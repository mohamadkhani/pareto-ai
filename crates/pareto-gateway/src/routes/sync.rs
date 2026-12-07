//! OpenRouter catalog/price sync trigger and status.
//!
//! `POST /api/sync/openrouter` starts a sync and returns immediately; the sync
//! runs in a spawned task and writes the `price_sync_runs` row and exactly one
//! `sync.openrouter` audit row when it finishes (D10). A failed fetch is not a
//! 5xx: the previous snapshot keeps serving and the run is recorded as
//! `stale-if-error`. `GET /api/sync/openrouter/status` reads the last run, the
//! in-flight state, and the snapshot's freshness against the 24h TTL.

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};

use crate::AppState;
use crate::auth::{ClientIp, RequireAdmin};
use pareto_core::catalog::{SyncRunView, SyncStartStatus, SyncStartView, SyncStatusView};
use pareto_core::error::{self, ApiError, ErrorBody};
use pareto_core::pricing::openrouter::{self, SyncRunRow};

/// Maps a run row to its API view (detail parsed, never secret material).
fn run_view(row: &SyncRunRow) -> SyncRunView {
    SyncRunView {
        id: row.id.clone(),
        source: row.source.clone(),
        started_at: row.started_at.clone(),
        finished_at: row.finished_at.clone(),
        status: row.status.clone(),
        model_count: row.model_count,
        detail: row
            .detail_json
            .as_deref()
            .and_then(|raw| serde_json::from_str(raw).ok()),
    }
}

/// Starts an OpenRouter catalog/price sync in the background. Admin only.
///
/// The response is `202 Accepted` with the run id; the run and its
/// `sync.openrouter` audit row are written when the task finishes. A trigger
/// while another run is in flight is `409`. The client polls
/// `GET /api/sync/openrouter/status` until `running` is false, then confirms
/// `last_run.id` matches `run_id` (a mismatch means the run could not be
/// recorded). The spawned task owns a pool clone, so a client disconnect
/// cannot cancel it; the endpoint fan-out has its own deadline.
#[utoipa::path(
    post,
    path = "/api/sync/openrouter",
    tag = "catalog",
    responses(
        (status = 202, description = "sync started; poll the status endpoint", body = SyncStartView),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "forbidden or CSRF failure", body = ErrorBody),
        (status = 409, description = "another sync is already running", body = ErrorBody)
    )
)]
pub async fn trigger(
    State(state): State<AppState>,
    RequireAdmin(admin): RequireAdmin,
    ip: ClientIp,
    headers: HeaderMap,
) -> Result<(StatusCode, Json<SyncStartView>), ApiError> {
    let rid = error::request_id(&headers);
    let start = openrouter::start_sync(
        &state.openrouter_sync,
        state.pool.clone(),
        admin.user_id.clone(),
        ip.0.clone(),
        state.openrouter_fetchers.clone(),
        state.audit.clone(),
    )
    .ok_or_else(|| {
        ApiError::conflict("an OpenRouter sync is already running").with_request_id(rid)
    })?;

    Ok((
        StatusCode::ACCEPTED,
        Json(SyncStartView {
            run_id: start.run_id,
            status: SyncStartStatus::Running,
            started_at: start.started_at,
        }),
    ))
}

