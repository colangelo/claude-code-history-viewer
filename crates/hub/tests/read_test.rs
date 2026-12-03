//! Integration tests for the read API (search + browse).
//!
//! Read endpoints span every machine in the archive, so each test uses a unique
//! hostname and scopes its queries with `machine=<hostname>` to stay isolated
//! within the shared test database. Requires `TEST_DATABASE_URL`/`DATABASE_URL`.

use archive_protocol::{IngestBatch, IngestMessage, IngestProject, IngestSession, MachineInfo};
use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use std::collections::HashMap;
use tokio::net::TcpListener;
use uuid::Uuid;

fn test_db_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .expect("TEST_DATABASE_URL or DATABASE_URL must be set")
}

struct TestHub {
    base: String,
    token: String,
    machine_id: Uuid,
    hostname: String,
}

async fn spawn() -> TestHub {
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&test_db_url())
        .await
        .expect("connect");
    hub::MIGRATOR.run(&pool).await.expect("migrate");

    let machine_id = Uuid::new_v4();
    let hostname = format!("host-{}", &machine_id.simple().to_string()[..12]);
    let token = format!("tok-{machine_id}");
    let mut tokens = HashMap::new();
    tokens.insert(token.clone(), machine_id);

    let state = hub::AppState::new(pool, tokens, Vec::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, hub::router(state, None))
            .await
            .unwrap();
    });

    TestHub {
        base: format!("http://{addr}"),
        token,
        machine_id,
        hostname,
    }
}

fn proj(path: &str, name: &str) -> IngestProject {
    IngestProject {
        provider: "claude".into(),
        project_path: path.into(),
        name: Some(name.into()),
        storage_type: Some("jsonl".into()),
        session_count: None,
        message_count: None,
        last_modified: None,
        ..Default::default()
    }
}

fn sess(session: &str, project_path: &str) -> IngestSession {
    IngestSession {
        provider: "claude".into(),
        session_id: session.into(),
        project_path: Some(project_path.into()),
        file_path: None,
        entrypoint: None,
        summary: Some(format!("summary of {session}")),
        message_count: None,
        first_message_time: None,
        last_message_time: None,
        last_modified: None,
        has_tool_use: Some(false),
        has_errors: Some(false),
        storage_type: Some("jsonl".into()),
    }
}

fn msg(session: &str, key: &str, seq: i32, ts: &str, text: &str) -> IngestMessage {
    IngestMessage {
        provider: "claude".into(),
        session_id: session.into(),
        message_key: key.into(),
        uuid: Some(key.into()),
        parent_uuid: None,
        seq,
        timestamp: Some(ts.into()),
        message_type: Some("user".into()),
        role: Some("user".into()),
        model: None,
        stop_reason: None,
        input_tokens: None,
        output_tokens: None,
        cache_creation_tokens: None,
        cache_read_tokens: None,
        cost_usd: None,
        duration_ms: None,
        is_sidechain: false,
        content: Some(json!([{ "type": "text", "text": text }])),
        raw: json!({ "text": text }),
        search_text: Some(text.into()),
    }
}

async fn ingest(hub: &TestHub, batch: &IngestBatch) {
    let resp = reqwest::Client::new()
        .post(format!("{}/v1/ingest", hub.base))
        .bearer_auth(&hub.token)
        .json(batch)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "ingest setup failed");
}

fn batch(
    hub: &TestHub,
    projects: Vec<IngestProject>,
    sessions: Vec<IngestSession>,
    messages: Vec<IngestMessage>,
) -> IngestBatch {
    IngestBatch {
        machine: MachineInfo {
            machine_id: hub.machine_id,
            hostname: hub.hostname.clone(),
            os: Some("macos".into()),
        },
        projects,
        sessions,
        messages,
    }
}

async fn get(
    hub: &TestHub,
    path: &str,
    query: &[(&str, &str)],
    token: Option<&str>,
) -> reqwest::Response {
    let mut req = reqwest::Client::new()
        .get(format!("{}{}", hub.base, path))
        .query(query);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    req.send().await.unwrap()
}

#[tokio::test]
async fn healthz_reports_ok_unauthenticated() {
    let hub = spawn().await;
    // /v1/healthz is unauthenticated and reflects database connectivity.
    let resp = get(&hub, "/v1/healthz", &[], None).await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["db"], "up");
    // #39: a swap is proven by reading the running build, not by guessing it
    // from which routes answer. Exact semver, equal to the workspace version
    // `just sync-version` derives from package.json.
    let version = body["version"].as_str().expect("version reported");
    assert_eq!(version, env!("CARGO_PKG_VERSION"));
    let parts: Vec<&str> = version.split('.').collect();
    assert!(
        parts.len() == 3 && parts.iter().all(|p| p.parse::<u32>().is_ok()),
        "not exact semver: {version}"
    );
}

#[tokio::test]
async fn api_responses_are_no_store() {
    // Every `/v1/*` response must forbid browser caching, or a reload can serve
    // a stale journal/search/browse GET (the "refreshed but yesterday still
    // missing" bug). Static assets set their own Cache-Control and are left
    // untouched by the `if_not_present` layer (covered in static_test.rs).
    let hub = spawn().await;
    let resp = get(&hub, "/v1/healthz", &[], None).await;
    assert_eq!(
        resp.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store"),
        "API responses must be Cache-Control: no-store"
    );
}

#[tokio::test]
async fn search_returns_ranked_matches_with_context() {
    let hub = spawn().await;
    let b = batch(
        &hub,
        vec![proj("/tmp/a", "alpha")],
        vec![sess("s1", "/tmp/a")],
        vec![
            msg("s1", "k1", 0, "2026-01-01T00:00:00Z", "the quick brown fox"),
            msg("s1", "k2", 1, "2026-01-01T00:01:00Z", "a slow green turtle"),
        ],
    );
    ingest(&hub, &b).await;

    let resp = get(
        &hub,
        "/v1/search",
        &[("q", "fox"), ("machine", &hub.hostname)],
        Some(&hub.token),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    let results = body["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["session_id"], "s1");
    assert_eq!(results[0]["project_name"], "alpha");
    assert_eq!(results[0]["machine_hostname"], hub.hostname);
    assert!(results[0]["rank"].as_f64().unwrap() > 0.0);
    assert!(results[0]["snippet"].as_str().unwrap().contains("fox"));
}

#[tokio::test]
async fn search_filters_narrow_results() {
    let hub = spawn().await;
    let b = batch(
        &hub,
        vec![proj("/tmp/a", "alpha"), proj("/tmp/b", "beta")],
        vec![sess("sa", "/tmp/a"), sess("sb", "/tmp/b")],
        vec![
            msg("sa", "ka", 0, "2026-01-01T00:00:00Z", "shared needle alpha"),
            msg("sb", "kb", 0, "2026-01-01T00:00:00Z", "shared needle beta"),
        ],
    );
    ingest(&hub, &b).await;

    // Without a project filter: both match "needle".
    let all = get(
        &hub,
        "/v1/search",
        &[("q", "needle"), ("machine", &hub.hostname)],
        Some(&hub.token),
    )
    .await;
    let all: Value = all.json().await.unwrap();
    assert_eq!(all["results"].as_array().unwrap().len(), 2);

    // With project=alpha: only the alpha hit.
    let filtered = get(
        &hub,
        "/v1/search",
        &[
            ("q", "needle"),
            ("machine", &hub.hostname),
            ("project", "alpha"),
        ],
        Some(&hub.token),
    )
    .await;
    let filtered: Value = filtered.json().await.unwrap();
    let r = filtered["results"].as_array().unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0]["project_name"], "alpha");
}

