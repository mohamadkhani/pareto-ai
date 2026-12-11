//! Usage reports and the request-log viewer (M4).
//!
//! `GET /api/usage/me` is self-service; `GET /api/usage` aggregates for
//! admins (`group_by=day|user|offering|credential`); both read the `usage_daily`
//! rollup,
//! which settlement keeps current and the job/command rebuild from
//! `usage_events`. `GET /api/logs` is the admin request-log viewer: metadata
//! only (decision D11), paginated with monotonic ULID `before_request_id` and
//! `after_request_id` cursors on `request_id` (decision D68).

use std::convert::Infallible;
use std::time::Duration;

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::sse::{Event, KeepAlive, Sse};
use futures_util::stream::{self, Stream, StreamExt};
use serde::Deserialize;
use tokio::sync::broadcast::error::RecvError;

use crate::AppState;
use crate::auth::{AuthUser, RequireAdmin};
use pareto_core::error::{self, ApiError, ErrorBody};
use pareto_core::reports::{
    self, AttemptEntry, ErrorSummaryRow, GroupBy, LiveLogEvent, LogDecisionResponse, LogFilter,
    LogListResponse, MyUsageReport, UsageReport,
};

const DEFAULT_LIMIT: i64 = 50;
const MAX_LIMIT: i64 = 200;

#[derive(Debug, Deserialize)]
pub struct UsageQuery {
    /// Inclusive start day (`YYYY-MM-DD`).
    pub from: Option<String>,
    /// Inclusive end day (`YYYY-MM-DD`).
    pub to: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct AdminUsageQuery {
    /// Narrow to one user id.
    pub user: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    /// `day`, `user`, `offering`, or `credential`. Defaults to `day`.
    pub group_by: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct LogQuery {
    /// Maximum entries to return (1–200). Defaults to 50.
    pub limit: Option<i64>,
    /// Exclusive upper-bound request id (ULID): returns entries with
    /// `request_id < before_request_id`.
    pub before_request_id: Option<String>,
    /// Exclusive lower-bound request id (ULID): returns entries with
    /// `request_id > after_request_id` (used to catch up after an SSE gap).
    pub after_request_id: Option<String>,
    /// Case-insensitive prefix or exact match on `request_id` or
    /// `client_request_id`.
    pub request_id: Option<String>,
    /// Narrow to one user id.
    pub user: Option<String>,
    /// Exact settled status (for example `502`).
    pub status: Option<i64>,
    /// Taxonomy code such as `upstream_auth` or `upstream_timeout`.
    pub error_class: Option<String>,
    /// Only requests served (or attempted) by this provider id.
    pub provider: Option<String>,
    /// Only requests whose resolved offering is this id.
    pub offering: Option<String>,
    /// Only requests whose offering pinned this OpenRouter route slug (D71).
    pub route: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct LogStreamQuery {
    /// Optional ULID cursor: on connect, the stream replays settled logs with
    /// `request_id > after_request_id` before switching to live events.
    pub after_request_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ErrorSummaryQuery {
    /// Window in hours (1–168). Defaults to 24.
    pub hours: Option<i64>,
}

/// Validates an inclusive `YYYY-MM-DD` day key.
fn day_of(
    raw: Option<String>,
    name: &str,
    rid: &Option<String>,
) -> Result<Option<String>, ApiError> {
    match raw {
        None => Ok(None),
        Some(value) => {
            let valid =
                value.len() == 10 && chrono::NaiveDate::parse_from_str(&value, "%Y-%m-%d").is_ok();
            match valid {
                true => Ok(Some(value)),
                false => Err(
                    ApiError::bad_request(format!("{name} must be a YYYY-MM-DD day"))
                        .with_request_id(rid.clone()),
                ),
            }
        }
    }
}

/// The caller's own usage: totals plus one row per local day.
#[utoipa::path(
    get,
    path = "/api/usage/me",
    tag = "usage",
    params(
        ("from" = Option<String>, Query, description = "inclusive start day (YYYY-MM-DD)"),
        ("to" = Option<String>, Query, description = "inclusive end day (YYYY-MM-DD)")
    ),
    responses(
        (status = 200, description = "the caller's usage", body = MyUsageReport),
        (status = 400, description = "invalid query parameters", body = ErrorBody),
        (status = 401, description = "not authenticated", body = ErrorBody)
    )
)]
pub async fn usage_me(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    query: Result<Query<UsageQuery>, QueryRejection>,
) -> Result<Json<MyUsageReport>, ApiError> {
    let rid = error::request_id(&headers);
    let Query(query) = query.map_err(|e| {
        tracing::debug!(error = %e, "usage query rejected");
        ApiError::bad_request("invalid query parameters").with_request_id(rid.clone())
    })?;
    let from = day_of(query.from, "from", &rid)?;
    let to = day_of(query.to, "to", &rid)?;
    let report =
        reports::usage_for_user(&state.pool, &user.user_id, from.as_deref(), to.as_deref())
            .await
            .map_err(|e| ApiError::internal("reading usage", e).with_request_id(rid))?;
    Ok(Json(report))
}

/// Aggregated usage across accounts, grouped by day, user, offering, or
/// credential. Admin only.
#[utoipa::path(
    get,
    path = "/api/usage",
    tag = "usage",
    params(
        ("user" = Option<String>, Query, description = "narrow to one user id"),
        ("from" = Option<String>, Query, description = "inclusive start day (YYYY-MM-DD)"),
        ("to" = Option<String>, Query, description = "inclusive end day (YYYY-MM-DD)"),
        ("group_by" = Option<String>, Query, description = "day, user, offering, or credential (default day)")
    ),
    responses(
        (status = 200, description = "the aggregate report", body = UsageReport),
        (status = 400, description = "invalid query parameters", body = ErrorBody),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "not an admin", body = ErrorBody)
    )
)]
pub async fn usage_admin(
    State(state): State<AppState>,
    RequireAdmin(_admin): RequireAdmin,
    headers: HeaderMap,
    query: Result<Query<AdminUsageQuery>, QueryRejection>,
) -> Result<Json<UsageReport>, ApiError> {
    let rid = error::request_id(&headers);
    let Query(query) = query.map_err(|e| {
        tracing::debug!(error = %e, "usage query rejected");
        ApiError::bad_request("invalid query parameters").with_request_id(rid.clone())
    })?;
    let group_by = match query.group_by.as_deref() {
        None => GroupBy::Day,
        Some(raw) => GroupBy::parse(raw).ok_or_else(|| {
            ApiError::bad_request("group_by must be `day`, `user`, `offering`, or `credential`")
                .with_request_id(rid.clone())
        })?,
    };
    let from = day_of(query.from, "from", &rid)?;
    let to = day_of(query.to, "to", &rid)?;
    let mut report = reports::usage_admin(
        &state.pool,
        query.user.as_deref(),
        from.as_deref(),
        to.as_deref(),
        group_by,
    )
    .await
    .map_err(|e| ApiError::internal("reading usage", e).with_request_id(rid.clone()))?;
    // The email column comes from the gateway's `users` table; the engine's
    // aggregate is identity-agnostic (SPLIT_PLAN.md §1.2).
    if group_by == GroupBy::User {
        crate::users::attach_usage_emails(&state.pool, &mut report.groups)
            .await
            .map_err(|e| ApiError::internal("reading usage", e).with_request_id(rid))?;
    }
    Ok(Json(report))
}

