//! Journal entries: the distilled per-`(entry_date, project_path)` retrieval
//! units (issue #12).
//!
//! * `GET  /v1/journal/pending`  (read-auth) — data-derived work list of
//!   `(entry_date, project_path)` groups needing distillation.
//! * `POST /v1/journal/entries`  (machine-token) — validated upsert by group key.
//! * `GET  /v1/journal/entries`  (read-auth) — browse `entry`-status rows.
//! * `GET  /v1/journal/open-questions` lives in [`crate::journal_threads`].
//!
//! The `/v1/search` journal block ([`search_journal`]) lives here too, next to
//! the schema knowledge, and is called from [`crate::search`].
//!
//! All queries here are **runtime-checked** (`sqlx::query*` functions, not the
//! `query!` macros): the gate builds with `SQLX_OFFLINE=true` and no sqlx-cli,
//! so new compile-time-checked queries could not get their `.sqlx` metadata
//! regenerated. Runtime queries need no metadata.

use axum::extract::{Query, State};
use axum::Json;
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;

use crate::auth::{AuthedMachine, Authenticated};
use crate::error::HubError;
use crate::pagination::Page;
use crate::state::AppState;

/// Hour at which a logical day starts, applied in UTC. Sessions whose first
/// message falls before this hour count toward the previous calendar day, so
/// late-night work lands in the day it belongs to. Fixed default (04:00 UTC);
/// nothing existing needs reconfiguring to get it.
///
/// `pub(crate)` so `health::healthz_journal` folds days identically — the
/// journal-staleness check must see the exact same closed-day boundary the
/// distiller drains against.
pub(crate) const DAY_START_HOUR: i32 = 4;

/// The tag every text field of a non-general journal row starts with in read
/// responses (#84 review 3 M2, openspec/changes/journal-read-protection-tag).
/// The client's manager holds the same string as a routing content term, so a
/// transcript that quotes such a field routes protected. Single source: tests,
/// the distiller fixture and the release probe all take it from here.
pub const PROTECTION_TAG: &str = "[cchv:protected-journal]";

/// `text` with the protection tag in front, once (a field that already starts
/// with it, e.g. wording the model copied, is returned as is).
pub fn tag_text(text: String) -> String {
    if text.starts_with(PROTECTION_TAG) {
        text
    } else {
        format!("{PROTECTION_TAG} {text}")
    }
}

/// Tags every text field of a row whose counted route is not `general`.
#[derive(Clone, Copy)]
struct Protect(bool);

impl Protect {
    fn for_route(route: Option<&str>) -> Self {
        Self(route != Some("general"))
    }
    fn one(self, text: String) -> String {
        if self.0 {
            tag_text(text)
        } else {
            text
        }
    }
    fn opt(self, text: Option<String>) -> Option<String> {
        text.map(|t| self.one(t))
    }
    fn all(self, texts: Vec<String>) -> Vec<String> {
        texts.into_iter().map(|t| self.one(t)).collect()
    }
}

/// `route=general` on a journal read: only rows whose counted route is
/// `general`. No other value is accepted.
pub fn parse_route_filter(route: Option<&str>) -> Result<bool, HubError> {
    match route {
        None | Some("") => Ok(false),
        Some("general") => Ok(true),
        Some(other) => Err(HubError::BadRequest(format!(
            "unknown route `{other}` (expected general)"
        ))),
    }
}

/// The shared logical-day fold, as a CTE body.
///
/// A session belongs to every logical day on which it has **a message** — not to
/// the single day it started. Bucketing by `sessions.first_message_time` filed a
/// midnight-spanning session's entire content under its start date, so a session
/// running from the 19th into the 20th put a day of the 20th's work in the 19th's
/// entry and left it out of the 20th's altogether (#35).
///
/// Three call sites need this fold and must not disagree about it: the pending
/// work list, the write endpoint's provenance check, and `healthz_journal`. It
/// used to be written out three times, with comments asking the next reader to
/// keep the copies in step. It is written once here instead.
///
/// Bind positions are fixed: **`$1`** = `day_start_hour` (`int4`), **`$2`** = an
/// optional inclusive `from` date (`date`; `NULL` = archive start). Callers
/// number their own parameters from `$3`.
///
/// `$2` is pushed onto `messages."timestamp"`, not merely onto the computed
/// `entry_date`, so a bounded call does not scan the archive's whole history.
/// The two are exactly equivalent — `entry_date >= F` iff `ts >= F 00:00 UTC + H`
/// — because the fold is a constant shift.
///
/// `latest_arrival` rides along because `healthz_journal` needs it and the
/// grouping is already being done: it is a `max()` over rows this CTE groups
/// anyway, so it is free here and a second full pass over `messages` anywhere
/// else. Health used to take that second pass and it cost **6.9 s** against
/// **3.7 s** for the single-pass form, measured on the live archive — enough that
/// the endpoint intermittently timed out at the proxy and answered `502`.
///
/// It is also the more correct number. Computed from the group's *sessions*, a
/// midnight-spanning session hands the 19th an arrival timestamp belonging to the
/// 20th's data — the same misattribution this whole change exists to remove,
/// surviving in the one column nobody looked at. Computed here it is the latest
/// arrival of data **for that day**.
/// `work_mem` for the two statements that run [`SESSION_DAYS_CTE`], applied per
/// transaction by [`begin_fold_tx`].
///
/// The fold aggregates ~2.4 M rows over a 7-day window and **spills to disk at the
/// server default of 4 MB**: `external merge` sorts of ~35 MB in each of the leader
/// and its two parallel workers, 17,163 temp blocks written per call. At the health
/// monitor's 300 s cadence that is ~25 GB/day of temp write I/O spent answering a
/// check that usually returns nothing.
///
/// 64 MB is one step past the knee, and the knee is sharp because the entire win is
/// *whether the sort spills at all* — measured on pg1 2026-08-23, interleaved and
/// warm, `healthz_journal` runs **3,545 ms at 4 MB** and **2,333 / 2,251 / 2,298 /
/// 2,305 ms at 48 / 64 / 128 / 256 MB**. Nothing above the knee buys anything, so the
/// smallest safe value is the right one: `work_mem` is per *process*, and a parallel
/// plan spends it once per worker, so 64 MB bounds one request at ~192 MB where 256 MB
/// would allow ~768 MB.
///
/// This is the whole of #36's fix. A covering index was specced and measured against
/// this and is **deliberately not built**: it is worth a further ~5 % once the spill is
/// gone, for ~400 MB and a production DDL (`journal-query-floor`, #36 comment 7511).
pub const JOURNAL_FOLD_WORK_MEM: &str = "64MB";

