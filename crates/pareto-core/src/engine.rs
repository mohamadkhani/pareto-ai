//! The engine handle a host drives.
//!
//! `Engine` owns everything the chat pipeline needs that is not a gateway
//! concern: the SQLite pool, the engine configuration, the credential secret
//! box, the upstream client, the breaker, telemetry, the mix-profile cache,
//! the live-log hub, and the two host seams ([`Quota`] and [`AuditSink`]).
//!
//! The engine never authenticates and never reads a gateway table. The host
//! authenticates, loads whatever access data its own model needs, and passes a
//! [`CallContext`] whose [`ModelAccess`] and [`TokenThrottle`] are its
//! implementations. That is what lets the same engine run against a database
//! that has none of `users`, `sessions`, `api_keys`, `grants`, or `audit_log`.
//!
//! Background jobs stay free functions the host spawns with
//! [`crate::supervisor::supervise`]; they need the pool and, for credential
//! work, the secret box, which the host reads through the accessors here.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use chrono_tz::Tz;

use crate::audit::AuditSink;
use crate::breaker::{BreakerConfig, BreakerRegistry};
use crate::chat::{self, ChatFailure, ChatOutcome};
use crate::mix::MixProfileCache;
use crate::quota::Quota;
use crate::reports::LiveLogHub;
use crate::secrets::{MasterKey, SecretBox};
use crate::telemetry::TelemetryStore;
use crate::upstream::UpstreamClient;

/// Why building or opening the engine's database failed.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("migration error: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error("catalog repair failed: {0}")]
    Repair(String),
    #[error("cannot prepare the data directory {}: {source}", path.display())]
    DataDir {
        path: PathBuf,
        source: std::io::Error,
    },
}

/// Configuration the host constructs and hands to [`Engine::from_pool`].
///
/// It is not parsed from the environment: the engine must not depend on
/// variables named after a host that may not be running (`GATEWAY_*` for the
/// gateway, `PARETO_*` for liria). The host maps its own variables onto these
/// fields.
///
/// The upstream client arrives prebuilt because building it is fallible and
/// belongs to host startup: the constructor below is infallible, so a TLS
/// backend failure must be reported by the host that can still refuse to
/// start.
pub struct EngineConfig {
    /// Directory holding the database and the credential master key file.
    pub data_dir: PathBuf,
    /// Credential encryption key. The host resolves it (environment or
    /// `<data>/master.key`) before building the engine.
    pub master_key: MasterKey,
    /// The configured IANA timezone name, kept for diagnostics.
    pub timezone: String,
    /// [`Self::timezone`] parsed; used for budget days and rollup keys.
    pub tz: Tz,
    /// Largest chat request body the host should accept, in bytes.
    pub max_body_bytes: usize,
    /// Upstream TCP connect timeout.
    pub timeout_connect: Duration,
    /// Budget from upstream request start to the first response byte.
    pub timeout_first_byte: Duration,
    /// Maximum gap between upstream body chunks.
    pub timeout_idle: Duration,
    /// Total budget for one client request, failover attempts included.
    pub timeout_total: Duration,
    /// How often the per-offering telemetry cache rebuilds.
    pub telemetry_refresh: Duration,
    /// Consecutive failures before a (credential, offering) breaker opens.
    pub breaker_threshold: u32,
    /// How long an open breaker excludes the pair.
    pub breaker_cooldown: Duration,
    /// Default token-mix profile selector (name or id).
    pub token_mix_profile: Option<String>,
    /// The shared upstream HTTP client. See the struct docs.
    pub upstream: Arc<UpstreamClient>,
}

/// The two host-owned behaviors the chat pipeline calls into.
#[derive(Clone)]
pub struct EngineSeams {
    /// Reserves and settles the request's provider-cost accounting.
    pub quota: Arc<dyn Quota>,
    /// Receives the engine's audit rows through [`crate::catalog::Actor`].
    pub audit: Arc<dyn AuditSink>,
}

/// One caller request, in the shape the engine needs.
///
/// The access data is already loaded: the engine evaluates
/// [`ModelAccess::allows`] per candidate and never queries a gateway table.
pub struct CallContext<'a> {
    /// Server-generated ledger key.
    pub request_id: &'a str,
    /// The client's optional `x-request-id` echo (never used as a key).
    pub client_request_id: Option<&'a str>,
    /// The budget owner: a gateway user id or a commercial account id.
    pub subject_id: &'a str,
    /// The API key behind the request, when the host has one.
    pub api_key_id: Option<&'a str>,
    /// Wall-clock request start, in the engine's timestamp format.
    pub started_at: String,
    pub method: &'a str,
    pub path: &'a str,
    /// The client's optional `X-Session-Id`, used by sticky combos.
    pub session_hint: Option<&'a str>,
    /// The caller's access, loaded once per request by the host.
    pub access: &'a dyn ModelAccess,
    /// The caller's token-rate throttle, when it has one.
    pub throttle: Option<&'a dyn TokenThrottle>,
}