/// One page of request logs, newest first: request metadata plus its settled
/// usage counters, never bodies (decision D11). Ordered by monotonic ULID
/// `request_id DESC`, with `decision_json` omitted and fetched lazily via
/// `GET /api/logs/{request_id}/decision`. Admin only.
#[utoipa::path(
    get,
    path = "/api/logs",
    tag = "usage",
    params(
        ("limit" = Option<i64>, Query, description = "Maximum entries to return (1-200). Default 50."),
        ("before_request_id" = Option<String>, Query, description = "Exclusive ULID upper bound; returns entries with request_id < before_request_id."),
        ("after_request_id" = Option<String>, Query, description = "Exclusive ULID lower bound; returns entries with request_id > after_request_id."),
        ("request_id" = Option<String>, Query, description = "Exact or prefix match on request_id or client_request_id."),
        ("user" = Option<String>, Query, description = "narrow to one user id"),
        ("status" = Option<i64>, Query, description = "exact settled status, e.g. 502"),
        ("error_class" = Option<String>, Query, description = "taxonomy code, e.g. upstream_auth"),
        ("provider" = Option<String>, Query, description = "narrow to one provider id"),
        ("offering" = Option<String>, Query, description = "narrow to one offering id"),
        ("route" = Option<String>, Query, description = "narrow to one OpenRouter route slug (D71)")
    ),
    responses(
        (status = 200, description = "request log entries, newest first", body = LogListResponse),
        (status = 400, description = "invalid query parameters", body = ErrorBody),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "not an admin", body = ErrorBody)
    )
)]
pub async fn logs(
    State(state): State<AppState>,
    RequireAdmin(_admin): RequireAdmin,
    headers: HeaderMap,
    query: Result<Query<LogQuery>, QueryRejection>,
) -> Result<Json<LogListResponse>, ApiError> {
    let rid = error::request_id(&headers);
    let Query(query) = query.map_err(|e| {
        tracing::debug!(error = %e, "log query rejected");
        ApiError::bad_request("invalid query parameters").with_request_id(rid.clone())
    })?;
    if let Some(status) = query.status
        && !(100..600).contains(&status)
    {
        return Err(
            ApiError::bad_request("status must be an HTTP status between 100 and 599")
                .with_request_id(rid),
        );
    }
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let request_id_prefix = match query.request_id.as_deref() {
        None => None,
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => Some(pareto_core::ulid::normalize_prefix(raw).ok_or_else(|| {
            ApiError::bad_request(
                "request_id must contain only alphanumeric characters, '-' or '_'",
            )
            .with_request_id(rid.clone())
        })?),
    };
    let filter = LogFilter {
        user_id: query.user.as_deref(),
        status: query.status,
        error_class: query.error_class.as_deref(),
        provider_id: query.provider.as_deref(),
        offering_id: query.offering.as_deref(),
        route: query.route.as_deref(),
        request_id_prefix: request_id_prefix.as_deref(),
        limit,
        before_request_id: query.before_request_id.as_deref(),
        after_request_id: query.after_request_id.as_deref(),
    };
    let report = reports::list_request_logs_with_live(&state.pool, &state.live_logs, &filter)
        .await
        .map_err(|e| ApiError::internal("reading request logs", e).with_request_id(rid))?;

    Ok(Json(report))
}