/// Begin a transaction with [`JOURNAL_FOLD_WORK_MEM`] applied to it.
///
/// **`SET LOCAL`, never a bare `SET`.** These run on a pooled connection that is handed
/// straight back to unrelated statements; a session-level `SET` would leak this
/// allocation to every later query on that connection, which is how a targeted fix
/// becomes a server-wide memory change nobody remembers making. `SET LOCAL` is scoped to
/// the transaction, so the connection returns to the pool unchanged.
///
/// The caller may simply drop the transaction — both statements are read-only, so a
/// rollback and a commit are equivalent here; committing is done for clarity, not effect.
pub async fn begin_fold_tx(
    pool: &sqlx::PgPool,
) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    // `SET` takes no bind parameters, so this is formatted — from a crate constant with
    // no caller input anywhere in it.
    sqlx::query(&format!("SET LOCAL work_mem = '{JOURNAL_FOLD_WORK_MEM}'"))
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

pub(crate) const SESSION_DAYS_CTE: &str = r#"
    msg_days AS (
        SELECT
            ((m."timestamp" - make_interval(hours => $1::int))
                AT TIME ZONE 'UTC')::date  AS entry_date,
            s.project_id                   AS project_id,
            m.session_id                   AS session_id,
            max(m.created_at)              AS latest_arrival
        FROM messages m
        JOIN sessions s ON m.session_id = s.id
        WHERE m."timestamp" IS NOT NULL
          AND ($2::date IS NULL
               OR m."timestamp" >= (($2::date + make_interval(hours => $1::int))
                                       AT TIME ZONE 'UTC'))
        GROUP BY 1, 2, 3
    )
"#;

/// The half-open UTC window `[start, end)` of one logical day, under the same
/// fold as [`SESSION_DAYS_CTE`].
///
/// The provenance check needs the window as values rather than as SQL so it can
/// bind it into a per-session `EXISTS` probe, and it is the one piece of the fold
/// that is worth unit-testing directly.
pub(crate) fn day_bounds(
    entry_date: NaiveDate,
    day_start_hour: i32,
) -> (DateTime<Utc>, DateTime<Utc>) {
    let shift = chrono::Duration::hours(i64::from(day_start_hour));
    let start = entry_date
        .and_hms_opt(0, 0, 0)
        .expect("midnight is representable")
        .and_utc()
        + shift;
    (start, start + chrono::Duration::days(1))
}

/// Number of `topics` an `entry`-status row must carry (inclusive range).
const MIN_TOPICS: usize = 3;
const MAX_TOPICS: usize = 8;

// ---------------------------------------------------------------------------
// GET /v1/journal/pending
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct PendingParams {
    /// Inclusive lower bound on `entry_date` (`YYYY-MM-DD`).
    pub from: Option<String>,
    pub limit: Option<i64>,
}

/// One pending `(entry_date, project_path)` group, carrying the surrogate
/// session ids the distiller needs (so it takes no second lookup) and the
/// `as_of` snapshot to echo back in the entry POST: storing the snapshot taken
/// *before* the distiller reads any transcript makes dirty-detection cover the
/// whole read-generate-POST window (data committing anywhere inside it is not
/// visible in `as_of` → the group stays dirty).
#[derive(Debug, Serialize, FromRow)]
pub struct PendingGroup {
    pub entry_date: NaiveDate,
    pub project_path: String,
    pub session_ids: Vec<i64>,
    pub as_of: String,
    /// The hub's class of the group (security E3): `client` when any session
    /// is client, `unscanned` when any is not scanned under the current
    /// generation, else `lab`. Absent when client scope is off. The distiller
    /// sends anything but `lab` to the protected route only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_scope: Option<String>,
}

pub(crate) fn exclusion_clause(bind_index: usize) -> String {
    format!("AND NOT (g.project_path LIKE ANY(${bind_index}::text[]))")
}

fn parse_date(s: Option<&str>, which: &str) -> Result<Option<NaiveDate>, HubError> {
    match s {
        None => Ok(None),
        Some(v) => NaiveDate::parse_from_str(v, "%Y-%m-%d")
            .map(Some)
            .map_err(|_| HubError::BadRequest(format!("invalid `{which}` date (need YYYY-MM-DD)"))),
    }
}

/// Data-derived work list. A group is pending when it has archived sessions but
/// no journal row, **or** when a session's `ingest_xid` is not visible in the
/// row's `generated_snapshot` (dirty): that ingest committed after the entry's
/// snapshot was taken, so the entry cannot have seen its data — commit-order
/// exact, immune to wall-clock interleaving — **or** when the stored entry's
/// `session_ids` are not the set the group computes today (provenance drift).
///
/// The ingest test is asked of **that day's messages**, via `messages.ingest_xid`
/// (migration 0008). It used to be asked of `sessions.ingest_xid`, which was the
/// right granularity only while a session belonged to one group. Once a session
/// belonged to every day it had messages on, one still-running session re-dirtied
/// every day it had ever touched, on every ingest — frozen days re-distilled
/// forever, `healthz/journal` permanently 503 (#37). The mechanism is unchanged
/// and deliberately so: still `pg_visible_in_snapshot`, still commit-order exact,
/// just asked about the right rows. A NULL `ingest_xid` is a row predating the
/// migration and counts as visible.
///
/// Drift is what repairs history written under the old session-start fold, and
/// it repairs it the same way everything else here works: from the data, not
/// from an operator remembering to pass a flag. A group re-distilled with the
/// right set stops matching and never comes back. The comparison is by value, so
/// both sides must be canonical — `grp` aggregates `ORDER BY`, and `upsert`
/// stores the sorted, deduplicated ids.
///
/// Groups on the still-open logical day are excluded. Newest-first, honoring
/// `from` + `limit`.
pub async fn pending(
    auth: Authenticated,
    State(state): State<AppState>,
    Query(params): Query<PendingParams>,
) -> Result<Json<Vec<PendingGroup>>, HubError> {
    let from = parse_date(params.from.as_deref(), "from")?;
    // A lab reader lists only groups whose every session it may see; the
    // distiller reads with its client-read token and lists all.
    let visible = auth.visibility(&state).all_sessions_ok("g.session_ids");
    let page = Page::from(params.limit, None);

    let mut tx = begin_fold_tx(&state.pool).await?;
    let rows = sqlx::query_as::<_, PendingGroup>(&format!(
        r#"
        WITH {SESSION_DAYS_CTE},
        grp AS (
            SELECT d.entry_date                                  AS entry_date,
                   p.project_path                                AS project_path,
                   array_agg(d.session_id ORDER BY d.session_id) AS session_ids
            FROM msg_days d
            JOIN projects p ON d.project_id = p.id
            GROUP BY 1, 2
        )
        SELECT g.entry_date, g.project_path, g.session_ids,
               pg_current_snapshot()::text AS as_of,
               CASE WHEN $4::bool THEN
                 CASE
                   WHEN EXISTS (SELECT 1 FROM sessions cs WHERE cs.id = ANY(g.session_ids)
                                 AND cs.client_class IS NOT NULL AND cs.client_class <> 'none')
                     THEN 'client'
                   WHEN EXISTS (SELECT 1 FROM sessions cs WHERE cs.id = ANY(g.session_ids)
                                 AND (cs.client_class IS NULL
                                      OR cs.client_gen IS DISTINCT FROM $5::text))
                     THEN 'unscanned'
                   ELSE 'lab'
                 END
               END AS client_scope
        FROM grp g
        LEFT JOIN journal_entries j
            ON j.entry_date = g.entry_date
           AND j.project_path = g.project_path
        WHERE g.entry_date
                < ((now() - make_interval(hours => $1::int)) AT TIME ZONE 'UTC')::date
          AND (j.id IS NULL
               OR j.session_ids IS DISTINCT FROM g.session_ids
               OR EXISTS (
                    SELECT 1
                    FROM messages m
                    WHERE m.session_id = ANY(g.session_ids)
                      AND m."timestamp" >= ((g.entry_date
                            + make_interval(hours => $1::int)) AT TIME ZONE 'UTC')
                      AND m."timestamp" <  ((g.entry_date + 1
                            + make_interval(hours => $1::int)) AT TIME ZONE 'UTC')
                      AND m.ingest_xid IS NOT NULL
                      AND NOT pg_visible_in_snapshot(
                                m.ingest_xid, j.generated_snapshot)))
          AND {visible}
          {exclusions}
        ORDER BY g.entry_date DESC, g.project_path DESC
        LIMIT $3
        "#,
        exclusions = exclusion_clause(6),
    ))
    .bind(DAY_START_HOUR)
    .bind(from)
    .bind(page.limit)
    .bind(state.client_scope.is_some())
    .bind(
        state
            .client_scope
            .as_ref()
            .and_then(|c| c.snapshot().generation().map(str::to_string)),
    )
    .bind(&state.journal.exclude_patterns)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok(Json(rows))
}