/// The identity of one candidate the router may pick.
///
/// `provider_id` is carried because a host may map access to providers, and
/// the engine already has it on every candidate; without it the host would
/// need a second lookup per candidate.
pub struct CandidateRef<'a> {
    pub model_id: &'a str,
    pub offering_id: &'a str,
    pub provider_id: &'a str,
    pub credential_id: Option<&'a str>,
}

/// Whether the caller may use one candidate.
///
/// The gateway implements this from `grants` and the caller's role; a
/// commercial host implements it from its own plan and provider rules. The
/// engine calls it while filtering the routing candidate set.
pub trait ModelAccess: Send + Sync {
    /// Whether the candidate survives the caller's access policy.
    fn allows(&self, candidate: &CandidateRef<'_>) -> bool;

    /// Human explanation for an admin access map; empty by default.
    fn reason(&self, _candidate: &CandidateRef<'_>) -> String {
        String::new()
    }
}

/// Charges the caller's token-rate bucket after a reservation succeeds.
pub trait TokenThrottle: Send + Sync {
    /// Charges `tokens`, returning how long to wait when the bucket refuses.
    fn charge_tokens(&self, tokens: i64) -> Result<(), Duration>;
}

/// The engine a host drives.
///
/// Cheap to clone: every field is either a pool handle or an `Arc`. The chat
/// pipeline clones it into the spawned runner task.
#[derive(Clone)]
pub struct Engine {
    pub(crate) pool: sqlx::SqlitePool,
    pub(crate) config: Arc<EngineConfig>,
    pub(crate) secrets: Arc<SecretBox>,
    pub(crate) upstream: Arc<UpstreamClient>,
    pub(crate) breaker: Arc<BreakerRegistry>,
    pub(crate) telemetry: Arc<TelemetryStore>,
    pub(crate) mix_profiles: Arc<MixProfileCache>,
    pub(crate) live_logs: Arc<LiveLogHub>,
    pub(crate) quota: Arc<dyn Quota>,
    pub(crate) audit: Arc<dyn AuditSink>,
}

impl Engine {
    /// Builds the engine around an already-opened pool.
    ///
    /// The host has applied its migrator (see [`crate::db::open_pool`]) and
    /// resolved the master key before calling this.
    pub fn from_pool(pool: sqlx::SqlitePool, config: EngineConfig, seams: EngineSeams) -> Engine {
        let breaker = Arc::new(BreakerRegistry::new(BreakerConfig {
            threshold: config.breaker_threshold,
            cooldown: config.breaker_cooldown,
        }));
        let secrets = Arc::new(SecretBox::new(config.master_key.clone()));
        let upstream = Arc::clone(&config.upstream);
        Engine {
            pool,
            config: Arc::new(config),
            secrets,
            upstream,
            breaker,
            telemetry: Arc::new(TelemetryStore::new()),
            mix_profiles: Arc::new(MixProfileCache::new()),
            live_logs: Arc::new(LiveLogHub::new()),
            quota: seams.quota,
            audit: seams.audit,
        }
    }

    /// Runs one chat completion.
    ///
    /// The host authenticates first and builds the [`CallContext`]; this entry
    /// point never reads an identity or access table.
    pub async fn chat(
        &self,
        ctx: &CallContext<'_>,
        body: Bytes,
    ) -> Result<ChatOutcome, ChatFailure> {
        chat::execute(self, ctx, body).await
    }

    /// Reads the settled raw usage for one server-generated request id.
    pub async fn settled_usage(
        &self,
        request_id: &str,
    ) -> Result<Option<crate::usage::Usage>, crate::usage::UsageError> {
        crate::usage::lookup(&self.pool, request_id).await
    }

    /// The shared pool (background jobs and host routes need it).
    pub fn pool(&self) -> sqlx::SqlitePool {
        self.pool.clone()
    }

    /// The engine configuration.
    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    /// The credential secret box.
    pub fn secrets(&self) -> Arc<SecretBox> {
        Arc::clone(&self.secrets)
    }

    /// The shared upstream client.
    pub fn upstream_client(&self) -> Arc<UpstreamClient> {
        Arc::clone(&self.upstream)
    }

