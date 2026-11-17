//! Shared application state: the Postgres pool, the token → machine-id map,
//! and the (optional) sentence embedder for semantic journal search.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use sqlx::PgPool;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::embed::Embedder;
use crate::mirror::Mirror;

#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    /// Bearer token → machine id. `Arc` so the state stays cheap to clone per request.
    pub tokens: Arc<HashMap<String, Uuid>>,
    /// Tokens (a subset of `tokens`) limited to `/v1/ingest`: refused by every
    /// read route and every other machine-token write. For fenced guests that
    /// archive their own sessions but must not read the archive.
    pub ingest_only: Arc<HashSet<String>>,
    /// Tokens (a subset of `tokens`) limited to reading: accepted by
    /// `Authenticated`, refused by every write (see `auth`).
    pub read_only: Arc<HashSet<String>>,
    /// Reader tokens limited to the stats-read routes (`stats_only = true`):
    /// a subset of `read_only`, refused everywhere else by
    /// [`crate::auth::refuse_stats_only_elsewhere`].
    pub stats_only: Arc<HashSet<String>>,
    /// Tailscale logins granted READ scope via the `Tailscale-User-Login`
    /// header (see `HubConfig::trust_tailscale_identity`). Empty = disabled.
    pub trusted_identities: Arc<Vec<String>>,
    /// Sentence embedder for semantic journal search. `None` (unconfigured)
    /// and a configured-but-failed load both degrade queries to keyword.
    pub embedder: Option<Arc<dyn Embedder>>,
    /// Wakes the embedding sweep early (journal writes nudge it so fresh
    /// entries become semantically searchable without waiting an interval).
    /// Always present; notifying with no sweep listening is a no-op.
    pub embed_nudge: Arc<Notify>,
    /// The statistics read model. `None` means the mirror could not be opened
    /// at all (a disk-level fault) — every other subsystem keeps working and
    /// `/v1/stats/*` answers 503, which is the same answer a warming mirror
    /// gives, so there is one degraded shape rather than two.
    pub mirror: Option<Arc<Mirror>>,
    /// Credential rules in redact mode (`[redaction] redact`). Empty means
    /// every rule only flags (Gitea #34).
    pub redact_rules: Arc<Vec<crate::redact::Rule>>,
    /// Client scope (`[client_scope]`). `None` = off: nothing is classified
    /// and every reader reads as before.
    pub client_scope: Option<Arc<crate::client_state::ClientScope>>,
    /// sha256(token) → machine id of the client-read principals (R2-H).
    pub client_readers: Arc<HashMap<String, Uuid>>,
    /// Browser sessions minted by `/v1/login` (R2-H).
    pub logins: crate::login::Logins,
    /// The hub's own origins, normalized (`HubConfig::public_origins`).
    pub public_origins: Arc<Vec<String>>,
    /// Pages allowed cross-origin (`HubConfig::cors_origins`), normalized.
    pub cors_origins: Arc<Vec<String>>,
    /// Identity-header requests refused for a foreign Origin or Host (F1).
    pub origin_refusals: crate::origin_guard::Refusals,
    /// Requests by credential kind and failed checks (hub-read-needs-credential D1, D4).
    pub auth_stats: crate::auth_stats::Shared,
    pub journal: Arc<crate::config::JournalConfig>,
}

impl AppState {
    pub fn new(
        pool: PgPool,
        tokens: HashMap<String, Uuid>,
        trusted_identities: Vec<String>,
    ) -> Self {
        Self {
            pool,
            tokens: Arc::new(tokens),
            ingest_only: Arc::new(HashSet::new()),
            read_only: Arc::new(HashSet::new()),
            stats_only: Arc::new(HashSet::new()),
            trusted_identities: Arc::new(trusted_identities),
            embedder: None,
            embed_nudge: Arc::new(Notify::new()),
            mirror: None,
            redact_rules: Arc::new(Vec::new()),
            client_scope: None,
            client_readers: Arc::new(HashMap::new()),
            logins: crate::login::Logins::default(),
            public_origins: Arc::new(Vec::new()),
            cors_origins: Arc::new(Vec::new()),
            origin_refusals: crate::origin_guard::Refusals::default(),
            auth_stats: crate::auth_stats::Shared::default(),
            journal: Arc::new(crate::config::JournalConfig::default()),
        }
    }

