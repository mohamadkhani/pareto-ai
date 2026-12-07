//! pareto-gateway — process entry point.
//!
//! The engine lives in `pareto-core`; this binary owns configuration loading,
//! startup, background-job supervision, serving, and the embedded-UI feature
//! wiring.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use axum::Router;
use tower_http::trace::TraceLayer;

use pareto_core::{
    benchmark_sync, combos, connectors, master_key, pricing, reports, supervisor, telemetry,
    upstream,
};
#[cfg(feature = "embedded-ui")]
use pareto_gateway::static_files;
use pareto_gateway::{
    AppState, api_keys, auth, bootstrap, cli, config, db, money, request_id, routes, setup, tls,
};

use pareto_gateway::audit::SqliteAudit;
use pareto_gateway::provider_cost::ProviderCostQuota;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("gateway=info")),
        )
        .init();

    // The password reset is the recovery path for a lost admin password (D56)
    // and must work when the rest of the configuration cannot be parsed. It
    // needs only the data directory, so dispatch it before `Config::from_env`
    // (which validates the timezone, timeouts, and master key).
    if std::env::args().nth(1).as_deref() == Some("reset-password") {
        let data_dir = config::data_dir_from_env().context("resolving the data directory")?;
        let args: Vec<String> = std::env::args().skip(2).collect();
        return cli::run_reset_password(&data_dir, &args, &SqliteAudit).await;
    }

    // D60: refresh the external canonical-model ids. Like the reset command it
    // needs only the data directory, so it runs before `Config::from_env`.
    if std::env::args().nth(1).as_deref() == Some("sync-model-registry") {
        let data_dir = config::data_dir_from_env().context("resolving the data directory")?;
        let args: Vec<String> = std::env::args().skip(2).collect();
        return cli::run_sync_model_registry(&data_dir, &args, &SqliteAudit).await;
    }

    let config = Arc::new(config::Config::from_env().context("reading configuration")?);

    // The remaining operator command runs without serving (rollups hold no
    // secrets). `gateway rebuild-rollups` re-derives `usage_daily` from
    // `usage_events` and exits before the server starts.
    if std::env::args().nth(1).as_deref() == Some("rebuild-rollups") {
        let pool = db::open(&config.database_path(), &SqliteAudit)
            .await
            .context("starting database")?;
        let stats = reports::rebuild_rollups(&pool, config.tz)
            .await
            .context("rebuilding usage rollups")?;
        println!(
            "rebuilt usage_daily: {} rows from {} usage_events",
            stats.rows, stats.events
        );
        return Ok(());
    }
    // Credential encryption needs a key from the very first request. An
    // explicit `GATEWAY_MASTER_KEY` wins; otherwise the key is read from (or
    // generated into) `<data>/master.key`. Only the path is logged, never the
    // key.
    let resolved_key = master_key::resolve(config.master_key.as_ref(), &config.data_dir)?;
    if let Some(path) = &resolved_key.path {
        tracing::info!(
            path = %path.display(),
            source = resolved_key.source.as_str(),
            "credential master key loaded from the data directory"
        );
    }
    let master_key_source = resolved_key.source;

    let upstream = Arc::new(
        upstream::UpstreamClient::new(config.timeout_connect)
            .context("building the upstream HTTP client")?,
    );
    if config.trusted_proxies.is_empty() && !config.listen.ip().is_loopback() {
        tracing::warn!(
            "GATEWAY_TRUSTED_PROXY is not set while listening on {} (non-loopback); \
             behind a reverse proxy every client will be recorded as the proxy's address, \
             because X-Forwarded-For is only read from trusted proxies",
            config.listen
        );
    }

    // The schema belongs to `pareto-core`: `db::open` applies every pending
    // migration from the library's `GATEWAY_MIGRATOR` (the frozen `0001`-`0032`
    // range plus the engine's `1001`+ range, with foreign keys off for table
    // rebuilds) before handing back the pool. The gateway keeps no migration
    // files of its own.
    let pool = db::open(&config.database_path(), &SqliteAudit)
        .await
        .context("starting database")?;

    // The engine is the chat pipeline's owner. The gateway keeps transport,
    // auth, and admin state; it hands the engine a prebuilt upstream client,
    // its audit sink, and the provider-cost quota.
    let audit: Arc<dyn pareto_core::audit::AuditSink> = Arc::new(SqliteAudit);
    let engine = pareto_core::engine::Engine::from_pool(
        pool.clone(),
        pareto_core::engine::EngineConfig {
            data_dir: config.data_dir.clone(),
            master_key: resolved_key.key.clone(),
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
        },
        pareto_core::engine::EngineSeams {
            quota: Arc::new(ProviderCostQuota::new(pool.clone(), config.tz)),
            audit: audit.clone(),
        },
    );

    let bootstrap = bootstrap::ensure_admin(&pool).await?;
    let mode = setup::resolve_mode(&pool)
        .await
        .context("resolving setup mode")?;
    if bootstrap.setup_required() != (mode == setup::Mode::Setup) {
        // Defensive: the two derive from the same table and setting; a
        // disagreement means something changed under us mid-start.
        tracing::warn!(?bootstrap, mode = mode.as_str(), "setup mode mismatch");
    }
    if mode == setup::Mode::Unprotected {
        // Heal databases from before migration 0016 (and any lost row): the
        // unauthenticated local operator must exist in `users` or every
        // audited mutation fails its foreign key.
        setup::ensure_local_operator(&pool)
            .await
            .context("seeding the local operator account")?;
    }

    // Exposure rule: setup and unprotected are local conveniences. Binding a
    // network interface in those modes would publish every route without a
    // password, so it refuses to start unless the operator insists.
    match setup::exposure(config.listen, mode, config.allow_public_no_auth) {
        Err(message) => bail!(message),
        Ok(Some(warning)) => tracing::warn!(%warning, "gateway is exposed"),
        Ok(None) => {}
    }
    match mode {
        setup::Mode::Setup => tracing::warn!(
            bind = %config.listen,
            "no users exist: open the console to run the first-run setup wizard, or send \
             POST /api/setup/skip to run without a password on this machine"
        ),
        setup::Mode::Unprotected => tracing::warn!(
            bind = %config.listen,
            "running without a password (setup was skipped); open Settings to set one"
        ),
        setup::Mode::Protected => {}
    }

    let tls_runtime = Arc::new(tls::TlsRuntime::new(config.tls.clone(), config.listen));
    match tls_runtime.decision() {
        tls::TlsDecision::Enabled { domain } => tracing::info!(
            %domain,
            https_port = config.tls.https_port,
            "automatic HTTPS will start in the background (D54)"
        ),
        tls::TlsDecision::Disabled { reason } => {
            tracing::debug!(reason = reason.as_str(), "automatic HTTPS is off")
        }
    }
    let state = AppState {
        engine: engine.clone(),
        config,
        pool: engine.pool(),
        secrets: engine.secrets(),
        setup: Arc::new(setup::SetupState::new(mode, master_key_source)),
        upstream: engine.upstream_client(),
        started: Instant::now(),
        login_limiter: Arc::new(auth::LoginRateLimiter::new()),
        key_limiter: Arc::new(api_keys::KeyRateLimiter::new()),
        key_usage_stamps: Arc::new(api_keys::KeyUsageStamps::new()),
        session_activity: Arc::new(auth::SessionActivity::new()),
        audit: engine.audit(),
        mix_profiles: engine.mix_profiles(),
        telemetry: engine.telemetry(),
        breaker: engine.breaker(),
        benchmark_sync: Arc::new(tokio::sync::Mutex::new(())),
        openrouter_sync: Arc::new(pricing::openrouter::SyncCoordinator::default()),
        openrouter_fetchers: pricing::openrouter::SyncFetchers::default(),
        tls: tls_runtime,
        live_logs: engine.live_logs(),
    };

    // Warm the telemetry cache from `telemetry_snapshots` before the first
    // request is served — routing must not impute 0.5 for every offering
    // until the first background refresh lands (review m1 wires
    // `TelemetryStore::warm`; `warm_at_startup` is what runs here and what
    // the test pins).
    telemetry::warm_at_startup(&state.pool, &state.telemetry).await;

    // Background upkeep (M4): stale reservations must not lock budgets, and
    // the usage rollups are rebuilt periodically on top of the incremental
    // settlement updates. M5 adds the telemetry cache refresh (derived from
    // `telemetry_attempts`, the per-attempt samples the settle transaction
    // writes — decision D26).
    //
    // Supervised (review finding 12): each job is an infinite loop, so a task
    // that terminates has panicked or hit a bug. `supervisor::supervise` keeps
    // the `JoinHandle`, logs `error!` when the task terminates, and restarts
    // the job with exponential backoff (1 s doubling to 60 s, reset after a
    // healthy minute); the gateway keeps serving while the job is down. The
    // handles live for the lifetime of the process.
    // Automatic benchmark download (D31): a supervised job that syncs the
    // sources whose last success is older than the 5 h TTL.
    let benchmark_fetcher =
        benchmark_sync::HttpFetcher::new().context("building the benchmark sync client")?;

    let _background: [tokio::task::JoinHandle<()>; 7] = [
        supervisor::supervise("reservation reconciler", {
            let pool = state.pool.clone();
            let timeout = state.config.timeout_total;
            move || money::spawn_reconciler(pool.clone(), timeout)
        }),
        supervisor::supervise("usage rollup", {
            let pool = state.pool.clone();
            let tz = state.config.tz;
            move || reports::spawn_rollup_job(pool.clone(), tz)
        }),
        supervisor::supervise("telemetry refresh", {
            let pool = state.pool.clone();
            let store = state.telemetry.clone();
            let interval = state.config.telemetry_refresh;
            move || telemetry::spawn_telemetry_job(pool.clone(), store.clone(), interval)
        }),
        supervisor::supervise("benchmark sync", {
            let pool = state.pool.clone();
            let gate = state.benchmark_sync.clone();
            let fetcher = benchmark_fetcher.clone();
            move || benchmark_sync::spawn_sync_job(pool.clone(), fetcher.clone(), gate.clone())
        }),
        // D35: sticky pins expire after the combo's TTL; prune them
        // opportunistically every minute so the table stays bounded.
        supervisor::supervise("combo sticky prune", {
            let pool = state.pool.clone();
            move || combos::spawn_prune_job(pool.clone(), std::time::Duration::from_secs(60))
        }),
        // D42: provider balance connectors refresh each credential on their
        // own cadence (default 15 min, min 60 s, max 24 h) with exponential
        // backoff and jitter. Catalog refresh stays on demand unless a
        // connector opts in with `catalog.refresh_seconds`.
        supervisor::supervise("provider balance refresh", {
            let pool = state.pool.clone();
            let secrets = state.secrets.clone();
            move || connectors::spawn_balance_job(pool.clone(), secrets.clone())
        }),
        supervisor::supervise("provider catalog refresh", {
            let pool = state.pool.clone();
            let secrets = state.secrets.clone();
            move || connectors::spawn_catalog_job(pool.clone(), secrets.clone())
        }),
    ];

    let app = request_id::stack(
        Router::new()
            .merge(routes::public_routes())
            // The API router mounts itself at `/api` with its own fallbacks:
            // unknown `/api/*` paths and wrong methods get the uniform API error
            // shape instead of falling through to the UI.
            .merge(routes::api_routes(state.clone())),
    )
    .layer(TraceLayer::new_for_http())
    .with_state(state.clone());

    // The compiled Angular app is the fallback handler for everything outside
    // `/api`: either a static asset or an app route.
    #[cfg(feature = "embedded-ui")]
    let app = app.fallback(static_files::serve);

    let listener = tokio::net::TcpListener::bind(state.config.listen)
        .await
        .with_context(|| format!("binding {}", state.config.listen))?;

    tracing::info!(
        listen = %state.config.listen,
        version = %state.config.version,
        database = %state.config.database_path().display(),
        "gateway started"
    );

    // Automatic HTTPS (D54) runs beside the plain-HTTP listener. It binds port
    // 80 and the HTTPS port in its own task, so a slow or failing ACME server
    // never delays startup.
    tls::service::spawn(&state, app.clone());

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .context("server loop")?;

    Ok(())
}

/// Resolves on Ctrl-C or SIGTERM, then lets in-flight requests finish.
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("install Ctrl-C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    tracing::info!("shutdown signal received");
}
