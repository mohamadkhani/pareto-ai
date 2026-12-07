//! Engine test harness: a throwaway database, an `Engine`, and the shared
//! helpers engine modules assert against.
//!
//! The router/session harness (`TestApp` with a real `Router`, login, API
//! cookies) lives in `pareto_gateway::test_support`; an engine test that needs
//! the HTTP surface belongs to the gateway. What stays here is the part the
//! engine modules use: `pool`, `secrets`, `create_user`, and the two
//! single-purpose servers used by the connector and probe tests.

use std::sync::Arc;

use async_trait::async_trait;
use sqlx::SqlitePool;

use crate::audit::{AuditError, AuditEvent, AuditSink};
use crate::db;
use crate::engine::{Engine, EngineConfig, EngineSeams};
use crate::quota::{
    Quota, QuotaDenial, QuotaError, QuotaSettlement, ReservationHandle, ReservationRequest,
};
use crate::rate_card::RateCard;
use crate::secrets::{MasterKey, SecretBox};
use crate::upstream::UpstreamClient;
use crate::upstream::sse::Usage;

/// The password stored for every [`TestApp::create_user`] account.
pub const TEST_PASSWORD: &str = "test-password-1234";

/// The account role a test seeds, mirroring the gateway's `users.role`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Admin,
    User,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::User => "user",
        }
    }
}

/// The engine harness's audit sink: writes the same `audit_log` row the
/// gateway's `SqliteAudit` writes, so engine tests can keep asserting audit
/// rows. Engine-only tests that open `1001` pass
/// [`crate::audit::NullAudit`] instead.
pub struct TestAudit;

#[async_trait]
impl AuditSink for TestAudit {
    async fn record(
        &self,
        conn: &mut sqlx::SqliteConnection,
        event: &AuditEvent<'_>,
    ) -> Result<(), AuditError> {
        sqlx::query(
            "INSERT INTO audit_log (actor_user_id, action, target_type, target_id, detail_json, ip, \
                                    insecure) \
             VALUES (?, ?, ?, ?, ?, ?, \
                     COALESCE((SELECT is_placeholder FROM users WHERE id = ?), 0))",
        )
        .bind(event.actor_id)
        .bind(event.action)
        .bind(event.target_type)
        .bind(event.target_id)
        .bind(event.detail_json)
        .bind(event.ip)
        .bind(event.actor_id)
        .execute(conn)
        .await?;
        Ok(())
    }
}

/// A permissive quota for engine tests that never exercise the accounting:
/// every reservation is granted and every settlement reports `Settled`.
/// Budget and reservation behavior is tested against the gateway's real quota.
pub struct FakeQuota;

#[async_trait]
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

/// The parts of the old `AppState` an engine test touches.
pub struct TestState {
    pub pool: SqlitePool,
    /// Credential secret box (connector tests seal credentials with it).
    pub secrets: Arc<SecretBox>,
    pub engine: Engine,
}

/// A throwaway engine instance backed by a temporary SQLite database.
pub struct TestApp {
    pub state: TestState,
    dir: std::path::PathBuf,
}

impl TestApp {
    pub async fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("engine-test-{}", crate::ulid::new_id()));
        let database = dir.join("gateway.db");
        let pool = open_gateway_db(&database, &TestAudit)
            .await
            .expect("open test database");
        let master_key = MasterKey::from_bytes([7u8; 32]);
        let upstream = Arc::new(
            UpstreamClient::new(std::time::Duration::from_secs(5)).expect("test upstream client"),
        );
        let engine = Engine::from_pool(
            pool.clone(),
            EngineConfig {
                data_dir: dir.clone(),
                master_key,
                timezone: "UTC".to_string(),
                tz: chrono_tz::Tz::UTC,
                max_body_bytes: 32 * 1024 * 1024,
                timeout_connect: std::time::Duration::from_secs(10),
                timeout_first_byte: std::time::Duration::from_secs(30),
                timeout_idle: std::time::Duration::from_secs(60),
                timeout_total: std::time::Duration::from_secs(600),
                telemetry_refresh: std::time::Duration::from_secs(30),
                breaker_threshold: crate::breaker::DEFAULT_THRESHOLD,
                breaker_cooldown: crate::breaker::DEFAULT_COOLDOWN,
                token_mix_profile: None,
                upstream,
            },
            EngineSeams {
                quota: Arc::new(FakeQuota),
                audit: Arc::new(TestAudit),
            },
        );
        Self {
            state: TestState {
                pool: engine.pool(),
                secrets: engine.secrets(),
                engine,
            },
            dir,
        }
    }

    /// The throwaway data directory.
    pub fn data_dir(&self) -> &std::path::Path {
        &self.dir
    }

    /// Creates a user and returns the new id (the engine's `subject_id`).
    pub async fn create_user(&self, email: &str, role: Role, is_active: bool) -> String {
        let id = crate::ulid::new_id();
        sqlx::query(
            "INSERT INTO users (id, email, display_name, password_hash, role, is_active) \
             VALUES (?, ?, ?, 'x', ?, ?)",
        )
        .bind(&id)
        .bind(email)
        .bind(email)
        .bind(role.as_str())
        .bind(i64::from(is_active))
        .execute(&self.state.pool)
        .await
        .expect("insert test user");
        id
    }
}

impl Drop for TestApp {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

/// The gateway schema (frozen `0001`-`0032`, `5001`+, and the engine range),
/// built here so an engine test can assert the gateway's `audit_log` rows.
fn gateway_schema() -> &'static sqlx::migrate::Migrator {
    use std::sync::LazyLock;

    static MIGRATOR: LazyLock<sqlx::migrate::Migrator> = LazyLock::new(|| {
        db::migrator_for_host(
            db::LEGACY_MIGRATOR
                .iter()
                .chain(db::GATEWAY_FORWARD_MIGRATOR.iter())
                .cloned(),
        )
    });
    &MIGRATOR
}

/// Opens (or creates) a test database with the full gateway schema.
pub async fn open_gateway_db(
    path: &std::path::Path,
    audit: &dyn AuditSink,
) -> Result<SqlitePool, crate::engine::EngineError> {
    db::open_pool(path, gateway_schema(), audit)
        .await
        .map(|(pool, _report)| pool)
}

/// Serves one canned HTTP response per connection and records the raw request
/// bytes of each, so tests can assert what went on the wire (used by the
/// credential probe tests against a local "provider").
pub async fn spawn_static_server(
    status_line: &'static str,
    body: &str,
) -> (std::net::SocketAddr, Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test listener");
    let addr = listener.local_addr().expect("test listener address");
    let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = Arc::clone(&seen);
    let body = body.to_string();

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let captured = Arc::clone(&captured);
            let body = body.clone();
            tokio::spawn(async move {
                let mut stream = stream;
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                captured
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(String::from_utf8_lossy(&buf).to_string());

                let response = format!(
                    "HTTP/1.1 {status_line}\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    (addr, seen)
}

/// Accepts connections but never answers, so callers exercise their timeout
/// path without waiting on a real provider.
pub async fn spawn_hanging_server() -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind hanging listener");
    let addr = listener.local_addr().expect("hanging listener address");
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });
    addr
}
