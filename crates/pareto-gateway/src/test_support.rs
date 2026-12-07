//! Shared helpers for handler and route tests: a throwaway gateway state on a
//! temporary database, request builders, and response capture.
//!
//! The engine-only harness (pool, secrets, user seeding) lives in
//! `pareto_core::test_support`; anything that needs the HTTP surface belongs
//! here.

use std::sync::Arc;
use std::time::Instant;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use tower::ServiceExt;

use pareto_core::audit::AuditSink;
use pareto_core::engine::{Engine, EngineConfig, EngineSeams};
use pareto_core::quota::{
    Quota, QuotaDenial, QuotaError, QuotaSettlement, ReservationHandle, ReservationRequest,
};
use pareto_core::rate_card::{self, RateCard};
use pareto_core::secrets::MasterKey;
use pareto_core::upstream::UpstreamClient;
use pareto_core::upstream::sse::Usage;

use crate::config::Config;
use crate::db;
use crate::money;
use crate::password;
use crate::routes;
use crate::{AppState, auth, setup};

/// The password given to every [`TestApp::create_user`] account.
pub const TEST_PASSWORD: &str = "test-password-1234";

/// The test harness's audit sink: writes the same `audit_log` row the
/// gateway's `SqliteAudit` writes, including the `insecure` flag. Routes tests
/// assert `audit_log` rows, so the harness uses this instead of the production
/// sink (which is otherwise identical).
pub struct TestAudit;

