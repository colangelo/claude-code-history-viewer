use chrono::{Duration, Utc};
use serde_json::{json, Value};
use sqlx::{postgres::PgPoolOptions, PgPool};
use tokio::{net::TcpListener, task::JoinHandle};
use uuid::Uuid;

struct TestHub {
    base: String,
    token: String,
    machine_id: Uuid,
    pool: PgPool,
    server: JoinHandle<()>,
}

impl Drop for TestHub {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl TestHub {
    async fn spawn(extra_config: &str) -> Self {
        let url = std::env::var("TEST_DATABASE_URL").expect("isolated TEST_DATABASE_URL required");
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        let schema = format!("jh_policy_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE SCHEMA {schema}"))
            .execute(&admin)
            .await
            .unwrap();
        admin.close().await;
        let pool = PgPoolOptions::new()
            .max_connections(5)
            .after_connect(move |conn, _| {
                let search_path = format!("SET search_path TO {schema}, public");
                Box::pin(async move {
                    sqlx::query(&search_path).execute(conn).await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        hub::MIGRATOR.run(&pool).await.unwrap();
        let machine_id = Uuid::new_v4();
        let token = format!("journal-test-token-{}", Uuid::new_v4().simple());
        let config: hub::config::HubConfig = toml::from_str(&format!(
            "database_url = 'unused-local-test-url'\n\
             [[tokens]]\ntoken = '{token}'\nmachine_id = '{machine_id}'\n{extra_config}"
        ))
        .unwrap();
        config.validate().unwrap();
        let state = hub::AppState::from_config(pool.clone(), &config).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, hub::router(state, None))
                .await
                .unwrap();
        });
        Self {
            base: format!("http://{addr}"),
            token,
            machine_id,
            pool,
            server,
        }
    }