/// Reads the last sync run, whether one is in flight, and whether the snapshot
/// is past its 24h TTL. Admin only, read-only (not audited).
#[utoipa::path(
    get,
    path = "/api/sync/openrouter/status",
    tag = "catalog",
    responses(
        (status = 200, description = "in-flight state, last run, and snapshot freshness", body = SyncStatusView),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "not an admin", body = ErrorBody)
    )
)]
pub async fn status(
    State(state): State<AppState>,
    RequireAdmin(_admin): RequireAdmin,
    headers: HeaderMap,
) -> Result<Json<SyncStatusView>, ApiError> {
    let rid = error::request_id(&headers);
    // Read the in-flight flag first. The lease is dropped only after the run
    // row commits, so a `running: false` observation guarantees the following
    // `last_run` read sees that run. The other order races: the task can
    // finish between the two reads and the response then says "not running"
    // with the previous (or no) run.
    let running = state.openrouter_sync.running();
    let last = openrouter::last_run(&state.pool)
        .await
        .map_err(|e| ApiError::internal("reading sync status", e).with_request_id(rid.clone()))?;

    // Freshness is judged on the last *successful* run: that is the snapshot
    // being served, whatever the most recent attempt's status was.
    let snapshot_at = openrouter::snapshot_finished_at(&state.pool)
        .await
        .map_err(|e| ApiError::internal("reading sync status", e).with_request_id(rid))?;
    let now = chrono::Utc::now();
    let snapshot_stale = !openrouter::snapshot_is_fresh(snapshot_at.as_deref(), &now);

    Ok(Json(SyncStatusView {
        last_run: last.as_ref().map(run_view),
        running: running.is_some(),
        running_since: running.map(|run| run.started_at),
        snapshot_stale,
        ttl_hours: (openrouter::SNAPSHOT_TTL.as_secs() / 3600) as i64,
    }))
}

#[cfg(test)]
mod tests {
    use std::future::Future;

    use crate::auth::Role;
    use crate::test_support::{self, TestApp, api_request, send};
    use axum::http::{Method, StatusCode};
    use pareto_core::catalog::Actor;
    use pareto_core::pricing::openrouter::{self, SyncStatus};
    use serde_json::json;

    const FIXTURE: &str = include_str!("../../tests/fixtures/openrouter_models.json");

    fn fixture_fetch() -> impl Future<Output = Result<String, openrouter::SyncError>> {
        std::future::ready(Ok(FIXTURE.to_string()))
    }