// ---------------------------------------------------------------------------
// POST /v1/journal/entries
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct EntryPayload {
    pub entry_date: NaiveDate,
    pub project_path: String,
    /// `"entry"` or `"skip"`.
    pub status: String,
    #[serde(default)]
    pub headline: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub topics: Vec<String>,
    #[serde(default)]
    pub open_questions: Vec<String>,
    #[serde(default)]
    pub session_ids: Vec<i64>,
    #[serde(default)]
    pub model: Option<String>,
    /// One optional thread id per open question, same order (#15): `null` (or the
    /// whole field absent) = a new thread, whose id the hub assigns.
    #[serde(default)]
    pub open_question_threads: Option<Vec<Option<i64>>>,
    /// Threads this day's work settled (#15).
    #[serde(default)]
    pub resolved_threads: Vec<i64>,
    /// The `as_of` snapshot echoed from `GET /v1/journal/pending`. When set,
    /// dirty-detection is anchored to the moment the distiller *read* the
    /// group; when omitted (manual callers, tests) it defaults to POST time.
    #[serde(default)]
    pub as_of: Option<String>,
    /// The route the entry was generated on, `general` or `protected` (#84
    /// finding #12). Absent (an older distiller) is stored as none, which the
    /// thread fold treats as protected origin.
    #[serde(default)]
    pub route: Option<String>,
}

/// Build the flattened FTS text for an entry. Covers the prose (headline,
/// summary, topics, and open questions) AND the entry's identifying fields —
/// `entry_date`, `project_path`, and the session ids — so `/v1/search` can find
/// a journal row by any of them, as the search contract requires.
fn entry_search_text(p: &EntryPayload) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.push(p.entry_date.format("%Y-%m-%d").to_string());
    parts.push(p.project_path.clone());
    if let Some(h) = &p.headline {
        parts.push(h.clone());
    }
    if let Some(s) = &p.summary {
        parts.push(s.clone());
    }
    parts.extend(p.topics.iter().cloned());
    parts.extend(p.open_questions.iter().cloned());
    parts.extend(p.session_ids.iter().map(i64::to_string));
    parts.join(" ")
}

