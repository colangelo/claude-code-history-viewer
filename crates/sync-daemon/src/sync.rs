//! The sync pass: enumerate every provider via history-core, deliver each
//! changed session's records to the hub (which dedups), and advance the
//! checkpoint only after the hub acknowledges.
//!
//! Backfill and incremental are the same pass: a session with no checkpoint is
//! delivered in full. A changed session is re-parsed in full, but only the
//! messages after the last acknowledged one are SENT, when the current parse
//! still starts with exactly what the hub acknowledged (`tail_plan`); anything
//! else — a shrunk file, a rewritten prefix, an old checkpoint — is re-sent in
//! full, and the hub's idempotent ingest keeps that free of duplicates. A file
//! that disappears is simply not seen again — the daemon never issues deletes
//! (cumulative archive).
//!
//! Why the tail (#49): re-sending whole sessions meant ~99.8 % of what reached
//! pg1 was rows it already had — ~522k messages in 10 minutes for ~1k new ones,
//! a steady ~4.5 MB/s (2026-10-09). Parsing only the appended bytes is a further
//! optimization, not done: the parse is local and cheap next to the wire.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use archive_protocol::{IngestBatch, IngestMessage, IngestResponse, MachineInfo};
use history_core::providers::{self, ProviderId};
use sha2::{Digest, Sha256};

use crate::checkpoint::{Checkpoint, FileState};
use crate::client::HubClient;
use crate::convert::{to_ingest_message, to_ingest_project, to_ingest_session};
use crate::identity::Identity;
use crate::path_exclude::PathExclude;

/// Default hard deadline for a single `client.ingest()` call, independent of
/// whatever the `HubClient` implementation does internally — defense in depth
/// against a `HubClient` that hangs for any reason. Overridable via
/// `CCHV_INGEST_DEADLINE_SECS`.
const DEFAULT_INGEST_DEADLINE_SECS: u64 = 600;

/// Read a positive-integer-seconds env var, falling back to `default_secs`
/// when unset or invalid.
fn env_duration_secs(var: &str, default_secs: u64) -> Duration {
    std::env::var(var)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&secs| secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(default_secs))
}

/// Run `client.ingest(batch)` under a hard deadline. A `HubClient` that never
/// resolves (for any reason) must never wedge the sync loop — this is what
/// bounds it regardless of the client implementation.
async fn ingest_with_deadline<C: HubClient>(
    client: &C,
    batch: &IngestBatch,
    deadline: Duration,
) -> anyhow::Result<IngestResponse> {
    if let Ok(result) = tokio::time::timeout(deadline, client.ingest(batch)).await {
        result
    } else {
        tracing::warn!(?deadline, "ingest exceeded per-batch deadline");
        anyhow::bail!("ingest exceeded per-batch deadline of {deadline:?}")
    }
}

