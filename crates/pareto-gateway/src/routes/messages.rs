//! `POST /v1/messages` and `POST /v1/messages/count_tokens`: the
//! Anthropic-compatible data plane (D77).
//!
//! The handler is thin: it authenticates (`x-api-key` or a bearer key), reads
//! the body under the same limit as `/v1/chat/completions`, translates the
//! request with [`pareto_core::protocol::anthropic`], and hands the
//! OpenAI-shaped bytes to [`pareto_core::chat::execute`]. Routing, access,
//! budget, breaker, failover, streaming and settlement all stay in the
//! pipeline; this module only translates at the two edges.
//!
//! Errors use the Anthropic envelope and carry `request-id` (and the
//! middleware's `x-request-id`). `/v1` stays CSRF-exempt for the same reason it
//! is on the OpenAI surface.

use axum::Json;
use axum::extract::{FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use serde_json::{Value, json};

use crate::AppState;
use crate::access::GrantsAccess;
use crate::api_keys::KeyThrottle;
use crate::auth::{DataPlaneAuth, DataPlaneCaller};
use pareto_core::chat as pipeline;
use pareto_core::engine::{CallContext, TokenThrottle};
use pareto_core::error::{self, ApiError};
use pareto_core::protocol::anthropic::{self, RenderContext, StreamContext};

/// The Anthropic surface's `/v1/messages` path, used for the ledger.
const MESSAGES_PATH: &str = "/v1/messages";

/// The sticky-session hint: the generic header wins, then Claude Code's own.
/// `metadata.user_id` is the last resort and is applied by the handler.
fn session_header(headers: &axum::http::HeaderMap) -> Option<String> {
    ["x-session-id", "x-claude-code-session-id"]
        .iter()
        .find_map(|name| {
            headers
                .get(*name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        })
}

/// The data-plane caller, extracted with the Anthropic error envelope as the
/// rejection body. It is exactly [`DataPlaneAuth`] (bearer key, `x-api-key`,
/// or an admin session); only the failure shape differs.
pub struct AnthropicAuth(pub DataPlaneCaller);

impl FromRequestParts<AppState> for AnthropicAuth {
    type Rejection = AnthropicRejection;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        DataPlaneAuth::from_request_parts(parts, state)
            .await
            .map(|DataPlaneAuth(caller)| Self(caller))
            .map_err(AnthropicRejection)
    }
}

/// A uniform [`ApiError`] rendered as the Anthropic envelope. It keeps the
/// primitive `ApiError` for the host's own error plumbing and only changes the
/// response body on the way out.
pub struct AnthropicRejection(ApiError);

impl IntoResponse for AnthropicRejection {
    fn into_response(self) -> Response {
        let (status, code, error_message, request_id, retry_after) = self.0.into_parts();
        let message = anthropic::message_with_code(code, &error_message);
        let envelope = anthropic::envelope(anthropic::error_type(status.as_u16()), &message);
        let mut response = json_response(status, &envelope, request_id.as_deref());
        if let Some(seconds) = retry_after
            && let Ok(value) = HeaderValue::from_str(&seconds.to_string())
        {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        response
    }
}

/// Creates one message (JSON or SSE).
pub async fn create(
    State(state): State<AppState>,
    AnthropicAuth(caller): AnthropicAuth,
    req: Request,
) -> Result<Response, AnthropicRejection> {
    let rid = error::request_id(req.headers()).or_else(|| Some(pareto_core::ulid::new_id()));
    let client_rid = crate::request_id::client_request_id(req.extensions());
    let header_session = session_header(req.headers());
    let started_at = pareto_core::catalog::now_ts();
    let request_id = rid.clone().unwrap_or_default();
    let api_key_id = caller.api_key.as_ref().map(|key| key.key_id.clone());

    let read =
        crate::routes::chat::read_limited_body(req.into_body(), state.config.max_body_bytes).await;
    if let Some(mut failure) = read.failure {
        // Anthropic answers 413 for a body over the limit; the OpenAI surface
        // keeps its historical 400. The byte count tells the two read failures
        // apart.
        if read.bytes_in > state.config.max_body_bytes as u64 {
            failure.status = StatusCode::PAYLOAD_TOO_LARGE;
            failure.code = "request_too_large";
            failure.message = format!(
                "request body exceeds the {} byte limit",
                state.config.max_body_bytes
            );
        }
        settle_rejection(
            &state,
            &caller,
            &request_id,
            client_rid.as_deref(),
            &started_at,
            header_session.as_deref(),
            api_key_id.as_deref(),
            read.bytes_in,
            &failure,
        )
        .await;
        return Err(AnthropicRejection(failure.into_api_error(rid)));
    }

    let translation = match anthropic::translate_request(&read.body) {
        Ok(translation) => translation,
        Err(e) => {
            let failure = invalid_request(e.code(), e.to_string());
            settle_rejection(
                &state,
                &caller,
                &request_id,
                client_rid.as_deref(),
                &started_at,
                header_session.as_deref(),
                api_key_id.as_deref(),
                read.bytes_in,
                &failure,
            )
            .await;
            return Err(AnthropicRejection(failure.into_api_error(rid)));
        }
    };
    if translation.max_tokens.is_none() {
        let failure = invalid_request("invalid_request", "`max_tokens` is required");
        settle_rejection(
            &state,
            &caller,
            &request_id,
            client_rid.as_deref(),
            &started_at,
            header_session.as_deref(),
            api_key_id.as_deref(),
            read.bytes_in,
            &failure,
        )
        .await;
        return Err(AnthropicRejection(failure.into_api_error(rid)));
    }
    let body = match translation.body_bytes() {
        Ok(body) => body,
        Err(e) => {
            tracing::error!(error = %e, "translating the Anthropic request failed");
            let failure = internal_failure();
            settle_rejection(
                &state,
                &caller,
                &request_id,
                client_rid.as_deref(),
                &started_at,
                header_session.as_deref(),
                api_key_id.as_deref(),
                read.bytes_in,
                &failure,
            )
            .await;
            return Err(AnthropicRejection(failure.into_api_error(rid)));
        }
    };

    // D77: `metadata.user_id` is a sticky-session hint only when the client
    // set no `x-session-id`, exactly like the OpenAI surface's header.
    let session_hint = header_session.or_else(|| translation.metadata_user_id.clone());

    let access = GrantsAccess::load(
        &state.pool,
        caller.role,
        &caller.user_id,
        api_key_id.as_deref(),
    )
    .await
    .map_err(|e| {
        AnthropicRejection(ApiError::internal("loading grants", e).with_request_id(rid.clone()))
    })?;
    let throttle = caller.api_key.as_ref().map(|key| {
        KeyThrottle::new(
            state.key_limiter.clone(),
            key.key_id.clone(),
            key.rate_limit_tpm,
        )
    });
    let ctx = CallContext {
        request_id: &request_id,
        client_request_id: client_rid.as_deref(),
        subject_id: &caller.user_id,
        api_key_id: api_key_id.as_deref(),
        started_at,
        method: "POST",
        path: MESSAGES_PATH,
        session_hint: session_hint.as_deref(),
        access: &access,
        throttle: throttle
            .as_ref()
            .map(|throttle| throttle as &dyn TokenThrottle),
    };

    match pipeline::execute(&state.engine, &ctx, Bytes::from(body)).await {
        Ok(pipeline::ChatOutcome::Json(bytes)) => {
            let context = RenderContext {
                request_id: request_id.clone(),
                model: translation.model.clone(),
                stop_sequences: translation.stop_sequences.clone(),
            };
            let message = anthropic::render_message(&bytes, &context).map_err(|e| {
                tracing::error!(error = %e, "rendering the Anthropic response failed");
                AnthropicRejection(
                    ApiError::bad_gateway("the upstream response could not be translated")
                        .with_request_id(rid.clone()),
                )
            })?;
            Ok(json_response(StatusCode::OK, &message, Some(&request_id)))
        }
        Ok(pipeline::ChatOutcome::Sse { body, .. }) => {
            let stream = anthropic::adapt_body(
                body,
                StreamContext {
                    request_id: request_id.clone(),
                    model: translation.model.clone(),
                    stop_sequences: translation.stop_sequences.clone(),
                    input_tokens: translation.input_token_estimate(),
                },
            );
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
                .header(header::CACHE_CONTROL, "no-cache")
                .header("request-id", request_id.as_str())
                .body(stream)
                .map_err(|e| {
                    AnthropicRejection(
                        ApiError::internal("building response", e).with_request_id(rid.clone()),
                    )
                })
        }
        Err(failure) => Err(AnthropicRejection(failure.into_api_error(rid))),
    }
}

/// Counts the input tokens of a request without reading usage, enforcing a
/// budget, or calling upstream: the same reservation estimate the pipeline
/// books at pre-flight, extended with tool schemas and image payloads.
pub async fn count_tokens(
    State(state): State<AppState>,
    AnthropicAuth(_caller): AnthropicAuth,
    req: Request,
) -> Result<Response, AnthropicRejection> {
    let rid = error::request_id(req.headers()).or_else(|| Some(pareto_core::ulid::new_id()));
    let read =
        crate::routes::chat::read_limited_body(req.into_body(), state.config.max_body_bytes).await;
    if let Some(mut failure) = read.failure {
        // Anthropic answers 413 for a body over the limit; the OpenAI surface
        // keeps its historical 400. The byte count tells the two read failures
        // apart.
        if read.bytes_in > state.config.max_body_bytes as u64 {
            failure.status = StatusCode::PAYLOAD_TOO_LARGE;
            failure.code = "request_too_large";
            failure.message = format!(
                "request body exceeds the {} byte limit",
                state.config.max_body_bytes
            );
        }
        return Err(AnthropicRejection(failure.into_api_error(rid)));
    }
    let translation = anthropic::translate_request(&read.body).map_err(|e| {
        AnthropicRejection(invalid_request(e.code(), e.to_string()).into_api_error(rid.clone()))
    })?;
    let request_id = rid.unwrap_or_default();
    Ok(json_response(
        StatusCode::OK,
        &json!({ "input_tokens": translation.count_input_tokens() }),
        Some(&request_id),
    ))
}

/// Records the rejection row a pre-pipeline failure still owes the ledger.
#[allow(clippy::too_many_arguments)]
async fn settle_rejection(
    state: &AppState,
    caller: &DataPlaneCaller,
    request_id: &str,
    client_rid: Option<&str>,
    started_at: &str,
    session_hint: Option<&str>,
    api_key_id: Option<&str>,
    bytes_in: u64,
    failure: &pipeline::ChatFailure,
) {
    let access = crate::routes::chat::DenyAccess;
    let ctx = CallContext {
        request_id,
        client_request_id: client_rid,
        subject_id: &caller.user_id,
        api_key_id,
        started_at: started_at.to_string(),
        method: "POST",
        path: MESSAGES_PATH,
        session_hint,
        access: &access,
        throttle: None,
    };
    pipeline::record_rejection(&state.engine, &ctx, bytes_in, failure).await;
}

/// The `400 invalid_request` failure for a translation or validation error.
fn invalid_request(code: &'static str, message: impl Into<String>) -> pipeline::ChatFailure {
    pipeline::ChatFailure {
        status: StatusCode::BAD_REQUEST,
        code,
        message: message.into(),
        retry_after: None,
        detail: None,
    }
}

/// A generic internal failure for serialization.
fn internal_failure() -> pipeline::ChatFailure {
    pipeline::ChatFailure {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        code: "internal",
        message: "internal error".to_string(),
        retry_after: None,
        detail: None,
    }
}

/// A JSON response with the `request-id` header.
fn json_response(status: StatusCode, body: &Value, request_id: Option<&str>) -> Response {
    let mut response = (status, Json(body)).into_response();
    if let Some(request_id) = request_id
        && let Ok(value) = HeaderValue::from_str(request_id)
    {
        response.headers_mut().insert("request-id", value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;

    #[test]
    fn the_generic_session_header_wins_over_claude_codes() {
        let mut headers = HeaderMap::new();
        headers.insert("x-claude-code-session-id", "cc".parse().expect("header"));
        assert_eq!(session_header(&headers).as_deref(), Some("cc"));

        headers.insert("x-session-id", "generic".parse().expect("header"));
        assert_eq!(session_header(&headers).as_deref(), Some("generic"));

        assert_eq!(session_header(&HeaderMap::new()), None);
    }
}