/// Validated upsert by `(entry_date, project_path)`. Machine-token auth (same
/// model as ingest). Invalid payloads are rejected with a `4xx` and no write.
pub async fn create(
    _machine: AuthedMachine,
    State(state): State<AppState>,
    Json(payload): Json<EntryPayload>,
) -> Result<Json<serde_json::Value>, HubError> {
    // -- validate ----------------------------------------------------------
    let is_skip = match payload.status.as_str() {
        "entry" => false,
        "skip" => true,
        other => {
            return Err(HubError::BadRequest(format!(
                "unknown status `{other}` (expected `entry` or `skip`)"
            )))
        }
    };

    if !is_skip {
        let headline = payload.headline.as_deref().unwrap_or("").trim();
        if headline.is_empty() {
            return Err(HubError::BadRequest(
                "entry status requires a headline".into(),
            ));
        }
        let summary = payload.summary.as_deref().unwrap_or("").trim();
        if summary.is_empty() {
            return Err(HubError::BadRequest(
                "entry status requires a summary".into(),
            ));
        }
        let n = payload.topics.len();
        if !(MIN_TOPICS..=MAX_TOPICS).contains(&n) {
            return Err(HubError::BadRequest(format!(
                "entry status requires between {MIN_TOPICS} and {MAX_TOPICS} topics (got {n})"
            )));
        }
        // The spec requires every entry to record the model that generated it.
        if payload.model.as_deref().unwrap_or("").trim().is_empty() {
            return Err(HubError::BadRequest(
                "entry status requires a non-empty model".into(),
            ));
        }
    }

    match payload.route.as_deref() {
        None | Some("general" | "protected") => {}
        Some(other) => {
            return Err(HubError::BadRequest(format!(
                "unknown route `{other}` (expected `general` or `protected`)"
            )))
        }
    }

    // Session provenance is mandatory for BOTH statuses: an entry distills real
    // archived sessions, and a skip watermark must record which sessions it
    // judged. An empty set would let a caller clear pending with no drill-down
    // provenance, so reject it.
    if payload.session_ids.is_empty() {
        return Err(HubError::BadRequest(
            "session_ids must reference at least one archived session".into(),
        ));
    }
    let mut ids = payload.session_ids.clone();
    ids.sort_unstable();
    ids.dedup();

    // Provenance must be exact: every referenced session must BELONG to the
    // posted (entry_date, project_path) group — same logical-day fold as the
    // pending query — and the set must COVER the whole group. Membership stops
    // a mismatched id (existing, but from another project/date) from clearing
    // a group it never distilled; coverage stops a partial set from
    // watermarking sessions it never saw. A group that grew between the
    // distiller's pending read and this POST is therefore rejected — correct,
    // since the group is dirty again anyway and re-distills next run.
    //
    // Membership is now "has a message inside the day", which is a question
    // about `messages`, not about `sessions`. Asked directly — scan the day's
    // messages for the project — it costs **6.6 s** on the live archive, once
    // per POST, up to 50 POSTs a tick. So narrow first on the two bounds
    // `sessions` already stores: only a session whose span overlaps the day can
    // possibly have a message in it, which leaves a handful of candidates, each
    // settled by one 0.115 ms index probe. Measured on the worst group in the
    // archive (54 sessions): **10.8 ms**.
    let (day_start, day_end) = day_bounds(payload.entry_date, DAY_START_HOUR);
    let group_ids: Vec<i64> = sqlx::query_scalar(
        r#"
        SELECT s.id
        FROM sessions s
        JOIN projects p ON s.project_id = p.id
        WHERE p.project_path = $1
          AND s.first_message_time < $3
          AND s.last_message_time >= $2
          AND EXISTS (
                SELECT 1 FROM messages m
                WHERE m.session_id = s.id
                  AND m."timestamp" >= $2
                  AND m."timestamp" <  $3)
        ORDER BY s.id
        "#,
    )
    .bind(&payload.project_path)
    .bind(day_start)
    .bind(day_end)
    .fetch_all(&state.pool)
    .await?;
    if ids.iter().any(|id| !group_ids.contains(id)) {
        return Err(HubError::BadRequest(
            "one or more session ids have no message in this (entry_date, project_path) group"
                .into(),
        ));
    }
    if group_ids.iter().any(|id| !ids.contains(id)) {
        return Err(HubError::BadRequest(
            "incomplete provenance: session_ids must cover every archived session in the group"
                .into(),
        ));
    }

    // Validate the optional `as_of` snapshot before it reaches the INSERT (a
    // bad cast inside the write would surface as a 500, not a client error).
    if let Some(snap) = payload.as_of.as_deref() {
        sqlx::query_scalar::<_, String>("SELECT ($1::pg_snapshot)::text")
            .bind(snap)
            .fetch_one(&state.pool)
            .await
            .map_err(|_| {
                HubError::BadRequest("invalid `as_of` (expected a pg_snapshot string)".into())
            })?;
    }

    // A `general` entry may not continue or resolve a thread that is not of
    // general origin as of its own date (#84 #12, review M5): that thread's
    // wording came from a protected entry, and only a protected call may carry
    // it on. The distiller never offers such a thread; this holds it here too.
    if !is_skip && payload.route.as_deref() == Some("general") {
        let referenced: Vec<i64> = payload
            .open_question_threads
            .iter()
            .flatten()
            .flatten()
            .chain(payload.resolved_threads.iter())
            .copied()
            .collect();
        let refused = crate::journal_threads::not_general_origin(
            &state.pool,
            payload.entry_date,
            &payload.project_path,
            &referenced,
        )
        .await?;
        if !refused.is_empty() {
            return Err(HubError::BadRequest(format!(
                "a general entry may not continue or resolve {} thread(s) of protected origin: {refused:?}",
                refused.len()
            )));
        }
    }

    // Thread links (#15): validated and given ids before anything is written.
    // Skip rows carry none.
    let (thread_ids, resolved_threads) = if is_skip {
        (Vec::new(), Vec::new())
    } else {
        crate::journal_threads::resolve_links(
            &state.pool,
            payload.entry_date,
            &payload.project_path,
            &payload.open_questions,
            payload.open_question_threads.as_deref(),
            &payload.resolved_threads,
        )
        .await?
    };

    // -- upsert ------------------------------------------------------------
    // Skip rows carry no content and no FTS text (they never surface in browse
    // or search); entries carry the flattened search_text.
    let (headline, summary, search_text) = if is_skip {
        (None, None, None)
    } else {
        let st = entry_search_text(&payload);
        (payload.headline.clone(), payload.summary.clone(), Some(st))
    };
    let topics: Vec<String> = if is_skip {
        Vec::new()
    } else {
        payload.topics.clone()
    };
    let open_questions: Vec<String> = if is_skip {
        Vec::new()
    } else {
        payload.open_questions.clone()
    };

    // Client scope (R2-B): the sessions of a protected entry are one family.
    // Before the entry is written, so a failure leaves them client, never lab.
    if state.client_scope.is_some() && payload.route.as_deref() == Some("protected") {
        sqlx::query(
            "UPDATE sessions SET client_class = 'family:protected-entry', client_rev = client_rev + 1
             WHERE id = ANY($1) AND (client_class IS NULL OR client_class = 'none')",
        )
        .bind(&payload.session_ids)
        .execute(&state.pool)
        .await?;
    }

    // `generated_snapshot` anchors dirty-detection: sessions whose `ingest_xid`
    // is not visible in it are dirty. The distiller echoes the `as_of` snapshot
    // it received from the pending endpoint (taken BEFORE it read any
    // transcript), so data committing anywhere in the read-generate-POST window
    // keeps the group dirty; callers that omit it (tests, manual) anchor to
    // POST time. `generated_at` stays as the human-facing timestamp.
    // `generated_at` and `route_at` come from one `statement_timestamp()`, so
    // they are equal exactly when the route was written with the row; a hub
    // that predates `route` rewrites `generated_at` alone (#84 #12, review M6).
    sqlx::query(
        r"
        INSERT INTO journal_entries
            (entry_date, project_path, status, headline, summary, topics,
             open_questions, session_ids, model, generated_at, generated_snapshot,
             search_text, open_question_threads, resolved_threads, route, route_at)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, statement_timestamp(),
                coalesce($10::pg_snapshot, pg_current_snapshot()), $11, $12, $13,
                $14, statement_timestamp())
        ON CONFLICT (entry_date, project_path)
        DO UPDATE SET status             = excluded.status,
                      headline           = excluded.headline,
                      summary            = excluded.summary,
                      topics             = excluded.topics,
                      open_questions     = excluded.open_questions,
                      session_ids        = excluded.session_ids,
                      model              = excluded.model,
                      generated_at       = statement_timestamp(),
                      generated_snapshot = excluded.generated_snapshot,
                      search_text        = excluded.search_text,
                      open_question_threads = excluded.open_question_threads,
                      resolved_threads   = excluded.resolved_threads,
                      route              = excluded.route,
                      route_at           = statement_timestamp()
        ",
    )
    .bind(payload.entry_date)
    .bind(&payload.project_path)
    .bind(&payload.status)
    .bind(headline)
    .bind(summary)
    .bind(&topics)
    .bind(&open_questions)
    // `ids`, not `payload.session_ids`: stored provenance must be canonical
    // (sorted, deduplicated) because `pending` now compares it **by value** to
    // detect drift. Every row written so far happens to be sorted — the
    // distiller posts the pending list's order, which is sorted — so this
    // repairs nothing; it makes the invariant hold by construction rather than
    // by the caller's good manners.
    .bind(&ids)
    .bind(&payload.model)
    .bind(&payload.as_of)
    .bind(search_text)
    .bind(&thread_ids)
    .bind(&resolved_threads)
    .bind(&payload.route)
    .execute(&state.pool)
    .await?;

    // Fresh content should become semantically searchable promptly: nudge the
    // embedding sweep (no-op when no sweeper is running).
    state.embed_nudge.notify_one();

    Ok(Json(serde_json::json!({ "status": "ok" })))
}

// ---------------------------------------------------------------------------
// POST /v1/journal/ticks
// ---------------------------------------------------------------------------

/// How long tick records are kept. Long enough to answer "has this thing run
/// this week", short enough that the table never becomes something anyone has to
/// think about: at ~24 ticks/day this is a few hundred rows.
const TICK_RETENTION_DAYS: i64 = 30;