#[derive(Debug, Default, Clone)]
pub struct SyncStats {
    pub sessions_scanned: usize,
    pub sessions_synced: usize,
    pub sessions_skipped: usize,
    /// Changed sessions not attempted this pass because they are inside a
    /// delivery-failure backoff window (see `checkpoint::FailState`).
    pub sessions_deferred: usize,
    pub messages_delivered: usize,
    /// Messages of changed sessions NOT sent because the hub had already
    /// acknowledged them on an earlier pass (#49).
    pub messages_already_acknowledged: usize,
    /// Changed sessions whose acknowledged prefix no longer matched the parse,
    /// so they were re-sent in full (#49). Each is logged, counts only.
    pub digest_misses: usize,
    /// Projects skipped whole because `project_path_exclude` matched them.
    pub projects_path_excluded: usize,
    /// An empty batch was sent because nothing else was delivered this pass: it
    /// moves the machine's `last_seen`, so an idle machine reads "daemon alive".
    pub heartbeat_sent: bool,
    pub errors: usize,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// File size + mtime(ms), or `None` if the path can't be stat'd (e.g. a virtual
/// path) — in which case the session is treated as always-changed.
fn file_meta(path: &str) -> Option<(u64, u64)> {
    let md = std::fs::metadata(path).ok()?;
    let mtime = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    Some((md.len(), mtime))
}

/// Messages per diagnostic chunk digest.
const CHUNK: usize = 64;

/// Providers whose parser merges a tool result into the assistant message that
/// made the call, however late the result arrives. That rewrites an
/// already-acknowledged message, so the last messages are never trusted as
/// acknowledged: they are re-sent (the hub dedups) and kept out of the digest.
const SETTLE_WINDOW: usize = 64;

fn settle_window(provider: &str) -> usize {
    match provider {
        "codex" | "openinterpreter" | "copilot" => SETTLE_WINDOW,
        _ => 0,
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn digest_of(messages: &[IngestMessage]) -> Sha256 {
    let mut h = Sha256::new();
    for m in messages {
        h.update(m.message_key.as_bytes());
        h.update([0]);
    }
    h
}

/// Digest of a run of message keys: the identity of what the hub acknowledged
/// for a session. Keys are deterministic per position (`convert::message_key`),
/// so an unchanged prefix reproduces it exactly.
fn prefix_digest(messages: &[IngestMessage]) -> String {
    hex(&digest_of(messages).finalize())
}

fn chunk_digests(messages: &[IngestMessage]) -> Vec<String> {
    messages
        .chunks(CHUNK)
        .map(|c| hex(&digest_of(c).finalize()[..8]))
        .collect()
}

/// What to checkpoint after a successful delivery of `messages`.
fn acknowledged(provider: &str, messages: &[IngestMessage]) -> (usize, String, Vec<String>) {
    let len = messages.len().saturating_sub(settle_window(provider));
    (
        len,
        prefix_digest(&messages[..len]),
        chunk_digests(&messages[..len]),
    )
}

/// Where this pass starts sending, and why it could not start later.
struct TailPlan {
    start: usize,
    /// Set when a digest existed but the parse no longer reproduces it.
    miss: Option<DigestMiss>,
}

/// Why the acknowledged prefix could not be reused.
#[derive(Clone, Copy)]
enum DigestMiss {
    /// The file shrank or has fewer messages than were acknowledged.
    Shrunk,
    /// A prefix key changed (a rewrite): the index of the first message of the
    /// first differing chunk (at most `CHUNK - 1` before the first differing
    /// key), when it could be narrowed.
    Rewritten(Option<usize>),
}

/// Index of the first message this pass must send. Past what the hub already
/// acknowledged when the current parse is a plain append of it; 0 (a full
/// re-send, which the hub dedups) whenever that cannot be shown: no checkpoint,
/// an entry from before #49 with no digest, a file that shrank, fewer messages
/// than acknowledged, or a prefix whose keys changed (a rewrite).
fn tail_plan(prev: Option<&FileState>, size: u64, messages: &[IngestMessage]) -> TailPlan {
    let full = |miss| TailPlan { start: 0, miss };
    let Some(prev) = prev else { return full(None) };
    let Some(acked) = prev.prefix_digest.as_deref() else {
        return full(None);
    };
    let len = prev.digest_len.unwrap_or(prev.message_count);
    if size < prev.size || messages.len() < len {
        return full(Some(DigestMiss::Shrunk));
    }
    if prefix_digest(&messages[..len]) == acked {
        return TailPlan {
            start: len,
            miss: None,
        };
    }
    let first_bad = chunk_digests(&messages[..len])
        .iter()
        .zip(&prev.chunk_digests)
        .position(|(now, then)| now != then)
        .map(|i| i * CHUNK);
    full(Some(DigestMiss::Rewritten(first_bad)))
}

/// Run one full sync pass and return what happened. `exclude` lists providers
/// whose discovery is skipped entirely on this machine (see
/// `DaemonConfig::providers_exclude`).
pub async fn run_once<C: HubClient>(
    client: &C,
    identity: &Identity,
    checkpoint: &mut Checkpoint,
    batch_max: usize,
    exclude: &[ProviderId],
) -> SyncStats {
    run_once_scoped(
        client,
        identity,
        checkpoint,
        batch_max,
        exclude,
        &PathExclude::default(),
        &[],
    )
    .await
}

/// [`run_once`], also skipping every project whose path `path_exclude`
/// matches, before any of its sessions is parsed (`project_path_exclude`).
pub async fn run_once_scoped<C: HubClient>(
    client: &C,
    identity: &Identity,
    checkpoint: &mut Checkpoint,
    batch_max: usize,
    exclude: &[ProviderId],
    path_exclude: &PathExclude,
    claude_extra_roots: &[PathBuf],
) -> SyncStats {
    let mut stats = SyncStats::default();
    let machine = MachineInfo {
        machine_id: identity.machine_id,
        hostname: identity.hostname.clone(),
        os: Some(std::env::consts::OS.to_string()),
    };
    let mut fp_cache = crate::git_fingerprint::FingerprintCache::default();

    let mut projects = providers::scan_all_projects_except(exclude);
    if !exclude.contains(&ProviderId::Claude) {
        for root in claude_extra_roots {
            match providers::claude::scan_projects(&root.to_string_lossy()) {
                Ok(found) => projects.extend(found.into_iter().map(|mut p| {
                    p.provider = Some(ProviderId::Claude.as_str().to_string());
                    p
                })),
                Err(e) => {
                    tracing::warn!(root = %root.display(), error = %e, "scan of an extra Claude folder failed");
                    stats.errors += 1;
                }
            }
        }
    }

    for project in projects {
        let Some(provider_str) = project.provider.clone() else {
            continue;
        };
        let Some(provider) = ProviderId::parse(&provider_str) else {
            continue;
        };
        let project_path = if project.actual_path.is_empty() {
            project.path.clone()
        } else {
            project.actual_path.clone()
        };
        if path_exclude.excludes(&project_path) {
            stats.projects_path_excluded += 1;
            continue;
        }

        let sessions = match providers::load_sessions(provider, &project.path, false) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(provider = %provider_str, error = %e, "load_sessions failed");
                stats.errors += 1;
                continue;
            }
        };
        // Git fingerprint for project identity — memoized per pass because
        // several providers usually map to the same directory.
        let fingerprint = fp_cache.get(&project_path);
        let ing_project =
            to_ingest_project(&provider_str, &project_path, &project, fingerprint.as_ref());

        for session in &sessions {
            stats.sessions_scanned += 1;
            let file = &session.file_path;
            // `file` may be a virtual locator; change detection stats its backing file.
            let meta = file_meta(&providers::source_file(provider, file));
            let (size, mtime) = meta.unwrap_or((0, 0));
            if meta.is_some() && checkpoint.is_unchanged(file, size, mtime) {
                stats.sessions_skipped += 1;
                continue;
            }

            // A session that has failed delivery every pass is not worth paying
            // the full retry ladder for on every pass; it waits out a widening
            // backoff instead. Checked before parsing, so a deferred session
            // costs a stat() and nothing more.
            if let Some(remaining) = checkpoint.defer_remaining_secs(file, size, mtime, now_ms()) {
                tracing::debug!(file = %file, retry_in_secs = remaining, "session deferred after repeated ingest failures");
                stats.sessions_deferred += 1;
                continue;
            }

            let messages = match providers::load_messages(provider, file) {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!(file = %file, error = %e, "load_messages failed");
                    stats.errors += 1;
                    continue;
                }
            };

            // Canonical session id: prefer the messages' own id so they link to
            // the session row; fall back to the session's ids.
            let sid = messages
                .first()
                .map(|m| m.session_id.clone())
                .filter(|s| !s.is_empty())
                .or_else(|| Some(session.actual_session_id.clone()).filter(|s| !s.is_empty()))
                .unwrap_or_else(|| session.session_id.clone());

            let ing_session = to_ingest_session(&provider_str, &project_path, &sid, session);
            let ing_messages: Vec<_> = messages
                .iter()
                .enumerate()
                .map(|(i, m)| {
                    let seq = i32::try_from(i).unwrap_or(i32::MAX);
                    to_ingest_message(&provider_str, &sid, seq, m)
                })
                .collect();

            // Every message is converted (keys and seq stay absolute), but only
            // the unacknowledged tail goes on the wire. An empty tail still
            // sends the session row, so its metadata keeps refreshing.
            let plan = tail_plan(checkpoint.files.get(file.as_str()), size, &ing_messages);
            let start = plan.start;
            stats.messages_already_acknowledged += start;
            if let Some(miss) = plan.miss {
                stats.digest_misses += 1;
                let first_diff = match miss {
                    DigestMiss::Shrunk => None,
                    DigestMiss::Rewritten(at) => at,
                };
                // Counts only: no keys, text, paths or session ids.
                tracing::info!(
                    provider = %provider_str,
                    messages = ing_messages.len(),
                    first_diff_chunk_start = ?first_diff,
                    chunk = CHUNK,
                    "acknowledged prefix no longer matches the parse; re-sending the session in full"
                );
            }
            let ok = deliver_session(
                client,
                &machine,
                &ing_project,
                &ing_session,
                &ing_messages[start..],
                batch_max,
                &mut stats,
            )
            .await;

            if ok {
                let (digest_len, digest, chunks) = acknowledged(&provider_str, &ing_messages);
                checkpoint.record(
                    file.clone(),
                    FileState {
                        size,
                        mtime_ms: mtime,
                        message_count: ing_messages.len(),
                        last_synced_ms: now_ms(),
                        prefix_digest: Some(digest),
                        digest_len: Some(digest_len),
                        chunk_digests: chunks,
                    },
                );
                if let Err(e) = checkpoint.save() {
                    tracing::error!(error = %e, "checkpoint save failed");
                }
                stats.sessions_synced += 1;
            } else {
                let streak = checkpoint.note_failure(file, size, mtime, now_ms());
                if streak == crate::checkpoint::FAILURE_GRACE {
                    // One loud line at the moment a session goes from "flaky" to
                    // "chronically failing" — the per-pass skips are debug-level.
                    tracing::warn!(
                        file = %file,
                        consecutive_failures = streak,
                        "session entering ingest backoff; it will be retried on a widening schedule"
                    );
                }
                if let Err(e) = checkpoint.save() {
                    tracing::error!(error = %e, "checkpoint save failed");
                }
                stats.errors += 1;
            }
        }
    }
    // A pass that delivered no session still tells the hub the daemon is alive:
    // `machines.last_seen` moves only on an ingest, so an idle machine would
    // read stale on `/v1/healthz/ingest` for as long as it has no sessions.
    if stats.sessions_synced == 0 {
        let beat = IngestBatch {
            machine,
            projects: vec![],
            sessions: vec![],
            messages: vec![],
        };
        let deadline = env_duration_secs("CCHV_INGEST_DEADLINE_SECS", DEFAULT_INGEST_DEADLINE_SECS);
        match ingest_with_deadline(client, &beat, deadline).await {
            Ok(_) => stats.heartbeat_sent = true,
            Err(e) => tracing::warn!(error = %e, "heartbeat ingest failed"),
        }
    }
    stats
}