#[tokio::test]
async fn search_no_matches_is_empty_200() {
    let hub = spawn().await;
    let b = batch(
        &hub,
        vec![proj("/tmp/a", "alpha")],
        vec![sess("s1", "/tmp/a")],
        vec![msg("s1", "k1", 0, "2026-01-01T00:00:00Z", "ordinary words")],
    );
    ingest(&hub, &b).await;

    let resp = get(
        &hub,
        "/v1/search",
        &[("q", "zzzznevermatches"), ("machine", &hub.hostname)],
        Some(&hub.token),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["results"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn projects_list_carries_provenance_and_aggregates() {
    let hub = spawn().await;
    let b = batch(
        &hub,
        vec![proj("/tmp/a", "alpha")],
        vec![sess("s1", "/tmp/a")],
        vec![
            msg("s1", "k1", 0, "2026-01-01T00:00:00Z", "one"),
            msg("s1", "k2", 1, "2026-01-01T00:01:00Z", "two"),
        ],
    );
    ingest(&hub, &b).await;

    let resp = get(
        &hub,
        "/v1/projects",
        &[("machine", &hub.hostname)],
        Some(&hub.token),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let projects: Value = resp.json().await.unwrap();
    let arr = projects.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["name"], "alpha");
    assert_eq!(arr[0]["machine_hostname"], hub.hostname);
    assert_eq!(arr[0]["session_count"], 1);
    assert_eq!(arr[0]["message_count"], 2);
}

/// A content-less state record (`attachment`, `permission-mode`, …): it is a row in
/// `messages`, but not a conversation turn (#41).
fn state_record(session: &str, key: &str, seq: i32, ts: &str, kind: &str) -> IngestMessage {
    IngestMessage {
        message_type: Some(kind.into()),
        role: None,
        content: None,
        raw: json!({ "type": kind }),
        search_text: None,
        ..msg(session, key, seq, ts, "")
    }
}

#[tokio::test]
async fn session_rows_count_conversation_items_apart_from_records() {
    let hub = spawn().await;
    // N = 2 conversation rows, M = 3 content-NULL rows (one of them an attachment).
    let b = batch(
        &hub,
        vec![proj("/tmp/a", "alpha")],
        vec![sess("s1", "/tmp/a"), sess("s2", "/tmp/a")],
        vec![
            msg("s1", "k1", 0, "2026-01-01T00:00:00Z", "one"),
            state_record("s1", "k2", 1, "2026-01-01T00:00:30Z", "attachment"),
            msg("s1", "k3", 2, "2026-01-01T00:01:00Z", "two"),
            state_record("s1", "k4", 3, "2026-01-01T00:01:30Z", "permission-mode"),
            state_record("s1", "k5", 4, "2026-01-01T00:02:00Z", "attachment"),
            // s2 has no state records: the two counts must agree, and s1's must not leak in.
            msg("s2", "k6", 0, "2026-01-02T00:00:00Z", "solo"),
        ],
    );
    ingest(&hub, &b).await;

    let resp = get(
        &hub,
        "/v1/sessions",
        &[("machine", &hub.hostname)],
        Some(&hub.token),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let sessions: Value = resp.json().await.unwrap();
    let by_id = |id: &str| {
        sessions
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["session_id"] == id)
            .unwrap_or_else(|| panic!("session {id} missing from {sessions}"))
            .clone()
    };

    let s1 = by_id("s1");
    assert_eq!(s1["conversation_count"], 2, "conversation items only");
    // Set by ingest's incremental counter for this fixture — pinned to show the field
    // is untouched, NOT a guarantee that message_count equals the stored rows (#47).
    assert_eq!(s1["message_count"], 5, "message_count is unchanged");

    let s2 = by_id("s2");
    assert_eq!(s2["conversation_count"], 1);
    assert_eq!(s2["message_count"], 1);
}

#[tokio::test]
async fn session_messages_returned_in_order() {
    let hub = spawn().await;
    // Insert messages out of seq order; the endpoint must return them by seq.
    let b = batch(
        &hub,
        vec![proj("/tmp/a", "alpha")],
        vec![sess("s1", "/tmp/a")],
        vec![
            msg("s1", "k2", 2, "2026-01-01T00:02:00Z", "third"),
            msg("s1", "k0", 0, "2026-01-01T00:00:00Z", "first"),
            msg("s1", "k1", 1, "2026-01-01T00:01:00Z", "second"),
        ],
    );
    ingest(&hub, &b).await;

    // Resolve the surrogate session id via the sessions list.
    let sessions = get(
        &hub,
        "/v1/sessions",
        &[("machine", &hub.hostname)],
        Some(&hub.token),
    )
    .await;
    let sessions: Value = sessions.json().await.unwrap();
    let sid = sessions[0]["id"].as_i64().unwrap();

    let msgs = get(
        &hub,
        &format!("/v1/sessions/{sid}/messages"),
        &[],
        Some(&hub.token),
    )
    .await;
    assert_eq!(msgs.status(), 200);
    let msgs: Value = msgs.json().await.unwrap();
    let seqs: Vec<i64> = msgs
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["seq"].as_i64().unwrap())
        .collect();
    assert_eq!(seqs, vec![0, 1, 2], "messages must be ordered by seq");
}

#[tokio::test]
async fn session_messages_accepts_session_uuid() {
    let hub = spawn().await;
    // A realistic provider session id (UUID), not the surrogate PK.
    let suid = Uuid::new_v4().to_string();
    let b = batch(
        &hub,
        vec![proj("/tmp/a", "alpha")],
        vec![sess(&suid, "/tmp/a")],
        vec![
            msg(&suid, "k0", 0, "2026-01-01T00:00:00Z", "first"),
            msg(&suid, "k1", 1, "2026-01-01T00:01:00Z", "second"),
        ],
    );
    ingest(&hub, &b).await;

    let msgs = get(
        &hub,
        &format!("/v1/sessions/{suid}/messages"),
        &[],
        Some(&hub.token),
    )
    .await;
    assert_eq!(msgs.status(), 200, "session UUID in the path must resolve");
    let msgs: Value = msgs.json().await.unwrap();
    assert_eq!(msgs.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn session_messages_multi_file_sessions_are_chronological() {
    let hub = spawn().await;
    // Subagent transcript files carry the parent session id, so one hub session
    // can aggregate several files, each with its own seq numbering from 0.
    // Ordering must be chronological, not seq-major (which interleaves files).
    let suid = Uuid::new_v4().to_string();
    let b = batch(
        &hub,
        vec![proj("/tmp/a", "alpha")],
        vec![sess(&suid, "/tmp/a")],
        vec![
            // main transcript
            msg(&suid, "main-0", 0, "2026-01-01T00:00:00Z", "m0"),
            msg(&suid, "main-1", 1, "2026-01-01T00:01:00Z", "m1"),
            msg(&suid, "main-2", 2, "2026-01-01T00:04:00Z", "m2"),
            // subagent transcript, seq restarts at 0, runs between m1 and m2
            msg(&suid, "agent-0", 0, "2026-01-01T00:02:00Z", "a0"),
            msg(&suid, "agent-1", 1, "2026-01-01T00:03:00Z", "a1"),
        ],
    );
    ingest(&hub, &b).await;

    let msgs = get(
        &hub,
        &format!("/v1/sessions/{suid}/messages"),
        &[],
        Some(&hub.token),
    )
    .await;
    let msgs: Value = msgs.json().await.unwrap();
    let keys: Vec<&str> = msgs
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["message_key"].as_str().unwrap())
        .collect();
    assert_eq!(
        keys,
        vec!["main-0", "main-1", "agent-0", "agent-1", "main-2"],
        "messages must be in chronological order across files"
    );
}

#[tokio::test]
async fn session_messages_reports_total_count_so_truncation_is_detectable() {
    let hub = spawn().await;
    let suid = Uuid::new_v4().to_string();
    let messages: Vec<IngestMessage> = (0..3)
        .map(|i| {
            msg(
                &suid,
                &format!("k{i}"),
                i,
                &format!("2026-01-01T00:0{i}:00Z"),
                "x",
            )
        })
        .collect();
    let b = batch(
        &hub,
        vec![proj("/tmp/a", "alpha")],
        vec![sess(&suid, "/tmp/a")],
        messages,
    );
    ingest(&hub, &b).await;

    let resp = get(
        &hub,
        &format!("/v1/sessions/{suid}/messages"),
        &[("limit", "2")],
        Some(&hub.token),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let total = resp
        .headers()
        .get("x-total-count")
        .expect("X-Total-Count header must be present")
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(
        total, "3",
        "header carries the session's total message count"
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body.as_array().unwrap().len(),
        2,
        "body is still the limited page"
    );
}

#[tokio::test]
async fn session_messages_unknown_session_uuid_is_404() {
    let hub = spawn().await;
    let resp = get(
        &hub,
        &format!("/v1/sessions/{}/messages", Uuid::new_v4()),
        &[],
        Some(&hub.token),
    )
    .await;
    assert_eq!(resp.status(), 404);
}

#[tokio::test]
async fn session_messages_ambiguous_session_uuid_is_400_with_candidates() {
    // Two machines (two hub handles on the shared DB) archive the same
    // provider session id; resolving it by UUID must refuse with candidates.
    let hub_a = spawn().await;
    let hub_b = spawn().await;
    let suid = Uuid::new_v4().to_string();
    for hub in [&hub_a, &hub_b] {
        let b = batch(
            hub,
            vec![proj("/tmp/a", "alpha")],
            vec![sess(&suid, "/tmp/a")],
            vec![msg(&suid, "k0", 0, "2026-01-01T00:00:00Z", "hello")],
        );
        ingest(hub, &b).await;
    }

    let resp = get(
        &hub_a,
        &format!("/v1/sessions/{suid}/messages"),
        &[],
        Some(&hub_a.token),
    )
    .await;
    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    let err = body["error"].as_str().unwrap();
    assert!(
        err.contains("ambiguous"),
        "error should say ambiguous: {err}"
    );
}

#[tokio::test]
async fn unauthenticated_read_is_401() {
    let hub = spawn().await;
    let resp = get(&hub, "/v1/projects", &[], None).await;
    assert_eq!(resp.status(), 401);
    let resp = get(&hub, "/v1/search", &[("q", "x")], Some("bad-token")).await;
    assert_eq!(resp.status(), 401);
}

#[tokio::test]
async fn paging_is_stable() {
    let hub = spawn().await;
    // Five sessions; page through them two at a time and assert no dup/drop.
    let projects = vec![proj("/tmp/a", "alpha")];
    let sessions: Vec<IngestSession> = (0..5).map(|i| sess(&format!("s{i}"), "/tmp/a")).collect();
    let messages: Vec<IngestMessage> = (0..5)
        .map(|i| {
            msg(
                &format!("s{i}"),
                &format!("k{i}"),
                0,
                &format!("2026-01-0{}T00:00:00Z", i + 1),
                "x",
            )
        })
        .collect();
    ingest(&hub, &batch(&hub, projects, sessions, messages)).await;

    let mut seen = std::collections::HashSet::new();
    for offset in ["0", "2", "4"] {
        let page = get(
            &hub,
            "/v1/sessions",
            &[
                ("machine", &hub.hostname),
                ("limit", "2"),
                ("offset", offset),
            ],
            Some(&hub.token),
        )
        .await;
        let page: Value = page.json().await.unwrap();
        for s in page.as_array().unwrap() {
            let id = s["id"].as_i64().unwrap();
            assert!(
                seen.insert(id),
                "session {id} appeared on more than one page"
            );
        }
    }
    assert_eq!(seen.len(), 5, "all five sessions paged exactly once");
}

// ---------------------------------------------------------------------------
// Browse-list DX regressions (found scripting /v1/sessions during the v0.15.0
// provenance check): an unknown query param silently returned the unfiltered
// list, and the silent MAX_LIMIT clamp made a capped page indistinguishable
// from the whole result set.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sessions_project_id_filter_narrows_results() {
    let hub = spawn().await;
    let b = batch(
        &hub,
        vec![proj("/tmp/a", "alpha"), proj("/tmp/b", "beta")],
        vec![sess("sa", "/tmp/a"), sess("sb", "/tmp/b")],
        vec![
            msg("sa", "ka", 0, "2026-01-01T00:00:00Z", "in alpha"),
            msg("sb", "kb", 0, "2026-01-01T00:00:00Z", "in beta"),
        ],
    );
    ingest(&hub, &b).await;

    // Resolve alpha's surrogate project id from the projects list.
    let projects = get(
        &hub,
        "/v1/projects",
        &[("machine", &hub.hostname)],
        Some(&hub.token),
    )
    .await;
    let projects: Value = projects.json().await.unwrap();
    let alpha_id = projects
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "alpha")
        .expect("alpha project listed")["id"]
        .as_i64()
        .unwrap();

    let resp = get(
        &hub,
        "/v1/sessions",
        &[
            ("machine", &hub.hostname),
            ("project_id", &alpha_id.to_string()),
        ],
        Some(&hub.token),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let sessions: Value = resp.json().await.unwrap();
    let arr = sessions.as_array().unwrap();
    assert_eq!(arr.len(), 1, "project_id must filter, not be ignored");
    assert_eq!(arr[0]["session_id"], "sa");

    // A nonexistent project id matches nothing — it must NOT fall back to the
    // unfiltered list (the shape of the original bug).
    let resp = get(
        &hub,
        "/v1/sessions",
        &[("machine", &hub.hostname), ("project_id", "999999999")],
        Some(&hub.token),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let sessions: Value = resp.json().await.unwrap();
    assert_eq!(sessions.as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn browse_unknown_query_params_are_rejected() {
    let hub = spawn().await;
    // e.g. the plausible-but-unsupported `projectid` typo: a 200 with the
    // unfiltered list reads exactly like a real answer.
    for path in ["/v1/projects", "/v1/sessions"] {
        let resp = get(&hub, path, &[("projectid", "1")], Some(&hub.token)).await;
        assert_eq!(resp.status(), 400, "{path} must 400 on unknown params");
    }
    let resp = get(
        &hub,
        "/v1/sessions/1/messages",
        &[("bogus", "1")],
        Some(&hub.token),
    )
    .await;
    assert_eq!(resp.status(), 400);
}

#[tokio::test]
async fn browse_lists_report_total_count_so_truncation_is_detectable() {
    let hub = spawn().await;
    let projects = vec![proj("/tmp/a", "alpha")];
    let sessions: Vec<IngestSession> = (0..3).map(|i| sess(&format!("s{i}"), "/tmp/a")).collect();
    let messages: Vec<IngestMessage> = (0..3)
        .map(|i| {
            msg(
                &format!("s{i}"),
                &format!("k{i}"),
                0,
                &format!("2026-01-0{}T00:00:00Z", i + 1),
                "x",
            )
        })
        .collect();
    ingest(&hub, &batch(&hub, projects, sessions, messages)).await;

    let resp = get(
        &hub,
        "/v1/sessions",
        &[("machine", &hub.hostname), ("limit", "2")],
        Some(&hub.token),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let total = resp
        .headers()
        .get("x-total-count")
        .expect("X-Total-Count header must be present on the sessions list")
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(
        total, "3",
        "header carries the filtered total, not page size"
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body.as_array().unwrap().len(),
        2,
        "body is the limited page"
    );

    let resp = get(
        &hub,
        "/v1/projects",
        &[("machine", &hub.hostname)],
        Some(&hub.token),
    )
    .await;
    let total = resp
        .headers()
        .get("x-total-count")
        .expect("X-Total-Count header must be present on the projects list")
        .to_str()
        .unwrap()
        .to_string();
    assert_eq!(total, "1");
}

// ---------------------------------------------------------------------------
// issue #19 — FTS prefix matching for plain queries
// ---------------------------------------------------------------------------

#[tokio::test]
async fn search_prefix_matches_word_stems() {
    let hub = spawn().await;
    ingest(
        &hub,
        &batch(
            &hub,
            vec![proj("/w/stems", "stems")],
            vec![sess("s-stems", "/w/stems")],
            vec![msg(
                "s-stems",
                "k-stems-1",
                0,
                "2026-01-01T00:00:00Z",
                "the distiller runs nightly",
            )],
        ),
    )
    .await;

    // Whole-lexeme websearch alone would return nothing for `distill` —
    // the prefix variant must find `distiller`.
    let resp = get(
        &hub,
        "/v1/search",
        &[("q", "distill"), ("machine", &hub.hostname)],
        Some(&hub.token),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    let results = body["results"].as_array().unwrap();
    assert_eq!(results.len(), 1, "prefix query must match `distiller`");
    assert_eq!(results[0]["session_id"], "s-stems");

    // Advanced websearch syntax disables the prefix variant: negation keeps
    // exact whole-lexeme semantics, so `distill` alone matches nothing.
    let resp = get(
        &hub,
        "/v1/search",
        &[("q", "distill -nightly"), ("machine", &hub.hostname)],
        Some(&hub.token),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["results"].as_array().unwrap().len(),
        0,
        "advanced syntax must keep exact websearch semantics"
    );
}

#[tokio::test]
async fn journal_search_prefix_matches_word_stems() {
    let hub = spawn().await;
    // Seed a journal entry directly (text_search is GENERATED from
    // search_text); the POST path requires full session provenance which is
    // irrelevant to FTS behavior.
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&test_db_url())
        .await
        .unwrap();
    let project = format!("/w/journal-{}", hub.hostname);
    sqlx::query(
        "INSERT INTO journal_entries
             (entry_date, project_path, status, headline, summary, model, search_text)
         VALUES ('2026-01-02', $1, 'entry', 'Distiller hardening',
                 'Hardened the distiller against DNS flakes.', 'test-model',
                 'Distiller hardening. Hardened the distiller against DNS flakes.')",
    )
    .bind(&project)
    .execute(&pool)
    .await
    .unwrap();

    let resp = get(
        &hub,
        "/v1/search",
        &[
            ("q", "distill"),
            ("project", &project),
            ("scope", "journal"),
        ],
        Some(&hub.token),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    let journal = body["journal"].as_array().unwrap();
    assert_eq!(
        journal.len(),
        1,
        "journal prefix query must match `distiller`"
    );
    assert_eq!(journal[0]["project_path"], Value::String(project));
}

// ---------------------------------------------------------------------------
// issue #20 — search hits carry their browse-order position
// ---------------------------------------------------------------------------

#[tokio::test]
async fn search_hits_carry_browse_order_position() {
    let hub = spawn().await;
    ingest(
        &hub,
        &batch(
            &hub,
            vec![proj("/w/pos", "pos")],
            vec![sess("s-pos", "/w/pos")],
            vec![
                msg(
                    "s-pos",
                    "k-pos-0",
                    0,
                    "2026-01-01T00:00:00Z",
                    "alpha filler",
                ),
                msg("s-pos", "k-pos-1", 1, "2026-01-01T00:01:00Z", "beta filler"),
                msg(
                    "s-pos",
                    "k-pos-2",
                    2,
                    "2026-01-01T00:02:00Z",
                    "needle-zzq here",
                ),
            ],
        ),
    )
    .await;

    let resp = get(
        &hub,
        "/v1/search",
        &[("q", "needle-zzq"), ("machine", &hub.hostname)],
        Some(&hub.token),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    let results = body["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    // Third message in browse ordering (timestamp ASC) → 0-based position 2.
    assert_eq!(results[0]["position"], 2);

    // Sanity: the position indexes into the browse messages listing.
    let session_pk = results[0]["session_pk"].as_i64().unwrap();
    let resp = get(
        &hub,
        &format!("/v1/sessions/{session_pk}/messages"),
        &[],
        Some(&hub.token),
    )
    .await;
    let messages: Value = resp.json().await.unwrap();
    assert_eq!(
        messages.as_array().unwrap()[2]["message_key"],
        results[0]["message_key"]
    );
}

// ---------------------------------------------------------------------------
// journal staleness health — GET /v1/healthz/journal
//
// The endpoint is GLOBAL (no machine filter, by design — it monitors the whole
// pipeline), so in the shared test DB we can't assert a global 200 (another
// test's data may legitimately be stale). Each test therefore asserts on ITS
// OWN uniquely-pathed group's presence / stale flag, which is isolation-robust.
// A 503 assertion is safe only when this test forces its own group stale (a
// stale group MUST flip the whole endpoint to 503); a 400 is safe because param
// validation runs before the query.
// ---------------------------------------------------------------------------

async fn connect_pool() -> sqlx::PgPool {
    PgPoolOptions::new()
        .max_connections(1)
        .connect(&test_db_url())
        .await
        .unwrap()
}

/// This machine's group for `project`, or panic if the endpoint didn't list it.
fn find_group<'a>(body: &'a Value, project: &str) -> &'a Value {
    body["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["project_path"] == Value::String(project.to_string()))
        .unwrap_or_else(|| panic!("group {project} not listed in {body:?}"))
}

fn group_absent(body: &Value, project: &str) -> bool {
    !body["groups"]
        .as_array()
        .unwrap()
        .iter()
        .any(|g| g["project_path"] == Value::String(project.to_string()))
}

/// Ingest one closed-day session for this machine (project, session, one
/// message), then push its logical day and data-arrival time via raw SQL.
///
/// The logical day is set on **`messages."timestamp"`**, because that is what
/// the fold reads: a session belongs to the days its messages fall on, not to
/// the day it started. `sessions.first_message_time`/`last_message_time` are
/// moved to match — they no longer drive the fold, but the provenance check
/// narrows candidates on them, so a fixture that left them at their ingested
/// values would be internally inconsistent in a way that only some queries
/// notice. `messages.created_at` is the arrival. All scoped by `machine_id`, so
/// nothing else in the shared DB is touched.
async fn seed_day(
    hub: &TestHub,
    pool: &sqlx::PgPool,
    project: &str,
    day_interval: &str,
    arrival_interval: &str,
) {
    let b = batch(
        hub,
        vec![proj(project, "jh")],
        vec![sess("s-jh", project)],
        vec![msg(
            "s-jh",
            "k-jh",
            0,
            "2026-01-01T00:00:00Z",
            "work happened",
        )],
    );
    ingest(hub, &b).await;
    sqlx::query(&format!(
        "UPDATE messages
            SET \"timestamp\" = now() - interval '{day_interval}',
                created_at    = now() - interval '{arrival_interval}'
          WHERE machine_id = $1"
    ))
    .bind(hub.machine_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(&format!(
        "UPDATE sessions
            SET first_message_time = now() - interval '{day_interval}',
                last_message_time  = now() - interval '{day_interval}'
          WHERE machine_id = $1"
    ))
    .bind(hub.machine_id)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn journal_health_stale_closed_day_pages() {
    let hub = spawn().await;
    let pool = connect_pool().await;
    let project = format!("/w/jh-stale-{}", hub.hostname);
    // Closed, in-window day: data arrived 3 days ago and the day closed 2 days
    // ago, both far past the default 2h grace whatever the time of day is.
    seed_day(&hub, &pool, &project, "3 days", "3 days").await;

    let resp = get(&hub, "/v1/healthz/journal", &[], Some(&hub.token)).await;
    // A stale group forces the whole endpoint to 503 regardless of other data.
    assert_eq!(resp.status(), 503);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "stale");
    assert_eq!(find_group(&body, &project)["stale"], Value::Bool(true));
}

/// Security L1 (2026-11-02): the health route takes no credential, so its group
/// list must not name a project to a caller that is not a read principal. The
/// verdict, the status code and the per-group dates stay, so the monitor works.
#[tokio::test]
async fn journal_health_names_no_project_without_a_read_credential() {
    let hub = spawn().await;
    let pool = connect_pool().await;
    let project = format!("/w/jh-anon-{}", hub.hostname);
    seed_day(&hub, &pool, &project, "3 days", "3 days").await;

    for token in [None, Some("tok-not-a-real-token")] {
        let resp = get(&hub, "/v1/healthz/journal", &[], token).await;
        assert_eq!(resp.status(), 503, "{token:?}: the verdict is unchanged");
        let text = resp.text().await.unwrap();
        let body: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(body["status"], "stale", "{token:?}");
        // Review M2 (cchv#114): without a read credential the groups list is
        // empty; only the aggregate count remains.
        assert_eq!(body["groups"], serde_json::json!([]), "{token:?}");
        assert!(
            body["pending_groups"].as_u64().unwrap() >= 1,
            "{token:?}: the pending count is still public"
        );
        assert!(
            !text.contains(&project),
            "{token:?}: the project path appears nowhere in the body"
        );
    }

    // A read principal still gets the detail it needs to triage.
    let body: Value = get(&hub, "/v1/healthz/journal", &[], Some(&hub.token))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(find_group(&body, &project)["stale"], Value::Bool(true));
}

#[tokio::test]
async fn journal_health_fresh_within_grace_not_stale() {
    let hub = spawn().await;
    let pool = connect_pool().await;
    let project = format!("/w/jh-fresh-{}", hub.hostname);
    // Closed, in-window day whose data just arrived → pending but within grace.
    seed_day(&hub, &pool, &project, "1 day", "1 minute").await;

    let resp = get(&hub, "/v1/healthz/journal", &[], Some(&hub.token)).await;
    let body: Value = resp.json().await.unwrap();
    // Present (it is pending) but not stale — the hourly tick still has time.
    assert_eq!(find_group(&body, &project)["stale"], Value::Bool(false));
}

#[tokio::test]
async fn journal_health_old_history_outside_window_ignored() {
    let hub = spawn().await;
    let pool = connect_pool().await;
    let project = format!("/w/jh-old-{}", hub.hostname);
    // 10 logical days ago, arrived 10 days ago: never auto-distilled, awaiting
    // explicit backfill — must not page under the default 7-day horizon.
    seed_day(&hub, &pool, &project, "10 days", "10 days").await;

    let resp = get(&hub, "/v1/healthz/journal", &[], Some(&hub.token)).await;
    let body: Value = resp.json().await.unwrap();
    assert!(
        group_absent(&body, &project),
        "old day must not be evaluated"
    );

    // Widening the horizon to 30 days brings the same group into scope (proving
    // the window — not some other filter — is what excluded it), and it's stale.
    let resp = get(
        &hub,
        "/v1/healthz/journal",
        &[("within_days", "30")],
        Some(&hub.token),
    )
    .await;
    let body: Value = resp.json().await.unwrap();
    assert_eq!(find_group(&body, &project)["stale"], Value::Bool(true));
}

#[tokio::test]
async fn journal_health_drained_day_absent() {
    let hub = spawn().await;
    let pool = connect_pool().await;
    let project = format!("/w/jh-drained-{}", hub.hostname);
    seed_day(&hub, &pool, &project, "1 day", "3 hours").await;
    // Insert a journal entry for the group AFTER ingest: its default snapshot
    // (pg_current_snapshot at insert) sees the session's ingest xid → not dirty
    // → not pending → not evaluated, even though its arrival is 3h old.
    //
    // `session_ids` must be the group's real set, not left empty: provenance
    // drift is itself a pending condition now, so an entry that names no
    // sessions is dirty on arrival.
    sqlx::query(
        "INSERT INTO journal_entries (entry_date, project_path, status, headline, summary, model, search_text, session_ids)
         SELECT ((m.\"timestamp\" - make_interval(hours => 4)) AT TIME ZONE 'UTC')::date,
                p.project_path, 'entry', 'h', 's', 'm', 'h s',
                array_agg(DISTINCT s.id ORDER BY s.id)
         FROM messages m
         JOIN sessions s ON m.session_id = s.id
         JOIN projects p ON s.project_id = p.id
         WHERE s.machine_id = $1
         GROUP BY 1, 2",
    )
    .bind(hub.machine_id)
    .execute(&pool)
    .await
    .unwrap();

    let resp = get(&hub, "/v1/healthz/journal", &[], Some(&hub.token)).await;
    let body: Value = resp.json().await.unwrap();
    assert!(
        group_absent(&body, &project),
        "drained day must not be evaluated"
    );
}

#[tokio::test]
async fn journal_health_open_day_absent() {
    let hub = spawn().await;
    let pool = connect_pool().await;
    let project = format!("/w/jh-open-{}", hub.hostname);
    // The still-open logical day (first message == now) is never evaluated.
    seed_day(&hub, &pool, &project, "0 seconds", "0 seconds").await;

    let resp = get(&hub, "/v1/healthz/journal", &[], Some(&hub.token)).await;
    let body: Value = resp.json().await.unwrap();
    assert!(
        group_absent(&body, &project),
        "open day must not be evaluated"
    );
}

#[tokio::test]
async fn journal_health_rejects_bad_params() {
    let hub = spawn().await;
    for q in [
        ("grace_secs", "abc"),
        ("grace_secs", "0"),
        ("within_days", "-1"),
        ("within_days", "notanumber"),
        ("max_tick_age_secs", "0"),
        ("max_tick_age_secs", "abc"),
    ] {
        let resp = get(&hub, "/v1/healthz/journal", &[q], Some(&hub.token)).await;
        assert_eq!(resp.status(), 400, "param {q:?} must 400");
    }
}

/// Grace runs from the **later** of a group's arrival and its day's close
/// (cchv#122, 2026-12-03; it used to run from the arrival alone).
///
/// Before: a group that landed more than `grace_secs` before its day closed was
/// stale the second the day closed, so the status page went red every day at
/// 04:00Z until the next distiller tick drained it. That was written down as
/// accepted ("a day close is never a net drain"), and ac's rule of 2026-12-02
/// (a red on the status page is fixed or retuned, a standing red is not allowed)
/// ends the acceptance. After: a freshly closed day is pending but within grace;
/// a distiller that is really stuck pages `grace_secs` after the close, and
/// `no_tick` covers one that does not run. The close-relative cases are in the
/// `group_is_stale` unit test, with fixed clocks; this test uses days that
/// closed long ago, so it does not depend on the time of day it runs.
///
/// Two groups on the same long-closed day: one arrived 3 days ago (stale), one
/// whose data just landed (arrival is later than the close, and recent, so it is
/// within grace).
#[tokio::test]
async fn journal_health_grace_runs_from_the_later_of_arrival_and_close() {
    let old = spawn().await;
    let fresh = spawn().await;
    let pool = connect_pool().await;
    let old_project = format!("/w/jh-close-old-{}", old.hostname);
    let fresh_project = format!("/w/jh-close-fresh-{}", fresh.hostname);

    seed_day(&old, &pool, &old_project, "3 days", "3 days").await;
    seed_day(&fresh, &pool, &fresh_project, "3 days", "1 minute").await;

    let resp = get(&old, "/v1/healthz/journal", &[], Some(&old.token)).await;
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        find_group(&body, &old_project)["stale"],
        Value::Bool(true),
        "arrival and close both older than grace: stale"
    );
    assert_eq!(
        find_group(&body, &fresh_project)["stale"],
        Value::Bool(false),
        "arrival within grace: not stale although the day closed long ago"
    );
    assert_eq!(
        find_group(&body, &old_project)["entry_date"],
        find_group(&body, &fresh_project)["entry_date"],
        "the two groups must share a day for this to prove anything"
    );
}

// ---------------------------------------------------------------------------
// distiller tick records — POST /v1/journal/ticks, and their health fields
//
// `distiller_ticks` is a GLOBAL table (there is one distiller), so unlike the
// group assertions above these tests cannot scope themselves by machine. They
// clear the table first instead, which is safe because these are the only tests
// that write it. Cargo runs test binaries sequentially and the gate passes
// `--test-threads=1`, so no other test observes the window.
// ---------------------------------------------------------------------------

async fn clear_ticks(pool: &sqlx::PgPool) {
    sqlx::query("DELETE FROM distiller_ticks")
        .execute(pool)
        .await
        .unwrap();
}

async fn post_tick(hub: &TestHub, body: Value, auth: bool) -> reqwest::Response {
    let req = reqwest::Client::new()
        .post(format!("{}/v1/journal/ticks", hub.base))
        .json(&body);
    let req = if auth {
        req.bearer_auth(&hub.token)
    } else {
        req
    };
    req.send().await.unwrap()
}

#[tokio::test]
async fn journal_tick_record_surfaces_in_health() {
    let hub = spawn().await;
    let pool = connect_pool().await;
    clear_ticks(&pool).await;

    let resp = post_tick(&hub, json!({"mode": "forward", "groups_pending": 41}), true).await;
    assert_eq!(resp.status(), 200);
    let recorded: Value = resp.json().await.unwrap();
    assert!(recorded["tick_at"].is_string(), "{recorded:?}");

    let body: Value = get(&hub, "/v1/healthz/journal", &[], Some(&hub.token))
        .await
        .json()
        .await
        .unwrap();
    assert!(body["last_tick_at"].is_string(), "{body:?}");
    assert_eq!(body["last_tick_mode"], "forward");
    assert_eq!(body["last_tick_groups_pending"], 41);
    assert_eq!(body["ticks_last_24h"], 1);
    // The point of the field: an operator can tell "ran a minute ago" from
    // "has not run since Tuesday" without reading the distiller's log file.
    let age = body["last_tick_age_secs"].as_i64().expect("age reported");
    assert!((0..60).contains(&age), "fresh tick, got age {age}");

    // A backfill is a tick too — it drains real work — and says so.
    post_tick(&hub, json!({"mode": "backfill", "groups_pending": 0}), true).await;
    let body: Value = get(&hub, "/v1/healthz/journal", &[], Some(&hub.token))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(body["last_tick_mode"], "backfill");
    assert_eq!(body["ticks_last_24h"], 2);
}

#[tokio::test]
async fn journal_tick_record_validates_and_requires_a_token() {
    let hub = spawn().await;
    let pool = connect_pool().await;
    clear_ticks(&pool).await;

    for bad in [
        json!({"mode": "sideways", "groups_pending": 1}),
        json!({"mode": "forward", "groups_pending": -1}),
    ] {
        let resp = post_tick(&hub, bad.clone(), true).await;
        assert_eq!(resp.status(), 400, "payload {bad:?} must 400");
    }
    let resp = post_tick(&hub, json!({"mode": "forward", "groups_pending": 1}), false).await;
    assert!(
        resp.status().is_client_error(),
        "recording a tick needs a machine token, got {}",
        resp.status()
    );

    // Nothing above wrote a row, so health still reports "never ticked".
    let body: Value = get(&hub, "/v1/healthz/journal", &[], Some(&hub.token))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(body["last_tick_at"], Value::Null);
    assert_eq!(body["last_tick_age_secs"], Value::Null);
    assert_eq!(body["ticks_last_24h"], 0);
}

/// #40: the tick record carries which distiller copy ticked, and journal health
/// reports it next to the hub's own version — so "did both halves of the release
/// land" is one GET instead of a hub probe plus an ssh and a `cmp`.
#[tokio::test]
async fn journal_tick_identity_is_stored_and_reported() {
    let hub = spawn().await;
    let pool = connect_pool().await;
    clear_ticks(&pool).await;

    // Empty table: identity is null, but the hub still names itself.
    let body: Value = get(&hub, "/v1/healthz/journal", &[], Some(&hub.token))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(body["hub_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(body["last_tick_distiller_version"], Value::Null);
    assert_eq!(body["last_tick_distiller_blob"], Value::Null);

    // A pre-identity distiller (no fields at all) is still a tick — and reads as
    // "an old distiller is ticking", which is itself the point.
    let resp = post_tick(&hub, json!({"mode": "forward", "groups_pending": 0}), true).await;
    assert_eq!(resp.status(), 200);
    let body: Value = get(&hub, "/v1/healthz/journal", &[], Some(&hub.token))
        .await
        .json()
        .await
        .unwrap();
    assert!(body["last_tick_at"].is_string());
    assert_eq!(body["last_tick_distiller_version"], Value::Null);
    assert_eq!(body["last_tick_distiller_blob"], Value::Null);

    // A distiller that says who it is.
    let blob = "0123456789abcdef0123456789abcdef01234567";
    let resp = post_tick(
        &hub,
        json!({
            "mode": "forward",
            "groups_pending": 3,
            "distiller_version": "0.21.0",
            "distiller_blob": blob,
        }),
        true,
    )
    .await;
    assert_eq!(resp.status(), 200);
    let body: Value = get(&hub, "/v1/healthz/journal", &[], Some(&hub.token))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(body["last_tick_distiller_version"], "0.21.0");
    assert_eq!(body["last_tick_distiller_blob"], blob);
    assert_eq!(body["hub_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(body["ticks_last_24h"], 2);
    let stored: (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT distiller_version, distiller_blob FROM distiller_ticks ORDER BY tick_at DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(stored, (Some("0.21.0".into()), Some(blob.into())));
}

/// A malformed identity is worse than none, because it reads as one.
#[tokio::test]
async fn journal_tick_rejects_a_malformed_blob_id() {
    let hub = spawn().await;
    let pool = connect_pool().await;
    clear_ticks(&pool).await;

    for bad in [
        "0123456789abcdef0123456789abcdef0123456",  // 39 chars
        "0123456789ABCDEF0123456789ABCDEF01234567", // uppercase
        "0123456789abcdef0123456789abcdef0123456g", // non-hex
        "",
    ] {
        let resp = post_tick(
            &hub,
            json!({"mode": "forward", "groups_pending": 0, "distiller_blob": bad}),
            true,
        )
        .await;
        assert_eq!(resp.status(), 400, "blob {bad:?} must 400");
        let msg: Value = resp.json().await.unwrap();
        assert!(
            msg.to_string().contains("distiller_blob"),
            "400 must name the field: {msg}"
        );
    }
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM distiller_ticks")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0, "a rejected tick writes nothing");
}

/// Tick age is reported always and alerts only on request — the `max_lag_rows`
/// rule from `/v1/healthz/stats`. A default here would be an assumption about
/// how often the host wakes, and this host sleeps dozens of times a day.
#[tokio::test]
async fn journal_tick_age_alerts_only_when_a_budget_is_supplied() {
    let hub = spawn().await;
    let pool = connect_pool().await;
    clear_ticks(&pool).await;
    // A stale group so the endpoint has a verdict to be outranked.
    let project = format!("/w/jh-tick-{}", hub.hostname);
    seed_day(&hub, &pool, &project, "1 day", "3 hours").await;

    // No tick has ever been recorded — and with no budget that changes nothing.
    let resp = get(&hub, "/v1/healthz/journal", &[], Some(&hub.token)).await;
    assert_eq!(resp.status(), 503);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "stale");
    assert_eq!(body["max_tick_age_secs"], Value::Null);

    // Ask, and never having ticked is the strongest form of overdue.
    let resp = get(
        &hub,
        "/v1/healthz/journal",
        &[("max_tick_age_secs", "3600")],
        None,
    )
    .await;
    assert_eq!(resp.status(), 503);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["status"], "no_tick",
        "no tick outranks the stale backlog it explains"
    );

    // A tick lands: the cause is gone, the symptom remains, and the status says
    // so — this is the discrimination the whole change exists for.
    post_tick(&hub, json!({"mode": "forward", "groups_pending": 1}), true).await;
    let resp = get(
        &hub,
        "/v1/healthz/journal",
        &[("max_tick_age_secs", "3600")],
        None,
    )
    .await;
    assert_eq!(resp.status(), 503);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "stale");

    // Age that tick past the budget: back to `no_tick` without touching groups.
    sqlx::query("UPDATE distiller_ticks SET tick_at = now() - interval '2 days'")
        .execute(&pool)
        .await
        .unwrap();
    let body: Value = get(
        &hub,
        "/v1/healthz/journal",
        &[("max_tick_age_secs", "3600")],
        None,
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(body["status"], "no_tick");
    assert_eq!(
        body["ticks_last_24h"], 0,
        "a tick two days old is not a tick today"
    );
    assert!(
        body["last_tick_age_secs"].as_i64().unwrap() > 3600,
        "the age is still reported, only the verdict changed"
    );
}

// ingest liveness health — GET /v1/healthz/ingest (#42, #45)

/// Pins what the per-machine probe must return, independent of how the query is
/// shaped. #45 rewrote it from one GROUP BY over all of `messages` (a full seq
/// scan, ~9.5 s on pg1, past Gatus's 10 s client timeout) to one index probe
/// per machine. The answer must not change: the newest `created_at` of the
/// machine's own messages, and null for a machine with none.
#[tokio::test]
async fn ingest_health_reports_each_machines_latest_message() {
    let hub = spawn().await;
    let project = format!("/w/ih-{}", hub.hostname);
    ingest(
        &hub,
        &batch(
            &hub,
            vec![proj(&project, "ih")],
            vec![sess("ih-s1", &project)],
            vec![
                msg("ih-s1", "ih-k1", 0, "2026-01-01T00:00:00Z", "first"),
                msg("ih-s1", "ih-k2", 1, "2026-01-01T00:01:00Z", "second"),
            ],
        ),
    )
    .await;
    let pool = connect_pool().await;
    let newest: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT max(created_at) FROM messages WHERE machine_id = $1")
            .bind(hub.machine_id)
            .fetch_one(&pool)
            .await
            .unwrap();

    // A machine that has checked in but never sent a message.
    let silent = Uuid::new_v4();
    sqlx::query("INSERT INTO machines (machine_id, hostname) VALUES ($1, $2)")
        .bind(silent)
        .bind(format!("silent-{}", &silent.simple().to_string()[..12]))
        .execute(&pool)
        .await
        .unwrap();

    let resp = get(&hub, "/v1/healthz/ingest", &[], None).await;
    let body: Value = resp.json().await.unwrap();
    let machine = |id: Uuid| {
        body["machines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["machine_id"] == id.to_string())
            .cloned()
            .unwrap_or_else(|| panic!("machine {id} missing from {body}"))
    };

    let ours = machine(hub.machine_id);
    assert_eq!(ours["hostname"], hub.hostname);
    let reported: chrono::DateTime<chrono::Utc> =
        serde_json::from_value(ours["last_message_at"].clone()).expect("last_message_at");
    assert_eq!(
        reported, newest,
        "must be the newest created_at of this machine's messages"
    );
    assert_eq!(machine(silent)["last_message_at"], Value::Null);
}

// ---------------------------------------------------------------------------
// ingest health handler — GET /v1/healthz/ingest (#42)
//
// Three off-repo consumers (two Gatus checks and a deploy gate that rolls back
// on failure) depend on the handler, not just the param parsing. The endpoint
// is global, so isolation is by TIME: fixtures sit 30 years in the past and are
// judged against a 20-year threshold, which no other test's machine (last_seen
// defaults to now()) can cross. Fixtures are swept by prefix before and after,
// because a leftover ancient row would turn every later 20-year reading red.
// ---------------------------------------------------------------------------

const IHX_THRESHOLD: &str = "631152000"; // 20 years in seconds

async fn ihx_sweep(pool: &sqlx::PgPool) {
    sqlx::query("DELETE FROM machines WHERE hostname ILIKE 'ihx-%'")
        .execute(pool)
        .await
        .unwrap();
}

/// An ancient (stale under `IHX_THRESHOLD`) machine with a verbatim mDNS-style
/// hostname in mixed case, so a normalized echo would be visible.
async fn ihx_ancient_machine(pool: &sqlx::PgPool) -> (Uuid, String, String) {
    let id = Uuid::new_v4();
    let short = format!("ihx-{}", &id.simple().to_string()[..12]);
    let stored = format!("{}.Local", short.to_uppercase());
    sqlx::query(
        "INSERT INTO machines (machine_id, hostname, last_seen)
         VALUES ($1, $2, now() - interval '30 years')",
    )
    .bind(id)
    .bind(&stored)
    .execute(pool)
    .await
    .unwrap();
    (id, short, stored)
}

fn ihx_machine(body: &Value, id: Uuid) -> Value {
    body["machines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["machine_id"] == id.to_string())
        .cloned()
        .unwrap_or_else(|| panic!("machine {id} missing from {body}"))
}

#[tokio::test]
async fn ingest_health_exclude_decides_the_verdict_and_hostname_is_verbatim() {
    let hub = spawn().await;
    let pool = connect_pool().await;
    ihx_sweep(&pool).await;
    let (id, short, stored) = ihx_ancient_machine(&pool).await;

    // Control: the same stale machine, NOT excluded, must page. Without this the
    // 200 below could come from a fixture that was never stale.
    let resp = get(
        &hub,
        "/v1/healthz/ingest",
        &[("stale_after_secs", IHX_THRESHOLD)],
        None,
    )
    .await;
    assert_eq!(resp.status(), 503);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "stale");
    let m = ihx_machine(&body, id);
    assert_eq!(m["stale"], true);
    assert_eq!(m["excluded"], false);

    // Excluded by its bare lowercase name: still listed, still reported stale,
    // but it no longer flips the endpoint (`any_stale |= stale && !excluded`).
    let resp = get(
        &hub,
        "/v1/healthz/ingest",
        &[("stale_after_secs", IHX_THRESHOLD), ("exclude", &short)],
        None,
    )
    .await;
    let status = resp.status();
    let body: Value = resp.json().await.unwrap();
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], "ok");
    assert_eq!(body["stale_after_secs"], 631_152_000_i64);
    let m = ihx_machine(&body, id);
    assert_eq!(
        m["stale"], true,
        "excluded machines keep their real stale flag"
    );
    assert_eq!(m["excluded"], true, "excluded machines stay listed");
    // Verbatim, NOT normalize_host: consumers substring-match `<host>.local`
    // against the raw body, one of them a deploy gate that rolls back on failure.
    assert_eq!(m["hostname"], Value::String(stored.clone()));
    assert_ne!(m["hostname"], Value::String(short.clone()));

    ihx_sweep(&pool).await;
}

#[tokio::test]
async fn ingest_health_echoes_the_window_and_rejects_bad_ones() {
    let hub = spawn().await;

    let resp = get(&hub, "/v1/healthz/ingest", &[], None).await;
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["stale_after_secs"], 7200,
        "default window is 2x the hourly scan"
    );

    let resp = get(
        &hub,
        "/v1/healthz/ingest",
        &[("stale_after_secs", "129600")],
        None,
    )
    .await;
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        body["stale_after_secs"], 129_600,
        "the Gatus window, echoed as parsed"
    );

    for bad in ["abc", "0", "-5", ""] {
        let resp = get(
            &hub,
            "/v1/healthz/ingest",
            &[("stale_after_secs", bad)],
            None,
        )
        .await;
        assert_eq!(
            resp.status(),
            400,
            "stale_after_secs={bad:?} must be rejected"
        );
    }
}

/// #84 M1/C3: every message carries a `cwd` key; null when the stored record has none.
#[tokio::test]
async fn session_messages_return_the_working_folder() {
    let hub = spawn().await;
    // A fresh session id per run, like the other tests here: a fixed one is
    // ambiguous (400) on a test database that already holds an earlier run.
    let suid = Uuid::new_v4().to_string();
    let mut with = msg(&suid, "k-cwd-1", 0, "2026-10-31T10:00:00Z", "a");
    with.raw = json!({ "text": "a", "cwd": "/w/_clientx/repo" });
    let without = msg(&suid, "k-cwd-2", 1, "2026-10-31T10:00:01Z", "b");
    let b = batch(
        &hub,
        vec![proj("/w/p", "p")],
        vec![sess(&suid, "/w/p")],
        vec![with, without],
    );
    ingest(&hub, &b).await;
    let msgs = get(
        &hub,
        &format!("/v1/sessions/{suid}/messages"),
        &[],
        Some(&hub.token),
    )
    .await;
    assert_eq!(msgs.status(), 200);
    let msgs: Value = msgs.json().await.unwrap();
    assert_eq!(msgs[0]["cwd"], json!("/w/_clientx/repo"));
    assert!(
        msgs[1].as_object().unwrap().contains_key("cwd"),
        "the key is always present"
    );
    assert!(msgs[1]["cwd"].is_null());
}