    /// An endpoints fetcher that finds no per-provider endpoints, so the sync
    /// keeps one aggregated offering per model (the pre-D71 behaviour).
    fn no_endpoints(
        _model_id: String,
    ) -> futures_util::future::BoxFuture<'static, Result<String, openrouter::SyncError>> {
        Box::pin(std::future::ready(Ok(
            "{\"data\":{\"endpoints\":[]}}".to_string()
        )))
    }

    /// The fetchers the spawned background run uses: the catalog fixture and
    /// no per-provider endpoints, so the trigger test never touches the
    /// network.
    fn fixture_fetchers() -> openrouter::SyncFetchers {
        openrouter::SyncFetchers {
            models: std::sync::Arc::new(|| Box::pin(std::future::ready(Ok(FIXTURE.to_string())))),
            endpoints: std::sync::Arc::new(|_model_id: String| {
                Box::pin(std::future::ready(Ok(
                    "{\"data\":{\"endpoints\":[]}}".to_string()
                )))
            }),
        }
    }

    #[tokio::test]
    async fn sync_status_reports_the_last_run_and_snapshot_freshness() {
        let app = TestApp::new().await;
        let admin_id = app
            .create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, _csrf) = test_support::login(&router, "admin@example.com").await;

        // Before any sync: no run, and the missing snapshot is stale.
        let empty = send(
            router.clone(),
            api_request(
                Method::GET,
                "/api/sync/openrouter/status",
                None,
                Some(&cookie),
                None,
            ),
        )
        .await;
        assert_eq!(empty.status, StatusCode::OK, "{}", empty.body);
        assert!(empty.body["last_run"].is_null());
        assert_eq!(empty.body["running"], false);
        assert!(empty.body["running_since"].is_null());
        assert_eq!(empty.body["snapshot_stale"], true);
        assert_eq!(empty.body["ttl_hours"], 24);

        // A successful sync (fixture-driven; the live endpoint is unreachable
        // from this network) makes the snapshot fresh.
        let outcome = openrouter::run_sync(
            &app.state.pool,
            fixture_fetch,
            no_endpoints,
            &Actor {
                user_id: &admin_id,
                ip: "127.0.0.1",
                audit: &crate::test_support::TestAudit,
            },
        )
        .await
        .expect("sync");
        assert_eq!(outcome.status, SyncStatus::Success);

        let status = send(
            router.clone(),
            api_request(
                Method::GET,
                "/api/sync/openrouter/status",
                None,
                Some(&cookie),
                None,
            ),
        )
        .await;
        assert_eq!(status.status, StatusCode::OK);
        assert_eq!(status.body["last_run"]["status"], "success");
        assert_eq!(status.body["last_run"]["model_count"], 5);
        assert_eq!(status.body["last_run"]["source"], "openrouter");
        assert_eq!(status.body["snapshot_stale"], false);
        assert!(
            status.body["last_run"]["detail"]["raw_prices"].is_object(),
            "the run detail carries the raw source prices"
        );

        // A failed attempt records its run and flips nothing about the
        // snapshot's freshness (the last success is still the snapshot).
        openrouter::run_sync(
            &app.state.pool,
            || std::future::ready(Err(openrouter::SyncError::Fetch("timed out".to_string()))),
            no_endpoints,
            &Actor {
                user_id: &admin_id,
                ip: "127.0.0.1",
                audit: &crate::test_support::TestAudit,
            },
        )
        .await
        .expect("failed run");
        let after_failure = send(
            router.clone(),
            api_request(
                Method::GET,
                "/api/sync/openrouter/status",
                None,
                Some(&cookie),
                None,
            ),
        )
        .await;
        assert_eq!(after_failure.body["last_run"]["status"], "stale-if-error");
        assert_eq!(after_failure.body["snapshot_stale"], false);
    }

    #[tokio::test]
    async fn sync_status_reports_an_in_flight_run() {
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, _) = test_support::login(&router, "admin@example.com").await;

        let lease = app
            .state
            .openrouter_sync
            .try_start(
                "run-in-flight".to_string(),
                "2026-12-04T00:00:00.000Z".to_string(),
            )
            .expect("the sync slot is free");

        let status = send(
            router.clone(),
            api_request(
                Method::GET,
                "/api/sync/openrouter/status",
                None,
                Some(&cookie),
                None,
            ),
        )
        .await;
        assert_eq!(status.status, StatusCode::OK, "{}", status.body);
        assert_eq!(status.body["running"], true);
        assert_eq!(status.body["running_since"], "2026-12-04T00:00:00.000Z");
        assert!(status.body["last_run"].is_null());

        // Dropping the lease (what the spawned task does when it ends) makes
        // the next poll report the run as finished.
        drop(lease);
        let finished = send(
            router.clone(),
            api_request(
                Method::GET,
                "/api/sync/openrouter/status",
                None,
                Some(&cookie),
                None,
            ),
        )
        .await;
        assert_eq!(finished.body["running"], false);
        assert!(finished.body["running_since"].is_null());
    }

    #[tokio::test]
    async fn a_trigger_returns_202_with_the_run_it_started() {
        let mut app = TestApp::new().await;
        app.state.openrouter_fetchers = fixture_fetchers();
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;

        let response = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/sync/openrouter",
                None,
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(response.status, StatusCode::ACCEPTED, "{}", response.body);
        assert_eq!(response.body["status"], "running");
        let run_id = response.body["run_id"]
            .as_str()
            .expect("the trigger returns the run id")
            .to_string();
        let started_at = response.body["started_at"]
            .as_str()
            .expect("the trigger returns the start timestamp")
            .to_string();
        assert!(!run_id.is_empty());
        assert!(started_at.ends_with('Z'));

        // The spawned task records exactly the run the response named and
        // clears the in-flight flag when it finishes.
        let mut status = serde_json::Value::Null;
        for _ in 0..200 {
            status = send(
                router.clone(),
                api_request(
                    Method::GET,
                    "/api/sync/openrouter/status",
                    None,
                    Some(&cookie),
                    None,
                ),
            )
            .await
            .body;
            if status["running"] == false {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(status["running"], false, "the spawned run finished");
        assert_eq!(status["last_run"]["id"], run_id);
        assert_eq!(status["last_run"]["started_at"], started_at);
        assert_eq!(status["last_run"]["status"], "success");
    }

    #[tokio::test]
    async fn a_second_trigger_is_rejected_while_a_run_is_in_flight() {
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        let _lease = app
            .state
            .openrouter_sync
            .try_start("run-1".to_string(), "2026-12-04T00:00:00.000Z".to_string())
            .expect("the sync slot is free");

        // The guard is taken before the task starts, so this never reaches the
        // live fetchers.
        let response = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/sync/openrouter",
                None,
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(response.status, StatusCode::CONFLICT, "{}", response.body);
        assert_eq!(response.body["error"]["code"], "conflict");
    }

    #[tokio::test]
    async fn sync_trigger_requires_an_admin_session_and_csrf() {
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        app.create_user("user@example.com", Role::User, true).await;
        let router = app.router();

        // These reject before the handler runs, so no live fetch happens.
        let anonymous = send(
            router.clone(),
            api_request(Method::POST, "/api/sync/openrouter", None, None, None),
        )
        .await;
        assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);

        let (user_cookie, user_csrf) = test_support::login(&router, "user@example.com").await;
        let non_admin = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/sync/openrouter",
                None,
                Some(&user_cookie),
                Some(&user_csrf),
            ),
        )
        .await;
        assert_eq!(non_admin.status, StatusCode::FORBIDDEN);

        let (admin_cookie, _) = test_support::login(&router, "admin@example.com").await;
        let no_csrf = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/sync/openrouter",
                None,
                Some(&admin_cookie),
                None,
            ),
        )
        .await;
        assert_eq!(no_csrf.status, StatusCode::FORBIDDEN);
        assert_eq!(no_csrf.body["error"]["code"], "csrf_failed");
    }

    #[tokio::test]
    async fn manual_price_override_survives_a_later_sync() {
        let app = TestApp::new().await;
        let admin_id = app
            .create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        let actor = Actor {
            user_id: &admin_id,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };

        // The fixture sync creates the openrouter provider and offerings.
        openrouter::run_sync(&app.state.pool, fixture_fetch, no_endpoints, &actor)
            .await
            .expect("first sync");
        let offering_id: String = sqlx::query_scalar(
            "SELECT o.id FROM offerings o JOIN models m ON m.id = o.model_id \
             WHERE m.canonical_name = 'openai/gpt-4o'",
        )
        .fetch_one(&app.state.pool)
        .await
        .expect("offering id");

        // The admin overrides that price over HTTP.
        let override_response = send(
            router.clone(),
            api_request(
                Method::PUT,
                &format!("/api/offerings/{offering_id}/price"),
                Some(json!({ "input_per_m": 42.0, "output_per_m": 84.0 })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(
            override_response.status,
            StatusCode::OK,
            "{}",
            override_response.body
        );
        assert_eq!(override_response.body["source"], "manual");

        // A later sync updates everything else but leaves the manual row.
        openrouter::run_sync(&app.state.pool, fixture_fetch, no_endpoints, &actor)
            .await
            .expect("second sync");
        let (source, input, output): (String, Option<f64>, Option<f64>) = sqlx::query_as(
            "SELECT source, input_per_m, output_per_m FROM prices WHERE offering_id = ?",
        )
        .bind(&offering_id)
        .fetch_one(&app.state.pool)
        .await
        .expect("price row");
        assert_eq!(source, "manual");
        assert_eq!(
            input,
            Some(42.0),
            "the sync must not overwrite manual prices"
        );
        assert_eq!(output, Some(84.0));

        // And /v1/models advertises the manual price.
        let listing = send(
            router.clone(),
            api_request(Method::GET, "/v1/models", None, Some(&cookie), None),
        )
        .await;
        let entry = listing.body["data"]
            .as_array()
            .expect("data")
            .iter()
            .find(|m| m["id"] == "openai/gpt-4o")
            .expect("gpt-4o offering");
        assert_eq!(entry["price"]["input_per_m"], 42.0);
    }
}
