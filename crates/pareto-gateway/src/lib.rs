//! The HTTP gateway: routes, auth, admin, TLS, setup, and the process's
//! transport state.
//!
//! It depends on `pareto-core` (the engine), never the reverse. The engine
//! owns the catalog, routing, chat pipeline, usage accounting, and the
//! `RateCard`/`Quota`/`ModelAccess` seams; this crate owns everything a
//! caller-facing server needs and the embedded UI (ADR 0008).

pub mod access;
pub mod access_map;
pub mod api_keys;
pub mod audit;
pub mod auth;
pub mod bootstrap;
pub mod cli;
pub mod config;
pub mod db;
pub mod ip;
pub mod listing;
pub mod money;
pub mod openapi;
pub mod password;
pub mod provider_cost;
pub mod request_id;
pub mod routes;
pub mod setup;
#[cfg(feature = "embedded-ui")]
pub mod static_files;
pub mod throttle;
pub mod tls;
pub mod users;

#[cfg(test)]
mod anthropic_tests;
#[cfg(test)]
mod catalog_discovery_tests;
#[cfg(test)]
mod catalog_overview_tests;
#[cfg(test)]
mod chat_tests;
#[cfg(test)]
pub mod load_test;
#[cfg(test)]
pub mod perf_bench;
#[cfg(test)]
pub mod test_support;

use std::sync::Arc;
use std::time::Instant;

use pareto_core::engine::Engine;
use pareto_core::secrets::SecretBox;
use pareto_core::upstream;

use crate::config::Config;

/// Shared application state. Cheap to clone; the pool is internally pooled.
#[derive(Clone)]
pub struct AppState {
    /// The engine the chat pipeline runs on.
    pub engine: Engine,
    pub config: Arc<Config>,
    pub pool: sqlx::SqlitePool,
    /// Credential secret encryption (D16); built from `GATEWAY_MASTER_KEY` or
    /// the generated `<data>/master.key`.
    pub secrets: Arc<SecretBox>,
    /// First-run mode machine and master-key provenance.
    pub setup: Arc<setup::SetupState>,
    /// Shared HTTP client for upstream calls (M3): pooled connections.
    pub upstream: Arc<upstream::UpstreamClient>,
    pub started: Instant,
    /// In-memory login failure tracking, shared by all requests.
    pub login_limiter: Arc<auth::LoginRateLimiter>,
    /// Per-key RPM/TPM token buckets for the data plane (M4).
    pub key_limiter: Arc<api_keys::KeyRateLimiter>,
    /// Meshed timestamps for the API-key `last_used_at` column (M4): the
    /// stamp is written at most once per key per
    /// [`api_keys::USAGE_STAMP_INTERVAL`] instead of on every request.
    pub key_usage_stamps: Arc<api_keys::KeyUsageStamps>,
    /// Session activity stamps (`sessions.last_seen_at`) at a slower cadence.
    pub session_activity: Arc<auth::SessionActivity>,
    /// Where engine mutations write their audit row. The gateway installs its
    /// `SqliteAudit`; an engine-only host installs its own sink.
    pub audit: Arc<dyn pareto_core::audit::AuditSink>,
    /// Resolved token-mix profiles (D34), loaded once and invalidated by the
    /// admin mutations.
    pub mix_profiles: Arc<pareto_core::mix::MixProfileCache>,
    /// Per-offering rolling telemetry cache (M5), refreshed in the background.
    pub telemetry: Arc<pareto_core::telemetry::TelemetryStore>,
    /// Per-(credential, offering) circuit breaker state (M5).
    pub breaker: Arc<pareto_core::breaker::BreakerRegistry>,
    /// Guard shared by the background benchmark sync and the admin trigger,
    /// so two syncs never overlap (D31).
    pub benchmark_sync: Arc<tokio::sync::Mutex<()>>,
    /// Coordinates the single in-flight OpenRouter price sync. The admin
    /// trigger returns immediately; the status endpoint reads the start time.
    pub openrouter_sync: Arc<pareto_core::pricing::openrouter::SyncCoordinator>,
    /// The fetchers the OpenRouter sync runs on. Production uses the live
    /// endpoints; tests replace them with fixtures.
    pub openrouter_fetchers: pareto_core::pricing::openrouter::SyncFetchers,
    /// Automatic TLS state and the status reported by `/api/setup/status`
    /// (D54). Always present; inert when the decision kept TLS off.
    pub tls: Arc<tls::TlsRuntime>,
    /// Live in-flight request-log tracker and SSE broadcast hub.
    pub live_logs: Arc<pareto_core::reports::LiveLogHub>,
}

impl AppState {
    /// Reads the settled raw usage for one server-generated request id.
    ///
    /// Read-only and safe to call repeatedly; `Ok(None)` means the request has
    /// not settled yet or the id is unknown. See [`pareto_core::usage::lookup`].
    pub async fn settled_usage(
        &self,
        request_id: &str,
    ) -> Result<Option<pareto_core::usage::Usage>, pareto_core::usage::UsageError> {
        self.engine.settled_usage(request_id).await
    }
}