    async fn seed_stale(&self, path: &str, client: bool) {
        let session_id = format!("journal-{}", Uuid::new_v4());
        let response = reqwest::Client::new()
            .post(format!("{}/v1/ingest", self.base))
            .bearer_auth(&self.token)
            .json(&json!({
                "machine": {"machine_id": self.machine_id, "hostname": "journal-policy-test"},
                "projects": [{"provider": "claude", "project_path": path, "name": "synthetic"}],
                "sessions": [{"provider": "claude", "session_id": session_id, "project_path": path}],
                "messages": [{"provider": "claude", "session_id": session_id,
                    "message_key": "one", "seq": 0, "timestamp": (Utc::now() - Duration::days(1)).to_rfc3339(),
                    "type": "user", "role": "user", "content": [{"type": "text", "text": "synthetic work"}],
                    "raw": {}}]
            }))
            .send().await.unwrap();
        assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
        sqlx::query(
            "UPDATE messages SET created_at = now() - interval '3 hours' WHERE machine_id = $1",
        )
        .bind(self.machine_id)
        .execute(&self.pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE sessions SET client_class = $1 WHERE machine_id = $2 AND session_id = $3",
        )
        .bind(if client { "path_marker" } else { "none" })
        .bind(self.machine_id)
        .bind(session_id)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn get(&self, path: &str) -> reqwest::Response {
        reqwest::Client::new()
            .get(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap()
    }

    async fn tick(&self, payload: Value) -> reqwest::Response {
        reqwest::Client::new()
            .post(format!("{}/v1/journal/ticks", self.base))
            .bearer_auth(&self.token)
            .json(&payload)
            .send()
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn pending_and_health_share_configured_exclusions() {
    let hub = TestHub::spawn("[journal]\nhome = '/home/test'\nexclude_paths = ['~/.local/state/scratch/*', '~/scratch_%/*']").await;
    hub.seed_stale("/private/tmp/excluded", false).await;
    hub.seed_stale("/home/test/.local/state/scratch/excluded", false)
        .await;
    hub.seed_stale("/home/test/scratch_%/excluded", false).await;
    let pending: Vec<Value> = hub.get("/v1/journal/pending").await.json().await.unwrap();
    assert!(pending.is_empty());
    let health = hub.get("/v1/healthz/journal").await;
    assert_eq!(health.status(), 200);
    let body: Value = health.json().await.unwrap();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["groups"], json!([]));

    let normal = "/home/test/scratch_AB/visible";
    hub.seed_stale(normal, false).await;
    let pending: Vec<Value> = hub.get("/v1/journal/pending").await.json().await.unwrap();
    let health = hub.get("/v1/healthz/journal").await;
    assert_eq!(health.status(), 503);
    let body: Value = health.json().await.unwrap();
    let groups = body["groups"].as_array().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(groups.len(), 1);
    assert_eq!(pending[0]["project_path"], normal);
    assert_eq!(pending[0]["entry_date"], groups[0]["entry_date"]);
    assert_eq!(pending[0]["project_path"], groups[0]["project_path"]);
    assert_eq!(groups[0]["stale"], true);
}

#[tokio::test]
async fn client_groups_page_only_when_readable() {
    for (enforce, client_reader, expected) in
        [(true, false, 200), (true, true, 503), (false, false, 503)]
    {
        let reader = if client_reader {
            format!(
                "[[client_readers]]\ntoken_sha256 = '{}'\nmachine_id = '{}'\nlabel = 'synthetic'\n",
                "0".repeat(64),
                Uuid::new_v4()
            )
        } else {
            String::new()
        };
        let hub = TestHub::spawn(&format!(
            "{reader}[client_scope]\nrouting_file = '/unused-test-routing'\nfloor_file = '/unused-test-floor'\nenforce = {enforce}"
        )).await;
        hub.seed_stale("/w/synthetic-client", true).await;
        let response = hub.get("/v1/healthz/journal").await;
        assert_eq!(
            response.status().as_u16(),
            expected,
            "enforce={enforce}, reader={client_reader}"
        );
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["client_undistilled"], 1);
        assert_eq!(body["client_groups_page"], !enforce || client_reader);
        assert_eq!(body["pending_groups"], 1);
        if enforce {
            // A client group is counted, never listed, for a caller without client read.
            assert_eq!(body["groups"], json!([]));
        } else {
            assert_eq!(body["groups"][0]["client"], true);
        }
    }
}

#[tokio::test]
async fn pause_outranks_stale_and_overdue_then_forward_clears_it() {
    let hub = TestHub::spawn("").await;
    hub.seed_stale("/w/synthetic-stale", false).await;
    let paused = hub
        .tick(json!({"mode": "paused", "groups_pending": 0, "reason": "maintenance"}))
        .await;
    assert_eq!(paused.status(), 200, "{}", paused.text().await.unwrap());
    sqlx::query("UPDATE distiller_ticks SET tick_at = now() - interval '2 days'")
        .execute(&hub.pool)
        .await
        .unwrap();
    let response = hub.get("/v1/healthz/journal?max_tick_age_secs=1").await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["status"], "paused");
    assert_eq!(body["paused_reason"], "maintenance");
    assert!(body["paused_since"].as_str().is_some());
    assert_eq!(body["groups"][0]["stale"], true);
    assert_eq!(body["ticks_last_24h"], 0);

    assert_eq!(
        hub.tick(json!({"mode": "forward", "groups_pending": 1}))
            .await
            .status(),
        200
    );
    let response = hub.get("/v1/healthz/journal").await;
    assert_eq!(response.status(), 503);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["status"], "stale");
    assert!(body["paused_reason"].is_null());
    assert!(body["paused_since"].is_null());
}

#[tokio::test]
async fn pause_reason_is_validated_before_recording_any_tick() {
    let hub = TestHub::spawn("").await;
    for payload in [
        json!({"mode": "paused", "groups_pending": 0}),
        json!({"mode": "paused", "groups_pending": 0, "reason": " "}),
        json!({"mode": "paused", "groups_pending": 0, "reason": "x".repeat(501)}),
        json!({"mode": "forward", "groups_pending": 0, "reason": "maintenance"}),
        json!({"mode": "backfill", "groups_pending": 0, "reason": "maintenance"}),
    ] {
        let response = hub.tick(payload).await;
        assert_eq!(response.status(), 400);
        assert!(response.text().await.unwrap().contains("reason"));
    }
    let ticks: i64 = sqlx::query_scalar("SELECT count(*) FROM distiller_ticks")
        .fetch_one(&hub.pool)
        .await
        .unwrap();
    assert_eq!(ticks, 0);
    assert_eq!(
        hub.tick(json!({"mode": "paused", "groups_pending": 0, "reason": "é".repeat(500)}))
            .await
            .status(),
        200
    );
}

#[tokio::test]
async fn an_unauthenticated_caller_gets_the_verdict_and_counts_but_no_groups_or_reason() {
    let hub = TestHub::spawn("").await;
    hub.seed_stale("/w/synthetic-stale", false).await;
    let anon = reqwest::Client::new()
        .get(format!("{}/v1/healthz/journal?within_days=3650", hub.base))
        .send()
        .await
        .unwrap();
    assert_eq!(anon.status(), 503);
    let body: Value = anon.json().await.unwrap();
    assert_eq!(body["status"], "stale");
    assert_eq!(body["pending_groups"], 1);
    assert_eq!(body["groups"], json!([]));
    assert_eq!(body["within_days"], 31);
    hub.tick(json!({"mode": "paused", "groups_pending": 0, "reason": "maintenance"}))
        .await;
    let anon: Value = reqwest::Client::new()
        .get(format!("{}/v1/healthz/journal", hub.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(anon["status"], "paused");
    assert!(anon["paused_reason"].is_null());
    // A reader still gets the reason.
    let reader: Value = hub.get("/v1/healthz/journal").await.json().await.unwrap();
    assert_eq!(reader["paused_reason"], "maintenance");
}

#[tokio::test]
async fn a_pause_older_than_max_pause_secs_expires_into_a_503() {
    let hub = TestHub::spawn("").await;
    hub.tick(json!({"mode": "paused", "groups_pending": 0, "reason": "maintenance"}))
        .await;
    let fresh = hub.get("/v1/healthz/journal").await;
    assert_eq!(fresh.status(), 200);
    sqlx::query("UPDATE distiller_ticks SET tick_at = now() - interval '8 days'")
        .execute(&hub.pool)
        .await
        .unwrap();
    let expired = hub.get("/v1/healthz/journal").await;
    assert_eq!(expired.status(), 503);
    let body: Value = expired.json().await.unwrap();
    assert_eq!(body["status"], "pause_expired");
    let allowed = hub.get("/v1/healthz/journal?max_pause_secs=1000000").await;
    assert_eq!(allowed.status(), 200);
}

#[tokio::test]
async fn tick_text_that_a_reader_will_see_is_validated() {
    let hub = TestHub::spawn("").await;
    // Built at run time and non-periodic, so it is neither a literal secret nor a placeholder.
    let alphabet = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let tail: String = (0..36)
        .map(|i| alphabet[(i * i * 7 + i * 3 + 5) % alphabet.len()] as char)
        .collect();
    let token = format!("ghp_{tail}");
    for payload in [
        json!({"mode": "paused", "groups_pending": 0, "reason": "line\u{0}break"}),
        json!({"mode": "paused", "groups_pending": 0, "reason": "zero\u{200b}width"}),
        json!({"mode": "paused", "groups_pending": 0, "reason": "bidi\u{202e}text"}),
        json!({"mode": "paused", "groups_pending": 0, "reason": format!("see {token}")}),
        json!({"mode": "forward", "groups_pending": 0, "distiller_version": "1.2"}),
        json!({"mode": "forward", "groups_pending": 0, "distiller_version": "x".repeat(40)}),
        json!({"mode": "forward", "groups_pending": 0, "distiller_version": "1.2.3\nboom"}),
    ] {
        let response = hub.tick(payload.clone()).await;
        assert_eq!(response.status(), 400, "{payload}");
    }
    for ok in ["0.45.1", "0.45.1-rc.1"] {
        let response = hub
            .tick(json!({"mode": "forward", "groups_pending": 0, "distiller_version": ok}))
            .await;
        assert_eq!(response.status(), 200, "{ok}");
    }
}