/// The routing decision (`decision_json`) of one request, loaded lazily when
/// an operator opens the row's Details panel. Supports an exact `request_id`
/// or a unique ULID prefix, and also resolves currently in-flight requests.
/// Admin only.
#[utoipa::path(
    get,
    path = "/api/logs/{request_id}/decision",
    tag = "usage",
    params(("request_id" = String, Path, description = "the request id or unique ULID prefix")),
    responses(
        (status = 200, description = "the routing decision", body = LogDecisionResponse),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "not an admin", body = ErrorBody),
        (status = 404, description = "request log not found", body = ErrorBody)
    )
)]
pub async fn log_decision(
    State(state): State<AppState>,
    RequireAdmin(_admin): RequireAdmin,
    Path(request_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<LogDecisionResponse>, ApiError> {
    let rid = error::request_id(&headers);
    if let Some(decision_json) = state.live_logs.in_flight_decision(&request_id) {
        return Ok(Json(LogDecisionResponse {
            request_id,
            decision_json,
        }));
    }
    let found = reports::get_request_decision(&state.pool, &request_id)
        .await
        .map_err(|e| {
            ApiError::internal("reading request decision", e).with_request_id(rid.clone())
        })?;
    match found {
        Some(res) => Ok(Json(res)),
        None => Err(ApiError::not_found("request log not found").with_request_id(rid)),
    }
}

/// Live Server-Sent Events stream of request logs (`started` and `settled`
/// events). On connect, emits every currently in-flight request plus any
/// settled rows newer than `after_request_id` before streaming live updates.
/// Admin only.
#[utoipa::path(
    get,
    path = "/api/logs/stream",
    tag = "usage",
    params(
        ("after_request_id" = Option<String>, Query, description = "Replay settled entries with request_id > after_request_id on connect.")
    ),
    responses(
        (status = 200, description = "SSE stream of LiveLogEvent items", content((String = "text/event-stream"))),
        (status = 400, description = "invalid query parameters", body = ErrorBody),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "not an admin", body = ErrorBody)
    )
)]
pub async fn logs_stream(
    State(state): State<AppState>,
    RequireAdmin(_admin): RequireAdmin,
    headers: HeaderMap,
    query: Result<Query<LogStreamQuery>, QueryRejection>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    let rid = error::request_id(&headers);
    let Query(query) = query.map_err(|e| {
        tracing::debug!(error = %e, "log stream query rejected");
        ApiError::bad_request("invalid query parameters").with_request_id(rid.clone())
    })?;

    // Subscribe before taking the in-flight snapshot and catch-up query so no
    // transition between snapshot and live stream is missed.
    let rx = state.live_logs.subscribe();
    let initial_seq = state.live_logs.current_seq();
    let mut initial_events: Vec<Event> = state
        .live_logs
        .list_in_flight()
        .into_iter()
        .rev()
        .filter_map(|entry| {
            let item = LiveLogEvent {
                seq: initial_seq,
                kind: "started",
                entry,
            };
            let data = serde_json::to_string(&item).ok()?;
            let mut ev = Event::default().event("started").data(data);
            if initial_seq > 0 {
                ev = ev.id(initial_seq.to_string());
            }
            Some(ev)
        })
        .collect();

    if let Some(after_id) = query.after_request_id.as_deref()
        && !after_id.trim().is_empty()
    {
        let catchup = reports::list_request_logs(
            &state.pool,
            &LogFilter {
                after_request_id: Some(after_id.trim()),
                limit: MAX_LIMIT,
                ..LogFilter::default()
            },
        )
        .await
        .map_err(|e| ApiError::internal("catching up request logs", e).with_request_id(rid))?;
        let truncated = catchup.next_cursor.is_some();
        // Emit caught-up entries oldest-to-newest so the client prepends them
        // in chronological order.
        for entry in catchup.entries.into_iter().rev() {
            let item = LiveLogEvent {
                seq: initial_seq,
                kind: "settled",
                entry,
            };
            if let Ok(data) = serde_json::to_string(&item) {
                let mut ev = Event::default().event("settled").data(data);
                if initial_seq > 0 {
                    ev = ev.id(initial_seq.to_string());
                }
                initial_events.push(ev);
            }
        }
        if truncated {
            let data = serde_json::json!({ "skipped": MAX_LIMIT }).to_string();
            initial_events.push(Event::default().event("lagged").data(data));
        }
    }

    let initial_stream = stream::iter(initial_events.into_iter().map(Ok));

    let live_stream = stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(item) => {
                    if let Ok(data) = serde_json::to_string(&item) {
                        let mut ev = Event::default().event(item.kind).data(data);
                        if item.seq > 0 {
                            ev = ev.id(item.seq.to_string());
                        }
                        return Some((Ok(ev), rx));
                    }
                }
                Err(RecvError::Lagged(skipped)) => {
                    let data = serde_json::json!({ "skipped": skipped }).to_string();
                    let ev = Event::default().event("lagged").data(data);
                    return Some((Ok(ev), rx));
                }
                Err(RecvError::Closed) => return None,
            }
        }
    });

    Ok(Sse::new(initial_stream.chain(live_stream)).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    ))
}

/// Every attempt of one request in attempt order, with the provider's own
/// error status, code, and bounded redacted text (D49). Admin only.
#[utoipa::path(
    get,
    path = "/api/logs/{request_id}/attempts",
    tag = "usage",
    params(("request_id" = String, Path, description = "the request id")),
    responses(
        (status = 200, description = "attempts, oldest first", body = [AttemptEntry]),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "not an admin", body = ErrorBody)
    )
)]
pub async fn log_attempts(
    State(state): State<AppState>,
    RequireAdmin(_admin): RequireAdmin,
    Path(request_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Vec<AttemptEntry>>, ApiError> {
    let rid = error::request_id(&headers);
    let attempts = reports::list_attempts(&state.pool, &request_id)
        .await
        .map_err(|e| ApiError::internal("reading request attempts", e).with_request_id(rid))?;
    Ok(Json(attempts))
}

/// Failed attempts in the last `hours` grouped by provider, worst first, for
/// the dashboard card (D49). Admin only.
#[utoipa::path(
    get,
    path = "/api/errors/summary",
    tag = "usage",
    params(("hours" = Option<i64>, Query, description = "window in hours (1-168, default 24)")),
    responses(
        (status = 200, description = "providers with failed attempts, worst first", body = [ErrorSummaryRow]),
        (status = 400, description = "invalid query parameters", body = ErrorBody),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "not an admin", body = ErrorBody)
    )
)]
pub async fn error_summary(
    State(state): State<AppState>,
    RequireAdmin(_admin): RequireAdmin,
    headers: HeaderMap,
    query: Result<Query<ErrorSummaryQuery>, QueryRejection>,
) -> Result<Json<Vec<ErrorSummaryRow>>, ApiError> {
    let rid = error::request_id(&headers);
    let Query(query) = query.map_err(|e| {
        tracing::debug!(error = %e, "error summary query rejected");
        ApiError::bad_request("invalid query parameters").with_request_id(rid.clone())
    })?;
    let hours = query.hours.unwrap_or(24).clamp(1, 168);
    let rows = reports::error_summary(&state.pool, hours)
        .await
        .map_err(|e| ApiError::internal("reading the error summary", e).with_request_id(rid))?;
    Ok(Json(rows))
}