/// A distiller announcing that it ran.
#[derive(Debug, Deserialize)]
pub struct TickPayload {
    /// `forward`, `backfill`, or `paused` with a reason.
    pub mode: String,
    /// Groups the tick found pending. Recorded before any LLM call, so it is the
    /// size of the work list — not of the work completed.
    pub groups_pending: i32,
    /// Which distiller copy is ticking (#40): the release version its script was
    /// cut at. Optional so a distiller that predates the field keeps ticking;
    /// absent reads back as `null`, which is itself the reading "an old
    /// distiller is ticking". Not validated against the hub's own version —
    /// skew is a *reading*, not an error, and seeing it is the whole point.
    #[serde(default)]
    pub distiller_version: Option<String>,
    /// Git blob id of the file that actually ran — `git hash-object` over its own
    /// bytes — so the log, this table and `/v1/healthz/journal` can be compared
    /// to `git rev-parse <rev>:scripts/cchv-distill.py` without an ssh. Exactly
    /// 40 lowercase hex when present; anything else is rejected, because a
    /// malformed identity is worse than none — it reads as one.
    #[serde(default)]
    pub distiller_blob: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

/// A pause reason is free text that a reader may see (security M2, 2026-11-30):
/// no control, zero-width or bidirectional-override characters, and nothing the
/// credential detector flags, so a pasted token or error line is refused, not stored.
fn validate_reason(reason: &str) -> Result<(), HubError> {
    let bad_char = reason.chars().any(|c| {
        c.is_control()
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
    });
    if bad_char {
        return Err(HubError::BadRequest(
            "reason must not contain control, zero-width or bidirectional characters".into(),
        ));
    }
    if !crate::redact::scan(reason).is_empty() {
        return Err(HubError::BadRequest(
            "reason looks like it holds a credential; describe the pause without pasting one"
                .into(),
        ));
    }
    Ok(())
}

/// `1.2.3`, with an optional `-suffix` of letters, digits, dots and hyphens, 32 characters at most.
fn is_semver(s: &str) -> bool {
    let (core, suffix) = match s.split_once('-') {
        Some((core, suffix)) => (core, Some(suffix)),
        None => (s, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    s.len() <= 32
        && parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        && suffix.map_or(true, |x| {
            !x.is_empty()
                && x.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        })
}

fn is_git_blob_id(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Records one distiller tick. Machine-token auth, same model as the entry
/// upsert: this is a write, and only the jobs that hold an ingest token have any
/// business claiming a tick happened.
///
/// **Why the distiller has to tell us at all.** Its only other hub interaction
/// per tick is `GET /v1/journal/pending`, which writes nothing, so an idle tick
/// leaves no trace and "ticking hourly into an empty work list" is
/// indistinguishable from "has not run since Tuesday". Deriving liveness from
/// `journal_entries.generated_at` instead does not work: that moves only when a
/// tick both had work *and* succeeded at it, which is the same ambiguity one
/// level down.
///
/// Recorded at the *start* of the work, so it asserts exactly one thing — a
/// distiller reached the hub and got a work list. Whether the work then got done
/// is what `pending` and `/v1/healthz/journal` already answer; pairing the two
/// signals is what separates "running but not draining" from "not running".
pub async fn record_tick(
    _machine: AuthedMachine,
    State(state): State<AppState>,
    Json(payload): Json<TickPayload>,
) -> Result<Json<serde_json::Value>, HubError> {
    if !matches!(payload.mode.as_str(), "forward" | "backfill" | "paused") {
        return Err(HubError::BadRequest(format!(
            "unknown mode `{}` (expected `forward`, `backfill`, or `paused`)",
            payload.mode
        )));
    }
    if payload.mode == "paused" {
        if !payload
            .reason
            .as_deref()
            .is_some_and(|reason| !reason.trim().is_empty() && reason.chars().count() <= 500)
        {
            return Err(HubError::BadRequest(
                "reason must contain 1 to 500 characters for paused mode".into(),
            ));
        }
    } else if payload.reason.is_some() {
        return Err(HubError::BadRequest(
            "reason is only allowed for paused mode".into(),
        ));
    }
    if let Some(reason) = payload.reason.as_deref() {
        validate_reason(reason)?;
    }
    if let Some(version) = payload.distiller_version.as_deref() {
        if !is_semver(version) {
            return Err(HubError::BadRequest(
                "distiller_version must look like 1.2.3 (digits, dots, an optional -suffix)".into(),
            ));
        }
    }
    if payload.groups_pending < 0 {
        return Err(HubError::BadRequest(format!(
            "groups_pending must be non-negative, got {}",
            payload.groups_pending
        )));
    }
    if let Some(blob) = payload.distiller_blob.as_deref() {
        if !is_git_blob_id(blob) {
            return Err(HubError::BadRequest(format!(
                "distiller_blob must be a 40-character lowercase hex git blob id, got `{blob}`"
            )));
        }
    }

    let tick_at: DateTime<Utc> = sqlx::query_scalar(
        r"INSERT INTO distiller_ticks (mode, groups_pending, distiller_version, distiller_blob, reason)
          VALUES ($1, $2, $3, $4, $5)
          RETURNING tick_at",
    )
    .bind(&payload.mode)
    .bind(payload.groups_pending)
    .bind(&payload.distiller_version)
    .bind(&payload.distiller_blob)
    .bind(&payload.reason)
    .fetch_one(&state.pool)
    .await?;

    // Prune inline rather than from a separate job, which would be one more
    // thing to deploy and forget. Indexed, bounded, and one row per hour of
    // arrivals to keep ahead of.
    if let Err(e) = sqlx::query(
        r"DELETE FROM distiller_ticks
          WHERE tick_at < now() - make_interval(days => $1::int)",
    )
    .bind(i32::try_from(TICK_RETENTION_DAYS).unwrap_or(30))
    .execute(&state.pool)
    .await
    {
        // Never fail the record over housekeeping: the tick genuinely happened,
        // and a table that is a few rows too long harms nobody.
        tracing::warn!(error = %e, "distiller_ticks prune failed");
    }

    Ok(Json(
        serde_json::json!({ "status": "ok", "tick_at": tick_at }),
    ))
}

// ---------------------------------------------------------------------------
// GET /v1/journal/entries (browse)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct BrowseParams {
    /// Match `project_path`, or `identity:<key>` for server-side expansion
    /// to the identity's member + aliased paths.
    pub project: Option<String>,
    /// In identity scope: `false` excludes worktree-only member paths.
    pub include_worktrees: Option<bool>,
    /// Inclusive `entry_date` bounds (`YYYY-MM-DD`).
    pub from: Option<String>,
    pub to: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    /// `general`: only rows whose counted route is `general` (#19, C7 step 1).
    pub route: Option<String>,
}

/// A full `entry`-status journal row.
#[derive(Debug, Serialize, FromRow)]
pub struct JournalEntry {
    pub entry_date: NaiveDate,
    pub project_path: String,
    pub status: String,
    pub headline: Option<String>,
    pub summary: Option<String>,
    pub topics: Vec<String>,
    pub open_questions: Vec<String>,
    pub session_ids: Vec<i64>,
    pub model: Option<String>,
    pub generated_at: DateTime<Utc>,
    /// The counted route: `route` when written with the row, else null (#19).
    pub route: Option<String>,
}

impl JournalEntry {
    /// The response form: every text field of a non-general row tagged. The
    /// destructuring names every field, so a new one fails to compile until it
    /// is placed here (review F4).
    fn protected(self) -> Self {
        let Self {
            entry_date,
            project_path,
            status,
            headline,
            summary,
            topics,
            open_questions,
            session_ids,
            model,
            generated_at,
            route,
        } = self;
        let p = Protect::for_route(route.as_deref());
        Self {
            entry_date,
            project_path,
            status,
            headline: p.opt(headline),
            summary: p.opt(summary),
            topics: p.all(topics),
            open_questions: p.all(open_questions),
            session_ids,
            model,
            generated_at,
            route,
        }
    }
}

/// Browse `entry`-status rows, filterable by project and date range,
/// newest-first, paginated. Skip rows never surface.
pub async fn browse(
    auth: Authenticated,
    State(state): State<AppState>,
    Query(params): Query<BrowseParams>,
) -> Result<Json<Vec<JournalEntry>>, HubError> {
    let visible = auth.visibility(&state).entry_ok("");
    let from = parse_date(params.from.as_deref(), "from")?;
    let to = parse_date(params.to.as_deref(), "to")?;
    let general_only = parse_route_filter(params.route.as_deref())?;
    let page = Page::from(params.limit, params.offset);
    let scope = crate::identity_filter::resolve_project_scope(
        &state.pool,
        params.project.as_deref(),
        params.include_worktrees.unwrap_or(true),
    )
    .await?;

    let rows = sqlx::query_as::<_, JournalEntry>(&format!(
        r"
        SELECT entry_date, project_path, status, headline, summary, topics,
               open_questions, session_ids, model, generated_at,
               CASE WHEN route_at = generated_at THEN route END AS route
        FROM journal_entries
        WHERE status = 'entry'
          AND ($1::text IS NULL OR project_path = $1)
          AND ($6::text[] IS NULL OR project_path = ANY($6))
          AND ($2::date IS NULL OR entry_date >= $2)
          AND ($3::date IS NULL OR entry_date <= $3)
          AND (NOT $7 OR (route = 'general' AND route_at = generated_at))
          AND {visible}
        ORDER BY entry_date DESC, project_path DESC, id DESC
        LIMIT $4 OFFSET $5
        "
    ))
    .bind(&scope.plain)
    .bind(from)
    .bind(to)
    .bind(page.limit)
    .bind(page.offset)
    .bind(scope.paths.as_deref())
    .bind(general_only)
    .fetch_all(&state.pool)
    .await?;

    Ok(Json(
        rows.into_iter().map(JournalEntry::protected).collect(),
    ))
}

// ---------------------------------------------------------------------------
// journal block for GET /v1/search
// ---------------------------------------------------------------------------

/// One journal search hit. Carries the entry's identifying fields plus its
/// content and independent FTS rank.
#[derive(Debug, Serialize, FromRow)]
pub struct JournalHit {
    pub entry_date: NaiveDate,
    pub project_path: String,
    pub headline: Option<String>,
    pub summary: Option<String>,
    pub topics: Vec<String>,
    pub open_questions: Vec<String>,
    pub session_ids: Vec<i64>,
    pub model: Option<String>,
    pub generated_at: DateTime<Utc>,
    pub rank: f32,
    /// The counted route (see [`JournalEntry::route`]).
    pub route: Option<String>,
}

impl JournalHit {
    /// The response form; see [`JournalEntry::protected`].
    fn protected(self) -> Self {
        let Self {
            entry_date,
            project_path,
            headline,
            summary,
            topics,
            open_questions,
            session_ids,
            model,
            generated_at,
            rank,
            route,
        } = self;
        let p = Protect::for_route(route.as_deref());
        Self {
            entry_date,
            project_path,
            headline: p.opt(headline),
            summary: p.opt(summary),
            topics: p.all(topics),
            open_questions: p.all(open_questions),
            session_ids,
            model,
            generated_at,
            rank,
            route,
        }
    }
}

/// Journal retrieval mode for the `/v1/search` journal block. `Keyword` is
/// the default and byte-compatible with pre-mode behavior; the other two are
/// defined in `openspec/specs/semantic-search/spec.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalMode {
    Keyword,
    Semantic,
    Hybrid,
}

impl JournalMode {
    pub fn parse(s: Option<&str>) -> Result<Self, HubError> {
        match s.unwrap_or("keyword") {
            "keyword" => Ok(Self::Keyword),
            "semantic" => Ok(Self::Semantic),
            "hybrid" => Ok(Self::Hybrid),
            other => Err(HubError::BadRequest(format!(
                "unknown mode `{other}` (expected `keyword`, `semantic`, or `hybrid`)"
            ))),
        }
    }
}

/// Reciprocal-rank-fusion constant (the standard k=60): rank-based fusion
/// needs no score normalization between `ts_rank` and cosine.
const RRF_K: f64 = 60.0;

/// A keyword/semantic hit paired with its journal-row id (ids drive fusion
/// and are not serialized).
#[derive(FromRow)]
struct RankedRow {
    id: i64,
    #[sqlx(flatten)]
    hit: JournalHit,
}

/// Ranked journal block for `/v1/search`. Returns the hits plus a degraded
/// flag: `true` when a semantic/hybrid request fell back to keyword because
/// the embedder or embeddings were unavailable (never an error). The project
/// scope carries either a plain `project_path` match or a pre-resolved
/// identity path set (see `identity_filter`).
///
/// Every hit leaves in its response form: text fields of a non-general row
/// tagged (#19). `general_only` keeps only rows whose counted route is
/// `general`, in every mode.
#[allow(clippy::too_many_arguments)]
pub async fn search_journal(
    state: &AppState,
    vis: &crate::auth::Visibility,
    q: &str,
    scope: &crate::identity_filter::ProjectScope,
    limit: i64,
    offset: i64,
    mode: JournalMode,
    general_only: bool,
) -> Result<(Vec<JournalHit>, bool), HubError> {
    let (hits, degraded) =
        ranked_journal(state, vis, q, scope, limit, offset, mode, general_only).await?;
    Ok((
        hits.into_iter().map(JournalHit::protected).collect(),
        degraded,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn ranked_journal(
    state: &AppState,
    vis: &crate::auth::Visibility,
    q: &str,
    scope: &crate::identity_filter::ProjectScope,
    limit: i64,
    offset: i64,
    mode: JournalMode,
    general_only: bool,
) -> Result<(Vec<JournalHit>, bool), HubError> {
    if mode == JournalMode::Keyword {
        let hits = keyword_hits(state, vis, q, scope, limit, offset, general_only).await?;
        return Ok((hits.into_iter().map(|r| r.hit).collect(), false));
    }

    // Semantic ranking over the scoped active-model vectors; `None` = the
    // capability is unavailable right now → keyword results + degraded flag.
    let Some(ranked) = semantic_ranked(state, vis, q, scope, general_only).await? else {
        let hits = keyword_hits(state, vis, q, scope, limit, offset, general_only).await?;
        return Ok((hits.into_iter().map(|r| r.hit).collect(), true));
    };

    // `top_k` = offset+limit rows from each ranking fill the requested page
    // from either side.
    let top_k: i64 = offset.max(0) + limit.max(0);
    let (start, end) = (offset.max(0) as usize, top_k as usize);
    match mode {
        JournalMode::Keyword => unreachable!("handled above"),
        JournalMode::Semantic => {
            let page: Vec<(i64, f64)> = ranked
                .iter()
                .skip(start)
                .take(end - start)
                .map(|(id, sim)| (*id, f64::from(*sim)))
                .collect();
            Ok((hits_for_ranked(state, &page).await?, false))
        }
        JournalMode::Hybrid => {
            let keyword = keyword_hits(state, vis, q, scope, top_k, 0, general_only).await?;
            let mut scores: std::collections::HashMap<i64, f64> = std::collections::HashMap::new();
            let mut hit_by_id: std::collections::HashMap<i64, JournalHit> =
                std::collections::HashMap::new();
            for (pos, row) in keyword.into_iter().enumerate() {
                *scores.entry(row.id).or_default() += 1.0 / (RRF_K + (pos + 1) as f64);
                hit_by_id.insert(row.id, row.hit);
            }
            for (pos, (id, _sim)) in ranked.iter().take(end).enumerate() {
                *scores.entry(*id).or_default() += 1.0 / (RRF_K + (pos + 1) as f64);
            }
            let mut fused: Vec<(i64, f64)> = scores.into_iter().collect();
            fused.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(b.0.cmp(&a.0))
            });
            let page: Vec<(i64, f64)> = fused.into_iter().skip(start).take(end - start).collect();
            // Reuse hits already fetched by the keyword leg; fetch the rest.
            let missing: Vec<i64> = page
                .iter()
                .map(|(id, _)| *id)
                .filter(|id| !hit_by_id.contains_key(id))
                .collect();
            hit_by_id.extend(hits_by_ids(state, &missing).await?);
            let mut out = Vec::with_capacity(page.len());
            for (id, score) in page {
                if let Some(mut hit) = hit_by_id.remove(&id) {
                    hit.rank = score as f32;
                    out.push(hit);
                }
            }
            Ok((out, false))
        }
    }
}

/// The pre-mode FTS ranking, unchanged except for carrying the row id.
/// `skip` rows have a NULL `search_text` and are filtered out anyway, so
/// they never match. Prefix variant for plain queries (issue #19) — see
/// `fts::prefix_tsquery`.
async fn keyword_hits(
    state: &AppState,
    vis: &crate::auth::Visibility,
    q: &str,
    scope: &crate::identity_filter::ProjectScope,
    limit: i64,
    offset: i64,
    general_only: bool,
) -> Result<Vec<RankedRow>, HubError> {
    let prefix = crate::fts::prefix_tsquery(q);
    let visible = vis.entry_ok("");
    let hits = sqlx::query_as::<_, RankedRow>(&format!(
        r"
        WITH q AS (
            SELECT CASE
                WHEN $6::text IS NULL THEN websearch_to_tsquery('simple', $1)
                ELSE websearch_to_tsquery('simple', $1) || to_tsquery('simple', $6)
            END AS tsq
        )
        SELECT id, entry_date, project_path, headline, summary, topics,
               open_questions, session_ids, model, generated_at,
               ts_rank(text_search, q.tsq) AS rank,
               CASE WHEN route_at = generated_at THEN route END AS route
        FROM q, journal_entries
        WHERE status = 'entry'
          AND text_search @@ q.tsq
          AND ($2::text IS NULL OR project_path = $2)
          AND ($5::text[] IS NULL OR project_path = ANY($5))
          AND (NOT $7 OR (route = 'general' AND route_at = generated_at))
          AND {visible}
        ORDER BY rank DESC, entry_date DESC, id DESC
        LIMIT $3 OFFSET $4
        "
    ))
    .bind(q)
    .bind(&scope.plain)
    .bind(limit)
    .bind(offset)
    .bind(scope.paths.as_deref())
    .bind(prefix)
    .bind(general_only)
    .fetch_all(&state.pool)
    .await?;

    Ok(hits)
}

/// Full best-first semantic ranking of the scoped entries, or `None` when
/// the capability is unavailable (no embedder configured, embed failure, or
/// no active-model vectors in scope) — the caller degrades to keyword.
/// Exact in-process cosine over the whole (journal-scale) set; vectors whose
/// dimension mismatches the query are skipped defensively.
async fn semantic_ranked(
    state: &AppState,
    vis: &crate::auth::Visibility,
    q: &str,
    scope: &crate::identity_filter::ProjectScope,
    general_only: bool,
) -> Result<Option<Vec<(i64, f32)>>, HubError> {
    let Some(embedder) = state.embedder.as_ref() else {
        return Ok(None);
    };
    let query_vec = match embedder.embed(&crate::embed::query_text(q)) {
        Ok(v) => v,
        Err(e) => {
            tracing::debug!(error = %format!("{e:#}"), "query embed unavailable; degrading");
            return Ok(None);
        }
    };

    let visible = vis.entry_ok("je.");
    let rows = sqlx::query(&format!(
        r"
        SELECT e.journal_entry_id, e.embedding
        FROM journal_embeddings e
        JOIN journal_entries je ON je.id = e.journal_entry_id
        WHERE e.model = $1
          AND je.status = 'entry'
          AND ($2::text IS NULL OR je.project_path = $2)
          AND ($3::text[] IS NULL OR je.project_path = ANY($3))
          AND (NOT $4 OR (je.route = 'general' AND je.route_at = je.generated_at))
          AND {visible}
        "
    ))
    .bind(embedder.model_id())
    .bind(&scope.plain)
    .bind(scope.paths.as_deref())
    .bind(general_only)
    .fetch_all(&state.pool)
    .await?;

    let mut ranked: Vec<(i64, f32)> = rows
        .iter()
        .filter_map(|row| {
            use sqlx::Row;
            let id: i64 = row.get(0);
            let embedding: Vec<f32> = row.get(1);
            crate::embed::cosine(&query_vec, &embedding).map(|sim| (id, sim))
        })
        .collect();
    if ranked.is_empty() {
        return Ok(None);
    }
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b.0.cmp(&a.0))
    });
    Ok(Some(ranked))
}