#[async_trait::async_trait]
impl AuditSink for TestAudit {
    async fn record(
        &self,
        conn: &mut sqlx::SqliteConnection,
        event: &pareto_core::audit::AuditEvent<'_>,
    ) -> Result<(), pareto_core::audit::AuditError> {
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

/// Cheap Argon2id parameters keep password hashing fast in tests; verification
/// honours whatever parameters are stored in the hash.
const TEST_ARGON2_M_COST_KIB: u32 = 8 * 1024;
const TEST_ARGON2_T_COST: u32 = 1;
const TEST_ARGON2_P_COST: u32 = 1;

/// The harness's provider-cost [`Quota`]: the same reservation ledger and
/// settlement the gateway's `ProviderCostQuota` uses, so routes and chat tests
/// keep asserting `reservations`, `budgets`, and `token_caps` rows.
pub struct TestQuota {
    pool: sqlx::SqlitePool,
    tz: chrono_tz::Tz,
}

impl TestQuota {
    pub fn new(pool: sqlx::SqlitePool, tz: chrono_tz::Tz) -> Self {
        Self { pool, tz }
    }
}

#[async_trait::async_trait]
impl Quota for TestQuota {
    async fn reserve(
        &self,
        request: &ReservationRequest<'_>,
    ) -> Result<ReservationHandle, QuotaDenial> {
        let input = money::ReservationInput {
            request_id: request.request_id.to_string(),
            user_id: request.budget_owner.to_string(),
            api_key_id: request.api_key.map(str::to_string),
            offering_id: request.offering.to_string(),
            model_id: request.model.to_string(),
            estimated_tokens: request.estimated_tokens,
            estimated_usd: request.estimated_usd,
        };
        match money::open_reservation(&self.pool, self.tz, &input).await {
            Ok(()) => Ok(ReservationHandle::new(
                request.request_id,
                request.budget_owner,
                request.model,
                request.started_at,
            )),
            Err(money::ReservationDenied::Budget { period }) => {
                Err(QuotaDenial::BudgetExhausted { period })
            }
            Err(money::ReservationDenied::TokenCap { period, model_id }) => {
                Err(QuotaDenial::TokenCapExhausted {
                    period,
                    model: model_id,
                })
            }
            Err(money::ReservationDenied::Db(error)) => {
                tracing::error!(error = %error, "test quota reservation failed");
                Err(QuotaDenial::Unavailable)
            }
        }
    }

    async fn settle(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        handle: &ReservationHandle,
        usage: Option<&Usage>,
        rates: &dyn RateCard,
    ) -> Result<QuotaSettlement, QuotaError> {
        let cost = rate_card::compute_provider_cost(rates, handle.model(), usage);
        let tokens = usage.map(pareto_core::money::total_tokens).unwrap_or(0);
        let outcome = money::settle_reservation(
            tx,
            self.tz,
            &money::SettleInput {
                request_id: handle.request_id().to_string(),
                user_id: handle.budget_owner().to_string(),
                model_id: Some(handle.model().to_string()),
                started_at: handle.started_at(),
                billable: usage.is_some(),
                cost_usd: cost.cost_usd,
                tokens,
            },
        )
        .await
        .map_err(|error| {
            tracing::error!(error = %error, "test quota settlement failed");
            QuotaError::Storage(error.to_string())
        })?;
        Ok(match outcome {
            money::SettleOutcome::Settled => QuotaSettlement::Settled,
            money::SettleOutcome::Released => QuotaSettlement::Released,
            money::SettleOutcome::NoReservation => QuotaSettlement::NoReservation,
        })
    }
}

/// A throwaway gateway instance backed by a temporary SQLite database.
pub struct TestApp {
    pub state: AppState,
    dir: std::path::PathBuf,
}

impl TestApp {
    pub async fn new() -> Self {
        Self::with_config(|_| {}).await
    }

    /// A throwaway gateway that has skipped setup: every `/api` and `/v1`
    /// request acts as the trusted local operator. Mirrors the real skip
    /// flow: the local-operator placeholder row is seeded too.
    pub async fn unprotected() -> Self {
        let app = Self::new().await;
        setup::mark_skipped(&app.state.pool, "127.0.0.1")
            .await
            .expect("mark setup skipped");
        app.state.setup.set_mode(setup::Mode::Unprotected);
        app
    }

    /// Like [`TestApp::new`], with the config adjusted first (tests use this
    /// to shorten timeout budgets).
    pub async fn with_config(mutate: impl FnOnce(&mut Config)) -> Self {
        Self::build(mutate, false).await
    }

    /// Like [`TestApp::with_config`], with every SQL statement logged at
    /// `TRACE` (the performance harness counts them) and on an explicit data
    /// directory — so the harness can pick a real filesystem or `/tmp` (which
    /// may be tmpfs).
    pub async fn with_config_logging_at(
        dir: std::path::PathBuf,
        mutate: impl FnOnce(&mut Config),
    ) -> Self {
        Self::build_at(dir, mutate, true).await
    }

    async fn build(mutate: impl FnOnce(&mut Config), log_statements: bool) -> Self {
        let dir =
            std::env::temp_dir().join(format!("gateway-routes-{}", pareto_core::ulid::new_id()));
        Self::build_at(dir, mutate, log_statements).await
    }

    async fn build_at(
        dir: std::path::PathBuf,
        mutate: impl FnOnce(&mut Config),
        log_statements: bool,
    ) -> Self {
        // Test hashing is cheap hashing; production always uses the full
        // Argon2id cost (see `password::cost`).
        password::set_test_cost(
            TEST_ARGON2_M_COST_KIB,
            TEST_ARGON2_T_COST,
            TEST_ARGON2_P_COST,
        );
        let database = dir.join("gateway.db");
        let pool = match log_statements {
            true => db::open_logged(&database, &TestAudit).await,
            false => db::open(&database, &TestAudit).await,
        }
        .expect("open test database");
        let mode = setup::resolve_mode(&pool)
            .await
            .expect("resolve the setup mode");
        let mut config = Config {
            listen: "127.0.0.1:0".parse().expect("static address"),
            data_dir: dir.clone(),
            tls: crate::config::TlsConfig::local(&dir),
            master_key: Some(MasterKey::from_bytes([7u8; 32])),
            allow_public_no_auth: false,
            timezone: "UTC".to_string(),
            tz: chrono_tz::Tz::UTC,
            insecure_cookies: true,
            trusted_proxies: Vec::new(),
            max_body_bytes: crate::config::DEFAULT_MAX_BODY_BYTES,
            timeout_connect: crate::config::DEFAULT_TIMEOUT_CONNECT,
            timeout_first_byte: crate::config::DEFAULT_TIMEOUT_FIRST_BYTE,
            timeout_idle: crate::config::DEFAULT_TIMEOUT_IDLE,
            timeout_total: crate::config::DEFAULT_TIMEOUT_TOTAL,
            telemetry_refresh: crate::config::DEFAULT_TELEMETRY_REFRESH,
            breaker_threshold: crate::config::DEFAULT_BREAKER_THRESHOLD,
            breaker_cooldown: crate::config::DEFAULT_BREAKER_COOLDOWN,
            token_mix_profile: None,
            version: "test".to_string(),
        };
        mutate(&mut config);
        let tls = Arc::new(crate::tls::TlsRuntime::new(
            config.tls.clone(),
            config.listen,
        ));
        let upstream = Arc::new(
            UpstreamClient::new(std::time::Duration::from_secs(5)).expect("test upstream client"),
        );
        let master_key = MasterKey::from_bytes([7u8; 32]);
        let engine_config = EngineConfig {
            data_dir: config.data_dir.clone(),
            master_key,
            timezone: config.timezone.clone(),
            tz: config.tz,
            max_body_bytes: config.max_body_bytes,
            timeout_connect: config.timeout_connect,
            timeout_first_byte: config.timeout_first_byte,
            timeout_idle: config.timeout_idle,
            timeout_total: config.timeout_total,
            telemetry_refresh: config.telemetry_refresh,
            breaker_threshold: config.breaker_threshold,
            breaker_cooldown: config.breaker_cooldown,
            token_mix_profile: config.token_mix_profile.clone(),
            upstream: upstream.clone(),
        };
        let audit: Arc<dyn AuditSink> = Arc::new(TestAudit);
        let engine = Engine::from_pool(
            pool.clone(),
            engine_config,
            EngineSeams {
                quota: Arc::new(TestQuota::new(pool.clone(), config.tz)),
                audit: audit.clone(),
            },
        );
        let state = AppState {
            engine: engine.clone(),
            config: Arc::new(config),
            pool: engine.pool(),
            secrets: engine.secrets(),
            setup: Arc::new(setup::SetupState::new(
                mode,
                pareto_core::master_key::MasterKeySource::Env,
            )),
            upstream: engine.upstream_client(),
            started: Instant::now(),
            login_limiter: Arc::new(auth::LoginRateLimiter::new()),
            key_limiter: Arc::new(crate::api_keys::KeyRateLimiter::new()),
            key_usage_stamps: Arc::new(crate::api_keys::KeyUsageStamps::new()),
            session_activity: Arc::new(auth::SessionActivity::new()),
            audit: engine.audit(),
            mix_profiles: engine.mix_profiles(),
            telemetry: engine.telemetry(),
            breaker: engine.breaker(),
            benchmark_sync: Arc::new(tokio::sync::Mutex::new(())),
            openrouter_sync: Arc::new(pareto_core::pricing::openrouter::SyncCoordinator::default()),
            openrouter_fetchers: pareto_core::pricing::openrouter::SyncFetchers::default(),
            tls,
            live_logs: engine.live_logs(),
        };
        Self { state, dir }
    }

    /// The full router, wired like `main`: the request-id stack, public
    /// routes, the API router with its error-shape fallbacks, and (when built
    /// with `embedded-ui`) the UI fallback for everything else.
    pub fn router(&self) -> Router {
        let app = crate::request_id::stack(
            Router::new()
                .merge(routes::public_routes())
                .merge(routes::api_routes(self.state.clone())),
        );
        #[cfg(feature = "embedded-ui")]
        let app = app.fallback(crate::static_files::serve);
        app.with_state(self.state.clone())
    }

    /// The throwaway data directory (the performance harness measures the
    /// WAL file next to the database).
    pub fn data_dir(&self) -> &std::path::Path {
        &self.dir
    }

    /// Creates a user with [`TEST_PASSWORD`] and returns the new user id.
    pub async fn create_user(&self, email: &str, role: auth::Role, is_active: bool) -> String {
        let id = pareto_core::ulid::new_id();
        let hash = password::hash_password(TEST_PASSWORD).expect("hash test password");
        sqlx::query(
            "INSERT INTO users (id, email, display_name, password_hash, role, is_active) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(email)
        .bind(email)
        .bind(&hash)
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

/// A captured response: status, headers, and the body as JSON (null when the
/// body is empty or not JSON).
pub struct TestResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: serde_json::Value,
}

pub async fn send(router: Router, request: Request<Body>) -> TestResponse {
    let response = router.oneshot(request).await.expect("router response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("response body");
    let body = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
    };
    TestResponse {
        status,
        headers,
        body,
    }
}

/// Like [`send`], but hands back the raw body instead of buffering it:
/// streaming tests read chunk by chunk and the disconnect test drops it
/// mid-stream (which is what hyper does when the client hangs up).
pub async fn send_streaming(
    router: Router,
    request: Request<Body>,
) -> (StatusCode, HeaderMap, Body) {
    let response = router.oneshot(request).await.expect("router response");
    (
        response.status(),
        response.headers().clone(),
        response.into_body(),
    )
}

/// Drains a response body into one string (SSE or JSON).
pub async fn body_text(body: Body) -> String {
    use futures_util::StreamExt;
    let mut stream = body.into_data_stream();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        out.extend_from_slice(&chunk.expect("body chunk"));
    }
    String::from_utf8_lossy(&out).to_string()
}

/// Builds an API request with optional JSON body, session cookie, and CSRF
/// token.
pub fn api_request(
    method: Method,
    uri: &str,
    body: Option<serde_json::Value>,
    cookie: Option<&str>,
    csrf: Option<&str>,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(cookie) = cookie {
        builder = builder.header(axum::http::header::COOKIE, cookie);
    }
    if let Some(csrf) = csrf {
        builder = builder.header(auth::CSRF_HEADER, csrf);
    }
    match body {
        Some(value) => builder
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(Body::from(value.to_string()))
            .expect("request"),
        None => builder.body(Body::empty()).expect("request"),
    }
}

/// [`api_request`] with a TCP peer address, so loopback-only routes (setup)
/// see the peer they would see in production.
pub fn api_request_from(
    method: Method,
    uri: &str,
    body: Option<serde_json::Value>,
    cookie: Option<&str>,
    csrf: Option<&str>,
    peer: Option<&str>,
) -> Request<Body> {
    let mut request = api_request(method, uri, body, cookie, csrf);
    if let Some(peer) = peer {
        request.extensions_mut().insert(axum::extract::ConnectInfo(
            peer.parse::<std::net::SocketAddr>()
                .expect("test peer address"),
        ));
    }
    request
}

/// The `gateway_session=...` pair from a response's `Set-Cookie` header, ready
/// to be sent back in a `Cookie` header.
pub fn session_cookie_from(headers: &HeaderMap) -> String {
    let raw = headers
        .get(axum::http::header::SET_COOKIE)
        .expect("Set-Cookie header")
        .to_str()
        .expect("ASCII cookie");
    raw.split(';').next().expect("cookie pair").to_string()
}

/// Logs in and returns `(session cookie, csrf token)`.
pub async fn login(router: &Router, email: &str) -> (String, String) {
    let response = send(
        router.clone(),
        api_request(
            Method::POST,
            "/api/auth/login",
            Some(serde_json::json!({ "email": email, "password": TEST_PASSWORD })),
            None,
            None,
        ),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "login for {email}");
    let cookie = session_cookie_from(&response.headers);
    let csrf = response.body["csrf_token"]
        .as_str()
        .expect("csrf_token in login response")
        .to_string();
    (cookie, csrf)
}

/// Serves one canned HTTP response per connection and records the raw request
/// bytes of each, so tests can assert what went on the wire (used by the
/// credential probe and discovery tests against a local "provider").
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