/// Byte budget for one ingest batch's messages. The hub caps request bodies
/// (32 MiB today); count-only chunking blew through it on old sessions with
/// huge messages (413s during Time Machine backfills). Overridable via
/// `CCHV_INGEST_MAX_BATCH_BYTES`.
const DEFAULT_MAX_BATCH_BYTES: usize = 8 * 1024 * 1024;

fn max_batch_bytes() -> usize {
    std::env::var("CCHV_INGEST_MAX_BATCH_BYTES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&b| b > 0)
        .unwrap_or(DEFAULT_MAX_BATCH_BYTES)
}

/// Split messages into chunks bounded by count AND serialized size. A single
/// message over the byte budget still ships (alone) — the hub is the arbiter
/// of a hard reject, and hiding it here would silently drop history.
fn chunk_by_count_and_bytes(
    messages: &[archive_protocol::IngestMessage],
    batch_max: usize,
    byte_max: usize,
) -> Vec<&[archive_protocol::IngestMessage]> {
    let mut chunks = Vec::new();
    let mut start = 0;
    let mut bytes = 0usize;
    for (i, m) in messages.iter().enumerate() {
        let size = serde_json::to_vec(m).map(|v| v.len()).unwrap_or(0);
        let count_full = i - start >= batch_max.max(1);
        let bytes_full = i > start && bytes + size > byte_max;
        if count_full || bytes_full {
            chunks.push(&messages[start..i]);
            start = i;
            bytes = 0;
        }
        bytes += size;
    }
    if start < messages.len() {
        chunks.push(&messages[start..]);
    }
    chunks
}

/// Deliver one session's project+session+messages, chunked. Returns false if any
/// batch failed (so the caller leaves the checkpoint un-advanced and retries
/// next pass — the hub dedups the re-delivery).
async fn deliver_session<C: HubClient>(
    client: &C,
    machine: &MachineInfo,
    project: &archive_protocol::IngestProject,
    session: &archive_protocol::IngestSession,
    messages: &[archive_protocol::IngestMessage],
    batch_max: usize,
    stats: &mut SyncStats,
) -> bool {
    let deadline = env_duration_secs("CCHV_INGEST_DEADLINE_SECS", DEFAULT_INGEST_DEADLINE_SECS);
    if messages.is_empty() {
        let batch = IngestBatch {
            machine: machine.clone(),
            projects: vec![project.clone()],
            sessions: vec![session.clone()],
            messages: vec![],
        };
        return match ingest_with_deadline(client, &batch, deadline).await {
            Ok(_) => true,
            Err(e) => {
                log_ingest_failure(session, &batch, 0, 1, &e);
                false
            }
        };
    }
    let chunks = chunk_by_count_and_bytes(messages, batch_max, max_batch_bytes());
    let chunk_total = chunks.len();
    for (chunk_index, chunk) in chunks.into_iter().enumerate() {
        let batch = IngestBatch {
            machine: machine.clone(),
            projects: vec![project.clone()],
            sessions: vec![session.clone()],
            messages: chunk.to_vec(),
        };
        match ingest_with_deadline(client, &batch, deadline).await {
            Ok(_) => stats.messages_delivered += chunk.len(),
            Err(e) => {
                log_ingest_failure(session, &batch, chunk_index, chunk_total, &e);
                return false;
            }
        }
    }
    true
}

/// Name the session that failed. Without these fields a failing session is
/// invisible in the log — the operator sees only "ingest failed" and cannot
/// tell *which* session (or how big its payload was) is wedging the backlog.
/// The re-serialization here only happens on the failure path.
fn log_ingest_failure(
    session: &archive_protocol::IngestSession,
    batch: &IngestBatch,
    chunk_index: usize,
    chunk_total: usize,
    error: &anyhow::Error,
) {
    let payload_bytes = serde_json::to_vec(batch).map(|v| v.len()).unwrap_or(0);
    tracing::error!(
        error = %error,
        provider = %session.provider,
        session_id = %session.session_id,
        file = session.file_path.as_deref().unwrap_or(""),
        chunk = chunk_index + 1,
        chunks = chunk_total,
        messages = batch.messages.len(),
        payload_bytes,
        "ingest failed"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(text_len: usize) -> archive_protocol::IngestMessage {
        archive_protocol::IngestMessage {
            provider: "claude".into(),
            session_id: "s".into(),
            message_key: "k".into(),
            uuid: None,
            parent_uuid: None,
            seq: 0,
            timestamp: None,
            message_type: None,
            role: None,
            model: None,
            stop_reason: None,
            input_tokens: None,
            output_tokens: None,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            cost_usd: None,
            duration_ms: None,
            is_sidechain: false,
            content: None,
            raw: serde_json::json!({}),
            search_text: Some("x".repeat(text_len)),
        }
    }

    #[test]
    fn chunks_respect_count_cap() {
        let msgs: Vec<_> = (0..10).map(|_| msg(10)).collect();
        let chunks = chunk_by_count_and_bytes(&msgs, 4, usize::MAX);
        let sizes: Vec<usize> = chunks.iter().map(|c| c.len()).collect();
        assert_eq!(sizes, vec![4, 4, 2]);
    }

    #[test]
    fn chunks_respect_byte_cap() {
        // Each message serializes to a bit over 1000 bytes; cap at ~2 messages.
        let msgs: Vec<_> = (0..5).map(|_| msg(1000)).collect();
        let per = serde_json::to_vec(&msgs[0]).unwrap().len();
        let chunks = chunk_by_count_and_bytes(&msgs, 500, per * 2);
        assert!(chunks.iter().all(|c| c.len() <= 2), "chunks: {chunks:?}");
        let total: usize = chunks.iter().map(|c| c.len()).sum();
        assert_eq!(total, 5, "no message lost");
    }

    #[test]
    fn oversized_single_message_ships_alone() {
        let msgs = vec![msg(10), msg(100_000), msg(10)];
        let chunks = chunk_by_count_and_bytes(&msgs, 500, 1000);
        let sizes: Vec<usize> = chunks.iter().map(|c| c.len()).collect();
        assert_eq!(sizes, vec![1, 1, 1]);
    }

    #[test]
    fn empty_input_yields_no_chunks() {
        let chunks = chunk_by_count_and_bytes(&[], 500, 1000);
        assert!(chunks.is_empty());
    }
}