/// Fetch full journal hits for `(id, score)` pairs, preserving the given
/// order and stamping `rank` with the mode's score.
async fn hits_for_ranked(
    state: &AppState,
    ranked: &[(i64, f64)],
) -> Result<Vec<JournalHit>, HubError> {
    let ids: Vec<i64> = ranked.iter().map(|(id, _)| *id).collect();
    let mut by_id = hits_by_ids(state, &ids).await?;
    Ok(ranked
        .iter()
        .filter_map(|(id, score)| {
            by_id.remove(id).map(|mut hit| {
                hit.rank = *score as f32;
                hit
            })
        })
        .collect())
}

/// Load journal hits keyed by row id (`rank` left at 0 for the caller to
/// stamp with the active mode's score).
async fn hits_by_ids(
    state: &AppState,
    ids: &[i64],
) -> Result<std::collections::HashMap<i64, JournalHit>, HubError> {
    if ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let rows = sqlx::query_as::<_, RankedRow>(
        r"
        SELECT id, entry_date, project_path, headline, summary, topics,
               open_questions, session_ids, model, generated_at,
               0.0::float4 AS rank,
               CASE WHEN route_at = generated_at THEN route END AS route
        FROM journal_entries
        WHERE id = ANY($1)
        ",
    )
    .bind(ids)
    .fetch_all(&state.pool)
    .await?;
    Ok(rows.into_iter().map(|r| (r.id, r.hit)).collect())
}