    /// The state `run()` serves from, minus the embedder and the mirror: the
    /// token map, the trusted identities, the ingest-only and reader sets and
    /// the redaction rules, all from one `HubConfig`. Tests build their state
    /// here too, so a scope wired in the config but dropped on the way to the
    /// state fails a test (security C3).
    pub fn from_config(pool: PgPool, config: &crate::config::HubConfig) -> anyhow::Result<Self> {
        Ok(Self::new(
            pool,
            config.token_map(),
            config.trust_tailscale_identity.clone(),
        )
        .with_ingest_only_tokens(config.ingest_only_tokens())
        .with_read_only_tokens(config.read_only_tokens())
        .with_stats_only_tokens(config.stats_only_tokens())
        .with_redact_rules(config.redaction.rules()?)
        .with_client_scope(config.client_scope.clone())
        .with_client_readers(config.client_reader_map())
        .with_public_origins(config.public_origins.clone())
        .with_cors_origins(config.cors_origins.clone())
        .with_journal(config.journal.clone())
        // `run()` swaps in the hub's file key; a test hub keeps a random one.
        .with_logins(crate::login::Logins::new(
            crate::login::random_key(),
            config.login_eligible(),
        )))
    }

    pub fn with_journal(mut self, journal: crate::config::JournalConfig) -> Self {
        self.journal = Arc::new(journal);
        self
    }

    /// The browser-login side (builder-style, same reason).
    pub fn with_logins(mut self, logins: crate::login::Logins) -> Self {
        self.logins = logins;
        self
    }

    /// The hub's own origins (builder-style, same reason). Invalid entries are
    /// dropped; `HubConfig::validate` refuses them at load.
    pub fn with_public_origins(mut self, origins: Vec<String>) -> Self {
        self.public_origins = Arc::new(
            origins
                .iter()
                .filter_map(|o| crate::origin_guard::normalize_origin(o))
                .collect(),
        );
        self
    }

    /// Pages allowed cross-origin (builder-style, same reason).
    pub fn with_cors_origins(mut self, origins: Vec<String>) -> Self {
        self.cors_origins = Arc::new(
            origins
                .iter()
                .filter_map(|o| crate::origin_guard::normalize_origin(o))
                .collect(),
        );
        self
    }

    /// Client-read principals by token hash (builder-style, same reason).
    pub fn with_client_readers(mut self, readers: HashMap<String, Uuid>) -> Self {
        self.client_readers = Arc::new(readers);
        self
    }

    /// Security K1: the latch lives in the database, so a config without
    /// `[client_scope]` (a stale pre-feature render, a deleted section) must not
    /// lift it. When the latch is set and the section is missing, client scope is
    /// turned on with no policy: lab readers see no session, and
    /// `/v1/healthz/client-scope` answers 503.
    pub async fn with_orphan_latch(mut self) -> anyhow::Result<Self> {
        if self.client_scope.is_some() {
            return Ok(self);
        }
        let latched: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("SELECT enforced_at FROM client_scope_state")
                .fetch_optional(&self.pool)
                .await?
                .flatten();
        if latched.is_some() {
            tracing::error!(
                "client scope was enforced, but the config has no [client_scope]: \
                 every session is client to lab readers until the section is restored"
            );
            self.client_scope = Some(Arc::new(crate::client_state::ClientScope::without_section()));
        }
        Ok(self)
    }

    /// Turn client scope on with this config (builder-style, same reason).
    /// Call [`crate::client_state::ClientScope::refresh`] before serving.
    pub fn with_client_scope(mut self, cfg: Option<crate::config::ClientScopeConfig>) -> Self {
        self.client_scope = cfg.map(|c| Arc::new(crate::client_state::ClientScope::new(c)));
        self
    }

    /// Limit these tokens to `/v1/ingest` (builder-style, same reason).
    pub fn with_ingest_only_tokens(mut self, tokens: HashSet<String>) -> Self {
        self.ingest_only = Arc::new(tokens);
        self
    }

    /// Limit these reader tokens to the stats-read routes (builder-style).
    pub fn with_stats_only_tokens(mut self, tokens: HashSet<String>) -> Self {
        self.stats_only = Arc::new(tokens);
        self
    }

    /// Limit these tokens to reading (builder-style, same reason).
    pub fn with_read_only_tokens(mut self, tokens: HashSet<String>) -> Self {
        self.read_only = Arc::new(tokens);
        self
    }

    /// Put these credential rules in redact mode (builder-style, same reason).
    pub fn with_redact_rules(mut self, rules: Vec<crate::redact::Rule>) -> Self {
        self.redact_rules = Arc::new(rules);
        self
    }

    /// Attach an embedder (builder-style so existing constructions stay valid).
    pub fn with_embedder(mut self, embedder: Arc<dyn Embedder>) -> Self {
        self.embedder = Some(embedder);
        self
    }

    /// Attach the statistics mirror (builder-style, same reason).
    pub fn with_mirror(mut self, mirror: Arc<Mirror>) -> Self {
        self.mirror = Some(mirror);
        self
    }
}