    /// The circuit-breaker registry.
    pub fn breaker(&self) -> Arc<BreakerRegistry> {
        Arc::clone(&self.breaker)
    }

    /// The per-offering telemetry cache.
    pub fn telemetry(&self) -> Arc<TelemetryStore> {
        Arc::clone(&self.telemetry)
    }

    /// The token-mix profile cache.
    pub fn mix_profiles(&self) -> Arc<MixProfileCache> {
        Arc::clone(&self.mix_profiles)
    }

    /// The live request-log hub.
    pub fn live_logs(&self) -> Arc<LiveLogHub> {
        Arc::clone(&self.live_logs)
    }

    /// The audit sink the host installed.
    pub fn audit(&self) -> Arc<dyn AuditSink> {
        Arc::clone(&self.audit)
    }

    /// The quota seam the host installed.
    pub fn quota(&self) -> Arc<dyn Quota> {
        Arc::clone(&self.quota)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use axum::http::StatusCode;

    use crate::audit::NullAudit;
    use crate::db::ENGINE_MIGRATOR;
    use crate::quota::{
        Quota, QuotaDenial, QuotaError, QuotaSettlement, ReservationHandle, ReservationRequest,
    };
    use crate::rate_card::RateCard;
    use crate::secrets::{MasterKey, SecretBox};
    use crate::upstream::UpstreamClient;
    use crate::upstream::sse::Usage;
    use crate::upstream::stub::{Scenario, Stub};

    use super::*;

    struct AllowAll;

    impl ModelAccess for AllowAll {
        fn allows(&self, _candidate: &CandidateRef<'_>) -> bool {
            true
        }
    }

    struct AllowModel(&'static str);

    impl ModelAccess for AllowModel {
        fn allows(&self, candidate: &CandidateRef<'_>) -> bool {
            candidate.model_id == self.0
        }
    }

    #[derive(Default)]
    struct FakeThrottle {
        charged: Mutex<Vec<i64>>,
    }

    impl TokenThrottle for FakeThrottle {
        fn charge_tokens(&self, tokens: i64) -> Result<(), Duration> {
            self.charged
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(tokens);
            Ok(())
        }
    }

    struct FakeQuota;

    #[async_trait::async_trait]
    impl Quota for FakeQuota {
        async fn reserve(
            &self,
            request: &ReservationRequest<'_>,
        ) -> Result<ReservationHandle, QuotaDenial> {
            Ok(ReservationHandle::new(
                request.request_id,
                request.budget_owner,
                request.model,
                request.started_at,
            ))
        }

        async fn settle(
            &self,
            _tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
            _handle: &ReservationHandle,
            _usage: Option<&Usage>,
            _rates: &dyn RateCard,
        ) -> Result<QuotaSettlement, QuotaError> {
            Ok(QuotaSettlement::Settled)
        }
    }

    /// An engine-only chat end to end: the database is built from
    /// `ENGINE_MIGRATOR` (25 tables, no `users`/`grants`/`audit_log`), access
    /// and throttling are fakes, and a stub upstream answers once. If the chat
    /// path touched a gateway table the query would fail, because the table
    /// does not exist.
    #[tokio::test]
    async fn engine_chat_runs_on_the_engine_schema_only() {
        let dir = std::env::temp_dir().join(format!("engine-chat-{}", crate::ulid::new_id()));
        std::fs::create_dir_all(&dir).expect("data dir");
        let path = dir.join("engine.db");
        let (pool, report) = crate::db::open_pool(&path, &ENGINE_MIGRATOR, &NullAudit)
            .await
            .expect("open the engine schema");
        assert!(report.merged.is_empty(), "a fresh catalog merges nothing");

        let master_key = MasterKey::from_bytes([9u8; 32]);
        let sealed = SecretBox::new(master_key.clone())
            .encrypt("sk-test", "cred-1")
            .expect("seal the test credential");

        sqlx::query(
            "INSERT INTO providers (id, name, base_url, enabled) \
             VALUES ('prov-1', 'stub', ?, 1)",
        )
        .bind("http://127.0.0.1:1/v1")
        .execute(&pool)
        .await
        .expect("provider");
        sqlx::query(
            "INSERT INTO provider_credentials (id, provider_id, label, secret_cipher) \
             VALUES ('cred-1', 'prov-1', 'test key', ?)",
        )
        .bind(&sealed)
        .execute(&pool)
        .await
        .expect("credential");
        sqlx::query(
            "INSERT INTO models (id, canonical_name, enabled) VALUES ('m-1', 'test-model', 1)",
        )
        .execute(&pool)
        .await
        .expect("model");
        sqlx::query(
            "INSERT INTO offerings (id, provider_id, model_id, upstream_model_id, route, enabled) \
             VALUES ('off-1', 'prov-1', 'm-1', 'upstream-model', '', 1)",
        )
        .execute(&pool)
        .await
        .expect("offering");
        sqlx::query(
            "INSERT INTO prices (id, offering_id, input_per_m, output_per_m, source) \
             VALUES ('price-1', 'off-1', 1.0, 2.0, 'manual')",
        )
        .execute(&pool)
        .await
        .expect("price");

        let upstream =
            Arc::new(UpstreamClient::new(Duration::from_secs(5)).expect("test upstream client"));
        let engine = Engine::from_pool(
            pool.clone(),
            EngineConfig {
                data_dir: dir.clone(),
                master_key,
                timezone: "UTC".to_string(),
                tz: chrono_tz::Tz::UTC,
                max_body_bytes: 1024 * 1024,
                timeout_connect: Duration::from_secs(5),
                timeout_first_byte: Duration::from_secs(5),
                timeout_idle: Duration::from_secs(5),
                timeout_total: Duration::from_secs(30),
                telemetry_refresh: Duration::from_secs(30),
                breaker_threshold: 5,
                breaker_cooldown: Duration::from_secs(60),
                token_mix_profile: None,
                upstream,
            },
            EngineSeams {
                quota: Arc::new(FakeQuota),
                audit: Arc::new(NullAudit),
            },
        );

        // Update the provider to the live stub now that it exists.
        let stub = Stub::spawn(vec![Scenario::Json {
            body: serde_json::json!({
                "id": "chatcmpl-1",
                "object": "chat.completion",
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "hello"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 9, "completion_tokens": 4, "total_tokens": 13}
            })
            .to_string(),
        }])
        .await;
        sqlx::query("UPDATE providers SET base_url = ? WHERE id = 'prov-1'")
            .bind(&stub.base_url)
            .execute(&pool)
            .await
            .expect("provider base url");

        let access = AllowAll;
        let throttle = FakeThrottle::default();
        let body = serde_json::json!({
            "model": "test-model",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": false
        });
        let ctx = CallContext {
            request_id: "engine-req-1",
            client_request_id: None,
            subject_id: "acct-1",
            api_key_id: Some("key-1"),
            started_at: crate::catalog::now_ts(),
            method: "POST",
            path: "/v1/chat/completions",
            session_hint: None,
            access: &access,
            throttle: Some(&throttle),
        };
        let outcome = engine
            .chat(&ctx, Bytes::from(body.to_string()))
            .await
            .expect("chat");
        assert!(matches!(outcome, ChatOutcome::Json(_)));

        let (request_id, cost): (String, Option<f64>) = sqlx::query_as(
            "SELECT request_id, cost_usd FROM usage_events WHERE request_id = 'engine-req-1'",
        )
        .fetch_one(&pool)
        .await
        .expect("usage row written without a gateway table");
        assert_eq!(request_id, "engine-req-1");
        let cost = cost.expect("the price row priced the usage");
        assert!((cost - 0.000_017).abs() < 1e-12, "provider cost: {cost}");
        let (logs,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM request_logs WHERE request_id = 'engine-req-1'")
                .fetch_one(&pool)
                .await
                .expect("request log");
        assert_eq!(logs, 1);
        assert_eq!(
            throttle.charged.lock().expect("throttle").len(),
            1,
            "the engine charged the caller's token throttle"
        );

        // The engine schema still has none of the gateway's auth/admin tables.
        let gateway_tables: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name IN \
             ('users','sessions','api_keys','grants','audit_log','budgets','token_caps','reservations')",
        )
        .fetch_one(&pool)
        .await
        .expect("gateway table count");
        assert_eq!(gateway_tables, 0, "no gateway table was created");

        // A denial is decided from the trait, before any upstream call.
        let deny = AllowModel("another-model");
        let denied = CallContext {
            request_id: "engine-req-2",
            client_request_id: None,
            subject_id: "acct-1",
            api_key_id: None,
            started_at: crate::catalog::now_ts(),
            method: "POST",
            path: "/v1/chat/completions",
            session_hint: None,
            access: &deny,
            throttle: None,
        };
        let failure = match engine.chat(&denied, Bytes::from(body.to_string())).await {
            Ok(_) => panic!("the model is denied"),
            Err(failure) => failure,
        };
        assert_eq!(failure.status, StatusCode::FORBIDDEN);
        assert_eq!(failure.code, "access_denied");

        drop(engine);
        drop(pool);
        std::fs::remove_dir_all(&dir).ok();
    }
}