#[cfg(test)]
mod protection_tests {
    use super::*;
    use std::collections::BTreeSet;

    fn at() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-10-31T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn entry(route: Option<&str>) -> JournalEntry {
        JournalEntry {
            entry_date: NaiveDate::from_ymd_opt(2026, 10, 31).unwrap(),
            project_path: "/w/p".into(),
            status: "entry".into(),
            headline: Some("VAL-headline".into()),
            summary: Some("VAL-summary".into()),
            topics: vec!["VAL-t1".into(), "VAL-t2".into(), "VAL-t3".into()],
            open_questions: vec!["VAL-q".into()],
            session_ids: vec![1],
            model: Some("m".into()),
            generated_at: at(),
            route: route.map(Into::into),
        }
    }

    fn hit(route: Option<&str>) -> JournalHit {
        let e = entry(route);
        JournalHit {
            entry_date: e.entry_date,
            project_path: e.project_path,
            headline: e.headline,
            summary: e.summary,
            topics: e.topics,
            open_questions: e.open_questions,
            session_ids: e.session_ids,
            model: e.model,
            generated_at: e.generated_at,
            rank: 1.0,
            route: e.route,
        }
    }

    /// (key, every string under it) for one serialized row.
    fn strings(v: &serde_json::Value) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for (k, x) in v.as_object().unwrap() {
            match x {
                serde_json::Value::String(s) => out.push((k.clone(), s.clone())),
                serde_json::Value::Array(a) => out.extend(
                    a.iter()
                        .filter_map(|y| y.as_str())
                        .map(|s| (k.clone(), s.to_string())),
                ),
                _ => {}
            }
        }
        out
    }

    /// Review F4: every model-written string of a non-general row starts with
    /// the tag, and the set of string-valued fields is pinned, so a new field
    /// fails here until someone decides whether it is tagged.
    #[test]
    fn every_text_field_of_a_non_general_row_is_tagged() {
        let known: BTreeSet<&str> = [
            "entry_date",
            "project_path",
            "status",
            "headline",
            "summary",
            "topics",
            "open_questions",
            "model",
            "generated_at",
            "route",
        ]
        .into();
        for route in [
            None,
            Some("protected"),
            Some("something-new"),
            Some("general"),
        ] {
            let tagged = route != Some("general");
            for v in [
                serde_json::to_value(entry(route).protected()).unwrap(),
                serde_json::to_value(hit(route).protected()).unwrap(),
            ] {
                for (k, s) in strings(&v) {
                    assert!(
                        known.contains(k.as_str()),
                        "new string field `{k}`: tag it or list it"
                    );
                    if s.starts_with("VAL-") || s.contains(" VAL-") {
                        assert_eq!(s.starts_with(PROTECTION_TAG), tagged, "{route:?} {k}: {s}");
                    }
                }
            }
        }
    }

    /// Review C4: the distiller's routing tests read journal responses that
    /// this serializer produced, never hand-typed JSON. `CCHV_WRITE_FIXTURES=1`
    /// rewrites the file; otherwise a drift fails here.
    #[test]
    fn the_distiller_fixture_is_what_the_hub_serializes() {
        use crate::journal_threads::{Origin, Thread, ThreadState};
        let row = |route: Option<&str>, word: &str| JournalEntry {
            headline: Some(format!("{word} headline")),
            summary: Some(format!("{word} summary of the day")),
            topics: vec![
                format!("{word} one"),
                format!("{word} two"),
                format!("{word} three"),
            ],
            open_questions: vec![format!("{word} question")],
            ..entry(route)
        };
        let rows = [
            (Some("protected"), "protected-entry"),
            (None, "unrouted-entry"),
            (Some("something-new"), "unknown-route-entry"),
            (Some("general"), "general-entry"),
        ];
        let browse: Vec<serde_json::Value> = rows
            .iter()
            .map(|(r, w)| serde_json::to_value(row(*r, w).protected()).unwrap())
            .collect();
        let search: Vec<serde_json::Value> = rows
            .iter()
            .map(|(r, w)| {
                let e = row(*r, w);
                let h = JournalHit {
                    entry_date: e.entry_date,
                    project_path: e.project_path,
                    headline: e.headline,
                    summary: e.summary,
                    topics: e.topics,
                    open_questions: e.open_questions,
                    session_ids: e.session_ids,
                    model: e.model,
                    generated_at: e.generated_at,
                    rank: 0.5,
                    route: e.route,
                };
                serde_json::to_value(h.protected()).unwrap()
            })
            .collect();
        let thread = |id: i64, origin: Origin, word: &str| {
            Thread {
                thread_id: id,
                question: format!("{word} question"),
                first_seen: NaiveDate::from_ymd_opt(2026, 10, 30).unwrap(),
                last_seen: NaiveDate::from_ymd_opt(2026, 10, 31).unwrap(),
                days_mentioned: 2,
                entry_dates: vec![],
                state: ThreadState::Open,
                resolved_on: None,
                origin,
            }
            .response_form()
        };
        let fixture = serde_json::json!({
            "tag": PROTECTION_TAG,
            "browse": browse,
            "search": { "journal": search },
            "report": { "threads": [
                thread(1, Origin::Protected, "protected-thread"),
                thread(2, Origin::General, "general-thread"),
            ]},
        });
        let text = serde_json::to_string_pretty(&fixture).unwrap() + "\n";
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../scripts/fixtures/journal-read-shapes.json");
        if std::env::var_os("CCHV_WRITE_FIXTURES").is_some() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &text).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(&path).unwrap_or_default(),
            text,
            "scripts/fixtures/journal-read-shapes.json drifted from the serializer: \
             rerun with CCHV_WRITE_FIXTURES=1 and commit it"
        );
    }

    #[test]
    fn tagging_is_idempotent() {
        let once = tag_text("x".into());
        assert_eq!(tag_text(once.clone()), once);
        assert_eq!(once, format!("{PROTECTION_TAG} x"));
    }
}