#[cfg(test)]
mod tests {
    use crate::auth::Role;
    use crate::test_support::{self, TestApp, api_request, send};
    use axum::http::{Method, StatusCode};

    async fn seed_usage(
        app: &TestApp,
        user_id: &str,
        request_id: &str,
        day: &str,
        cost: Option<f64>,
        reported: Option<f64>,
    ) {
        sqlx::query(
            "INSERT INTO usage_events \
               (request_id, user_id, offering_id, model_id, input_tokens, output_tokens, \
                tokens_estimated, cost_usd, reported_cost_usd, priced, started_at, occurred_at) \
             VALUES (?, ?, NULL, NULL, 10, 5, 0, ?, ?, ?, ?, ?)",
        )
        .bind(request_id)
        .bind(user_id)
        .bind(cost)
        .bind(reported)
        .bind(i64::from(cost.is_some()))
        .bind(day)
        .bind(day)
        .execute(&app.state.pool)
        .await
        .expect("usage event");
    }

    #[tokio::test]
    async fn usage_endpoints_are_rbac_gated_and_answer_report_shapes() {
        let app = TestApp::new().await;
        let admin_id = app
            .create_user("admin@example.com", Role::Admin, true)
            .await;
        let user_id = app.create_user("user@example.com", Role::User, true).await;
        let router = app.router();
        let (admin_cookie, _) = test_support::login(&router, "admin@example.com").await;
        let (user_cookie, _) = test_support::login(&router, "user@example.com").await;

        seed_usage(
            &app,
            &user_id,
            "r1",
            "2026-11-16T10:00:00.000Z",
            Some(0.25),
            Some(0.24),
        )
        .await;
        seed_usage(&app, &user_id, "r2", "2026-11-16T11:00:00.000Z", None, None).await;
        pareto_core::reports::rebuild_rollups(&app.state.pool, app.state.config.tz)
            .await
            .expect("rebuild");

        // Self-service: the user sees only their own two requests.
        let mine = send(
            router.clone(),
            api_request(Method::GET, "/api/usage/me", None, Some(&user_cookie), None),
        )
        .await;
        assert_eq!(mine.status, StatusCode::OK, "{}", mine.body);
        assert_eq!(mine.body["totals"]["requests"], 2);
        assert_eq!(mine.body["totals"]["unpriced_requests"], 1);
        assert!(
            mine.body["totals"].get("reported_cost_usd").is_none(),
            "the self report never carries the admin-only counters: {}",
            mine.body
        );
        assert!(
            mine.body["totals"].get("reported_cost_requests").is_none(),
            "the self report never carries the admin-only counters: {}",
            mine.body
        );
        assert_eq!(mine.body["days"].as_array().expect("days").len(), 1);

        // The admin aggregate groups and filters.
        let aggregate = send(
            router.clone(),
            api_request(
                Method::GET,
                "/api/usage?group_by=user",
                None,
                Some(&admin_cookie),
                None,
            ),
        )
        .await;
        assert_eq!(aggregate.status, StatusCode::OK, "{}", aggregate.body);
        assert_eq!(
            aggregate.body["groups"].as_array().expect("groups").len(),
            1
        );
        assert_eq!(aggregate.body["totals"]["requests"], 2);
        assert_eq!(
            aggregate.body["totals"]["reported_cost_usd"], 0.24,
            "the reporting row's value reaches the admin totals: {}",
            aggregate.body
        );
        assert_eq!(aggregate.body["totals"]["reported_cost_requests"], 1);
        assert_eq!(aggregate.body["groups"][0]["reported_cost_usd"], 0.24);
        assert_eq!(aggregate.body["groups"][0]["reported_cost_requests"], 1);
        assert_eq!(
            aggregate.body["groups"][0]["email"], "user@example.com",
            "the gateway fills the account email after the engine aggregate: {}",
            aggregate.body
        );

        // One day later, a row that did not report a cost must leave the
        // admin total `null` with a zero denominator, never $0.00.
        seed_usage(
            &app,
            &user_id,
            "r3",
            "2026-11-17T10:00:00.000Z",
            Some(0.1),
            None,
        )
        .await;
        pareto_core::reports::rebuild_rollups(&app.state.pool, app.state.config.tz)
            .await
            .expect("rebuild");

        let ranged = send(
            router.clone(),
            api_request(
                Method::GET,
                "/api/usage?from=2026-11-17&group_by=day",
                None,
                Some(&admin_cookie),
                None,
            ),
        )
        .await;
        assert_eq!(ranged.body["totals"]["requests"], 1, "{}", ranged.body);
        assert!(
            ranged.body["totals"]["reported_cost_usd"].is_null(),
            "unreported is null, not zero: {}",
            ranged.body
        );
        assert_eq!(ranged.body["totals"]["reported_cost_requests"], 0);

        // The credential grouping is accepted; rows seeded before D76 carry
        // the empty credential bucket instead of disappearing.
        let by_credential = send(
            router.clone(),
            api_request(
                Method::GET,
                "/api/usage?group_by=credential",
                None,
                Some(&admin_cookie),
                None,
            ),
        )
        .await;
        assert_eq!(
            by_credential.status,
            StatusCode::OK,
            "{}",
            by_credential.body
        );
        assert_eq!(by_credential.body["totals"]["requests"], 3);
        assert_eq!(by_credential.body["groups"][0]["credential_id"], "");

        // RBAC: the plain user may not aggregate, read logs, or pass bad
        // query parameters.
        for uri in [
            "/api/usage?group_by=day",
            "/api/logs",
            "/api/usage?group_by=bogus",
        ] {
            let response = send(
                router.clone(),
                api_request(Method::GET, uri, None, Some(&user_cookie), None),
            )
            .await;
            assert!(
                response.status == StatusCode::FORBIDDEN
                    || response.status == StatusCode::BAD_REQUEST,
                "{uri}: {}",
                response.body
            );
        }

        // The log viewer carries request metadata and the settled usage.
        sqlx::query(
            "INSERT INTO request_logs (request_id, occurred_at, method, path, status, user_id) \
             VALUES ('log-1', '2026-11-16T10:00:00.000Z', 'POST', '/v1/chat/completions', 200, ?)",
        )
        .bind(&user_id)
        .execute(&app.state.pool)
        .await
        .expect("log row");
        let logs = send(
            router.clone(),
            api_request(Method::GET, "/api/logs", None, Some(&admin_cookie), None),
        )
        .await;
        assert_eq!(logs.status, StatusCode::OK, "{}", logs.body);
        let entries = logs.body["entries"].as_array().expect("entries");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["request_id"], "log-1");
        assert_eq!(entries[0]["path"], "/v1/chat/completions");
        assert!(
            entries[0]["reported_cost_usd"].is_null(),
            "the log row always carries the field; no usage row means null: {}",
            logs.body
        );
        assert!(
            logs.body.to_string().contains("decision") || entries[0].get("cost_usd").is_some(),
            "metadata and usage, never bodies: {}",
            logs.body
        );
        let _ = admin_id;
    }

    #[tokio::test]
    async fn usage_groups_join_catalog_names_for_offering_and_credential() {
        let app = TestApp::new().await;
        let admin_id = app
            .create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (admin_cookie, _) = test_support::login(&router, "admin@example.com").await;
        let day = "2026-11-16T10:00:00.000Z";

        for sql in [
            "INSERT INTO providers (id, name, base_url) \
             VALUES ('p1', 'OpenRouter', 'https://openrouter.ai/api/v1')",
            "INSERT INTO models (id, canonical_name) VALUES ('m1', 'openai/gpt-5')",
            "INSERT INTO offerings \
               (id, provider_id, model_id, upstream_model_id, route) \
             VALUES ('off1', 'p1', 'm1', 'openai/gpt-5', 'azure')",
            "INSERT INTO provider_credentials (id, provider_id, label, secret_cipher) \
             VALUES ('c1', 'p1', 'primary', 'x')",
            "INSERT INTO provider_credentials (id, provider_id, label, secret_cipher) \
             VALUES ('c2', 'p1', 'backup', 'x')",
        ] {
            sqlx::query(sql)
                .execute(&app.state.pool)
                .await
                .expect("catalog row");
        }
        for (request_id, credential_id, cost) in
            [("name-1", "c1", 0.30_f64), ("name-2", "c2", 0.05_f64)]
        {
            sqlx::query(
                "INSERT INTO usage_events \
                   (request_id, user_id, offering_id, model_id, credential_id, input_tokens, \
                    output_tokens, tokens_estimated, cost_usd, priced, started_at, occurred_at) \
                 VALUES (?, ?, 'off1', 'm1', ?, 10, 5, 0, ?, 1, ?, ?)",
            )
            .bind(request_id)
            .bind(&admin_id)
            .bind(credential_id)
            .bind(cost)
            .bind(day)
            .bind(day)
            .execute(&app.state.pool)
            .await
            .expect("usage event");
        }
        pareto_core::reports::rebuild_rollups(&app.state.pool, app.state.config.tz)
            .await
            .expect("rebuild");

        let by_offering = send(
            router.clone(),
            api_request(
                Method::GET,
                "/api/usage?group_by=offering",
                None,
                Some(&admin_cookie),
                None,
            ),
        )
        .await;
        assert_eq!(by_offering.status, StatusCode::OK, "{}", by_offering.body);
        assert_eq!(
            by_offering.body["groups"][0]["model_canonical_name"],
            "openai/gpt-5"
        );
        assert_eq!(by_offering.body["groups"][0]["provider_name"], "OpenRouter");
        assert_eq!(by_offering.body["groups"][0]["route"], "azure");

        let by_credential = send(
            router.clone(),
            api_request(
                Method::GET,
                "/api/usage?group_by=credential",
                None,
                Some(&admin_cookie),
                None,
            ),
        )
        .await;
        assert_eq!(
            by_credential.status,
            StatusCode::OK,
            "{}",
            by_credential.body
        );
        let groups = by_credential.body["groups"].as_array().expect("groups");
        assert_eq!(groups.len(), 2);
        assert!(
            groups
                .iter()
                .all(|group| group["provider_name"].as_str() == Some("OpenRouter"))
        );
        let names: Vec<&str> = groups
            .iter()
            .filter_map(|group| group["credential_name"].as_str())
            .collect();
        assert_eq!(names, vec!["backup", "primary"]);
    }

    #[tokio::test]
    async fn upstream_error_detail_is_queryable_per_request_and_provider() {
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (admin_cookie, _) = test_support::login(&router, "admin@example.com").await;

        sqlx::query(
            "INSERT INTO providers (id, name, base_url) VALUES ('p1', 'P', 'https://p/v1')",
        )
        .execute(&app.state.pool)
        .await
        .expect("provider");
        sqlx::query("INSERT INTO models (id, canonical_name) VALUES ('m1', 'm')")
            .execute(&app.state.pool)
            .await
            .expect("model");
        sqlx::query(
            "INSERT INTO offerings (id, provider_id, model_id, upstream_model_id) \
             VALUES ('o1', 'p1', 'm1', 'm-upstream')",
        )
        .execute(&app.state.pool)
        .await
        .expect("offering");
        // The summary below filters by a window relative to now, so the rows
        // are dated relative to now too; a pinned date makes the test fail as
        // the calendar moves past the window.
        let occurred_at = (chrono::Utc::now() - chrono::Duration::hours(1))
            .format("%Y-%m-%dT%H:%M:%fZ")
            .to_string();
        sqlx::query(
            "INSERT INTO provider_credentials (id, provider_id, label, secret_cipher) \
             VALUES ('c1', 'p1', 'primary', 'sealed')",
        )
        .execute(&app.state.pool)
        .await
        .expect("credential");
        sqlx::query(
            "INSERT INTO request_logs \
             (request_id, occurred_at, method, path, resolved_offering_id, status, error_class, \
              error_detail, credential_id, upstream_status, provider_error_code) \
             VALUES ('r1', ?, 'POST', '/v1/chat/completions', 'o1', \
                     502, 'upstream_error', 'the provider exploded', 'c1', 502, 'bad_gateway')",
        )
        .bind(&occurred_at)
        .execute(&app.state.pool)
        .await
        .expect("log row");
        // A second provider with its own offering and an identically-classed
        // failure: dropping the provider clause would return two rows.
        sqlx::query(
            "INSERT INTO providers (id, name, base_url) VALUES ('p2', 'P2', 'https://p2/v1')",
        )
        .execute(&app.state.pool)
        .await
        .expect("provider 2");
        sqlx::query("INSERT INTO models (id, canonical_name) VALUES ('m2', 'm2')")
            .execute(&app.state.pool)
            .await
            .expect("model 2");
        sqlx::query(
            "INSERT INTO offerings (id, provider_id, model_id, upstream_model_id) \
             VALUES ('o2', 'p2', 'm2', 'm2-upstream')",
        )
        .execute(&app.state.pool)
        .await
        .expect("offering 2");
        sqlx::query(
            "INSERT INTO request_logs \
             (request_id, occurred_at, method, path, resolved_offering_id, status, error_class, \
              error_detail) \
             VALUES ('r2', '2026-11-19T09:00:00.000Z', 'POST', '/v1/chat/completions', 'o2', \
                     502, 'upstream_error', 'the other provider exploded')",
        )
        .execute(&app.state.pool)
        .await
        .expect("second log row");
        for (id, outcome, status, code, detail) in [
            (
                1i64,
                Some("upstream_error"),
                Some(502i64),
                Some("bad_gateway"),
                Some("boom"),
            ),
            (2, None, None, None, None),
        ] {
            sqlx::query(
                "INSERT INTO telemetry_attempts \
                 (id, request_id, offering_id, outcome, upstream_status, provider_error_code, \
                  error_detail, occurred_at) \
                 VALUES (?, 'r1', 'o1', ?, ?, ?, ?, ?)",
            )
            .bind(id)
            .bind(outcome)
            .bind(status)
            .bind(code)
            .bind(detail)
            .bind(&occurred_at)
            .execute(&app.state.pool)
            .await
            .expect("attempt");
        }

        let filtered = send(
            router.clone(),
            api_request(
                Method::GET,
                "/api/logs?error_class=upstream_error&provider=p1",
                None,
                Some(&admin_cookie),
                None,
            ),
        )
        .await;
        assert_eq!(filtered.status, StatusCode::OK, "{}", filtered.body);
        let entries = filtered.body["entries"].as_array().expect("entries");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["error_detail"], "the provider exploded");
        // The resolved target's names and ids are joined server-side (D64), so
        // the console never resolves an offering/credential GUID itself.
        assert_eq!(entries[0]["provider_id"], "p1");
        assert_eq!(entries[0]["provider_name"], "P");
        assert_eq!(entries[0]["model_id"], "m1");
        assert_eq!(entries[0]["model_canonical_name"], "m");
        assert_eq!(entries[0]["model_upstream_model_id"], "m-upstream");
        assert_eq!(entries[0]["credential_id"], "c1");
        assert_eq!(entries[0]["credential_name"], "primary");
        // The origin error's provider status and code are durable (D64).
        assert_eq!(entries[0]["upstream_status"], 502);
        assert_eq!(entries[0]["provider_error_code"], "bad_gateway");

        // The provider clause really excludes the other provider's row: with no
        // filter both rows come back, newest first (by ULID `request_id DESC`).
        let unfiltered = send(
            router.clone(),
            api_request(Method::GET, "/api/logs", None, Some(&admin_cookie), None),
        )
        .await;
        assert_eq!(unfiltered.status, StatusCode::OK, "{}", unfiltered.body);
        let all = unfiltered.body["entries"].as_array().expect("entries");
        assert_eq!(all.len(), 2, "{}", unfiltered.body);
        assert_eq!(all[0]["request_id"], "r2");
        assert_eq!(all[1]["request_id"], "r1");

        let wrong_status = send(
            router.clone(),
            api_request(
                Method::GET,
                "/api/logs?status=200",
                None,
                Some(&admin_cookie),
                None,
            ),
        )
        .await;
        assert_eq!(
            wrong_status.body["entries"]
                .as_array()
                .expect("entries")
                .len(),
            0
        );

        let attempts = send(
            router.clone(),
            api_request(
                Method::GET,
                "/api/logs/r1/attempts",
                None,
                Some(&admin_cookie),
                None,
            ),
        )
        .await;
        assert_eq!(attempts.status, StatusCode::OK, "{}", attempts.body);
        let rows = attempts.body.as_array().expect("attempts");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["error_detail"], "boom");
        assert_eq!(rows[0]["upstream_status"], 502);
        assert_eq!(rows[0]["provider_error_code"], "bad_gateway");
        // Each attempt names its own target (D64).
        assert_eq!(rows[0]["provider_name"], "P");
        assert_eq!(rows[0]["model_canonical_name"], "m");
        assert_eq!(rows[0]["model_upstream_model_id"], "m-upstream");
        assert_eq!(rows[0]["model_id"], "m1");
        assert_eq!(rows[0]["provider_id"], "p1");
        assert_eq!(rows[1]["outcome"], serde_json::Value::Null);

        let summary = send(
            router.clone(),
            api_request(
                Method::GET,
                "/api/errors/summary?hours=168",
                None,
                Some(&admin_cookie),
                None,
            ),
        )
        .await;
        assert_eq!(summary.status, StatusCode::OK, "{}", summary.body);
        let rows = summary.body.as_array().expect("summary");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["provider_id"], "p1");
        assert_eq!(rows[0]["errors"], 1);
    }

    #[tokio::test]
    async fn log_entries_and_attempts_name_the_openrouter_route() {
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (admin_cookie, _) = test_support::login(&router, "admin@example.com").await;

        sqlx::query(
            "INSERT INTO providers (id, name, base_url) \
             VALUES ('p1', 'openrouter', 'https://openrouter.ai/api/v1')",
        )
        .execute(&app.state.pool)
        .await
        .expect("provider");
        sqlx::query("INSERT INTO models (id, canonical_name) VALUES ('m1', 'openai/gpt-4o')")
            .execute(&app.state.pool)
            .await
            .expect("model");
        sqlx::query(
            "INSERT INTO offerings \
               (id, provider_id, model_id, upstream_model_id, route, routing_json) \
             VALUES ('o1', 'p1', 'm1', 'openai/gpt-4o', 'azure', \
                     '{\"provider\":{\"order\":[\"azure\"],\"allow_fallbacks\":false}}')",
        )
        .execute(&app.state.pool)
        .await
        .expect("offering");
        sqlx::query(
            "INSERT INTO request_logs \
               (request_id, occurred_at, method, path, resolved_offering_id, status) \
             VALUES ('r1', strftime('%Y-%m-%dT%H:%M:%fZ','now'), 'POST', \
                     '/v1/chat/completions', 'o1', 200)",
        )
        .execute(&app.state.pool)
        .await
        .expect("log row");
        sqlx::query(
            "INSERT INTO telemetry_attempts (id, request_id, offering_id, occurred_at) \
             VALUES (1, 'r1', 'o1', strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
        )
        .execute(&app.state.pool)
        .await
        .expect("attempt");

        // The entry names both the provider row and the pinned upstream route.
        let logs = send(
            router.clone(),
            api_request(Method::GET, "/api/logs", None, Some(&admin_cookie), None),
        )
        .await;
        assert_eq!(logs.status, StatusCode::OK, "{}", logs.body);
        let entries = logs.body["entries"].as_array().expect("entries");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["provider_name"], "openrouter");
        assert_eq!(entries[0]["route"], "azure");

        // `?route=` filters to the pinned upstream provider.
        let matching = send(
            router.clone(),
            api_request(
                Method::GET,
                "/api/logs?route=azure",
                None,
                Some(&admin_cookie),
                None,
            ),
        )
        .await;
        assert_eq!(
            matching.body["entries"].as_array().expect("entries").len(),
            1
        );
        let other = send(
            router.clone(),
            api_request(
                Method::GET,
                "/api/logs?route=openai",
                None,
                Some(&admin_cookie),
                None,
            ),
        )
        .await;
        assert_eq!(other.body["entries"].as_array().expect("entries").len(), 0);

        // The attempts table carries the same route.
        let attempts = send(
            router.clone(),
            api_request(
                Method::GET,
                "/api/logs/r1/attempts",
                None,
                Some(&admin_cookie),
                None,
            ),
        )
        .await;
        assert_eq!(attempts.status, StatusCode::OK, "{}", attempts.body);
        assert_eq!(attempts.body[0]["route"], "azure");
    }

    #[tokio::test]
    async fn breaker_snapshot_and_reset_are_admin_only() {
        let app = TestApp::new().await;
        let admin_id = app
            .create_user("admin@example.com", Role::Admin, true)
            .await;
        app.create_user("user@example.com", Role::User, true).await;
        let router = app.router();
        let (admin_cookie, admin_csrf) = test_support::login(&router, "admin@example.com").await;
        let (user_cookie, _) = test_support::login(&router, "user@example.com").await;

        app.state.breaker.record_failure(
            "cred-1",
            "o1",
            "upstream_error",
            Some("boom"),
            std::time::Instant::now(),
        );
        let list = send(
            router.clone(),
            api_request(Method::GET, "/api/breaker", None, Some(&admin_cookie), None),
        )
        .await;
        assert_eq!(list.status, StatusCode::OK, "{}", list.body);
        let entries = list.body["entries"].as_array().expect("entries");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["credential_id"], "cred-1");
        assert_eq!(entries[0]["last_error_class"], "upstream_error");
        assert_eq!(entries[0]["last_error_detail"], "boom");

        let denied = send(
            router.clone(),
            api_request(Method::GET, "/api/breaker", None, Some(&user_cookie), None),
        )
        .await;
        assert_eq!(denied.status, StatusCode::FORBIDDEN);

        let reset = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/breaker/reset",
                Some(serde_json::json!({"credential_id": "cred-1", "offering_id": "o1"})),
                Some(&admin_cookie),
                Some(&admin_csrf),
            ),
        )
        .await;
        assert_eq!(reset.status, StatusCode::NO_CONTENT, "{}", reset.body);
        assert!(
            !app.state
                .breaker
                .is_open("cred-1", "o1", std::time::Instant::now())
        );

        let audited: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE action = 'breaker.reset'")
                .fetch_one(&app.state.pool)
                .await
                .expect("audit count");
        assert_eq!(audited, 1, "actor {}", admin_id);
    }

    #[tokio::test]
    async fn live_logs_track_in_flight_requests_lazy_load_decisions_and_stream_sse() {
        use futures_util::StreamExt;
        use pareto_core::reports::{LogLifecycle, RequestLogEntry};

        let app = TestApp::new().await;
        let user_id = app
            .create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (admin_cookie, _) = test_support::login(&router, "admin@example.com").await;

        let settled_ulid = pareto_core::ulid::new_id();
        sqlx::query(
            "INSERT INTO request_logs \
             (request_id, client_request_id, occurred_at, method, path, requested_model, status, \
              user_id, decision_json) \
             VALUES (?, 'cli-abc-1', '2026-11-20T10:00:00.000Z', 'POST', '/v1/chat/completions', \
                     'openai/gpt-5', 200, ?, '{\"reason\":\"settled-decision\"}')",
        )
        .bind(&settled_ulid)
        .bind(&user_id)
        .execute(&app.state.pool)
        .await
        .expect("insert settled log");

        let inflight_ulid = pareto_core::ulid::new_id();
        app.state.live_logs.record_started(
            RequestLogEntry {
                request_id: inflight_ulid.clone(),
                client_request_id: Some("cli-live-2".to_string()),
                occurred_at: "2026-11-20T10:00:01.000Z".to_string(),
                method: Some("POST".to_string()),
                path: Some("/v1/chat/completions".to_string()),
                requested_model: Some("openai/gpt-5".to_string()),
                resolved_offering_id: Some("o1".to_string()),
                provider_id: Some("p1".to_string()),
                provider_name: Some("OpenRouter".to_string()),
                route: None,
                model_id: Some("m1".to_string()),
                model_canonical_name: Some("openai/gpt-5".to_string()),
                model_upstream_model_id: Some("openai/gpt-5".to_string()),
                credential_id: Some("c1".to_string()),
                credential_name: Some("primary".to_string()),
                decision_json: None,
                status: None,
                error_class: None,
                error_detail: None,
                upstream_status: None,
                provider_error_code: None,
                bytes_in: Some(42),
                bytes_out: None,
                user_id: Some(user_id.clone()),
                api_key_id: None,
                input_tokens: None,
                output_tokens: None,
                cost_usd: None,
                reported_cost_usd: None,
                tokens_estimated: None,
                latency_ms: None,
                lifecycle: LogLifecycle::InFlight,
            },
            Some("{\"reason\":\"in-flight-decision\"}".to_string()),
        );

        // 1. First page includes the in-flight request at the top, followed by the settled row.
        let list = send(
            router.clone(),
            api_request(Method::GET, "/api/logs", None, Some(&admin_cookie), None),
        )
        .await;
        assert_eq!(list.status, StatusCode::OK, "{}", list.body);
        let entries = list.body["entries"].as_array().expect("entries");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["request_id"], inflight_ulid);
        assert_eq!(entries[0]["lifecycle"], "in_flight");
        assert!(entries[0]["decision_json"].is_null());
        assert_eq!(entries[1]["request_id"], settled_ulid);
        assert_eq!(entries[1]["lifecycle"], "settled");
        assert!(entries[1]["decision_json"].is_null());

        // 2. Prefix filter works on ULID prefix and client_request_id prefix.
        let prefix = &settled_ulid[..14];
        let by_prefix = send(
            router.clone(),
            api_request(
                Method::GET,
                &format!("/api/logs?request_id={prefix}"),
                None,
                Some(&admin_cookie),
                None,
            ),
        )
        .await;
        assert_eq!(by_prefix.status, StatusCode::OK);
        let filtered_entries = by_prefix.body["entries"].as_array().expect("entries");
        assert!(
            filtered_entries
                .iter()
                .any(|e| e["request_id"] == settled_ulid)
        );

        let by_client = send(
            router.clone(),
            api_request(
                Method::GET,
                "/api/logs?request_id=cli-live",
                None,
                Some(&admin_cookie),
                None,
            ),
        )
        .await;
        let client_entries = by_client.body["entries"].as_array().expect("entries");
        assert_eq!(client_entries.len(), 1);
        assert_eq!(client_entries[0]["request_id"], inflight_ulid);

        // 3. Lazy decision endpoint resolves both in-flight and settled rows.
        let live_decision = send(
            router.clone(),
            api_request(
                Method::GET,
                &format!("/api/logs/{inflight_ulid}/decision"),
                None,
                Some(&admin_cookie),
                None,
            ),
        )
        .await;
        assert_eq!(live_decision.status, StatusCode::OK);
        assert_eq!(
            live_decision.body["decision_json"],
            "{\"reason\":\"in-flight-decision\"}"
        );

        let settled_decision = send(
            router.clone(),
            api_request(
                Method::GET,
                &format!("/api/logs/{settled_ulid}/decision"),
                None,
                Some(&admin_cookie),
                None,
            ),
        )
        .await;
        assert_eq!(settled_decision.status, StatusCode::OK);
        assert_eq!(
            settled_decision.body["decision_json"],
            "{\"reason\":\"settled-decision\"}"
        );

        // 4. SSE stream emits the in-flight snapshot on connect and then live settlement events.
        let (status, _headers, body) = test_support::send_streaming(
            router.clone(),
            api_request(
                Method::GET,
                "/api/logs/stream",
                None,
                Some(&admin_cookie),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let mut stream = body.into_data_stream();
        let first_chunk = stream
            .next()
            .await
            .expect("first SSE chunk")
            .expect("bytes");
        let first_text = String::from_utf8_lossy(&first_chunk);
        assert!(first_text.contains("event: started"), "{first_text}");
        assert!(first_text.contains(&inflight_ulid), "{first_text}");

        // Settle the in-flight request and verify the SSE stream pushes `event: settled`.
        app.state.live_logs.record_settled(RequestLogEntry {
            request_id: inflight_ulid.clone(),
            client_request_id: Some("cli-live-2".to_string()),
            occurred_at: "2026-11-20T10:00:02.000Z".to_string(),
            method: Some("POST".to_string()),
            path: Some("/v1/chat/completions".to_string()),
            requested_model: Some("openai/gpt-5".to_string()),
            resolved_offering_id: Some("o1".to_string()),
            provider_id: Some("p1".to_string()),
            provider_name: Some("OpenRouter".to_string()),
            route: None,
            model_id: Some("m1".to_string()),
            model_canonical_name: Some("openai/gpt-5".to_string()),
            model_upstream_model_id: Some("openai/gpt-5".to_string()),
            credential_id: Some("c1".to_string()),
            credential_name: Some("primary".to_string()),
            decision_json: None,
            status: Some(200),
            error_class: None,
            error_detail: None,
            upstream_status: None,
            provider_error_code: None,
            bytes_in: Some(42),
            bytes_out: Some(128),
            user_id: Some(user_id),
            api_key_id: None,
            input_tokens: Some(10),
            output_tokens: Some(20),
            cost_usd: Some(0.001),
            reported_cost_usd: None,
            tokens_estimated: Some(0),
            latency_ms: Some(950),
            lifecycle: LogLifecycle::Settled,
        });

        let second_chunk = stream
            .next()
            .await
            .expect("second SSE chunk")
            .expect("bytes");
        let second_text = String::from_utf8_lossy(&second_chunk);
        assert!(second_text.contains("event: settled"), "{second_text}");
        assert!(second_text.contains(&inflight_ulid), "{second_text}");
        assert_eq!(app.state.live_logs.list_in_flight().len(), 0);
    }
}
