//! HTTP-level chat tests: the `/v1/chat/completions` adapter and the
//! data-plane behavior visible through it (SSE framing, error bodies, the
//! usage/request-log columns, keys, grants, budgets, combos, and pins).
//!
//! These tests drive the real router and the real gateway state; they live in
//! the gateway crate because they assert the HTTP surface, not an engine
//! module's internals. The pure pipeline units stay in `pareto_core::chat`.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Method, StatusCode, header};
use futures_util::StreamExt;
use serde_json::json;

use bytes::Bytes;
use pareto_core::catalog::{
    self, Actor, CredentialInput, ModelInput, ModelPatch, OfferingInput, PriceInput, ProviderInput,
};

use pareto_core::chat::{
    Candidate, ChatOutcome, Credential, Decision, MAX_BUFFERED_RESPONSE, RequestMeta, Settlement,
    WireRequest, execute, pin_exceeds_tolerance, scoring_price, settle,
};
use pareto_core::combos;
use pareto_core::engine::CallContext;
use pareto_core::routing;
use pareto_core::upstream::sse::{self, Usage};
use pareto_core::upstream::stub::{Scenario, Stub};

use crate::auth::Role;
use crate::config::Config;
use crate::test_support::{TestApp, api_request, body_text, login, send, send_streaming};

// -----------------------------------------------------------------------
// Seeding and request helpers
// -----------------------------------------------------------------------

pub(crate) struct Seeded {
    pub(crate) app: TestApp,
    pub(crate) cookie: String,
    pub(crate) csrf: String,
    pub(crate) uid: String,
}

pub(crate) async fn seeded() -> Seeded {
    seeded_with(|_| {}).await
}

pub(crate) async fn seeded_with(mutate: impl FnOnce(&mut Config)) -> Seeded {
    let app = TestApp::with_config(mutate).await;
    let uid = app
        .create_user("admin@example.test", Role::Admin, true)
        .await;
    let (cookie, csrf) = login(&app.router(), "admin@example.test").await;
    Seeded {
        app,
        cookie,
        csrf,
        uid,
    }
}

pub(crate) fn headers(pairs: &[(&str, &str)]) -> Option<BTreeMap<String, serde_json::Value>> {
    match pairs.is_empty() {
        true => None,
        false => Some(
            pairs
                .iter()
                .map(|(name, value)| (name.to_string(), json!(value)))
                .collect(),
        ),
    }
}

pub(crate) async fn provider_with_credential(
    app: &TestApp,
    uid: &str,
    name: &str,
    base_url: &str,
    credential_headers: Option<BTreeMap<String, serde_json::Value>>,
) -> (String, String) {
    let actor = Actor {
        user_id: uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    let provider = catalog::create_provider(
        &app.state.pool,
        &actor,
        &ProviderInput {
            name: name.to_string(),
            base_url: base_url.to_string(),
            kind: None,
            enabled: None,
            preset: None,
            connectors: None,
            reported_cost: None,
        },
    )
    .await
    .expect("provider");
    let credential = catalog::create_credential(
        &app.state.pool,
        &app.state.secrets,
        &actor,
        &provider.id,
        &CredentialInput {
            label: format!("{name}-key"),
            secret: "sk-stub-secret".to_string(),
            headers: credential_headers,
            max_concurrency: None,
            balance_usd: None,
            balance_source: None,
            balance_low_threshold: None,
            balance_gate: None,
        },
    )
    .await
    .expect("credential");
    (provider.id, credential.id)
}

pub(crate) async fn add_credential(
    app: &TestApp,
    uid: &str,
    provider_id: &str,
    label: &str,
) -> String {
    let actor = Actor {
        user_id: uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    catalog::create_credential(
        &app.state.pool,
        &app.state.secrets,
        &actor,
        provider_id,
        &CredentialInput {
            label: label.to_string(),
            secret: format!("sk-{label}"),
            headers: None,
            max_concurrency: None,
            balance_usd: None,
            balance_source: None,
            balance_low_threshold: None,
            balance_gate: None,
        },
    )
    .await
    .expect("credential")
    .id
}

pub(crate) async fn model(
    app: &TestApp,
    uid: &str,
    name: &str,
    context: Option<i64>,
    max_output: Option<i64>,
) -> String {
    let actor = Actor {
        user_id: uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    catalog::create_model(
        &app.state.pool,
        &actor,
        &ModelInput {
            canonical_name: name.to_string(),
            family: None,
            modalities_input: None,
            modalities_output: None,
            context_length: context,
            max_output_tokens: max_output,
            capabilities: None,
        },
    )
    .await
    .expect("model")
    .id
}

/// Creates an offering pinned to `created_at` so the fixed candidate
/// order (creation order, id tiebreak) is deterministic in tests.
pub(crate) async fn offering(
    app: &TestApp,
    uid: &str,
    provider_id: &str,
    model_id: &str,
    upstream_model_id: &str,
    created_at: &str,
    offering_headers: Option<BTreeMap<String, serde_json::Value>>,
) -> String {
    let actor = Actor {
        user_id: uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    let row = catalog::create_offering(
        &app.state.pool,
        &app.state.secrets,
        &actor,
        &OfferingInput {
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
            upstream_model_id: upstream_model_id.to_string(),
            context_override: None,
            max_output_override: None,
            enabled: None,
            headers: offering_headers,
        },
    )
    .await
    .expect("offering");
    sqlx::query("UPDATE offerings SET created_at = ? WHERE id = ?")
        .bind(created_at)
        .bind(&row.id)
        .execute(&app.state.pool)
        .await
        .expect("pin offering order");
    row.id
}

pub(crate) fn chat_request(cookie: &str, body: serde_json::Value) -> axum::http::Request<Body> {
    // Deliberately no X-CSRF-Token: /v1 is exempt from the CSRF guard
    // (asserted by every test here).
    api_request(
        Method::POST,
        "/v1/chat/completions",
        Some(body),
        Some(cookie),
        None,
    )
}

fn response_request_id(headers: &axum::http::HeaderMap) -> String {
    headers
        .get("x-request-id")
        .map(|value| value.to_str().expect("ascii").to_string())
        .expect("response x-request-id")
}

async fn set_price_with_fee(app: &TestApp, uid: &str, offering_id: &str, fee: f64) {
    let actor = Actor {
        user_id: uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    catalog::set_manual_price(
        &app.state.pool,
        &actor,
        offering_id,
        &PriceInput {
            input_per_m: Some(1.0),
            output_per_m: Some(2.0),
            cache_read_per_m: Some(0.5),
            cache_write_per_m: Some(0.25),
            reasoning_per_m: Some(3.0),
            request_fee: Some(fee),
            currency: None,
        },
    )
    .await
    .expect("price");
}

pub(crate) fn chat_body(model: &str, stream: bool) -> serde_json::Value {
    json!({
        "model": model,
        "messages": [{"role": "user", "content": "hi"}],
        "stream": stream,
        "max_tokens": 42,
    })
}

fn event(i: usize) -> String {
    format!(r#"{{"choices":[{{"delta":{{"content":"c{i}"}}}}]}}"#)
}

pub(crate) fn usage_json(prompt: i64, completion: i64) -> serde_json::Value {
    json!({"prompt_tokens": prompt, "completion_tokens": completion})
}

// -----------------------------------------------------------------------
// Ledger access
// -----------------------------------------------------------------------

#[derive(sqlx::FromRow, Debug)]
struct UsageRow {
    request_id: String,
    user_id: Option<String>,
    offering_id: Option<String>,
    model_id: Option<String>,
    /// The credential that served the request, also written to the ledger
    /// (D76) so usage can be reported per credential.
    credential_id: Option<String>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
    reasoning_tokens: Option<i64>,
    tokens_estimated: i64,
    cost_usd: Option<f64>,
    reported_cost_usd: Option<f64>,
    priced: i64,
    latency_ms: Option<i64>,
    ttft_ms: Option<i64>,
    status: Option<i64>,
    error_class: Option<String>,
}

#[derive(sqlx::FromRow, Debug)]
struct LogRow {
    request_id: String,
    client_request_id: Option<String>,
    requested_model: Option<String>,
    resolved_offering_id: Option<String>,
    decision_json: Option<String>,
    status: Option<i64>,
    error_class: Option<String>,
    bytes_in: Option<i64>,
    bytes_out: Option<i64>,
    has_request_body: i64,
    /// The credential that served the request, durable on the row (D64).
    credential_id: Option<String>,
    upstream_status: Option<i64>,
    provider_error_code: Option<String>,
}

async fn usage_rows(app: &TestApp) -> Vec<UsageRow> {
    sqlx::query_as::<_, UsageRow>(
        "SELECT request_id, user_id, offering_id, model_id, credential_id, input_tokens, \
             output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, \
             tokens_estimated, cost_usd, reported_cost_usd, priced, latency_ms, ttft_ms, \
             status, error_class \
             FROM usage_events ORDER BY id",
    )
    .fetch_all(&app.state.pool)
    .await
    .expect("usage rows")
}

async fn log_rows(app: &TestApp) -> Vec<LogRow> {
    sqlx::query_as::<_, LogRow>(
        "SELECT request_id, client_request_id, requested_model, resolved_offering_id, \
             decision_json, status, error_class, bytes_in, bytes_out, has_request_body, \
             credential_id, upstream_status, provider_error_code \
             FROM request_logs ORDER BY rowid",
    )
    .fetch_all(&app.state.pool)
    .await
    .expect("log rows")
}

fn decision_of(log: &LogRow) -> serde_json::Value {
    let raw = log.decision_json.as_deref().expect("decision_json");
    serde_json::from_str(raw).expect("decision parses")
}

async fn cooldown_of(app: &TestApp, credential_id: &str) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT cooldown_until FROM provider_credentials WHERE id = ?",
    )
    .bind(credential_id)
    .fetch_one(&app.state.pool)
    .await
    .expect("cooldown row")
}

// -----------------------------------------------------------------------
// Streaming
// -----------------------------------------------------------------------

#[tokio::test]
async fn stream_with_usage_is_forwarded_and_settled() {
    let stub = Stub::spawn(vec![Scenario::Stream {
        events: vec![event(0)],
        usage: Some(json!({
            "prompt_tokens": 11,
            "completion_tokens": 7,
            "prompt_tokens_details": {"cached_tokens": 3, "cache_creation_tokens": 2},
            "completion_tokens_details": {"reasoning_tokens": 4},
            "cost": 0.00123,
        })),
    }])
    .await;
    let s = seeded().await;
    let (provider_id, _credential_id) = provider_with_credential(
        &s.app,
        &s.uid,
        "p1",
        &stub.base_url,
        headers(&[("x-tenant", "credential-value")]),
    )
    .await;
    let model_id = model(&s.app, &s.uid, "m", None, Some(128)).await;
    let offering_id = offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        headers(&[("x-tenant", "offering-value")]),
    )
    .await;

    let body = json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hi"}],
        "stream": true,
        "max_tokens": 999999,
        "temperature": 0.7,
    });
    let (status, response_headers, response_body) =
        send_streaming(s.app.router(), chat_request(&s.cookie, body.clone())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response_headers[header::CONTENT_TYPE],
        "text/event-stream; charset=utf-8"
    );
    let text = body_text(response_body).await;
    assert!(text.contains("c0"), "{text}");
    assert!(text.contains("data: [DONE]"), "{text}");

    // The upstream request was rewritten, clamped, and header-merged.
    let requests = stub.requests();
    assert_eq!(requests.len(), 1);
    let upstream = &requests[0];
    assert_eq!(upstream.path, "/chat/completions");
    assert_eq!(upstream.body["model"], "test-model");
    assert_eq!(upstream.body["stream"], true);
    assert_eq!(upstream.body["stream_options"]["include_usage"], true);
    assert_eq!(
        upstream.body["max_tokens"], 128,
        "clamped to the offering's output limit"
    );
    assert_eq!(upstream.body["temperature"], 0.7, "extras pass through");
    assert_eq!(
        upstream.headers.get("authorization").map(String::as_str),
        Some("Bearer sk-stub-secret")
    );
    assert_eq!(
        upstream.headers.get("x-tenant").map(String::as_str),
        Some("offering-value"),
        "the offering header wins over the credential's"
    );

    // Exactly one row pair, settled from the upstream's usage.
    let usage = usage_rows(&s.app).await;
    assert_eq!(
        usage.len(),
        1,
        "one usage row per request, never per attempt"
    );
    let row = &usage[0];
    assert_eq!(row.user_id.as_deref(), Some(s.uid.as_str()));
    assert_eq!(row.offering_id.as_deref(), Some(offering_id.as_str()));
    assert_eq!(row.model_id.as_deref(), Some(model_id.as_str()));
    assert_eq!(row.input_tokens, Some(11));
    assert_eq!(row.output_tokens, Some(7));
    assert_eq!(row.cache_read_tokens, Some(3));
    assert_eq!(row.cache_write_tokens, Some(2));
    assert_eq!(row.reasoning_tokens, Some(4));
    assert_eq!(row.tokens_estimated, 0);
    assert!(
        row.cost_usd.is_none(),
        "no price row is set for this offering"
    );
    assert_eq!(
        row.reported_cost_usd,
        Some(0.00123),
        "the provider's own cost is kept even when our price row is missing"
    );
    assert_eq!(
        row.priced, 0,
        "a provider-reported cost never makes an unpriced row look priced"
    );
    assert_eq!(row.status, Some(200));
    assert!(row.error_class.is_none());
    assert!(row.ttft_ms.is_some(), "ttft recorded from the first chunk");
    assert!(row.latency_ms.is_some());

    // The rollup treats the row as unpriced: the reported cost is not a price
    // and never enters the priced/unpriced split or the spend.
    let (priced, unpriced, partial, refused, daily_cost): (i64, i64, i64, i64, f64) =
        sqlx::query_as(
            "SELECT COALESCE(SUM(priced_requests), 0), COALESCE(SUM(unpriced_requests), 0), \
                    COALESCE(SUM(partial_requests), 0), COALESCE(SUM(refused_requests), 0), \
                    COALESCE(SUM(cost_usd), 0.0) \
             FROM usage_daily WHERE user_id = ?",
        )
        .bind(&s.uid)
        .fetch_one(&s.app.state.pool)
        .await
        .expect("usage_daily row");
    assert_eq!((priced, unpriced, partial, refused), (0, 1, 0, 0));
    assert!(daily_cost.abs() < 1e-12, "reported cost is not spend");

    let logs = log_rows(&s.app).await;
    assert_eq!(logs.len(), 1, "one request log row per request");
    let log = &logs[0];
    assert_eq!(log.request_id, row.request_id);
    assert_eq!(log.requested_model.as_deref(), Some("m"));
    assert_eq!(
        log.resolved_offering_id.as_deref(),
        Some(offering_id.as_str())
    );
    assert_eq!(log.status, Some(200));
    assert!(log.error_class.is_none());
    assert_eq!(log.bytes_in, Some(body.to_string().len() as i64));
    assert!(log.bytes_out.unwrap() > 0);
    assert_eq!(log.has_request_body, 1);
    // The serving credential is durable on the request row (D64); a
    // success has no origin error to record.
    assert!(
        log.credential_id.is_some(),
        "the serving credential is recorded"
    );
    assert!(log.upstream_status.is_none());
    assert!(log.provider_error_code.is_none());

    let decision = decision_of(log);
    let candidates = decision["candidates"].as_array().expect("candidates");
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0]["id"], offering_id);
    assert_eq!(candidates[0]["provider"], "p1");
    assert_eq!(candidates[0]["model"], "m");
    assert_eq!(candidates[0]["outcome"], "chosen");
    assert!(candidates[0]["price"].is_null(), "unknown price stays null");
    assert_eq!(decision["chosen_offering_id"], offering_id);
    let reason = decision["reason"].as_str().expect("reason");
    assert!(reason.contains(&offering_id), "{reason}");
}

#[tokio::test]
async fn stream_without_usage_estimates_content_chars_over_four() {
    // 39 characters on the wire, one content character: the estimate is
    // content/4 = 0, never frame/4 = 9 (review M1).
    let frame = r#"{"choices":[{"delta":{"content":"x"}}]}"#.to_string();
    assert_eq!(frame.chars().count(), 39);
    let stub = Stub::spawn(vec![Scenario::Stream {
        events: vec![frame],
        usage: None,
    }])
    .await;
    let s = seeded().await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let body = json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hello"}],
        "stream": true,
    });
    let (_, _, response_body) = send_streaming(s.app.router(), chat_request(&s.cookie, body)).await;
    let text = body_text(response_body).await;
    assert!(text.contains("data: [DONE]"), "{text}");

    let row = &usage_rows(&s.app).await[0];
    assert_eq!(row.tokens_estimated, 1, "estimation must be flagged");
    assert_eq!(
        row.input_tokens,
        Some(1),
        "message text (\"hello\" = 5 chars) / 4, not raw body bytes"
    );
    assert_eq!(
        row.output_tokens,
        Some(0),
        "one content char / 4, not the 39-char frame"
    );
    assert!(row.cache_read_tokens.is_none(), "unknown is NULL, never 0");
}

#[tokio::test]
async fn non_streaming_without_usage_estimates_content_chars() {
    let upstream_body = r#"{"id":"cmpl-1","object":"chat.completion","model":"test-model","choices":[{"message":{"role":"assistant","content":"hello"}}]}"#;
    let stub = Stub::spawn(vec![Scenario::Json {
        body: upstream_body.to_string(),
    }])
    .await;
    let s = seeded().await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let body = json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hello"}],
        "stream": false,
    });
    let response = send(s.app.router(), chat_request(&s.cookie, body)).await;
    assert_eq!(response.status, StatusCode::OK);

    let row = &usage_rows(&s.app).await[0];
    assert_eq!(row.tokens_estimated, 1);
    assert_eq!(row.input_tokens, Some(1), "message text / 4");
    assert_eq!(
        row.output_tokens,
        Some(1),
        "\"hello\" = 5 content chars / 4, not the ~130-char body"
    );
}

// -----------------------------------------------------------------------
// Provider-configured reported cost (D88)
// -----------------------------------------------------------------------

async fn provider_with_reported_cost(
    app: &TestApp,
    uid: &str,
    name: &str,
    base_url: &str,
    reported_cost: pareto_core::reported_cost::ReportedCostConfig,
) -> String {
    let actor = Actor {
        user_id: uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    let provider = catalog::create_provider(
        &app.state.pool,
        &actor,
        &ProviderInput {
            name: name.to_string(),
            base_url: base_url.to_string(),
            kind: None,
            enabled: None,
            preset: None,
            connectors: None,
            reported_cost: Some(reported_cost),
        },
    )
    .await
    .expect("provider");
    catalog::create_credential(
        &app.state.pool,
        &app.state.secrets,
        &actor,
        &provider.id,
        &CredentialInput {
            label: format!("{name}-key"),
            secret: "sk-stub-secret".to_string(),
            headers: None,
            max_concurrency: None,
            balance_usd: None,
            balance_source: None,
            balance_low_threshold: None,
            balance_gate: None,
        },
    )
    .await
    .expect("credential");
    provider.id
}

fn receipt_config() -> pareto_core::reported_cost::ReportedCostConfig {
    pareto_core::reported_cost::ReportedCostConfig {
        request_headers: BTreeMap::from([("x-receipt".to_string(), "1".to_string())]),
        paths: vec!["$.receipt.route.billing.amount_usd".to_string()],
        strip_paths: vec!["$.receipt".to_string()],
    }
}

const RECEIPT_FRAME: &str = r#"{"type":"response.vendor.receipt","object":"chat.completion","receipt":{"route":{"billing":{"amount_usd":"0.012345","status":"final"}}}}"#;
const OPENING_FRAME: &str = r#"{"type":"response.vendor.request","receipt":{"request_id":"r1"}}"#;

/// A streaming request to a provider with a reported-cost mapping sends the
/// configured request header, records the receipt's cost, and withholds the
/// receipt frames from the client.
#[tokio::test]
async fn configured_reported_cost_reads_a_streaming_receipt_and_strips_it() {
    // The receipt arrives after the usage chunk, as the provider sends it.
    // The stub appends its own usage chunk after `events`, so the usage chunk
    // is part of `events` and the receipt can follow it.
    let stub = Stub::spawn(vec![Scenario::Stream {
        events: vec![
            OPENING_FRAME.to_string(),
            event(0),
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":7}}"#.to_string(),
            RECEIPT_FRAME.to_string(),
        ],
        usage: None,
    }])
    .await;
    let s = seeded().await;
    let provider_id =
        provider_with_reported_cost(&s.app, &s.uid, "p1", &stub.base_url, receipt_config()).await;
    let model_id = model(&s.app, &s.uid, "m", None, Some(128)).await;
    let offering_id = offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    set_price_with_fee(&s.app, &s.uid, &offering_id, 0.001).await;

    let (status, _headers, body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let bytes = axum::body::to_bytes(body, 1024 * 1024)
        .await
        .expect("stream body");
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("\"content\":\"c0\""),
        "content reaches the client: {text}"
    );
    assert!(text.contains("[DONE]"));
    assert!(
        !text.contains("receipt"),
        "receipt frames are withheld from the client: {text}"
    );
    assert!(
        !text.contains("\n\n\n"),
        "no empty event left behind: {text:?}"
    );

    let recorded = stub.requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].headers.get("x-receipt").map(String::as_str),
        Some("1"),
        "the configured request header reaches the upstream"
    );
    assert_eq!(
        recorded[0].headers.get("authorization").map(String::as_str),
        Some("Bearer sk-stub-secret"),
        "the bearer secret is still sent"
    );

    let rows = usage_rows(&s.app).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].input_tokens, Some(11));
    assert_eq!(rows[0].output_tokens, Some(7));
    assert_eq!(
        rows[0].reported_cost_usd,
        Some(0.012345),
        "the provider-reported receipt cost is settled"
    );
    assert_eq!(
        rows[0].reported_cost_usd.map(|value| (value * 1e6).round()),
        Some(12345.0)
    );
    let _ = stub;
}

/// A buffered response whose cost sits outside `usage` is read through the
/// configured paths; the built-in parser stays the fallback.
#[tokio::test]
async fn configured_reported_cost_reads_a_buffered_body_path() {
    let upstream_body = json!({
        "id": "cmpl-1",
        "object": "chat.completion",
        "model": "test-model",
        "choices": [{"message": {"role": "assistant", "content": "ok"}}],
        "usage": {"prompt_tokens": 5, "completion_tokens": 2},
        "billing": {"charged_usd": "0.0125"},
    })
    .to_string();
    let stub = Stub::spawn(vec![Scenario::Json {
        body: upstream_body,
    }])
    .await;
    let s = seeded().await;
    let provider_id = provider_with_reported_cost(
        &s.app,
        &s.uid,
        "p1",
        &stub.base_url,
        pareto_core::reported_cost::ReportedCostConfig {
            request_headers: BTreeMap::new(),
            paths: vec!["$.billing.charged_usd".to_string()],
            strip_paths: Vec::new(),
        },
    )
    .await;
    let model_id = model(&s.app, &s.uid, "m", None, Some(128)).await;
    let offering_id = offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    set_price_with_fee(&s.app, &s.uid, &offering_id, 0.001).await;

    let response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", false)),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let rows = usage_rows(&s.app).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].reported_cost_usd, Some(0.0125));
    assert_eq!(rows[0].input_tokens, Some(5));
}

/// A configured cost path with no usage frame at all still prices the
/// request from the `chars/4` estimate and keeps the configured amount, so
/// token caps and budgets are charged (D88).
#[tokio::test]
async fn configured_reported_cost_without_usage_falls_back_to_the_estimate() {
    let stub = Stub::spawn(vec![Scenario::Stream {
        events: vec![
            event(0),
            r#"{"receipt":{"route":{"billing":{"amount_usd":"0.3"}}}}"#.to_string(),
        ],
        usage: None,
    }])
    .await;
    let s = seeded().await;
    let provider_id = provider_with_reported_cost(
        &s.app,
        &s.uid,
        "p1",
        &stub.base_url,
        pareto_core::reported_cost::ReportedCostConfig {
            request_headers: BTreeMap::new(),
            paths: vec!["$.receipt.route.billing.amount_usd".to_string()],
            strip_paths: vec!["$.receipt".to_string()],
        },
    )
    .await;
    let model_id = model(&s.app, &s.uid, "m", None, Some(128)).await;
    let offering_id = offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    set_price_with_fee(&s.app, &s.uid, &offering_id, 0.001).await;

    let body = json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hello there"}],
        "stream": true,
    });
    let (status, _headers, stream_body) =
        send_streaming(s.app.router(), chat_request(&s.cookie, body)).await;
    assert_eq!(status, StatusCode::OK);
    let bytes = axum::body::to_bytes(stream_body, 1024 * 1024)
        .await
        .expect("stream body");
    assert!(!String::from_utf8_lossy(&bytes).contains("receipt"));

    let rows = usage_rows(&s.app).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].tokens_estimated, 1, "the estimate flags the row");
    assert!(rows[0].input_tokens.is_some_and(|count| count > 0));
    assert_eq!(rows[0].reported_cost_usd, Some(0.3));
    assert!(
        rows[0].cost_usd.is_some_and(|cost| cost > 0.0),
        "the request is priced from the estimate"
    );
}

// -----------------------------------------------------------------------
// Raw usage lookup and the streaming usage handle
// -----------------------------------------------------------------------

#[tokio::test]
async fn settled_usage_lookup_returns_the_actual_row_once() {
    let upstream_body = json!({
        "id": "cmpl-1",
        "object": "chat.completion",
        "model": "test-model",
        "choices": [{"message": {"role": "assistant", "content": "ok"}}],
        "usage": {
            "prompt_tokens": 11,
            "completion_tokens": 7,
            "prompt_tokens_details": {"cached_tokens": 3, "cache_creation_tokens": 2},
            "completion_tokens_details": {"reasoning_tokens": 4},
            "cost": 0.0042,
        },
    })
    .to_string();
    let stub = Stub::spawn(vec![Scenario::Json {
        body: upstream_body,
    }])
    .await;
    let s = seeded().await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, Some(128)).await;
    let offering_id = offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    set_price_with_fee(&s.app, &s.uid, &offering_id, 0.001).await;

    let response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", false)),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    let rid = response_request_id(&response.headers);

    let first = pareto_core::usage::lookup(&s.app.state.pool, &rid)
        .await
        .expect("lookup")
        .expect("settled usage");
    assert_eq!(first.request_id, rid);
    assert_eq!(first.input_tokens, Some(11));
    assert_eq!(first.output_tokens, Some(7));
    assert_eq!(first.cache_read_tokens, Some(3));
    assert_eq!(first.cache_write_tokens, Some(2));
    assert_eq!(first.reasoning_tokens, Some(4));
    assert_eq!(first.request_fee_usd, Some(0.001));
    assert_eq!(
        first.reported_cost_usd,
        Some(0.0042),
        "the public settled-usage record carries the provider's own cost"
    );
    assert!(!first.estimated);
    assert_eq!(first.model.as_deref(), Some(model_id.as_str()));
    assert_eq!(first.status, Some(200));
    assert!(
        first
            .started_at
            .as_deref()
            .is_some_and(|at| at.ends_with('Z')),
        "started_at is the request's UTC wall clock: {:?}",
        first.started_at
    );
    assert!(!first.is_missing());

    let second = pareto_core::usage::lookup(&s.app.state.pool, &rid)
        .await
        .expect("lookup")
        .expect("same row");
    assert_eq!(first, second, "a duplicate lookup returns the same row");
    assert_eq!(
        usage_rows(&s.app).await.len(),
        1,
        "lookup is read-only and never settles again"
    );
}

#[tokio::test]
async fn duplicate_usage_lookups_do_not_double_count() {
    let stub = Stub::spawn(vec![completion(usage_json(5, 2))]).await;
    let s = seeded().await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", false)),
    )
    .await;
    let rid = response_request_id(&response.headers);
    let before: (i64, Option<i64>) =
        sqlx::query_as("SELECT COUNT(*), SUM(input_tokens) FROM usage_events WHERE request_id = ?")
            .bind(&rid)
            .fetch_one(&s.app.state.pool)
            .await
            .expect("usage totals");
    assert_eq!(before, (1, Some(5)));

    for _ in 0..3 {
        let row = pareto_core::usage::lookup(&s.app.state.pool, &rid)
            .await
            .expect("lookup")
            .expect("settled");
        assert_eq!(row.input_tokens, Some(5));
    }

    let after: (i64, Option<i64>) =
        sqlx::query_as("SELECT COUNT(*), SUM(input_tokens) FROM usage_events WHERE request_id = ?")
            .bind(&rid)
            .fetch_one(&s.app.state.pool)
            .await
            .expect("usage totals");
    assert_eq!(after, before, "repeated lookups never add or re-settle");
}

#[tokio::test]
async fn estimated_usage_is_flagged_by_lookup() {
    let frame = r#"{"choices":[{"delta":{"content":"x"}}]}"#.to_string();
    let stub = Stub::spawn(vec![Scenario::Stream {
        events: vec![frame],
        usage: None,
    }])
    .await;
    let s = seeded().await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let body = json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hello"}],
        "stream": true,
    });
    let (_, headers, response_body) =
        send_streaming(s.app.router(), chat_request(&s.cookie, body)).await;
    body_text(response_body).await;
    let rid = response_request_id(&headers);

    let usage = pareto_core::usage::lookup(&s.app.state.pool, &rid)
        .await
        .expect("lookup")
        .expect("settled usage");
    assert!(usage.estimated, "the chars/4 fallback must be flagged");
    assert_eq!(usage.input_tokens, Some(1));
    assert_eq!(usage.output_tokens, Some(0));
    assert!(
        usage.cache_read_tokens.is_none(),
        "an unknown component stays NULL, never 0"
    );
    assert!(!usage.is_missing());
    assert_eq!(usage.status, Some(200));
}

#[tokio::test]
async fn disconnected_stream_leaves_a_retrievable_settled_usage() {
    let stub = Stub::spawn(vec![Scenario::Drip {
        interval: Duration::from_millis(50),
        chunk: format!("data: {}\n\n", event(0)),
    }])
    .await;
    let s = seeded().await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let (_, headers, response_body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    let rid = response_request_id(&headers);
    let mut stream = response_body.into_data_stream();
    assert!(stream.next().await.is_some(), "first chunk arrives");
    assert!(stream.next().await.is_some(), "second chunk arrives");
    drop(stream);

    let deadline = Instant::now() + Duration::from_secs(2);
    let settled = loop {
        if let Some(usage) = pareto_core::usage::lookup(&s.app.state.pool, &rid)
            .await
            .expect("lookup")
        {
            break usage;
        }
        assert!(
            Instant::now() < deadline,
            "a disconnected stream must still settle a retrievable row"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(settled.request_id, rid);
    assert_eq!(settled.status, Some(499));
    assert!(
        settled.estimated,
        "a partial stream with no upstream usage is estimated"
    );
}

#[tokio::test]
async fn streaming_handle_exposes_usage_after_the_body_ends() {
    let stub = Stub::spawn(vec![Scenario::Stream {
        events: vec![event(0)],
        usage: Some(usage_json(9, 4)),
    }])
    .await;
    let s = seeded().await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let started_at = catalog::now_ts();
    let access = crate::access::GrantsAccess::from_grants(
        &crate::access::Grants::default(),
        Role::Admin,
        &s.uid,
        None,
    );
    let ctx = CallContext {
        request_id: "usage-handle-1",
        client_request_id: None,
        subject_id: &s.uid,
        api_key_id: None,
        started_at: started_at.clone(),
        method: "POST",
        path: "/v1/chat/completions",
        session_hint: None,
        access: &access,
        throttle: None,
    };
    let body = json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hi"}],
        "stream": true,
    });
    let outcome = execute(&s.app.state.engine, &ctx, Bytes::from(body.to_string()))
        .await
        .expect("execute");
    let ChatOutcome::Sse { body, usage } = outcome else {
        panic!("a streaming request must return SSE");
    };
    let text = body_text(body).await;
    assert!(text.contains("data: [DONE]"), "{text}");

    let settled = usage.wait().await.expect("settled usage");
    assert_eq!(settled.request_id, ctx.request_id);
    assert_eq!(settled.input_tokens, Some(9));
    assert_eq!(settled.output_tokens, Some(4));
    assert_eq!(settled.status, Some(200));
    assert!(!settled.estimated);

    let stored = pareto_core::usage::lookup(&s.app.state.pool, ctx.request_id)
        .await
        .expect("lookup")
        .expect("the handle's row is durable");
    assert_eq!(stored, settled);
}

#[tokio::test]
async fn missing_usage_and_zero_usage_remain_distinguishable() {
    let stub = Stub::spawn(vec![completion(usage_json(0, 0))]).await;
    let s = seeded().await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let zero_response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", false)),
    )
    .await;
    assert_eq!(zero_response.status, StatusCode::OK);
    let zero_rid = response_request_id(&zero_response.headers);
    let zero = pareto_core::usage::lookup(&s.app.state.pool, &zero_rid)
        .await
        .expect("lookup")
        .expect("settled zero usage");
    assert!(!zero.is_missing());
    assert_eq!(zero.input_tokens, Some(0));
    assert_eq!(zero.output_tokens, Some(0));
    assert!(!zero.estimated);

    let missing_response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("missing-model", false)),
    )
    .await;
    assert_eq!(missing_response.status, StatusCode::NOT_FOUND);
    let missing_rid = response_request_id(&missing_response.headers);
    let missing = pareto_core::usage::lookup(&s.app.state.pool, &missing_rid)
        .await
        .expect("lookup")
        .expect("a refused request still settles a row");
    assert!(missing.is_missing(), "missing usage is not zero usage");
    assert_eq!(missing.input_tokens, None);
    assert_eq!(missing.output_tokens, None);
    assert!(!missing.estimated);
    assert_eq!(missing.status, Some(404));
}

#[tokio::test]
async fn malformed_sse_surfaces_a_clean_in_band_error() {
    let stub = Stub::spawn(vec![Scenario::Malformed { after: 1 }]).await;
    let s = seeded().await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let (status, _, response_body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = body_text(response_body).await;
    assert!(text.contains("c0"), "{text}");
    assert!(
        !text.contains("this is not json"),
        "the offending chunk is never forwarded: {text}"
    );
    assert!(
        text.contains("\"code\":\"upstream_stream_failed\""),
        "{text}"
    );
    assert!(text.contains("data: [DONE]"), "{text}");

    let row = &usage_rows(&s.app).await[0];
    assert_eq!(row.error_class.as_deref(), Some("upstream_stream_failed"));
    assert_eq!(row.status, Some(200), "the stream was already committed");
}

#[tokio::test]
async fn truncated_stream_after_first_byte_never_fails_over() {
    // The second scenario would serve a full stream; it must never run.
    let stub = Stub::spawn(vec![
        Scenario::Truncate { after: 2 },
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(1, 1)),
        },
    ])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let off1 = offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;

    let (status, _, response_body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = body_text(response_body).await;
    assert!(text.contains("c0") && text.contains("c1"), "{text}");
    assert!(
        text.contains("\"code\":\"upstream_stream_failed\""),
        "{text}"
    );
    assert!(text.contains("data: [DONE]"), "{text}");
    assert_eq!(
        stub.request_count(),
        1,
        "failover is only allowed before the first byte"
    );

    let row = &usage_rows(&s.app).await[0];
    assert_eq!(row.error_class.as_deref(), Some("upstream_stream_failed"));
    let log = &log_rows(&s.app).await[0];
    let decision = decision_of(log);
    assert_eq!(decision["candidates"][0]["outcome"], "chosen");
    assert_eq!(
        decision["candidates"][0]["error_class"],
        "upstream_stream_failed"
    );
    assert_eq!(decision["candidates"][1]["outcome"], "not_tried");
    assert_eq!(decision["chosen_offering_id"], off1);
}

// -----------------------------------------------------------------------
// Timeouts
// -----------------------------------------------------------------------

#[tokio::test]
async fn slow_first_byte_times_out_within_budget() {
    let stub = Stub::spawn(vec![Scenario::SlowStart {
        delay: Duration::from_secs(10),
        then: Box::new(Scenario::Stream {
            events: vec![],
            usage: None,
        }),
    }])
    .await;
    let s = seeded_with(|config| {
        config.timeout_first_byte = Duration::from_millis(300);
    })
    .await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let started = Instant::now();
    let response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the request must not outlive its budget: {:?}",
        started.elapsed()
    );
    assert_eq!(response.status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(response.body["error"]["code"], "upstream_timeout");
    assert!(response.body["error"]["request_id"].is_string());
    assert_eq!(stub.request_count(), 1);

    let row = &usage_rows(&s.app).await[0];
    assert_eq!(row.error_class.as_deref(), Some("upstream_timeout"));
    assert_eq!(row.status, Some(504));
}

#[tokio::test]
async fn stall_mid_stream_times_out_in_band_without_failover() {
    let stub = Stub::spawn(vec![
        Scenario::Stall {
            after: 1,
            delay: Duration::from_secs(10),
        },
        Scenario::Stream {
            events: vec![],
            usage: None,
        },
    ])
    .await;
    let s = seeded_with(|config| {
        config.timeout_idle = Duration::from_millis(300);
    })
    .await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;

    let started = Instant::now();
    let (status, _, response_body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the stream was committed before the stall"
    );
    let text = body_text(response_body).await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the request must not outlive its budget: {:?}",
        started.elapsed()
    );
    assert!(text.contains("c0"), "{text}");
    assert!(text.contains("\"code\":\"upstream_timeout\""), "{text}");
    assert!(text.contains("data: [DONE]"), "{text}");
    assert_eq!(stub.request_count(), 1, "no failover after the first byte");

    let row = &usage_rows(&s.app).await[0];
    assert_eq!(row.error_class.as_deref(), Some("upstream_timeout"));
    assert_eq!(row.status, Some(200), "the client saw a committed 200");
}

#[tokio::test]
async fn total_budget_bounds_the_whole_request() {
    let stub = Stub::spawn(vec![Scenario::SlowStart {
        delay: Duration::from_secs(10),
        then: Box::new(Scenario::Stream {
            events: vec![],
            usage: None,
        }),
    }])
    .await;
    let s = seeded_with(|config| {
        config.timeout_total = Duration::from_millis(400);
        config.timeout_first_byte = Duration::from_secs(30);
    })
    .await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let started = Instant::now();
    let response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the total budget is absolute: {:?}",
        started.elapsed()
    );
    assert_eq!(response.status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(response.body["error"]["code"], "upstream_timeout");
}

#[tokio::test]
async fn client_disconnect_aborts_the_upstream_within_one_second() {
    let stub = Stub::spawn(vec![Scenario::Drip {
        interval: Duration::from_millis(50),
        chunk: format!("data: {}\n\n", event(0)),
    }])
    .await;
    let s = seeded().await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let (_, _, response_body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    let mut stream = response_body.into_data_stream();
    assert!(stream.next().await.is_some(), "first chunk arrives");
    assert!(stream.next().await.is_some(), "second chunk arrives");
    let dropped_at = Instant::now();
    drop(stream);

    let disconnected = stub
        .wait_for_disconnect(Duration::from_secs(1))
        .await
        .expect("the stub must see the upstream connection close");
    let after_drop = disconnected.saturating_duration_since(dropped_at);
    assert!(
        after_drop < Duration::from_secs(1),
        "upstream aborted within 1s of the disconnect: {after_drop:?}"
    );

    // The rows settle right after the abort.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let rows = usage_rows(&s.app).await;
        if !rows.is_empty() {
            assert_eq!(rows[0].error_class.as_deref(), Some("client_disconnected"));
            assert_eq!(rows[0].status, Some(499));
            break;
        }
        assert!(Instant::now() < deadline, "rows must settle: {rows:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// -----------------------------------------------------------------------
// Failover
// -----------------------------------------------------------------------

#[tokio::test]
async fn upstream_500_fails_over_to_the_next_candidate() {
    let stub = Stub::spawn(vec![
        Scenario::Status {
            code: 500,
            headers: Vec::new(),
            body: "{}".to_string(),
        },
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(5, 6)),
        },
    ])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, cred1) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, cred2) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let off1 = offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let off2 = offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;

    let (status, _, response_body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = body_text(response_body).await;
    assert!(text.contains("c0"), "{text}");
    assert_eq!(stub.request_count(), 2, "failover before the first byte");

    let rows = usage_rows(&s.app).await;
    assert_eq!(rows.len(), 1, "one settled row despite two attempts");
    assert_eq!(rows[0].offering_id.as_deref(), Some(off2.as_str()));
    assert_eq!(
        rows[0].input_tokens,
        Some(5),
        "usage of the serving attempt"
    );
    assert_eq!(rows[0].output_tokens, Some(6));
    assert_eq!(rows[0].tokens_estimated, 0);

    let log = &log_rows(&s.app).await[0];
    assert_eq!(log.resolved_offering_id.as_deref(), Some(off2.as_str()));
    // The durable credential belongs to the offering that served (the
    // second attempt), and a request that succeeded carries no origin error.
    assert_eq!(log.credential_id.as_deref(), Some(cred2.as_str()));
    assert_eq!(
        rows[0].credential_id.as_deref(),
        Some(cred2.as_str()),
        "the ledger attributes usage to the serving credential (D76)"
    );
    assert!(log.upstream_status.is_none());
    assert!(log.provider_error_code.is_none());
    let decision = decision_of(log);
    assert_eq!(decision["candidates"][0]["id"], off1);
    assert_eq!(decision["candidates"][0]["outcome"], "failed");
    assert_eq!(decision["candidates"][0]["error_class"], "upstream_error");
    assert_eq!(decision["candidates"][0]["status"], 500);
    assert_eq!(decision["candidates"][1]["id"], off2);
    assert_eq!(decision["candidates"][1]["outcome"], "chosen");
    assert_eq!(decision["chosen_offering_id"], off2);
    let reason = decision["reason"].as_str().expect("reason");
    assert!(reason.contains("upstream_error"), "{reason}");

    // A 500 is transient: no cooldown on the first credential.
    assert!(cooldown_of(&s.app, &cred1).await.is_none());
}

#[tokio::test]
async fn rate_limited_fails_over_and_records_the_cooldown() {
    let stub = Stub::spawn(vec![
        Scenario::Status {
            code: 429,
            headers: vec![("retry-after".to_string(), "7".to_string())],
            body: "{}".to_string(),
        },
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(3, 4)),
        },
    ])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, cred1) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let off2 = offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;

    let (status, _, response_body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = body_text(response_body).await;
    assert!(text.contains("c0"), "{text}");
    assert_eq!(stub.request_count(), 2);

    // Retry-After is honoured as a cooldown on that credential.
    let cooldown = cooldown_of(&s.app, &cred1).await.expect("cooldown set");
    let until = chrono::DateTime::parse_from_rfc3339(&cooldown).expect("rfc3339");
    let delta = until
        .signed_duration_since(chrono::Utc::now())
        .num_seconds();
    assert!(
        (3..=20).contains(&delta),
        "Retry-After 7 honoured as cooldown: {delta}s"
    );

    let rows = usage_rows(&s.app).await;
    assert_eq!(rows[0].offering_id.as_deref(), Some(off2.as_str()));
    let decision = decision_of(&log_rows(&s.app).await[0]);
    assert_eq!(
        decision["candidates"][0]["error_class"],
        "upstream_rate_limited"
    );
    assert_eq!(decision["candidates"][0]["outcome"], "failed");
    assert_eq!(decision["candidates"][1]["outcome"], "chosen");
}

#[tokio::test]
async fn auth_failure_falls_over_to_the_next_credential_of_the_same_offering() {
    let stub = Stub::spawn(vec![
        Scenario::Status {
            code: 401,
            headers: Vec::new(),
            body: "{}".to_string(),
        },
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(1, 1)),
        },
    ])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (provider_id, cred_a) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let cred_b = add_credential(&s.app, &s.uid, &provider_id, "second").await;
    let (first, second) = if cred_a < cred_b {
        (cred_a.clone(), cred_b.clone())
    } else {
        (cred_b.clone(), cred_a.clone())
    };
    let offering_id = offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let (status, _, response_body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = body_text(response_body).await;
    assert!(text.contains("c0"), "{text}");
    assert_eq!(
        stub.request_count(),
        2,
        "the same offering is retried with the second credential"
    );

    // One settlement row: a credential retry is not a second request.
    let rows = usage_rows(&s.app).await;
    assert_eq!(rows.len(), 1, "exactly one settled row");
    assert_eq!(rows[0].offering_id.as_deref(), Some(offering_id.as_str()));
    assert_eq!(rows[0].error_class, None);
    assert_eq!(log_rows(&s.app).await.len(), 1);

    let decision = decision_of(&log_rows(&s.app).await[0]);
    let attempts = decision["candidates"][0]["credential_attempts"]
        .as_array()
        .expect("credential_attempts array");
    assert_eq!(attempts.len(), 2, "{decision}");
    assert_eq!(attempts[0]["credential_id"], first);
    assert_eq!(attempts[0]["outcome"], "failed");
    assert_eq!(attempts[0]["error_class"], "upstream_auth");
    assert_eq!(attempts[0]["status"], 401);
    assert_eq!(attempts[1]["credential_id"], second);
    assert_eq!(attempts[1]["outcome"], "chosen");
    assert_eq!(decision["candidates"][0]["outcome"], "chosen");
    assert_eq!(decision["candidates"][0]["credential_id"], second);

    // The credential that failed is cooled down; the serving one is not.
    assert!(cooldown_of(&s.app, &first).await.is_some());
    assert!(cooldown_of(&s.app, &second).await.is_none());
}

#[tokio::test]
async fn both_credentials_failing_auth_end_in_502_with_both_recorded() {
    let stub = Stub::spawn(vec![
        Scenario::Status {
            code: 401,
            headers: Vec::new(),
            body: "{}".to_string(),
        },
        Scenario::Status {
            code: 403,
            headers: Vec::new(),
            body: "{}".to_string(),
        },
    ])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (provider_id, cred_a) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let cred_b = add_credential(&s.app, &s.uid, &provider_id, "second").await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_GATEWAY);
    assert_eq!(response.body["error"]["code"], "upstream_auth");
    assert_eq!(
        stub.request_count(),
        2,
        "both credentials are tried exactly once"
    );

    assert_eq!(usage_rows(&s.app).await.len(), 1, "one settlement row");
    let decision = decision_of(&log_rows(&s.app).await[0]);
    let attempts = decision["candidates"][0]["credential_attempts"]
        .as_array()
        .expect("credential_attempts array");
    assert_eq!(attempts.len(), 2, "{decision}");
    assert_eq!(attempts[0]["outcome"], "failed");
    assert_eq!(attempts[1]["outcome"], "failed");
    let recorded: Vec<&str> = attempts
        .iter()
        .filter_map(|attempt| attempt["credential_id"].as_str())
        .collect();
    assert!(recorded.contains(&cred_a.as_str()));
    assert!(recorded.contains(&cred_b.as_str()));
    assert_eq!(decision["candidates"][0]["outcome"], "failed");
    assert_eq!(decision["candidates"][0]["error_class"], "upstream_auth");
}

#[tokio::test]
async fn auth_failure_on_the_only_credential_still_cools_it() {
    let stub = Stub::spawn(vec![Scenario::Status {
        code: 401,
        headers: Vec::new(),
        body: "{}".to_string(),
    }])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, cred1) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_GATEWAY);
    assert_eq!(response.body["error"]["code"], "upstream_auth");
    assert_eq!(stub.request_count(), 1, "nothing else to try");

    // The broken credential is cooled down.
    let cooldown = cooldown_of(&s.app, &cred1).await.expect("cooldown set");
    assert!(!cooldown.is_empty());

    let row = &usage_rows(&s.app).await[0];
    assert_eq!(row.error_class.as_deref(), Some("upstream_auth"));
    assert_eq!(row.status, Some(502));
    let decision = decision_of(&log_rows(&s.app).await[0]);
    assert_eq!(decision["candidates"][0]["error_class"], "upstream_auth");
    let attempts = decision["candidates"][0]["credential_attempts"]
        .as_array()
        .expect("credential_attempts array");
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0]["credential_id"], cred1);
}

#[tokio::test]
async fn auth_failure_falls_over_to_the_next_offering() {
    let stub = Stub::spawn(vec![
        Scenario::Status {
            code: 401,
            headers: Vec::new(),
            body: "{}".to_string(),
        },
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(1, 1)),
        },
    ])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, cred1) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let off1 = offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let off2 = offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;

    let response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(
        stub.request_count(),
        2,
        "a credential fault advances to the next offering"
    );

    assert_eq!(usage_rows(&s.app).await.len(), 1);
    assert!(cooldown_of(&s.app, &cred1).await.is_some());
    let decision = decision_of(&log_rows(&s.app).await[0]);
    assert_eq!(decision["candidates"][0]["id"], off1);
    assert_eq!(decision["candidates"][0]["outcome"], "failed");
    assert_eq!(decision["candidates"][0]["error_class"], "upstream_auth");
    assert_eq!(decision["candidates"][1]["id"], off2);
    assert_eq!(decision["candidates"][1]["outcome"], "chosen");
}

#[tokio::test]
async fn rate_limit_on_one_credential_falls_over_to_the_other() {
    let stub = Stub::spawn(vec![
        Scenario::Status {
            code: 429,
            headers: vec![("retry-after".to_string(), "5".to_string())],
            body: "{}".to_string(),
        },
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(2, 3)),
        },
    ])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (provider_id, cred_a) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let cred_b = add_credential(&s.app, &s.uid, &provider_id, "second").await;
    let (first, second) = if cred_a < cred_b {
        (cred_a.clone(), cred_b.clone())
    } else {
        (cred_b.clone(), cred_a.clone())
    };
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(stub.request_count(), 2);
    assert_eq!(usage_rows(&s.app).await.len(), 1, "one settlement row");

    // Retry-After cools only the credential that was rate limited.
    assert!(cooldown_of(&s.app, &first).await.is_some());
    assert!(cooldown_of(&s.app, &second).await.is_none());
    let decision = decision_of(&log_rows(&s.app).await[0]);
    let attempts = decision["candidates"][0]["credential_attempts"]
        .as_array()
        .expect("credential_attempts array");
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["error_class"], "upstream_rate_limited");
    assert_eq!(attempts[1]["outcome"], "chosen");
    assert_eq!(decision["candidates"][0]["outcome"], "chosen");
}

#[tokio::test]
async fn rate_limits_fail_over_at_most_once() {
    let stub = Stub::spawn(vec![
        Scenario::Status {
            code: 429,
            headers: vec![("retry-after".to_string(), "1".to_string())],
            body: "{}".to_string(),
        },
        Scenario::Status {
            code: 429,
            headers: Vec::new(),
            body: "{}".to_string(),
        },
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(1, 1)),
        },
    ])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    for (name, created) in [
        ("p1", "2026-01-01T00:00:01.000Z"),
        ("p2", "2026-01-01T00:00:02.000Z"),
        ("p3", "2026-01-01T00:00:03.000Z"),
    ] {
        let (provider_id, _) =
            provider_with_credential(&s.app, &s.uid, name, &stub.base_url, None).await;
        offering(
            &s.app,
            &s.uid,
            &provider_id,
            &model_id,
            &format!("{name}-model"),
            created,
            None,
        )
        .await;
    }

    let response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert_eq!(response.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.body["error"]["code"], "upstream_rate_limited");
    assert!(
        response.headers.get(header::RETRY_AFTER).is_some(),
        "the cooldown is passed on as Retry-After"
    );
    assert_eq!(
        stub.request_count(),
        2,
        "429 is retried once on the next candidate, then given up"
    );
    let decision = decision_of(&log_rows(&s.app).await[0]);
    assert_eq!(decision["candidates"][0]["outcome"], "failed");
    assert_eq!(decision["candidates"][1]["outcome"], "failed");
    assert_eq!(decision["candidates"][2]["outcome"], "not_tried");
}

// -----------------------------------------------------------------------
// Validation and routing errors
// -----------------------------------------------------------------------

#[tokio::test]
async fn context_length_exceeded_never_calls_the_upstream() {
    let stub = Stub::spawn(vec![]).await;
    let s = seeded().await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", Some(64), Some(200)).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let body = json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hi"}],
        "stream": true,
        "max_tokens": 100,
    });
    let response = send(s.app.router(), chat_request(&s.cookie, body)).await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.body["error"]["code"], "context_length_exceeded");
    assert_eq!(stub.request_count(), 0, "checked before any upstream call");

    let row = &usage_rows(&s.app).await[0];
    assert_eq!(row.error_class.as_deref(), Some("context_length_exceeded"));
    assert_eq!(row.status, Some(400));
    assert!(row.input_tokens.is_none(), "no attempt, no token claim");
    assert_eq!(row.tokens_estimated, 0);
    assert_eq!(
        row.request_id,
        response.body["error"]["request_id"]
            .as_str()
            .expect("request_id"),
        "the error body and the rows share the request id"
    );

    let log = &log_rows(&s.app).await[0];
    let decision = decision_of(log);
    assert_eq!(decision["candidates"][0]["outcome"], "skipped_context");
    assert!(
        decision["reason"]
            .as_str()
            .expect("reason")
            .contains("skipped_context")
    );
}

#[tokio::test]
async fn unknown_models_get_model_not_found() {
    let stub = Stub::spawn(vec![]).await;
    let s = seeded().await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("nope", true)),
    )
    .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    assert_eq!(response.body["error"]["code"], "model_not_found");
    assert_eq!(stub.request_count(), 0);

    let row = &usage_rows(&s.app).await[0];
    assert_eq!(row.error_class.as_deref(), Some("model_not_found"));
    assert!(row.input_tokens.is_none());
    let log = &log_rows(&s.app).await[0];
    assert_eq!(log.requested_model.as_deref(), Some("nope"));
    assert!(
        decision_of(log)["candidates"]
            .as_array()
            .expect("candidates")
            .is_empty()
    );
}

#[tokio::test]
async fn a_model_disabled_for_all_providers_cannot_route_through_any_offering() {
    let stub = Stub::spawn(vec![]).await;
    let s = seeded().await;
    let (first_provider, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (second_provider, _) =
        provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    offering(
        &s.app,
        &s.uid,
        &first_provider,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    // Disable the model itself (D61), then add another provider's offering
    // after the switch was flipped: it must inherit the disabled state.
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    catalog::update_model(
        &s.app.state.pool,
        &actor,
        &model_id,
        &ModelPatch {
            enabled: Some(false),
            ..ModelPatch::default()
        },
    )
    .await
    .expect("disable model");
    offering(
        &s.app,
        &s.uid,
        &second_provider,
        &model_id,
        "test-model-copy",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;

    let response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND);
    assert_eq!(response.body["error"]["code"], "model_not_found");
    assert_eq!(
        stub.request_count(),
        0,
        "a disabled model never reaches an upstream"
    );

    // Enabling the model restores both offerings without touching their
    // own flags.
    catalog::update_model(
        &s.app.state.pool,
        &actor,
        &model_id,
        &ModelPatch {
            enabled: Some(true),
            ..ModelPatch::default()
        },
    )
    .await
    .expect("enable model");
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT id FROM offerings WHERE enabled = 1 ORDER BY id")
            .fetch_all(&s.app.state.pool)
            .await
            .expect("offerings");
    assert_eq!(rows.len(), 2, "the offering flags were never rewritten");
}

#[tokio::test]
async fn validation_failures_are_invalid_request_and_still_logged() {
    let stub = Stub::spawn(vec![]).await;
    let s = seeded().await;
    let router = s.app.router();

    let no_model = send(
        router.clone(),
        chat_request(&s.cookie, json!({"messages": [{"role": "user"}]})),
    )
    .await;
    assert_eq!(no_model.status, StatusCode::BAD_REQUEST);

    let bad_max = send(
        router.clone(),
        chat_request(
            &s.cookie,
            json!({"model": "m", "messages": [{"role": "user"}], "max_tokens": -1}),
        ),
    )
    .await;
    assert_eq!(bad_max.status, StatusCode::BAD_REQUEST);

    // A raw non-JSON body is still a validation failure.
    let raw = axum::http::Request::builder()
        .method(Method::POST)
        .uri("/v1/chat/completions")
        .header(axum::http::header::COOKIE, s.cookie.clone())
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(Body::from("not json"))
        .expect("request");
    let not_json = send(router, raw).await;
    assert_eq!(not_json.status, StatusCode::BAD_REQUEST);

    assert_eq!(stub.request_count(), 0);
    let rows = usage_rows(&s.app).await;
    assert_eq!(rows.len(), 3, "every completion is accounted for");
    for row in &rows {
        assert_eq!(row.error_class.as_deref(), Some("invalid_request"));
        assert_eq!(row.status, Some(400));
    }
}

#[tokio::test]
async fn v1_chat_completions_is_csrf_exempt() {
    // The session cookie is present, the X-CSRF-Token header is not: the
    // request must be routed (404 here), never rejected as csrf_failed.
    let stub = Stub::spawn(vec![]).await;
    let s = seeded().await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("nope", true)),
    )
    .await;
    assert_ne!(response.status, StatusCode::FORBIDDEN);
    assert_eq!(response.body["error"]["code"], "model_not_found");
}

#[tokio::test]
async fn oversized_bodies_are_rejected_and_logged() {
    let stub = Stub::spawn(vec![]).await;
    let s = seeded_with(|config| {
        config.max_body_bytes = 1024;
    })
    .await;

    let body = json!({
        "model": "m",
        "messages": [{"role": "user", "content": "x".repeat(4096)}],
        "stream": true,
    });
    let real_len = body.to_string().len() as i64;
    assert!(real_len > 1024);
    let response = send(s.app.router(), chat_request(&s.cookie, body)).await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.body["error"]["code"], "invalid_request");
    assert!(
        response.body["error"]["message"]
            .as_str()
            .expect("message")
            .contains("exceeds")
    );
    assert_eq!(stub.request_count(), 0);

    let rows = usage_rows(&s.app).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].error_class.as_deref(), Some("invalid_request"));
    let log = &log_rows(&s.app).await[0];
    assert_eq!(
        log.bytes_in,
        Some(real_len),
        "bytes_in is the body size actually received, not the limit"
    );
    assert_eq!(log.has_request_body, 1);
}

// -----------------------------------------------------------------------
// Non-streaming
// -----------------------------------------------------------------------

#[tokio::test]
async fn a_long_conversation_is_forwarded_instead_of_capped() {
    // D62: there is no message-count limit, so a 1000-message history must
    // reach the upstream instead of being refused with a local 400.
    let upstream_body = json!({
        "id": "c1",
        "object": "chat.completion",
        "model": "test-model",
        "choices": [{"message": {"role": "assistant", "content": "hi"}}],
        "usage": {"prompt_tokens": 4, "completion_tokens": 8},
    });
    let stub = Stub::spawn(vec![Scenario::Json {
        body: upstream_body.to_string(),
    }])
    .await;
    let s = seeded().await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let history = (0..1000)
        .map(|i| json!({"role": "user", "content": format!("m{i}")}))
        .collect::<Vec<_>>();
    let response = send(
        s.app.router(),
        chat_request(
            &s.cookie,
            json!({"model": "m", "messages": history, "max_tokens": 42}),
        ),
    )
    .await;

    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(stub.request_count(), 1, "the request reached the provider");
    assert_eq!(
        stub.requests()[0].body["messages"]
            .as_array()
            .expect("messages")
            .len(),
        1000
    );
}

#[tokio::test]
async fn non_streaming_returns_the_json_body_and_settles() {
    let upstream_body = json!({
        "id": "cmpl-1",
        "object": "chat.completion",
        "model": "test-model",
        "choices": [{"message": {"role": "assistant", "content": "hi"}}],
        "usage": {"prompt_tokens": 4, "completion_tokens": 8},
    });
    let stub = Stub::spawn(vec![Scenario::Json {
        body: upstream_body.to_string(),
    }])
    .await;
    let s = seeded().await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", false)),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.body, upstream_body, "passed through verbatim");
    assert_eq!(response.headers[header::CONTENT_TYPE], "application/json");

    let request = &stub.requests()[0];
    assert_eq!(request.body["stream"], false);
    assert!(
        request.body.get("stream_options").is_none(),
        "stream_options is only injected for streams"
    );

    let row = &usage_rows(&s.app).await[0];
    assert_eq!(row.input_tokens, Some(4));
    assert_eq!(row.output_tokens, Some(8));
    assert_eq!(row.tokens_estimated, 0);
    assert_eq!(row.status, Some(200));
    let log = &log_rows(&s.app).await[0];
    assert_eq!(log.bytes_out, Some(upstream_body.to_string().len() as i64));
}

#[tokio::test]
async fn non_streaming_failures_use_the_error_taxonomy() {
    let stub = Stub::spawn(vec![Scenario::Status {
        code: 500,
        headers: Vec::new(),
        body: "{}".to_string(),
    }])
    .await;
    let s = seeded().await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", false)),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_GATEWAY);
    assert_eq!(response.body["error"]["code"], "upstream_error");
    assert!(response.body["error"]["request_id"].is_string());
    assert_eq!(
        stub.request_count(),
        1,
        "a single candidate failure is not retried"
    );

    let row = &usage_rows(&s.app).await[0];
    assert_eq!(row.error_class.as_deref(), Some("upstream_error"));
    assert_eq!(row.status, Some(502));

    // The origin error's provider status is durable on the request row,
    // together with the credential that produced it (D64).
    let log = &log_rows(&s.app).await[0];
    assert_eq!(log.error_class.as_deref(), Some("upstream_error"));
    assert!(log.credential_id.is_some());
    assert_eq!(log.upstream_status, Some(500));
    assert_eq!(log.provider_error_code, None);
}

// -----------------------------------------------------------------------
// Deep-review regressions (2026-11-16)
// -----------------------------------------------------------------------

#[tokio::test]
async fn duplicate_client_request_ids_settle_two_independent_ledger_pairs() {
    // Review B1: a client-chosen `x-request-id` used to be the ledger key;
    // a duplicate made the second settlement roll back — zero rows for a
    // full 200. Both requests must settle their own pair now.
    let stub = Stub::spawn(vec![
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(1, 2)),
        },
        Scenario::Stream {
            events: vec![event(1)],
            usage: Some(usage_json(3, 4)),
        },
    ])
    .await;
    let s = seeded().await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let mut first = chat_request(&s.cookie, chat_body("m", true));
    first
        .headers_mut()
        .insert("x-request-id", "shared-echo".parse().expect("header"));
    let mut second = chat_request(&s.cookie, chat_body("m", true));
    second
        .headers_mut()
        .insert("x-request-id", "shared-echo".parse().expect("header"));

    let (status, first_headers, first_body) = send_streaming(s.app.router(), first).await;
    assert_eq!(status, StatusCode::OK);
    body_text(first_body).await;
    let (status, second_headers, second_body) = send_streaming(s.app.router(), second).await;
    assert_eq!(status, StatusCode::OK);
    body_text(second_body).await;

    let logs = log_rows(&s.app).await;
    assert_eq!(logs.len(), 2, "no rollback: both requests settle a log row");
    assert_ne!(
        logs[0].request_id, logs[1].request_id,
        "the ledger key is server-generated, never the client's echo"
    );
    for log in &logs {
        assert_eq!(
            log.client_request_id.as_deref(),
            Some("shared-echo"),
            "the echo is preserved for the ledger"
        );
    }
    let usage = usage_rows(&s.app).await;
    assert_eq!(usage.len(), 2, "exactly one usage row per request");
    assert_eq!(usage[0].request_id, logs[0].request_id);
    assert_eq!(usage[1].request_id, logs[1].request_id);

    // Clients see the server id (response header), never their echo.
    let server_id = |headers: &axum::http::HeaderMap| {
        headers
            .get("x-request-id")
            .map(|value| value.to_str().expect("ascii").to_string())
            .expect("response x-request-id")
    };
    assert_ne!(server_id(&first_headers), "shared-echo");
    assert_eq!(server_id(&first_headers), logs[0].request_id);
    assert_eq!(server_id(&second_headers), logs[1].request_id);
}

#[tokio::test]
async fn a_connect_timeout_attempt_books_no_token_estimate() {
    // Review M3: pre-send failures (decrypt errors, connect timeouts)
    // must book NULL tokens, not a fabricated estimate. The stub is a
    // black-hole address, so the connect never completes.
    let s = seeded_with(|config| {
        config.timeout_first_byte = Duration::from_millis(300);
    })
    .await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", "http://10.255.255.1:81", None).await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let started = Instant::now();
    let response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "must not hang: {:?}",
        started.elapsed()
    );
    assert_ne!(response.status, StatusCode::OK);

    let rows = usage_rows(&s.app).await;
    assert_eq!(rows.len(), 1, "the failure is still settled");
    assert!(rows[0].error_class.is_some());
    assert!(
        rows[0].input_tokens.is_none() && rows[0].output_tokens.is_none(),
        "nothing was sent upstream, so nothing may be estimated: {:?}",
        rows[0]
    );
    assert_eq!(rows[0].tokens_estimated, 0);
}

#[tokio::test]
async fn a_stalled_reader_cannot_pin_the_runner_past_the_total_budget() {
    // Review m1: `tx.send` must race the total deadline. The test reads
    // one chunk and then stops consuming (without disconnecting): the
    // runner's channel fills and its sends block until the deadline ends
    // the request and settles the rows.
    let stub = Stub::spawn(vec![Scenario::Drip {
        interval: Duration::from_millis(10),
        chunk: format!("data: {}\n\n", event(0)),
    }])
    .await;
    let s = seeded_with(|config| {
        config.timeout_total = Duration::from_millis(400);
    })
    .await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let (_, _, response_body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    let mut stream = response_body.into_data_stream();
    assert!(stream.next().await.is_some(), "first chunk arrives");
    // Stop reading here — the response body (and its cancel guard) stays
    // alive, so this is a stalled reader, not a disconnect.

    let started = Instant::now();
    let deadline = started + Duration::from_secs(2);
    loop {
        let rows = usage_rows(&s.app).await;
        if !rows.is_empty() {
            assert_eq!(rows[0].status, Some(200), "the stream was committed");
            assert_eq!(rows[0].error_class.as_deref(), Some("upstream_timeout"));
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the rows must settle at the total deadline: {rows:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(stream);
}

#[tokio::test]
async fn an_oversized_stream_line_ends_the_stream_in_band_without_failover() {
    // Review M2: a single line over the 1 MiB cap is an in-band
    // `upstream_stream_failed` error after the first byte; never failover.
    let huge = "x".repeat(sse::MAX_LINE_BYTES + 1);
    let stub = Stub::spawn(vec![
        Scenario::Stream {
            events: vec![event(0), huge],
            usage: None,
        },
        Scenario::Stream {
            events: vec![event(1)],
            usage: Some(usage_json(1, 1)),
        },
    ])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;

    let (status, _, response_body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the first event committed the stream"
    );
    let text = body_text(response_body).await;
    assert!(text.contains("c0"), "{text}");
    assert!(
        text.contains("\"code\":\"upstream_stream_failed\""),
        "{text}"
    );
    assert!(text.contains("data: [DONE]"), "{text}");
    assert_eq!(
        stub.request_count(),
        1,
        "line-cap overflow never fails over"
    );

    let row = &usage_rows(&s.app).await[0];
    assert_eq!(row.error_class.as_deref(), Some("upstream_stream_failed"));
    assert_eq!(row.status, Some(200));
}

#[tokio::test]
async fn malformed_first_chunk_fails_over_before_forwarding() {
    // Review m6: a protocol error in the very first chunk is still before
    // the first byte, so the next candidate is tried.
    let stub = Stub::spawn(vec![
        Scenario::Malformed { after: 0 },
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(1, 1)),
        },
    ])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let off1 = offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;

    let (status, _, response_body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = body_text(response_body).await;
    assert!(text.contains("c0"), "{text}");
    assert!(text.contains("data: [DONE]"), "{text}");
    assert_eq!(stub.request_count(), 2, "the first chunk failed over");

    let log = &log_rows(&s.app).await[0];
    let decision = decision_of(log);
    assert_eq!(decision["candidates"][0]["id"], off1);
    assert_eq!(decision["candidates"][0]["outcome"], "failed");
    assert_eq!(
        decision["candidates"][0]["error_class"],
        "upstream_stream_failed"
    );
    assert_eq!(decision["candidates"][1]["outcome"], "chosen");
}

#[tokio::test]
async fn empty_upstream_body_fails_over() {
    // Review m6: a 200 with an empty body is a stream failure before the
    // first byte, so the next candidate is tried.
    let stub = Stub::spawn(vec![
        Scenario::Json {
            body: String::new(),
        },
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(1, 1)),
        },
    ])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;

    let (status, _, response_body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = body_text(response_body).await;
    assert!(text.contains("c0"), "{text}");
    assert_eq!(
        stub.request_count(),
        2,
        "an empty body fails over before the first byte"
    );
    let decision = decision_of(&log_rows(&s.app).await[0]);
    assert_eq!(decision["candidates"][0]["outcome"], "failed");
    assert_eq!(decision["candidates"][1]["outcome"], "chosen");
}

#[tokio::test]
async fn the_total_budget_spans_both_attempts() {
    // Review m6: the total deadline is absolute across failover attempts.
    // Attempt 1 burns 250ms and fails; attempt 2 must hit the shared
    // deadline at ~400ms, not restart a fresh first-byte budget.
    let stub = Stub::spawn(vec![
        Scenario::SlowStart {
            delay: Duration::from_millis(250),
            then: Box::new(Scenario::Status {
                code: 500,
                headers: Vec::new(),
                body: "{}".to_string(),
            }),
        },
        Scenario::SlowStart {
            delay: Duration::from_secs(10),
            then: Box::new(Scenario::Stream {
                events: vec![],
                usage: None,
            }),
        },
    ])
    .await;
    let s = seeded_with(|config| {
        config.timeout_total = Duration::from_millis(400);
        config.timeout_first_byte = Duration::from_secs(30);
    })
    .await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;

    let started = Instant::now();
    let response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(350) && elapsed < Duration::from_secs(2),
        "the shared deadline bounds both attempts: {elapsed:?}"
    );
    assert_eq!(response.status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(response.body["error"]["code"], "upstream_timeout");
    assert_eq!(
        stub.request_count(),
        2,
        "attempt 2 was made, then timed out"
    );
}

#[tokio::test]
async fn buffered_cap_overflow_is_terminal_and_exact() {
    // Review m5/m6: one over-cap buffered response must not fail over (the
    // next candidate could buffer 32 MiB again) and the buffer must not
    // overshoot the cap by a chunk.
    let oversized = json!({"data": "x".repeat(MAX_BUFFERED_RESPONSE + 1)}).to_string();
    assert!(oversized.len() > MAX_BUFFERED_RESPONSE);
    let stub = Stub::spawn(vec![
        Scenario::Json { body: oversized },
        Scenario::Json {
            body: "{}".to_string(),
        },
    ])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;

    let response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", false)),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_GATEWAY);
    assert_eq!(response.body["error"]["code"], "upstream_stream_failed");
    assert_eq!(
        stub.request_count(),
        1,
        "the cap is terminal: no second 32 MiB buffer on another candidate"
    );
    let decision = decision_of(&log_rows(&s.app).await[0]);
    assert_eq!(decision["candidates"][0]["outcome"], "failed");
    assert_eq!(
        decision["candidates"][0]["error_class"],
        "upstream_stream_failed"
    );
    assert_eq!(decision["candidates"][1]["outcome"], "not_tried");
}

// M4: money, keys, and access on the data plane
// -----------------------------------------------------------------------

/// A non-streaming completion carrying `usage`, for the money tests.
pub(crate) fn completion(usage: serde_json::Value) -> Scenario {
    Scenario::Json {
        body: json!({
            "id": "cmpl-1",
            "object": "chat.completion",
            "model": "test-model",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop",
            }],
            "usage": usage,
        })
        .to_string(),
    }
}

/// One priced, budget-capped scenario: `used + open + estimate > limit`
/// rejects the second request with `402 budget_exceeded` and the report
/// shows the spend of the first.
#[tokio::test]
async fn budget_exhaustion_returns_402_and_the_report_shows_the_spend() {
    // A provider-reported cost far above the real spend must not reach the
    // budget: only the computed actual does.
    let mut usage = usage_json(11, 7);
    usage["cost"] = json!(999.0);
    let stub = Stub::spawn(vec![completion(usage)]).await;
    let s = seeded().await;
    let (provider_id, _credential_id) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, Some(128)).await;
    let offering_id = offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    catalog::set_manual_price(
        &s.app.state.pool,
        &actor,
        &offering_id,
        &PriceInput {
            input_per_m: Some(2.5),
            output_per_m: Some(10.0),
            cache_read_per_m: None,
            cache_write_per_m: None,
            reasoning_per_m: None,
            request_fee: None,
            currency: None,
        },
    )
    .await
    .expect("price");
    // The reservation estimate of one request is 42 output tokens at
    // 10/M = 0.00042 USD; the actual settles at 11*2.5/M + 7*10/M.
    crate::money::set_budget(
        &s.app.state.pool,
        &actor,
        s.app.state.config.tz,
        &s.uid,
        crate::money::Period::Total,
        0.0005,
    )
    .await
    .expect("budget");

    let body = chat_body("m", false);
    let first = send(s.app.router(), chat_request(&s.cookie, body.clone())).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);

    let second = send(s.app.router(), chat_request(&s.cookie, body)).await;
    assert_eq!(
        second.status,
        StatusCode::PAYMENT_REQUIRED,
        "{}",
        second.body
    );
    assert_eq!(second.body["error"]["code"], "budget_exceeded");

    // The ledger books the actual cost of the successful request only.
    let usage = usage_rows(&s.app).await;
    assert_eq!(usage.len(), 2);
    let actual = 11.0 * 2.5 / 1_000_000.0 + 7.0 * 10.0 / 1_000_000.0;
    assert!((usage[0].cost_usd.expect("priced cost") - actual).abs() < 1e-12);
    assert_eq!(
        usage[0].reported_cost_usd,
        Some(999.0),
        "the provider's own cost is stored separately"
    );
    assert_eq!(usage[1].cost_usd, Some(0.0), "a 402 consumes nothing");
    assert_eq!(usage[1].status, Some(402));

    // The refusal never reached an upstream, so its durable row carries
    // none of the target identity or origin-error fields (D64).
    let logs = log_rows(&s.app).await;
    assert_eq!(logs.len(), 2);
    assert_eq!(logs[1].status, Some(402));
    assert!(logs[1].credential_id.is_none());
    assert!(logs[1].upstream_status.is_none());
    assert!(logs[1].provider_error_code.is_none());

    let (used,): (f64,) = sqlx::query_as("SELECT used_usd FROM budgets WHERE user_id = ?")
        .bind(&s.uid)
        .fetch_one(&s.app.state.pool)
        .await
        .expect("budget row");
    assert!(
        (used - actual).abs() < 1e-12,
        "used_usd books the actual: {used}"
    );

    // The rollup also keeps the computed spend and the priced/refused split;
    // the 999.0 reported cost is not part of the spend.
    let (priced, unpriced, partial, refused, daily_cost): (i64, i64, i64, i64, f64) =
        sqlx::query_as(
            "SELECT COALESCE(SUM(priced_requests), 0), COALESCE(SUM(unpriced_requests), 0), \
                    COALESCE(SUM(partial_requests), 0), COALESCE(SUM(refused_requests), 0), \
                    COALESCE(SUM(cost_usd), 0.0) \
             FROM usage_daily WHERE user_id = ?",
        )
        .bind(&s.uid)
        .fetch_one(&s.app.state.pool)
        .await
        .expect("usage_daily row");
    assert_eq!((priced, unpriced, partial, refused), (1, 0, 0, 1));
    assert!((daily_cost - actual).abs() < 1e-12);

    // And the report shows the spend (acceptance curl sequence).
    let report = send(
        s.app.router(),
        api_request(Method::GET, "/api/usage/me", None, Some(&s.cookie), None),
    )
    .await;
    assert_eq!(report.status, StatusCode::OK, "{}", report.body);
    assert_eq!(report.body["totals"]["requests"], 2);
    assert!((report.body["totals"]["cost_usd"].as_f64().expect("cost") - actual).abs() < 1e-12);
}

/// Per-model token caps stop the second request with `429
/// token_cap_exceeded`.
#[tokio::test]
async fn token_cap_exhaustion_returns_429() {
    let stub = Stub::spawn(vec![completion(usage_json(11, 7))]).await;
    let s = seeded().await;
    let (provider_id, _credential_id) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, Some(128)).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    // One request reserves 42 tokens and settles 18; the cap fits one
    // request but not two.
    crate::money::set_token_cap(
        &s.app.state.pool,
        &actor,
        s.app.state.config.tz,
        &s.uid,
        &model_id,
        crate::money::Period::Total,
        50,
    )
    .await
    .expect("cap");

    let body = chat_body("m", false);
    let first = send(s.app.router(), chat_request(&s.cookie, body.clone())).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);

    let second = send(s.app.router(), chat_request(&s.cookie, body)).await;
    assert_eq!(
        second.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        second.body
    );
    assert_eq!(second.body["error"]["code"], "token_cap_exceeded");

    let (used,): (i64,) = sqlx::query_as("SELECT used_tokens FROM token_caps WHERE user_id = ?")
        .bind(&s.uid)
        .fetch_one(&s.app.state.pool)
        .await
        .expect("cap row");
    assert_eq!(used, 18);
}

/// A request that never reached the upstream releases its reservation and
/// books nothing: no permanent lockout.
#[tokio::test]
async fn failed_requests_release_the_reservation() {
    let stub = Stub::spawn(vec![Scenario::Status {
        code: 401,
        headers: vec![],
        body: "{}".to_string(),
    }])
    .await;
    let s = seeded().await;
    let (provider_id, _credential_id) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, Some(128)).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    // The budget fits exactly one reservation: a leaked one would lock
    // the account out for good.
    crate::money::set_budget(
        &s.app.state.pool,
        &actor,
        s.app.state.config.tz,
        &s.uid,
        crate::money::Period::Total,
        0.001,
    )
    .await
    .expect("budget");

    let failed = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", false)),
    )
    .await;
    assert_eq!(failed.status, StatusCode::BAD_GATEWAY, "{}", failed.body);

    let (status,): (String,) = sqlx::query_as("SELECT status FROM reservations")
        .fetch_one(&s.app.state.pool)
        .await
        .expect("reservation row");
    assert_eq!(
        status, "released",
        "nothing was consumed: the estimate frees"
    );
    let (used,): (f64,) = sqlx::query_as("SELECT used_usd FROM budgets WHERE user_id = ?")
        .bind(&s.uid)
        .fetch_one(&s.app.state.pool)
        .await
        .expect("budget row");
    assert_eq!(used, 0.0);

    // The headroom is available for the next request.
    let retry = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", false)),
    )
    .await;
    assert_eq!(
        retry.status,
        StatusCode::BAD_GATEWAY,
        "still failing upstream"
    );
    let open: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM reservations WHERE status = 'open'")
        .fetch_one(&s.app.state.pool)
        .await
        .expect("count");
    assert_eq!(open, 0, "no reservation outlives its request");
}

/// An API key authenticates `/v1`, is booked into the ledger, and its
/// per-key RPM/TPM buckets answer `429` with `Retry-After`.
#[tokio::test]
async fn api_key_requests_book_the_key_and_rate_limits_trip() {
    let stub = Stub::spawn(vec![
        completion(usage_json(11, 7)),
        completion(usage_json(11, 7)),
    ])
    .await;
    let s = seeded().await;
    let (provider_id, _credential_id) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, Some(128)).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let owner = s
        .app
        .create_user("owner@example.test", Role::User, true)
        .await;
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    // A one-request-per-minute key for its owner, with the user and key
    // both granted the model.
    let created = crate::api_keys::create_key(
        &s.app.state.pool,
        &actor,
        &owner,
        &crate::api_keys::ApiKeyInput {
            name: "sdk".to_string(),
            expires_at: None,
            scopes: None,
            rate_limit_rpm: Some(1),
            rate_limit_tpm: Some(100_000),
        },
    )
    .await
    .expect("key");
    for subject_type in ["user", "api_key"] {
        let subject_id = match subject_type {
            "user" => owner.clone(),
            _ => created.view.id.clone(),
        };
        for (resource_type, resource_id) in
            [("model", model_id.clone()), ("credential", "*".to_string())]
        {
            crate::access::create_grant(
                &s.app.state.pool,
                &actor,
                &crate::access::GrantInput {
                    subject_type: subject_type.to_string(),
                    subject_id: subject_id.clone(),
                    resource_type: resource_type.to_string(),
                    resource_id,
                    mode: "allow".to_string(),
                },
            )
            .await
            .expect("grant");
        }
    }

    let bearer = |key: &str, body: serde_json::Value| {
        axum::http::Request::builder()
            .method(Method::POST)
            .uri("/v1/chat/completions")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::from(body.to_string()))
            .expect("request")
    };

    let first = send(s.app.router(), bearer(&created.key, chat_body("m", false))).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);

    // The ledger knows which key spent the tokens.
    let (api_key_id,): (Option<String>,) =
        sqlx::query_as("SELECT api_key_id FROM usage_events ORDER BY id LIMIT 1")
            .fetch_one(&s.app.state.pool)
            .await
            .expect("usage row");
    assert_eq!(api_key_id.as_deref(), Some(created.view.id.as_str()));
    let last_used: Option<String> =
        sqlx::query_scalar("SELECT last_used_at FROM api_keys WHERE id = ?")
            .bind(&created.view.id)
            .fetch_one(&s.app.state.pool)
            .await
            .expect("key row");
    assert!(last_used.is_some(), "last_used_at is stamped on use");

    // The second request within the minute trips the RPM bucket.
    let second = send(s.app.router(), bearer(&created.key, chat_body("m", false))).await;
    assert_eq!(
        second.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        second.body
    );
    assert_eq!(second.body["error"]["code"], "rate_limited");
    assert!(
        second.headers.get(header::RETRY_AFTER).is_some(),
        "the 429 carries Retry-After"
    );

    // A TPM limit smaller than one request's estimate refuses outright.
    let chatty = crate::api_keys::create_key(
        &s.app.state.pool,
        &actor,
        &owner,
        &crate::api_keys::ApiKeyInput {
            name: "chatty".to_string(),
            expires_at: None,
            scopes: None,
            rate_limit_rpm: Some(100),
            rate_limit_tpm: Some(5),
        },
    )
    .await
    .expect("key");
    for (resource_type, resource_id) in
        [("model", model_id.clone()), ("credential", "*".to_string())]
    {
        crate::access::create_grant(
            &s.app.state.pool,
            &actor,
            &crate::access::GrantInput {
                subject_type: "api_key".to_string(),
                subject_id: chatty.view.id.clone(),
                resource_type: resource_type.to_string(),
                resource_id,
                mode: "allow".to_string(),
            },
        )
        .await
        .expect("grant");
    }
    let over = send(s.app.router(), bearer(&chatty.key, chat_body("m", false))).await;
    assert_eq!(over.status, StatusCode::TOO_MANY_REQUESTS, "{}", over.body);
    assert_eq!(over.body["error"]["code"], "rate_limited");
}

/// The grant matrix on the data plane: default deny for users, a key
/// without grants inheriting its owner (D59), explicit key scopes
/// intersecting, and deny beating allow.
#[tokio::test]
async fn grants_gate_the_data_plane_with_deny_precedence() {
    let stub = Stub::spawn(vec![
        completion(usage_json(11, 7)),
        completion(usage_json(11, 7)),
    ])
    .await;
    let s = seeded().await;
    let (provider_id, credential_id) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, Some(128)).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let owner = s
        .app
        .create_user("owner@example.test", Role::User, true)
        .await;
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    let created = crate::api_keys::create_key(
        &s.app.state.pool,
        &actor,
        &owner,
        &crate::api_keys::ApiKeyInput {
            name: "sdk".to_string(),
            expires_at: None,
            scopes: None,
            rate_limit_rpm: None,
            rate_limit_tpm: None,
        },
    )
    .await
    .expect("key");

    let bearer = |key: &str, body: serde_json::Value| {
        axum::http::Request::builder()
            .method(Method::POST)
            .uri("/v1/chat/completions")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::from(body.to_string()))
            .expect("request")
    };
    let listing = |key: &str| {
        axum::http::Request::builder()
            .method(Method::GET)
            .uri("/v1/models")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::empty())
            .expect("request")
    };

    // No grants at all: denied, and the listing is empty.
    let denied = send(s.app.router(), bearer(&created.key, chat_body("m", false))).await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN, "{}", denied.body);
    assert_eq!(denied.body["error"]["code"], "access_denied");
    let empty = send(s.app.router(), listing(&created.key)).await;
    assert_eq!(empty.status, StatusCode::OK);
    assert_eq!(empty.body["data"].as_array().expect("data").len(), 0);

    // Granting the account is enough: a key with no grants of its own
    // inherits its owner's access (D59).
    crate::access::create_grant(
        &s.app.state.pool,
        &actor,
        &crate::access::GrantInput {
            subject_type: "user".to_string(),
            subject_id: owner.clone(),
            resource_type: "model".to_string(),
            resource_id: model_id.clone(),
            mode: "allow".to_string(),
        },
    )
    .await
    .expect("user grant");
    // The model and the credential axes both allow; `*` covers every
    // credential, present and future.
    crate::access::create_grant(
        &s.app.state.pool,
        &actor,
        &crate::access::GrantInput {
            subject_type: "user".to_string(),
            subject_id: owner.clone(),
            resource_type: "credential".to_string(),
            resource_id: "*".to_string(),
            mode: "allow".to_string(),
        },
    )
    .await
    .expect("user credential grant");
    let inherited = send(s.app.router(), bearer(&created.key, chat_body("m", false))).await;
    assert_eq!(inherited.status, StatusCode::OK, "{}", inherited.body);
    let visible = send(s.app.router(), listing(&created.key)).await;
    assert_eq!(visible.body["data"].as_array().expect("data").len(), 1);

    // An explicit key grant turns the key into a scope; owner and key both
    // allowing still passes.
    crate::access::create_grant(
        &s.app.state.pool,
        &actor,
        &crate::access::GrantInput {
            subject_type: "api_key".to_string(),
            subject_id: created.view.id.clone(),
            resource_type: "model".to_string(),
            resource_id: model_id.clone(),
            mode: "allow".to_string(),
        },
    )
    .await
    .expect("key grant");
    crate::access::create_grant(
        &s.app.state.pool,
        &actor,
        &crate::access::GrantInput {
            subject_type: "api_key".to_string(),
            subject_id: created.view.id.clone(),
            resource_type: "credential".to_string(),
            resource_id: "*".to_string(),
            mode: "allow".to_string(),
        },
    )
    .await
    .expect("key credential grant");
    let allowed = send(s.app.router(), bearer(&created.key, chat_body("m", false))).await;
    assert_eq!(allowed.status, StatusCode::OK, "{}", allowed.body);

    // A pair deny beats the model and credential allows.
    crate::access::create_grant(
        &s.app.state.pool,
        &actor,
        &crate::access::GrantInput {
            subject_type: "api_key".to_string(),
            subject_id: created.view.id.clone(),
            resource_type: "pair".to_string(),
            resource_id: format!(
                "{}{}{}",
                model_id,
                crate::access::PAIR_SEPARATOR,
                credential_id
            ),
            mode: "deny".to_string(),
        },
    )
    .await
    .expect("deny grant");
    let blocked = send(s.app.router(), bearer(&created.key, chat_body("m", false))).await;
    assert_eq!(blocked.status, StatusCode::FORBIDDEN, "{}", blocked.body);
    assert_eq!(blocked.body["error"]["code"], "access_denied");
    // The listing follows the same verdict: a model the request path
    // refuses through every credential is not advertised either.
    let hidden = send(s.app.router(), listing(&created.key)).await;
    assert_eq!(
        hidden.body["data"].as_array().expect("data").len(),
        0,
        "a denied credential hides the model: {}",
        hidden.body
    );
}

/// The three identifiers a caller can meet in the console all name the
/// same model, and a **model + credential** grant must show up in the
/// listing exactly as it works on the request path. Regression: the
/// listing evaluated grants without credentials, so this model answered
/// requests but was missing from `GET /v1/models`.
#[tokio::test]
async fn a_model_and_credential_grant_lists_models_and_all_identifiers_call_them() {
    let stub = Stub::spawn(vec![
        completion(usage_json(11, 7)),
        completion(usage_json(11, 7)),
        completion(usage_json(11, 7)),
    ])
    .await;
    let s = seeded().await;
    let (provider_id, credential_id) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, Some(128)).await;
    let offering_id = offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    combo(&s, "smart", "ordered", None, &[(&offering_id, None)]).await;
    let owner = s
        .app
        .create_user("owner@example.test", Role::User, true)
        .await;
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    let created = crate::api_keys::create_key(
        &s.app.state.pool,
        &actor,
        &owner,
        &crate::api_keys::ApiKeyInput {
            name: "sdk".to_string(),
            expires_at: None,
            scopes: None,
            rate_limit_rpm: None,
            rate_limit_tpm: None,
        },
    )
    .await
    .expect("key");
    // The model and the credential both allow; the pair is usable.
    for (resource_type, resource_id) in [
        ("model", model_id.clone()),
        ("credential", credential_id.clone()),
    ] {
        crate::access::create_grant(
            &s.app.state.pool,
            &actor,
            &crate::access::GrantInput {
                subject_type: "user".to_string(),
                subject_id: owner.clone(),
                resource_type: resource_type.to_string(),
                resource_id,
                mode: "allow".to_string(),
            },
        )
        .await
        .expect("grant");
    }

    let listing = send(
        s.app.router(),
        axum::http::Request::builder()
            .method(Method::GET)
            .uri("/v1/models")
            .header(
                axum::http::header::AUTHORIZATION,
                format!("Bearer {}", created.key),
            )
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(listing.status, StatusCode::OK, "{}", listing.body);
    let ids: Vec<&str> = listing.body["data"]
        .as_array()
        .expect("data")
        .iter()
        .filter_map(|entry| entry["id"].as_str())
        .collect();
    assert!(
        ids.contains(&"test-model"),
        "a model + credential grant is a usable model: {}",
        listing.body
    );
    assert!(
        ids.contains(&"combo:smart"),
        "a combo reached through the same grant is visible: {}",
        listing.body
    );
    assert_eq!(ids.len(), 2, "one entry per callable id: {}", listing.body);

    for requested in ["test-model", model_id.as_str(), "M"] {
        let response = send(
            s.app.router(),
            axum::http::Request::builder()
                .method(Method::POST)
                .uri("/v1/chat/completions")
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .header(
                    axum::http::header::AUTHORIZATION,
                    format!("Bearer {}", created.key),
                )
                .body(Body::from(chat_body(requested, false).to_string()))
                .expect("request"),
        )
        .await;
        assert_eq!(
            response.status,
            StatusCode::OK,
            "model id {requested:?} must resolve: {}",
            response.body
        );
    }
}

/// A deny on one credential must not take the provider's other credentials
/// with it: an offering is served by the first credential the caller may
/// use, so denying the router's first pick moves to the next allowed
/// credential instead of removing every offering on that provider (D9).
#[tokio::test]
async fn a_credential_deny_keeps_the_providers_other_offerings_usable() {
    let stub = Stub::spawn(vec![completion(usage_json(11, 7))]).await;
    let s = seeded().await;
    let (provider_id, primary) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let secondary = add_credential(&s.app, &s.uid, &provider_id, "secondary").await;
    // Inside one tier the router orders credentials by id, so the deny has
    // to target the smaller id to cover the router's first pick.
    let (denied, served) = match primary < secondary {
        true => (primary.clone(), secondary.clone()),
        false => (secondary.clone(), primary.clone()),
    };
    let model_id = model(&s.app, &s.uid, "m", None, Some(128)).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let owner = s
        .app
        .create_user("owner@example.test", Role::User, true)
        .await;
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    let created = crate::api_keys::create_key(
        &s.app.state.pool,
        &actor,
        &owner,
        &crate::api_keys::ApiKeyInput {
            name: "sdk".to_string(),
            expires_at: None,
            scopes: None,
            rate_limit_rpm: None,
            rate_limit_tpm: None,
        },
    )
    .await
    .expect("key");
    // The account may use the model through any credential of the
    // provider, except the one explicitly denied.
    for (resource_type, resource_id, mode) in [
        ("model", model_id.clone(), "allow"),
        ("credential", "*".to_string(), "allow"),
        ("credential", denied.clone(), "deny"),
    ] {
        crate::access::create_grant(
            &s.app.state.pool,
            &actor,
            &crate::access::GrantInput {
                subject_type: "user".to_string(),
                subject_id: owner.clone(),
                resource_type: resource_type.to_string(),
                resource_id,
                mode: mode.to_string(),
            },
        )
        .await
        .expect("grant");
    }

    let response = send(
        s.app.router(),
        axum::http::Request::builder()
            .method(Method::POST)
            .uri("/v1/chat/completions")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .header(
                axum::http::header::AUTHORIZATION,
                format!("Bearer {}", created.key),
            )
            .body(Body::from(chat_body("m", false).to_string()))
            .expect("request"),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    let log = log_rows(&s.app).await.pop().expect("log row");
    assert_eq!(
        log.credential_id.as_deref(),
        Some(served.as_str()),
        "the denied credential is skipped, not the whole provider"
    );
}

/// The reservation is settled with the cost of the *chosen* offering and
/// partial prices flag the row `priced = 0` instead of pretending 0.
#[tokio::test]
async fn settlement_costs_the_chosen_offering_and_flags_partial_prices() {
    let stub = Stub::spawn(vec![
        completion(usage_json(1_000_000, 1_000_000)),
        completion(usage_json(1_000_000, 1_000_000)),
    ])
    .await;
    let s = seeded().await;
    let (provider_id, _credential_id) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, Some(128)).await;
    let offering_id = offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    // Only the input price is known: output contributes 0 and the row is
    // flagged incomplete (`priced = 0`).
    catalog::set_manual_price(
        &s.app.state.pool,
        &actor,
        &offering_id,
        &PriceInput {
            input_per_m: Some(2.0),
            output_per_m: None,
            cache_read_per_m: None,
            cache_write_per_m: None,
            reasoning_per_m: None,
            request_fee: None,
            currency: None,
        },
    )
    .await
    .expect("price");

    let response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", false)),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);

    let (cost, priced): (Option<f64>, i64) =
        sqlx::query_as("SELECT cost_usd, priced FROM usage_events")
            .fetch_one(&s.app.state.pool)
            .await
            .expect("usage row");
    assert_eq!(
        cost,
        Some(2.0),
        "1M input at 2/M; unpriced output contributes 0"
    );
    assert_eq!(priced, 0, "a used component without price is flagged");

    // With no price row at all the cost stays NULL: unpriced, never 0.
    let unpriced_app = seeded().await;
    let (provider_id, _credential_id) = provider_with_credential(
        &unpriced_app.app,
        &unpriced_app.uid,
        "p2",
        &stub.base_url,
        None,
    )
    .await;
    let model_id = model(&unpriced_app.app, &unpriced_app.uid, "m2", None, Some(128)).await;
    offering(
        &unpriced_app.app,
        &unpriced_app.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let response = send(
        unpriced_app.app.router(),
        chat_request(&unpriced_app.cookie, chat_body("m2", false)),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    let (cost, priced): (Option<f64>, i64) =
        sqlx::query_as("SELECT cost_usd, priced FROM usage_events")
            .fetch_one(&unpriced_app.app.state.pool)
            .await
            .expect("usage row");
    assert_eq!(cost, None, "unpriced rows stay NULL");
    assert_eq!(priced, 0);
}

/// A pre-send refusal settles a `refused = 1` row and the reports count
/// it in `refused_requests`, never in `priced_requests` (M4 UI-alignment
/// finding 1) — through `settle()` and through a full rollup rebuild.
#[tokio::test]
async fn refused_requests_get_their_own_counter_through_settle_and_rebuild() {
    /// The counter split one report must show, however it was derived.
    async fn assert_counters(pool: &sqlx::SqlitePool) {
        let (requests, refused, priced, unpriced, partial): (i64, i64, i64, i64, i64) =
            sqlx::query_as(
                "SELECT SUM(requests), SUM(refused_requests), SUM(priced_requests), \
                            SUM(unpriced_requests), SUM(partial_requests) FROM usage_daily",
            )
            .fetch_one(pool)
            .await
            .expect("counters");
        assert_eq!(requests, 2, "requests counts every row");
        assert_eq!(refused, 1, "the refusal has its own counter");
        assert_eq!(priced, 1, "only the billable request was priced");
        assert_eq!(unpriced, 0);
        assert_eq!(partial, 0);
    }

    let stub = Stub::spawn(vec![completion(usage_json(11, 7))]).await;
    let s = seeded().await;
    let (provider_id, _credential_id) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, Some(128)).await;
    let offering_id = offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    catalog::set_manual_price(
        &s.app.state.pool,
        &actor,
        &offering_id,
        &PriceInput {
            input_per_m: Some(2.5),
            output_per_m: Some(10.0),
            cache_read_per_m: None,
            cache_write_per_m: None,
            reasoning_per_m: None,
            request_fee: None,
            currency: None,
        },
    )
    .await
    .expect("price");

    // One billable request...
    let ok = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", false)),
    )
    .await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);

    // ...and one refused before anything is sent: a non-admin account with
    // no grants may not use the only offering (403 access_denied). Its key
    // has no grants either, so it inherits the account's deny (D59).
    let denied_user = s
        .app
        .create_user("denied@example.test", Role::User, true)
        .await;
    let created = crate::api_keys::create_key(
        &s.app.state.pool,
        &actor,
        &denied_user,
        &crate::api_keys::ApiKeyInput {
            name: "denied".to_string(),
            expires_at: None,
            scopes: None,
            rate_limit_rpm: None,
            rate_limit_tpm: None,
        },
    )
    .await
    .expect("key");
    let bearer = |key: &str, body: serde_json::Value| {
        axum::http::Request::builder()
            .method(Method::POST)
            .uri("/v1/chat/completions")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::from(body.to_string()))
            .expect("request")
    };
    let refused = send(s.app.router(), bearer(&created.key, chat_body("m", false))).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    assert_eq!(refused.body["error"]["code"], "access_denied");

    // The refusal's ledger row booked nothing: NULL tokens, cost 0.0,
    // and the `refused` marker the rollup rebuild derives from.
    let rows = usage_rows(&s.app).await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].status, Some(403));
    assert!(rows[1].input_tokens.is_none() && rows[1].output_tokens.is_none());
    assert_eq!(rows[1].cost_usd, Some(0.0), "a refusal costs exactly 0");
    let refused_marker: i64 =
        sqlx::query_scalar("SELECT refused FROM usage_events WHERE status = 403")
            .fetch_one(&s.app.state.pool)
            .await
            .expect("refused marker");
    assert_eq!(refused_marker, 1);

    // The incremental settlement books the split...
    assert_counters(&s.app.state.pool).await;

    // ...and the rebuild derives the same split from `usage_events`.
    pareto_core::reports::rebuild_rollups(&s.app.state.pool, s.app.state.config.tz)
        .await
        .expect("rebuild");
    assert_counters(&s.app.state.pool).await;
}

/// A `402`-refused request must not burn its key's TPM quota (review
/// m6): the budget/cap checks run before the rate-limit charge, so the
/// next request keeps its full token budget.
#[tokio::test]
async fn budget_rejection_does_not_burn_tpm_quota() {
    let stub = Stub::spawn(vec![
        completion(usage_json(11, 7)),
        completion(usage_json(11, 7)),
    ])
    .await;
    let s = seeded().await;
    let (provider_id, _credential_id) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, Some(128)).await;
    let offering_id = offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    catalog::set_manual_price(
        &s.app.state.pool,
        &actor,
        &offering_id,
        &PriceInput {
            input_per_m: Some(2.5),
            output_per_m: Some(10.0),
            cache_read_per_m: None,
            cache_write_per_m: None,
            reasoning_per_m: None,
            request_fee: None,
            currency: None,
        },
    )
    .await
    .expect("price");
    let owner = s
        .app
        .create_user("owner@example.test", Role::User, true)
        .await;
    // 50 TPM fits exactly one 42-token request: if the 402'd request
    // burned quota, the retry below would answer `429 rate_limited`.
    let created = crate::api_keys::create_key(
        &s.app.state.pool,
        &actor,
        &owner,
        &crate::api_keys::ApiKeyInput {
            name: "sdk".to_string(),
            expires_at: None,
            scopes: None,
            rate_limit_rpm: Some(100),
            rate_limit_tpm: Some(50),
        },
    )
    .await
    .expect("key");
    for subject_type in ["user", "api_key"] {
        let subject_id = match subject_type {
            "user" => owner.clone(),
            _ => created.view.id.clone(),
        };
        for (resource_type, resource_id) in
            [("model", model_id.clone()), ("credential", "*".to_string())]
        {
            crate::access::create_grant(
                &s.app.state.pool,
                &actor,
                &crate::access::GrantInput {
                    subject_type: subject_type.to_string(),
                    subject_id: subject_id.clone(),
                    resource_type: resource_type.to_string(),
                    resource_id,
                    mode: "allow".to_string(),
                },
            )
            .await
            .expect("grant");
        }
    }
    let bearer = |key: &str, body: serde_json::Value| {
        axum::http::Request::builder()
            .method(Method::POST)
            .uri("/v1/chat/completions")
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::from(body.to_string()))
            .expect("request")
    };

    // One request reserves 0.00042 USD (42 output tokens at 10/M); this
    // budget fits none.
    crate::money::set_budget(
        &s.app.state.pool,
        &actor,
        s.app.state.config.tz,
        &owner,
        crate::money::Period::Total,
        0.0001,
    )
    .await
    .expect("budget");

    let refused = send(s.app.router(), bearer(&created.key, chat_body("m", false))).await;
    assert_eq!(
        refused.status,
        StatusCode::PAYMENT_REQUIRED,
        "{}",
        refused.body
    );
    assert_eq!(refused.body["error"]["code"], "budget_exceeded");
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM reservations")
        .fetch_one(&s.app.state.pool)
        .await
        .expect("reservations");
    assert_eq!(rows, 0, "the denial leaves no reservation behind");

    // With headroom again the next request must fit its 42-token TPM
    // charge — the 402'd request burned nothing.
    crate::money::set_budget(
        &s.app.state.pool,
        &actor,
        s.app.state.config.tz,
        &owner,
        crate::money::Period::Total,
        1.0,
    )
    .await
    .expect("budget");
    let retry = send(s.app.router(), bearer(&created.key, chat_body("m", false))).await;
    assert_eq!(
        retry.status,
        StatusCode::OK,
        "the budget rejection must not burn TPM quota: {}",
        retry.body
    );

    // A TPM refusal (now charged only after the money gate) still opens
    // and then releases its reservation through the rejection settlement.
    let over = send(s.app.router(), bearer(&created.key, chat_body("m", false))).await;
    assert_eq!(over.status, StatusCode::TOO_MANY_REQUESTS, "{}", over.body);
    assert_eq!(over.body["error"]["code"], "rate_limited");
    let (released, settled): (i64, i64) = sqlx::query_as(
        "SELECT SUM(status = 'released'), SUM(status = 'settled') FROM reservations",
    )
    .fetch_one(&s.app.state.pool)
    .await
    .expect("reservations");
    assert_eq!(released, 1, "the TPM refusal releases its reservation");
    assert_eq!(settled, 1, "the successful request settled its own");
}

/// Hostile upstream usage can never credit the ledger (review M2):
/// negative counts book 0 and absurd `i64::MAX` counts debit without
/// overflowing — `used_usd`/`used_tokens` stay non-negative and finite.
#[tokio::test]
async fn hostile_upstream_usage_never_credits_the_ledger() {
    let negative = json!({
        "prompt_tokens": -5000000,
        "completion_tokens": -1,
        "prompt_tokens_details": {"cached_tokens": -3, "cache_creation_tokens": -4},
        "completion_tokens_details": {"reasoning_tokens": -9},
    });
    let extreme = json!({
        "prompt_tokens": i64::MAX,
        "completion_tokens": i64::MAX,
        "completion_tokens_details": {"reasoning_tokens": i64::MAX},
    });
    let stub = Stub::spawn(vec![completion(negative), completion(extreme)]).await;
    let s = seeded().await;
    let (provider_id, _credential_id) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let model_id = model(&s.app, &s.uid, "m", None, Some(128)).await;
    let offering_id = offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    catalog::set_manual_price(
        &s.app.state.pool,
        &actor,
        &offering_id,
        &PriceInput {
            input_per_m: Some(2.5),
            output_per_m: Some(10.0),
            cache_read_per_m: None,
            cache_write_per_m: None,
            reasoning_per_m: None,
            request_fee: None,
            currency: None,
        },
    )
    .await
    .expect("price");
    crate::money::set_budget(
        &s.app.state.pool,
        &actor,
        s.app.state.config.tz,
        &s.uid,
        crate::money::Period::Total,
        1.0,
    )
    .await
    .expect("budget");
    crate::money::set_token_cap(
        &s.app.state.pool,
        &actor,
        s.app.state.config.tz,
        &s.uid,
        &model_id,
        crate::money::Period::Total,
        10_000,
    )
    .await
    .expect("cap");

    let first = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", false)),
    )
    .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    // Negative counts clamp to 0: the row is priced at 0 and the budget
    // is not credited.
    let zeroed: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM usage_events WHERE cost_usd = 0.0 AND input_tokens = 0",
    )
    .fetch_one(&s.app.state.pool)
    .await
    .expect("usage row");
    assert_eq!(zeroed, 1, "clamped counts book 0, never a credit");
    let used: f64 = sqlx::query_scalar("SELECT used_usd FROM budgets WHERE user_id = ?")
        .bind(&s.uid)
        .fetch_one(&s.app.state.pool)
        .await
        .expect("budget row");
    assert_eq!(used, 0.0, "negative usage cannot raise remaining budget");

    let second = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", false)),
    )
    .await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.body);
    let (used, tokens_used): (f64, i64) =
            sqlx::query_as("SELECT used_usd, used_tokens FROM budgets JOIN token_caps USING (user_id) WHERE budgets.user_id = ?")
                .bind(&s.uid)
                .fetch_one(&s.app.state.pool)
                .await
                .expect("money rows");
    assert!(
        used > 0.0 && used.is_finite(),
        "absurd counts debit without overflow: {used}"
    );
    assert!(tokens_used >= 0, "saturating sums stay non-negative");
}

/// Period straddling end-to-end (review M1): a slow request that started
/// at 23:59 settles after the tiny 00:00:01 request opened the new day —
/// its cost lands in the 23:59 day bucket (budget *and* rollup), and the
/// new day's bucket is unaffected by it.
#[tokio::test]
async fn period_straddling_requests_book_into_their_start_buckets() {
    let s = seeded().await;
    let (provider_id, _credential_id) =
        provider_with_credential(&s.app, &s.uid, "p1", "https://up.example/v1", None).await;
    let model_id = model(&s.app, &s.uid, "m", None, Some(128)).await;
    let offering_id = offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    catalog::set_manual_price(
        &s.app.state.pool,
        &actor,
        &offering_id,
        &PriceInput {
            input_per_m: Some(2.5),
            output_per_m: Some(10.0),
            cache_read_per_m: None,
            cache_write_per_m: None,
            reasoning_per_m: None,
            request_fee: None,
            currency: None,
        },
    )
    .await
    .expect("price");
    crate::money::set_budget(
        &s.app.state.pool,
        &actor,
        s.app.state.config.tz,
        &s.uid,
        crate::money::Period::Day,
        5.0,
    )
    .await
    .expect("budget");

    // Both requests reserved while their buckets were current.
    for request_id in ["slow", "tiny"] {
        crate::money::open_reservation(
            &s.app.state.pool,
            s.app.state.config.tz,
            &crate::money::ReservationInput {
                request_id: request_id.to_string(),
                user_id: s.uid.clone(),
                api_key_id: None,
                offering_id: offering_id.clone(),
                model_id: model_id.clone(),
                estimated_tokens: 10,
                estimated_usd: 0.1,
            },
        )
        .await
        .expect("reserve");
    }

    let settlement = |request_id: &str, started_at: &str, input_tokens: i64| Settlement {
        meta: RequestMeta {
            request_id: request_id.to_string(),
            client_request_id: None,
            subject_id: s.uid.clone(),
            api_key_id: None,
            session_hint: None,
            started_at: started_at.to_string(),
            method: "POST".to_string(),
            path: "/v1/chat/completions".to_string(),
        },
        requested_model: Some("m".to_string()),
        decision: Decision::default(),
        offering_id: Some(offering_id.clone()),
        model_id: Some(model_id.clone()),
        usage: Some(Usage {
            input_tokens: Some(input_tokens),
            output_tokens: Some(0),
            ..Usage::default()
        }),
        output_chars: 0,
        input_chars: 4,
        requested_effort: None,
        sent: true,
        status: 200,
        error_class: None,
        error_detail: None,
        started: Instant::now(),
        ttft_ms: None,
        bytes_out: 0,
        bytes_in: 0,
        has_request_body: true,
        prices: HashMap::new(),
    };

    // The tiny request settles first (at 00:00:02) and opens the new
    // day; the slow one (started 23:59) settles after midnight.
    settle(
        &s.app.state.engine,
        &settlement("tiny", "2020-01-06T00:00:01.000Z", 40_000),
    )
    .await;
    settle(
        &s.app.state.engine,
        &settlement("slow", "2020-01-05T23:59:00.000Z", 1_600_000),
    )
    .await;

    // The budget charges each cost to the bucket derived from started_at.
    let buckets: Vec<(String, f64)> = sqlx::query_as(
        "SELECT period_start, used_usd FROM budgets \
             WHERE user_id = ? AND period = 'day' ORDER BY period_start",
    )
    .bind(&s.uid)
    .fetch_all(&s.app.state.pool)
    .await
    .expect("bucket rows");
    let find = |bucket: &str| {
        buckets
            .iter()
            .find(|(start, _)| start == bucket)
            .map(|(_, used)| *used)
    };
    assert_eq!(
        find("2020-01-05T00:00:00.000Z"),
        Some(4.0),
        "the big cost is charged to the day of 23:59"
    );
    assert_eq!(
        find("2020-01-06T00:00:00.000Z"),
        Some(0.1),
        "the new day keeps only the tiny request"
    );

    // And the rollup day keys follow started_at, end to end through the
    // settlement's report write.
    let days: Vec<(String, f64)> =
        sqlx::query_as("SELECT day, cost_usd FROM usage_daily WHERE user_id = ? ORDER BY day")
            .bind(&s.uid)
            .fetch_all(&s.app.state.pool)
            .await
            .expect("rollup rows");
    assert_eq!(
        days,
        [
            ("2020-01-05".to_string(), 4.0),
            ("2020-01-06".to_string(), 0.1)
        ]
    );
}

/// Settlement reuses the price row resolved during candidate resolution
/// instead of reading `prices` a second time. The cost is identical to a
/// fresh read, and an offering missing from the carried set (a failover
/// outside resolution) still falls back to the database read.
#[tokio::test]
async fn settlement_reuses_the_routing_price_row_and_falls_back() {
    let s = seeded().await;
    let (provider_id, _credential_id) =
        provider_with_credential(&s.app, &s.uid, "p1", "https://up.example/v1", None).await;
    let model_id = model(&s.app, &s.uid, "m", None, Some(128)).await;
    let offering_id = offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    catalog::set_manual_price(
        &s.app.state.pool,
        &actor,
        &offering_id,
        &PriceInput {
            input_per_m: Some(1.0),
            output_per_m: Some(2.0),
            cache_read_per_m: None,
            cache_write_per_m: None,
            reasoning_per_m: None,
            request_fee: None,
            currency: None,
        },
    )
    .await
    .expect("price");
    let resolved = catalog::get_price(&s.app.state.pool, &offering_id)
        .await
        .expect("read price")
        .expect("priced");

    // An admin edit after routing must not change what this request is
    // charged: settlement uses the row it already resolved.
    catalog::set_manual_price(
        &s.app.state.pool,
        &actor,
        &offering_id,
        &PriceInput {
            input_per_m: Some(100.0),
            output_per_m: Some(200.0),
            cache_read_per_m: None,
            cache_write_per_m: None,
            reasoning_per_m: None,
            request_fee: None,
            currency: None,
        },
    )
    .await
    .expect("new price");

    let usage = Usage {
        input_tokens: Some(1_000_000),
        output_tokens: Some(1_000_000),
        ..Usage::default()
    };
    let settlement =
        |request_id: &str, prices: HashMap<String, Option<catalog::PriceRow>>| Settlement {
            meta: RequestMeta {
                request_id: request_id.to_string(),
                client_request_id: None,
                subject_id: s.uid.clone(),
                api_key_id: None,
                session_hint: None,
                started_at: "2026-01-01T00:00:01.000Z".to_string(),
                method: "POST".to_string(),
                path: "/v1/chat/completions".to_string(),
            },
            requested_model: Some("m".to_string()),
            decision: Decision::default(),
            offering_id: Some(offering_id.clone()),
            model_id: Some(model_id.clone()),
            usage: Some(usage.clone()),
            output_chars: 0,
            input_chars: 4,
            requested_effort: None,
            sent: true,
            status: 200,
            error_class: None,
            error_detail: None,
            started: Instant::now(),
            ttft_ms: None,
            bytes_out: 0,
            bytes_in: 0,
            has_request_body: true,
            prices,
        };

    let carried = HashMap::from([(offering_id.clone(), Some(resolved))]);
    settle(&s.app.state.engine, &settlement("carried-price", carried)).await;
    let carried_cost: Option<f64> =
        sqlx::query_scalar("SELECT cost_usd FROM usage_events WHERE request_id = ?")
            .bind("carried-price")
            .fetch_one(&s.app.state.pool)
            .await
            .expect("usage row");
    assert_eq!(
        carried_cost,
        Some(3.0),
        "1M input at $1/M + 1M output at $2/M from the routing row"
    );

    // No carried row: the database fallback reads the current price.
    settle(
        &s.app.state.engine,
        &settlement("fallback-price", HashMap::new()),
    )
    .await;
    let fallback_cost: Option<f64> =
        sqlx::query_scalar("SELECT cost_usd FROM usage_events WHERE request_id = ?")
            .bind("fallback-price")
            .fetch_one(&s.app.state.pool)
            .await
            .expect("usage row");
    assert_eq!(
        fallback_cost,
        Some(300.0),
        "the fallback read sees the current $100/$200 row"
    );
}

// -----------------------------------------------------------------------
// M5: combo models and the circuit breaker
// -----------------------------------------------------------------------
/// Creates a combo and returns its id.
pub(crate) async fn combo(
    s: &Seeded,
    name: &str,
    strategy: &str,
    weights: Option<serde_json::Value>,
    members: &[(&str, Option<f64>)],
) -> String {
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    pareto_core::combos::create(
        &s.app.state.pool,
        &actor,
        &pareto_core::combos::ComboInput {
            name: name.to_string(),
            strategy: strategy.to_string(),
            weights,
            members: members
                .iter()
                .map(|(offering_id, weight)| pareto_core::combos::MemberInput {
                    offering_id: (*offering_id).to_string(),
                    weight: *weight,
                })
                .collect(),
            enabled: None,
            pool: None,
            min_quality: None,
            max_mix_price_per_m: None,
            require_reasoning: None,
            required_efforts: None,
            min_context_length: None,
            default_effort: None,
            price_class: None,
            mix_profile: None,
            stickiness: None,
            sort: None,
            sort_2: None,
            sort_3: None,
            provider_selection: None,
        },
    )
    .await
    .expect("combo")
    .id
}

#[tokio::test]
async fn combo_ordered_fails_over_to_the_next_member_on_a_401() {
    // The member list is the operator's explicit fallback chain (M5):
    // a 401 on member 1 advances to member 2 — unlike a plain model,
    // where auth failures are never retried.
    let stub = Stub::spawn(vec![
        Scenario::Status {
            code: 401,
            headers: Vec::new(),
            body: "{}".to_string(),
        },
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(3, 4)),
        },
    ])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, cred1) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let off1 = offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let off2 = offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;
    combo(
        &s,
        "test",
        "ordered",
        None,
        &[(off1.as_str(), None), (off2.as_str(), None)],
    )
    .await;

    let (status, _, response_body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("combo:test", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = body_text(response_body).await;
    assert!(text.contains("c0"), "{text}");
    assert_eq!(
        stub.request_count(),
        2,
        "the fallback chain advances past the 401"
    );

    let log = &log_rows(&s.app).await[0];
    assert_eq!(log.requested_model.as_deref(), Some("combo:test"));
    assert_eq!(log.resolved_offering_id.as_deref(), Some(off2.as_str()));
    let decision = decision_of(log);
    assert_eq!(decision["routing"]["strategy"], "ordered");
    assert_eq!(decision["routing"]["combo"], "test");
    assert_eq!(decision["candidates"][0]["id"], off1);
    assert_eq!(decision["candidates"][0]["outcome"], "failed");
    assert_eq!(decision["candidates"][0]["error_class"], "upstream_auth");
    assert_eq!(decision["candidates"][1]["outcome"], "chosen");
    assert_eq!(decision["chosen_offering_id"], off2);
    let explanation = decision["candidates"][0]["explanation"]
        .as_str()
        .expect("explanation");
    assert!(explanation.contains("upstream_auth"), "{explanation}");
    // The broken credential is cooled down (M3) and one failure counts
    // toward the pair's breaker (M5).
    assert!(cooldown_of(&s.app, &cred1).await.is_some());
}

#[tokio::test]
async fn combo_round_robin_alternates_between_members_across_requests() {
    let stub = Stub::spawn(vec![
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(1, 1)),
        },
        Scenario::Stream {
            events: vec![event(1)],
            usage: Some(usage_json(1, 1)),
        },
    ])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let off1 = offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "rr-a",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let off2 = offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "rr-b",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;
    combo(
        &s,
        "rr",
        "round_robin",
        None,
        &[(off1.as_str(), None), (off2.as_str(), None)],
    )
    .await;

    for _ in 0..2 {
        let (status, _, response_body) = send_streaming(
            s.app.router(),
            chat_request(&s.cookie, chat_body("combo:rr", true)),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        body_text(response_body).await;
    }

    let requests = stub.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].body["model"], "rr-a");
    assert_eq!(
        requests[1].body["model"], "rr-b",
        "the rotation is stable and persisted across requests"
    );
    let logs = log_rows(&s.app).await;
    assert_eq!(decision_of(&logs[0])["routing"]["rr_cursor"], 1);
    assert_eq!(decision_of(&logs[1])["routing"]["rr_cursor"], 2);
    assert_eq!(decision_of(&logs[0])["routing"]["strategy"], "round_robin");
}

#[tokio::test]
async fn unknown_and_disabled_combos_are_model_not_found() {
    let stub = Stub::spawn(vec![]).await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (provider_id, _) =
        provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let off1 = offering(
        &s.app,
        &s.uid,
        &provider_id,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    let unknown = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("combo:nope", true)),
    )
    .await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    assert_eq!(unknown.body["error"]["code"], "model_not_found");

    // A disabled combo is as good as unknown.
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    pareto_core::combos::create(
        &s.app.state.pool,
        &actor,
        &pareto_core::combos::ComboInput {
            name: "off".to_string(),
            strategy: "ordered".to_string(),
            weights: None,
            members: vec![pareto_core::combos::MemberInput {
                offering_id: off1.clone(),
                weight: None,
            }],
            enabled: Some(false),
            pool: None,
            min_quality: None,
            max_mix_price_per_m: None,
            require_reasoning: None,
            required_efforts: None,
            min_context_length: None,
            default_effort: None,
            price_class: None,
            mix_profile: None,
            stickiness: None,
            sort: None,
            sort_2: None,
            sort_3: None,
            provider_selection: None,
        },
    )
    .await
    .expect("disabled combo");
    let disabled = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("combo:off", true)),
    )
    .await;
    assert_eq!(disabled.status, StatusCode::NOT_FOUND);
    assert_eq!(disabled.body["error"]["code"], "model_not_found");
    assert_eq!(stub.request_count(), 0);
}

#[tokio::test]
async fn combo_weighted_scores_the_pool_and_explains_every_candidate() {
    let stub = Stub::spawn(vec![Scenario::Stream {
        events: vec![event(0)],
        usage: Some(usage_json(2, 2)),
    }])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let expensive = offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let cheap = offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    for (offering_id, per_m) in [(&expensive, 10.0), (&cheap, 1.0)] {
        catalog::set_manual_price(
            &s.app.state.pool,
            &actor,
            offering_id,
            &PriceInput {
                input_per_m: Some(per_m),
                output_per_m: Some(per_m),
                ..PriceInput::default()
            },
        )
        .await
        .expect("price");
    }
    combo(
        &s,
        "cheap",
        "weighted",
        Some(json!({"preset": "cheapest"})),
        &[(expensive.as_str(), None), (cheap.as_str(), None)],
    )
    .await;

    let (status, _, response_body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("combo:cheap", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    body_text(response_body).await;

    let log = &log_rows(&s.app).await[0];
    assert_eq!(log.resolved_offering_id.as_deref(), Some(cheap.as_str()));
    let decision = decision_of(log);
    assert_eq!(decision["routing"]["strategy"], "weighted");
    assert_eq!(decision["routing"]["preset"], "cheapest");
    assert_eq!(decision["routing"]["weights"]["price"], 1.0);

    let candidates = decision["candidates"].as_array().expect("candidates");
    assert_eq!(candidates[0]["id"], cheap, "scored order, best first");
    assert_eq!(candidates[0]["outcome"], "chosen");
    assert_eq!(candidates[0]["score"]["price"], 1.0);
    assert_eq!(candidates[0]["score"]["total"], 1.0);
    assert_eq!(candidates[1]["id"], expensive);
    assert_eq!(candidates[1]["score"]["price"], 0.0);
    assert_eq!(candidates[1]["score"]["total"], 0.0);
    // No telemetry and no benchmarks in this test: the missing speed,
    // quality, and reliability components are imputed at 0.5 and marked
    // in the score and the explanation.
    let imputed = candidates[0]["score"]["imputed"]
        .as_array()
        .expect("imputed");
    let imputed: Vec<&str> = imputed.iter().filter_map(|v| v.as_str()).collect();
    assert_eq!(imputed, ["speed", "quality", "reliability"]);
    let explanation = candidates[0]["explanation"].as_str().expect("explanation");
    assert!(explanation.contains("best weighted score"), "{explanation}");
    assert!(explanation.contains("imputed at 0.5"), "{explanation}");
    let not_chosen = candidates[1]["explanation"].as_str().expect("explanation");
    assert!(not_chosen.contains("below the leader"), "{not_chosen}");
    let reason = decision["reason"].as_str().expect("reason");
    assert!(reason.contains("best weighted score"), "{reason}");
}

/// Prices one offering component-wise for the mix-routing tests.
async fn set_price(
    app: &TestApp,
    uid: &str,
    offering_id: &str,
    input_per_m: f64,
    output_per_m: f64,
    cache_read_per_m: Option<f64>,
) {
    let actor = Actor {
        user_id: uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    catalog::set_manual_price(
        &app.state.pool,
        &actor,
        offering_id,
        &PriceInput {
            input_per_m: Some(input_per_m),
            output_per_m: Some(output_per_m),
            cache_read_per_m,
            ..PriceInput::default()
        },
    )
    .await
    .expect("price");
}

/// The key D34 regression: a cache-priced offering costs *more* on the old
/// input+output component sum but *less* at the default `code-agent` mix,
/// so mix routing must pick it where the old sum would pick the other.
///
/// cache:   $3 input / $15 output / $0.30 cache → sum 18, mix $0.5775/M
/// nocache: $1 input / $2 output, no cache     → sum 3,  mix $1.004/M
#[tokio::test]
async fn mix_price_reorders_routing_where_the_component_sum_ranks_the_other_way() {
    let stub = Stub::spawn(vec![Scenario::Stream {
        events: vec![event(0)],
        usage: Some(json!({"prompt_tokens": 100, "completion_tokens": 10})),
    }])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let cache = offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "cache-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let nocache = offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "nocache-model",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;
    set_price(&s.app, &s.uid, &cache, 3.0, 15.0, Some(0.3)).await;
    set_price(&s.app, &s.uid, &nocache, 1.0, 2.0, None).await;
    // The old scoring price would rank nocache first (3 < 18).
    let cache_row = catalog::get_price(&s.app.state.pool, &cache)
        .await
        .expect("price")
        .expect("row");
    let nocache_row = catalog::get_price(&s.app.state.pool, &nocache)
        .await
        .expect("price")
        .expect("row");
    assert!(
        scoring_price(Some(&nocache_row)).expect("sum")
            < scoring_price(Some(&cache_row)).expect("sum"),
        "the fixture must invert the old component-sum order"
    );

    combo(
        &s,
        "mix-cheapest",
        "weighted",
        Some(json!({"preset": "cheapest"})),
        &[(cache.as_str(), None), (nocache.as_str(), None)],
    )
    .await;

    let (status, _, response_body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("combo:mix-cheapest", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    body_text(response_body).await;

    let log = &log_rows(&s.app).await[0];
    assert_eq!(
        log.resolved_offering_id.as_deref(),
        Some(cache.as_str()),
        "the mix price, not the component sum, decides"
    );
    let decision = decision_of(log);
    assert_eq!(
        decision["routing"]["mix_profile"]["profile_name"],
        "code-agent"
    );
    assert_eq!(
        decision["routing"]["mix_profile"]["profile_id"],
        "mix-code-agent"
    );

    let candidates = decision["candidates"].as_array().expect("candidates");
    assert_eq!(candidates[0]["id"], cache);
    assert_eq!(candidates[0]["price_basis"], "mix");
    let mix = &candidates[0]["mix_price"];
    assert!(
        (mix["per_m"].as_f64().expect("per_m") - 0.5775).abs() < 1e-9,
        "{mix}"
    );
    assert_eq!(mix["profile_name"], "code-agent");
    assert_eq!(candidates[1]["id"], nocache);
    assert!(
        (candidates[1]["mix_price"]["per_m"].as_f64().expect("per_m") - 1.004).abs() < 1e-9,
        "cache-less falls back to the input price"
    );
    let explanation = candidates[0]["explanation"].as_str().expect("explanation");
    assert!(
        explanation.contains("price from mix $0.578/M at code-agent (8.1/0.4/91.5)"),
        "{explanation}"
    );
    let reason = decision["reason"].as_str().expect("reason");
    assert!(
        reason.contains("mix $0.578/M at code-agent (8.1/0.4/91.5)"),
        "{reason}"
    );

    // D34: billing stays component-based (D22) — the request's 100
    // prompt and 10 completion tokens bill at $3/$15, never at the mix.
    let usage = usage_rows(&s.app).await;
    assert_eq!(usage.len(), 1);
    let expected = 100.0 * 3.0 / 1_000_000.0 + 10.0 * 15.0 / 1_000_000.0;
    let cost = usage[0].cost_usd.expect("priced");
    assert!((cost - expected).abs() < 1e-12, "{cost} != {expected}");
    assert!((cost - 0.00045).abs() < 1e-12);
    assert!(
        (cost - 110.0 * 0.5775 / 1_000_000.0).abs() > 1e-9,
        "the mix price is not the billed cost"
    );
}

#[tokio::test]
async fn a_combo_mix_profile_overrides_the_global_default() {
    // Same fixture as the regression test, but the combo selects `chat`
    // (74/26/0): the cache-heavy offering is expensive at that shape and
    // the cache-less one wins, proving the combo-level override applies.
    let stub = Stub::spawn(vec![Scenario::Stream {
        events: vec![event(0)],
        usage: Some(usage_json(10, 5)),
    }])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let cache = offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "cache-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let nocache = offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "nocache-model",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;
    set_price(&s.app, &s.uid, &cache, 3.0, 15.0, Some(0.3)).await;
    set_price(&s.app, &s.uid, &nocache, 1.0, 2.0, None).await;
    combo(
        &s,
        "chat-cheapest",
        "weighted",
        Some(json!({"preset": "cheapest", "mix_profile": "chat"})),
        &[(cache.as_str(), None), (nocache.as_str(), None)],
    )
    .await;

    let (status, _, response_body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("combo:chat-cheapest", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    body_text(response_body).await;

    let log = &log_rows(&s.app).await[0];
    assert_eq!(log.resolved_offering_id.as_deref(), Some(nocache.as_str()));
    let decision = decision_of(log);
    assert_eq!(decision["routing"]["mix_profile"]["profile_name"], "chat");
    let candidates = decision["candidates"].as_array().expect("candidates");
    assert_eq!(candidates[0]["id"], nocache);
    assert!((candidates[0]["mix_price"]["per_m"].as_f64().expect("per_m") - 1.26).abs() < 1e-9);
    assert!((candidates[1]["mix_price"]["per_m"].as_f64().expect("per_m") - 6.12).abs() < 1e-9);
}

#[tokio::test]
async fn the_breaker_excludes_a_failing_pair_with_a_reason_and_recovers() {
    let stub = Stub::spawn(vec![
        Scenario::Status {
            code: 500,
            headers: Vec::new(),
            body: "{}".to_string(),
        },
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(1, 1)),
        },
        Scenario::Status {
            code: 500,
            headers: Vec::new(),
            body: "{}".to_string(),
        },
        Scenario::Stream {
            events: vec![event(1)],
            usage: Some(usage_json(1, 1)),
        },
        Scenario::Stream {
            events: vec![event(2)],
            usage: Some(usage_json(1, 1)),
        },
        Scenario::Stream {
            events: vec![event(3)],
            usage: Some(usage_json(1, 1)),
        },
    ])
    .await;
    let s = seeded_with(|config| {
        config.breaker_threshold = 2;
        config.breaker_cooldown = Duration::from_millis(300);
    })
    .await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, cred1) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let off1 = offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let off2 = offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;

    // Two requests: member 1 fails with 500 each time (failover serves
    // from member 2), and after the second consecutive failure the
    // breaker opens.
    for _ in 0..2 {
        let (status, _, response_body) = send_streaming(
            s.app.router(),
            chat_request(&s.cookie, chat_body("m", true)),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        body_text(response_body).await;
    }

    // Third request: the pair is excluded with its reason recorded.
    let (status, _, response_body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    body_text(response_body).await;
    let logs = log_rows(&s.app).await;
    let decision = decision_of(&logs[2]);
    assert_eq!(decision["candidates"][0]["id"], off1);
    assert_eq!(
        decision["candidates"][0]["outcome"], "skipped_breaker_open",
        "the open pair is excluded, not just demoted"
    );
    let explanation = decision["candidates"][0]["explanation"]
        .as_str()
        .expect("explanation");
    assert!(explanation.contains("circuit breaker"), "{explanation}");
    assert!(explanation.contains(&cred1), "{explanation}");
    assert!(
        explanation.contains("2 consecutive failures"),
        "the explanation reports the failure streak, not the trip count: {explanation}"
    );
    assert_eq!(decision["candidates"][1]["outcome"], "chosen");
    assert_eq!(decision["chosen_offering_id"], off2);

    // After the cooldown window the pair half-opens and recovers.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let (status, _, response_body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    body_text(response_body).await;
    let decision = decision_of(&log_rows(&s.app).await[3]);
    assert_eq!(
        decision["chosen_offering_id"], off1,
        "recovered after the window"
    );
    assert_eq!(stub.request_count(), 6);
}

#[tokio::test]
async fn an_upstream_400_never_trips_the_breaker() {
    // Review M1: `invalid_request` is the caller's own broken request —
    // one bad client integration must not exclude a healthy offering for
    // everyone. `internal` failures are gated the same way.
    let stub = Stub::spawn(vec![
        Scenario::Status {
            code: 400,
            headers: Vec::new(),
            body: "{}".to_string(),
        },
        Scenario::Status {
            code: 400,
            headers: Vec::new(),
            body: "{}".to_string(),
        },
        Scenario::Status {
            code: 400,
            headers: Vec::new(),
            body: "{}".to_string(),
        },
    ])
    .await;
    let s = seeded_with(|config| {
        config.breaker_threshold = 2;
    })
    .await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;

    // Three failing requests in a row — past the threshold of 2 — and the
    // pair must still be attempted every time.
    for _ in 0..3 {
        let response = send(
            s.app.router(),
            chat_request(&s.cookie, chat_body("m", false)),
        )
        .await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST);
        assert_eq!(response.body["error"]["code"], "invalid_request");
    }
    assert_eq!(
        stub.request_count(),
        3,
        "the third request was still dispatched"
    );
    let decision = decision_of(&log_rows(&s.app).await[2]);
    assert_eq!(decision["candidates"][0]["outcome"], "failed");
    assert_eq!(decision["candidates"][0]["error_class"], "invalid_request");
}

#[tokio::test]
async fn a_failover_rescued_401_counts_against_the_failing_offering() {
    // Decision D26: the rescued attempt must still teach the router about
    // the offering that failed — the single request row cannot.
    let stub = Stub::spawn(vec![
        Scenario::Status {
            code: 401,
            headers: Vec::new(),
            body: "{}".to_string(),
        },
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(1, 1)),
        },
    ])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let off1 = offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let off2 = offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;
    combo(
        &s,
        "test",
        "ordered",
        None,
        &[(off1.as_str(), None), (off2.as_str(), None)],
    )
    .await;

    let (status, _, response_body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("combo:test", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    body_text(response_body).await;

    s.app
        .state
        .telemetry
        .refresh(&s.app.state.pool)
        .await
        .expect("refresh");
    let failed = s.app.state.telemetry.stats(&off1).expect("off1 stats");
    assert_eq!(failed.samples, 1);
    assert_eq!(
        failed.failure_rate,
        Some(1.0),
        "the rescued 401 raises the failing offering's failure rate"
    );
    let rescued = s.app.state.telemetry.stats(&off2).expect("off2 stats");
    assert_eq!(rescued.samples, 1);
    assert_eq!(rescued.failure_rate, Some(0.0));
}

#[tokio::test]
async fn a_rescued_429_is_attributed_to_the_credential_not_the_offering() {
    // Decision D26: 429 is a credential-side limit. It must not touch the
    // offering's reliability — but stays recorded with its credential.
    let stub = Stub::spawn(vec![
        Scenario::Status {
            code: 429,
            headers: Vec::new(),
            body: "{}".to_string(),
        },
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(1, 1)),
        },
    ])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, cred1) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let off1 = offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let off2 = offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;
    combo(
        &s,
        "test",
        "ordered",
        None,
        &[(off1.as_str(), None), (off2.as_str(), None)],
    )
    .await;

    let (status, _, response_body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("combo:test", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    body_text(response_body).await;

    s.app
        .state
        .telemetry
        .refresh(&s.app.state.pool)
        .await
        .expect("refresh");
    assert!(
        s.app.state.telemetry.stats(&off1).is_none(),
        "a 429 leaves no reliability sample for the offering"
    );
    let row: (String, String) = sqlx::query_as(
        "SELECT credential_id, outcome FROM telemetry_attempts WHERE offering_id = ?",
    )
    .bind(&off1)
    .fetch_one(&s.app.state.pool)
    .await
    .expect("attempt row");
    assert_eq!(
        row,
        (cred1, "upstream_rate_limited".to_string()),
        "attributed to the credential that was limited"
    );
    assert_eq!(
        s.app
            .state
            .telemetry
            .stats(&off2)
            .expect("off2")
            .failure_rate,
        Some(0.0)
    );
}

#[tokio::test]
async fn untried_candidates_never_claim_nothing_was_attempted() {
    // Review m5: a terminal failure (400, never retried) leaves the
    // remaining candidates "not reached" *because* an attempt happened.
    let stub = Stub::spawn(vec![Scenario::Status {
        code: 400,
        headers: Vec::new(),
        body: "{}".to_string(),
    }])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;

    let response = send(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", false)),
    )
    .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);

    let decision = decision_of(&log_rows(&s.app).await[0]);
    assert_eq!(decision["candidates"][0]["outcome"], "failed");
    let untried = decision["candidates"][1]["explanation"]
        .as_str()
        .expect("explanation");
    assert!(
        untried.contains("every attempted candidate failed"),
        "{untried}"
    );
    assert!(!untried.contains("no candidate was attempted"), "{untried}");
}

#[tokio::test]
async fn a_refused_request_does_not_consume_the_round_robin_rotation() {
    // Review nit: requests refused before dispatch (here: context) must
    // not advance the persisted cursor.
    let stub = Stub::spawn(vec![
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(1, 1)),
        },
        Scenario::Stream {
            events: vec![event(1)],
            usage: Some(usage_json(1, 1)),
        },
    ])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", Some(128), None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let off1 = offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "rr-a",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let off2 = offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "rr-b",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;
    combo(
        &s,
        "rr",
        "round_robin",
        None,
        &[(off1.as_str(), None), (off2.as_str(), None)],
    )
    .await;

    // Refused before dispatch: max_tokens does not fit the context.
    let mut too_big = chat_body("combo:rr", true);
    too_big["max_tokens"] = json!(10_000);
    let refused = send(s.app.router(), chat_request(&s.cookie, too_big)).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.body["error"]["code"], "context_length_exceeded");
    let logs = log_rows(&s.app).await;
    assert!(
        decision_of(&logs[0])["routing"]["rr_cursor"].is_null(),
        "a refused request consumed no rotation"
    );
    let combo_row = pareto_core::combos::load_by_name(&s.app.state.pool, "rr")
        .await
        .expect("load")
        .expect("combo");
    assert_eq!(combo_row.rr_cursor, 0, "the cursor did not move");

    // The next two dispatched requests rotate exactly as if the refusal
    // never happened.
    for _ in 0..2 {
        let (status, _, response_body) = send_streaming(
            s.app.router(),
            chat_request(&s.cookie, chat_body("combo:rr", true)),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        body_text(response_body).await;
    }
    let requests = stub.requests();
    assert_eq!(requests[0].body["model"], "rr-a");
    assert_eq!(requests[1].body["model"], "rr-b");
    let logs = log_rows(&s.app).await;
    assert_eq!(decision_of(&logs[1])["routing"]["rr_cursor"], 1);
    assert_eq!(decision_of(&logs[2])["routing"]["rr_cursor"], 2);
}

#[tokio::test]
async fn every_candidate_carries_a_one_line_explanation() {
    let stub = Stub::spawn(vec![
        Scenario::Status {
            code: 500,
            headers: Vec::new(),
            body: "{}".to_string(),
        },
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(1, 1)),
        },
    ])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;

    let (status, _, response_body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("m", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    body_text(response_body).await;

    let decision = decision_of(&log_rows(&s.app).await[0]);
    assert_eq!(decision["routing"]["strategy"], "fixed_order");
    for candidate in decision["candidates"].as_array().expect("candidates") {
        let explanation = candidate["explanation"].as_str().expect("explanation");
        assert!(!explanation.is_empty(), "{candidate}");
    }
    assert!(
        decision["candidates"][0]["explanation"]
            .as_str()
            .expect("explanation")
            .contains("failed with upstream_error")
    );
    assert!(
        decision["candidates"][1]["explanation"]
            .as_str()
            .expect("explanation")
            .contains("served the request")
    );
}

// -----------------------------------------------------------------------
// D35: catalog pools, preview parity, and stickiness
// -----------------------------------------------------------------------

async fn create_pool_combo(
    s: &Seeded,
    name: &str,
    max_mix_price_per_m: Option<f64>,
    sticky: bool,
) -> String {
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    pareto_core::combos::create(
        &s.app.state.pool,
        &actor,
        &pareto_core::combos::ComboInput {
            name: name.to_string(),
            strategy: "weighted".to_string(),
            weights: Some(json!({"preset": "cheapest"})),
            members: Vec::new(),
            enabled: None,
            pool: Some("all".to_string()),
            min_quality: None,
            max_mix_price_per_m,
            require_reasoning: None,
            required_efforts: None,
            min_context_length: None,
            default_effort: None,
            price_class: None,
            mix_profile: None,
            stickiness: sticky.then(|| pareto_core::combos::StickinessInput {
                enabled: Some(true),
                ttl_seconds: Some(1800),
                key_source: Some("auto".to_string()),
                price_tolerance_pct: None,
            }),
            sort: None,
            sort_2: None,
            sort_3: None,
            provider_selection: None,
        },
    )
    .await
    .expect("pool combo")
    .id
}

/// A `pool = all`, sticky, `sort = quality` combo for the tolerance tests
/// (D71). The mix-price cap is generous so both test models stay in the
/// pool.
async fn create_quality_pool_combo(s: &Seeded, name: &str) -> String {
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    pareto_core::combos::create(
        &s.app.state.pool,
        &actor,
        &pareto_core::combos::ComboInput {
            name: name.to_string(),
            strategy: "weighted".to_string(),
            weights: Some(json!({"preset": "cheapest"})),
            members: Vec::new(),
            enabled: None,
            pool: Some("all".to_string()),
            min_quality: None,
            max_mix_price_per_m: Some(1000.0),
            mix_profile: None,
            stickiness: Some(pareto_core::combos::StickinessInput {
                enabled: Some(true),
                ttl_seconds: Some(1800),
                key_source: Some("auto".to_string()),
                price_tolerance_pct: None,
            }),
            require_reasoning: None,
            required_efforts: None,
            min_context_length: None,
            default_effort: None,
            price_class: None,
            sort: Some("quality".to_string()),
            sort_2: Some("price".to_string()),
            sort_3: Some("reliability".to_string()),
            provider_selection: None,
        },
    )
    .await
    .expect("quality pool combo")
    .id
}

/// A minimal ready candidate for the `pin_exceeds_tolerance` unit test:
/// one provider credential, enabled, no cooldown, no context cap.
fn unit_candidate(offering_id: &str, model_id: &str) -> Candidate {
    let credential = Credential {
        id: format!("cred-{offering_id}"),
        label: "primary".to_string(),
        secret_cipher: "cipher".to_string(),
        headers_json: None,
        cooled: false,
        balance_usd: None,
        balance_low_threshold: None,
        balance_currency: None,
    };
    Candidate {
        offering_id: offering_id.to_string(),
        model_id: model_id.to_string(),
        canonical_name: model_id.to_string(),
        upstream_model_id: model_id.to_string(),
        provider_id: format!("prov-{offering_id}"),
        provider_name: "p".to_string(),
        base_url: "https://example.test".to_string(),
        route: String::new(),
        route_removed: false,
        routing_json: None,
        enabled: true,
        context_length: None,
        max_output_tokens: None,
        modalities_input: None,
        offering_headers_json: None,
        reported_cost: None,
        credential: Some(credential.clone()),
        credentials: vec![credential],
    }
}

async fn price_offering(s: &Seeded, offering_id: &str, per_m: f64) {
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    catalog::set_manual_price(
        &s.app.state.pool,
        &actor,
        offering_id,
        &PriceInput {
            input_per_m: Some(per_m),
            output_per_m: Some(per_m),
            ..PriceInput::default()
        },
    )
    .await
    .expect("price");
}

fn chat_request_with_session(
    cookie: &str,
    body: serde_json::Value,
    session: &str,
) -> axum::http::Request<Body> {
    let mut request = chat_request(cookie, body);
    request.headers_mut().insert(
        "x-session-id",
        axum::http::HeaderValue::from_str(session).expect("session header"),
    );
    request
}

#[tokio::test]
async fn catalog_pool_preview_matches_the_runtime_choice() {
    let stub = Stub::spawn(vec![Scenario::Stream {
        events: vec![event(0)],
        usage: Some(usage_json(3, 4)),
    }])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let expensive = offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let cheap = offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;
    price_offering(&s, &expensive, 10.0).await;
    price_offering(&s, &cheap, 1.0).await;
    create_pool_combo(&s, "pool", Some(5.0), false).await;

    let preview = send(
        s.app.router(),
        api_request(
            Method::POST,
            "/api/combos/preview",
            Some(json!({
                "name": "pool",
                "strategy": "weighted",
                "weights": {"preset": "cheapest"},
                "members": [],
                "pool": "all",
                "max_mix_price_per_m": 5.0,
                "limit": 5
            })),
            Some(&s.cookie),
            None,
        ),
    )
    .await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.body);
    assert_eq!(
        preview.body["candidates"][0]["offering_id"],
        cheap.as_str(),
        "{}",
        preview.body
    );
    assert_eq!(preview.body["profile"]["profile_name"], "code-agent");
    assert_eq!(
        preview.body["scored"], 1,
        "the over-cap offering is excluded before scoring: {}",
        preview.body
    );
    assert!(
        preview.body["candidates"][0]["score"]["total"]
            .as_f64()
            .is_some()
    );

    let (status, _, body) = send_streaming(
        s.app.router(),
        chat_request(&s.cookie, chat_body("combo:pool", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = body_text(body).await;
    let log = &log_rows(&s.app).await[0];
    assert_eq!(log.resolved_offering_id.as_deref(), Some(cheap.as_str()));
    let decision = decision_of(log);
    assert_eq!(decision["candidates"][0]["id"], cheap.as_str());
    assert_eq!(decision["routing"]["strategy"], "weighted");
    assert_eq!(decision["sticky"]["enabled"], false);
}

#[tokio::test]
async fn a_member_route_the_sync_removed_is_previewed_as_removed() {
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", "http://127.0.0.1:1", None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", "http://127.0.0.1:1", None).await;
    let live = offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "live",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let removed = offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "old",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;
    price_offering(&s, &live, 1.0).await;
    sqlx::query("UPDATE offerings SET route_removed_at = ? WHERE id = ?")
        .bind("2026-11-27T00:00:00.000Z")
        .bind(&removed)
        .execute(&s.app.state.pool)
        .await
        .expect("mark removed");

    let preview = send(
        s.app.router(),
        api_request(
            Method::POST,
            "/api/combos/preview",
            Some(json!({
                "name": "members",
                "strategy": "ordered",
                "members": [
                    {"offering_id": removed.clone()},
                    {"offering_id": live.clone()}
                ],
                "pool": "members",
                "limit": 5
            })),
            Some(&s.cookie),
            None,
        ),
    )
    .await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.body);

    // A member whose route the sync removed is reported with the stable
    // `removed` reason instead of silently disappearing from the preview
    // (D71); the runtime still skips it.
    let excluded = preview.body["excluded"].as_array().expect("excluded");
    let row = excluded
        .iter()
        .find(|row| row["offering_id"] == removed)
        .expect("the removed member is reported, not dropped");
    assert_eq!(row["reason"], "removed");
    let candidates = preview.body["candidates"].as_array().expect("candidates");
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0]["offering_id"], live.as_str());
}

#[tokio::test]
async fn preview_scored_count_survives_the_candidate_limit() {
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", "http://127.0.0.1:1", None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", "http://127.0.0.1:1", None).await;
    let first = offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "first",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let second = offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "second",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;
    price_offering(&s, &first, 1.0).await;
    price_offering(&s, &second, 2.0).await;

    let preview = send(
        s.app.router(),
        api_request(
            Method::POST,
            "/api/combos/preview",
            Some(json!({
                "name": "limited",
                "strategy": "weighted",
                "weights": {"preset": "cheapest"},
                "members": [],
                "pool": "all",
                "max_mix_price_per_m": 100.0,
                "limit": 1
            })),
            Some(&s.cookie),
            None,
        ),
    )
    .await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.body);
    // Two offerings pass the filters; the list shows one because of
    // `limit`, and every explanation says "#1 of 2".
    assert_eq!(preview.body["scored"], 2, "{}", preview.body);
    assert_eq!(
        preview.body["candidates"]
            .as_array()
            .expect("candidates")
            .len(),
        1
    );
    assert!(
        preview.body["candidates"][0]["explanation"]
            .as_str()
            .is_some_and(|text| text.contains("of 2")),
        "{}",
        preview.body
    );
}

#[tokio::test]
async fn sticky_pins_hold_per_session_across_a_price_change() {
    let stub = Stub::spawn(vec![
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(3, 4)),
        },
        Scenario::Stream {
            events: vec![event(1)],
            usage: Some(usage_json(3, 4)),
        },
        Scenario::Stream {
            events: vec![event(2)],
            usage: Some(usage_json(3, 4)),
        },
    ])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let first = offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let second = offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;
    price_offering(&s, &first, 1.0).await;
    price_offering(&s, &second, 10.0).await;
    create_pool_combo(&s, "sticky", Some(50.0), true).await;

    let (status, _, body) = send_streaming(
        s.app.router(),
        chat_request_with_session(&s.cookie, chat_body("combo:sticky", true), "sess-a"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = body_text(body).await;
    assert_eq!(
        log_rows(&s.app).await[0].resolved_offering_id.as_deref(),
        Some(first.as_str())
    );

    // Re-price: per-turn re-picking would switch to `second`, but the
    // move is within the 5% tolerance so the pin keeps the warm-cache
    // offering for the same session (D71).
    price_offering(&s, &first, 1.02).await;
    price_offering(&s, &second, 1.0).await;
    let (status, _, body) = send_streaming(
        s.app.router(),
        chat_request_with_session(&s.cookie, chat_body("combo:sticky", true), "sess-a"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = body_text(body).await;
    let pinned_rows = log_rows(&s.app).await;
    let pinned_log = pinned_rows.last().expect("second request log");
    assert_eq!(
        pinned_log.resolved_offering_id.as_deref(),
        Some(first.as_str()),
        "the pin holds across the price change"
    );
    let decision = decision_of(pinned_log);
    assert_eq!(decision["sticky"]["enabled"], true);
    assert_eq!(decision["sticky"]["key_source"], "auto");
    assert_eq!(decision["sticky"]["pinned"], first.as_str());

    // A different session has no pin and follows the new prices.
    let (status, _, body) = send_streaming(
        s.app.router(),
        chat_request_with_session(&s.cookie, chat_body("combo:sticky", true), "sess-b"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = body_text(body).await;
    let other_rows = log_rows(&s.app).await;
    let other_log = other_rows.last().expect("third request log");
    assert_eq!(
        other_log.resolved_offering_id.as_deref(),
        Some(second.as_str())
    );
    let pins: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM combo_sticky_choices")
        .fetch_one(&s.app.state.pool)
        .await
        .expect("pin count");
    assert_eq!(pins, 2, "one pin per session");
}

#[tokio::test]
async fn a_pin_far_pricier_than_the_best_moves_to_the_cheaper_provider() {
    let stub = Stub::spawn(vec![
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(3, 4)),
        },
        Scenario::Stream {
            events: vec![event(1)],
            usage: Some(usage_json(3, 4)),
        },
    ])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let first = offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let second = offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;
    price_offering(&s, &first, 1.0).await;
    price_offering(&s, &second, 10.0).await;
    create_pool_combo(&s, "sticky-jump", Some(50.0), true).await;

    let (status, _, body) = send_streaming(
        s.app.router(),
        chat_request_with_session(&s.cookie, chat_body("combo:sticky-jump", true), "sess-a"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = body_text(body).await;
    assert_eq!(
        log_rows(&s.app).await[0].resolved_offering_id.as_deref(),
        Some(first.as_str())
    );

    // The pinned provider becomes 10x pricier: past the 5% tolerance, so
    // the session moves to the cheaper provider and the pin is rewritten.
    price_offering(&s, &first, 10.0).await;
    price_offering(&s, &second, 1.0).await;
    let (status, _, body) = send_streaming(
        s.app.router(),
        chat_request_with_session(&s.cookie, chat_body("combo:sticky-jump", true), "sess-a"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = body_text(body).await;
    let rows = log_rows(&s.app).await;
    let log = rows.last().expect("second request log");
    assert_eq!(
        log.resolved_offering_id.as_deref(),
        Some(second.as_str()),
        "a jump past the tolerance moves the session"
    );
    let decision = decision_of(log);
    assert_eq!(
        decision["sticky"]["replaced_why"], "price_moved",
        "{decision}"
    );
    assert_eq!(decision["sticky"]["pinned"], second.as_str());
    let stored: String = sqlx::query_scalar(
        "SELECT offering_id FROM combo_sticky_choices WHERE session_key = 'sess-a'",
    )
    .fetch_one(&s.app.state.pool)
    .await
    .expect("pin row");
    assert_eq!(stored, second, "the pin was rewritten to the new provider");
}

#[tokio::test]
async fn a_quality_pool_keeps_its_pinned_model_when_another_model_is_cheaper() {
    // D71 regression: the tolerance compares the pinned offering against
    // the other providers *of its own model*. A `sort = quality` pool
    // usually pins a model that is not the pool's cheapest, so comparing
    // across models would flag `price_moved` on every single request,
    // re-pinning and resetting the age/TTL each time.
    let stub = Stub::spawn(vec![
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(3, 4)),
        },
        Scenario::Stream {
            events: vec![event(1)],
            usage: Some(usage_json(3, 4)),
        },
    ])
    .await;
    let s = seeded().await;
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    let quality_model = model(&s.app, &s.uid, "quality-model", None, None).await;
    let cheap_model = model(&s.app, &s.uid, "cheap-model", None, None).await;
    // The pinned model ranks first by quality, though its provider costs
    // far more than the other model's.
    pareto_core::benchmarks::set_override(&s.app.state.pool, &actor, &quality_model, 1500.0)
        .await
        .expect("quality override");
    pareto_core::benchmarks::set_override(&s.app.state.pool, &actor, &cheap_model, 1000.0)
        .await
        .expect("quality override");
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let pinned = offering(
        &s.app,
        &s.uid,
        &p1,
        &quality_model,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let cheaper_model_offering = offering(
        &s.app,
        &s.uid,
        &p2,
        &cheap_model,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;
    price_offering(&s, &pinned, 10.0).await;
    price_offering(&s, &cheaper_model_offering, 1.0).await;
    create_quality_pool_combo(&s, "sticky-quality").await;

    let (status, _, body) = send_streaming(
        s.app.router(),
        chat_request_with_session(&s.cookie, chat_body("combo:sticky-quality", true), "sess-a"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = body_text(body).await;
    assert_eq!(
        log_rows(&s.app).await[0].resolved_offering_id.as_deref(),
        Some(pinned.as_str()),
        "the higher-quality model is chosen and pinned"
    );

    let (status, _, body) = send_streaming(
        s.app.router(),
        chat_request_with_session(&s.cookie, chat_body("combo:sticky-quality", true), "sess-a"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = body_text(body).await;
    let rows = log_rows(&s.app).await;
    let log = rows.last().expect("second request log");
    assert_eq!(
        log.resolved_offering_id.as_deref(),
        Some(pinned.as_str()),
        "the pin holds even though another model is cheaper"
    );
    let decision = decision_of(log);
    assert_eq!(decision["sticky"]["pinned"], pinned.as_str());
    assert!(
        decision["sticky"]["replaced_why"].is_null(),
        "the pin is kept, not flagged price_moved: {decision}"
    );
}

#[tokio::test]
async fn pin_tolerance_compares_only_the_pinned_models_providers() {
    let stub = Stub::spawn(vec![
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(3, 4)),
        },
        Scenario::Stream {
            events: vec![event(1)],
            usage: Some(usage_json(3, 4)),
        },
        Scenario::Stream {
            events: vec![event(2)],
            usage: Some(usage_json(3, 4)),
        },
    ])
    .await;
    let s = seeded().await;
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    let pinned_model = model(&s.app, &s.uid, "pinned-model", None, None).await;
    let other_model = model(&s.app, &s.uid, "other-model", None, None).await;
    pareto_core::benchmarks::set_override(&s.app.state.pool, &actor, &pinned_model, 1500.0)
        .await
        .expect("quality override");
    pareto_core::benchmarks::set_override(&s.app.state.pool, &actor, &other_model, 1000.0)
        .await
        .expect("quality override");
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let (p3, _) = provider_with_credential(&s.app, &s.uid, "p3", &stub.base_url, None).await;
    let pinned = offering(
        &s.app,
        &s.uid,
        &p1,
        &pinned_model,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let same_model = offering(
        &s.app,
        &s.uid,
        &p2,
        &pinned_model,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;
    let other_model_offering = offering(
        &s.app,
        &s.uid,
        &p3,
        &other_model,
        "test-model-3",
        "2026-01-01T00:00:03.000Z",
        None,
    )
    .await;
    price_offering(&s, &pinned, 0.5).await;
    price_offering(&s, &same_model, 10.0).await;
    price_offering(&s, &other_model_offering, 0.1).await;
    create_quality_pool_combo(&s, "sticky-same-model").await;

    let (status, _, body) = send_streaming(
        s.app.router(),
        chat_request_with_session(
            &s.cookie,
            chat_body("combo:sticky-same-model", true),
            "sess-a",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = body_text(body).await;
    assert_eq!(
        log_rows(&s.app).await[0].resolved_offering_id.as_deref(),
        Some(pinned.as_str())
    );

    // A cheaper provider of a *different* model cannot move the pin.
    let (status, _, body) = send_streaming(
        s.app.router(),
        chat_request_with_session(
            &s.cookie,
            chat_body("combo:sticky-same-model", true),
            "sess-a",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = body_text(body).await;
    let rows = log_rows(&s.app).await;
    let log = rows.last().expect("second request log");
    assert_eq!(
        log.resolved_offering_id.as_deref(),
        Some(pinned.as_str()),
        "a cheaper provider of another model does not move the pin"
    );
    assert!(
        decision_of(log)["sticky"]["replaced_why"].is_null(),
        "the pin is kept: {}",
        decision_of(log)
    );

    // A cheaper provider of the *same* model past the tolerance does move.
    price_offering(&s, &same_model, 0.05).await;
    let (status, _, body) = send_streaming(
        s.app.router(),
        chat_request_with_session(
            &s.cookie,
            chat_body("combo:sticky-same-model", true),
            "sess-a",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = body_text(body).await;
    let rows = log_rows(&s.app).await;
    let log = rows.last().expect("third request log");
    let decision = decision_of(log);
    assert_eq!(
        log.resolved_offering_id.as_deref(),
        Some(same_model.as_str()),
        "a cheaper same-model provider past the tolerance moves the pin"
    );
    assert_eq!(
        decision["sticky"]["replaced_why"], "price_moved",
        "{decision}"
    );
    assert_eq!(decision["sticky"]["pinned"], same_model.as_str());
}

#[tokio::test]
async fn pin_tolerance_ignores_excluded_same_model_candidates() {
    // A cheap same-model candidate that the routing filters already
    // excluded cannot become the `best` that discards a valid pin.
    let app = TestApp::new().await;
    let profile = pareto_core::mix::code_agent_profile();
    let mix = |per_m: f64| {
        Some(
            pareto_core::mix::mix_price_from(
                pareto_core::mix::ComponentPrices {
                    input_per_m: Some(per_m),
                    output_per_m: Some(per_m),
                    ..Default::default()
                },
                &profile,
            )
            .expect("mix price"),
        )
    };
    let parsed = WireRequest {
        model: "m".to_string(),
        messages: Vec::new(),
        stream: false,
        max_tokens: None,
        extra: serde_json::Map::new(),
    };
    let candidates = vec![
        unit_candidate("pinned", "m1"),
        unit_candidate("same-model-cheap", "m1"),
        unit_candidate("other-model-cheap", "m2"),
    ];
    let mut mix_prices: HashMap<String, Option<pareto_core::mix::MixPrice>> = HashMap::new();
    mix_prices.insert("pinned".to_string(), mix(10.0));
    mix_prices.insert("same-model-cheap".to_string(), mix(1.0));
    mix_prices.insert("other-model-cheap".to_string(), mix(1.0));
    let no_pool: HashMap<String, combos::PoolExclusion> = HashMap::new();
    let no_weighted: HashMap<String, routing::Exclusion> = HashMap::new();

    // Sanity: without exclusions, the same-model candidate at $1 is far
    // below the $10 pin, so the tolerance trips.
    assert!(pin_exceeds_tolerance(
        "pinned",
        "m1",
        5.0,
        &candidates,
        &mix_prices,
        &no_pool,
        &no_weighted,
        &app.state.engine,
        &parsed,
    ));

    // A `pool_exclusions` entry hides it: the pin is kept.
    let mut pool: HashMap<String, combos::PoolExclusion> = HashMap::new();
    pool.insert(
        "same-model-cheap".to_string(),
        combos::PoolExclusion {
            offering_id: "same-model-cheap".to_string(),
            model: "m1".to_string(),
            provider: "p".to_string(),
            reason: combos::PoolReason::BelowMinQuality,
            detail: "quality below the minimum".to_string(),
        },
    );
    assert!(!pin_exceeds_tolerance(
        "pinned",
        "m1",
        5.0,
        &candidates,
        &mix_prices,
        &pool,
        &no_weighted,
        &app.state.engine,
        &parsed,
    ));

    // A `weighted_exclusions` entry does the same.
    let mut weighted: HashMap<String, routing::Exclusion> = HashMap::new();
    weighted.insert(
        "same-model-cheap".to_string(),
        routing::Exclusion::AccessDenied,
    );
    assert!(!pin_exceeds_tolerance(
        "pinned",
        "m1",
        5.0,
        &candidates,
        &mix_prices,
        &no_pool,
        &weighted,
        &app.state.engine,
        &parsed,
    ));
}

#[tokio::test]
async fn a_failed_pinned_attempt_moves_the_pin_to_the_server_that_served() {
    let stub = Stub::spawn(vec![
        Scenario::Stream {
            events: vec![event(0)],
            usage: Some(usage_json(3, 4)),
        },
        Scenario::Status {
            code: 500,
            headers: Vec::new(),
            body: "{}".to_string(),
        },
        Scenario::Stream {
            events: vec![event(1)],
            usage: Some(usage_json(3, 4)),
        },
    ])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let pinned = offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let fallback = offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;
    price_offering(&s, &pinned, 1.0).await;
    price_offering(&s, &fallback, 10.0).await;
    let combo_id = create_pool_combo(&s, "failover", Some(50.0), true).await;

    let (status, _, body) = send_streaming(
        s.app.router(),
        chat_request_with_session(&s.cookie, chat_body("combo:failover", true), "sess-a"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = body_text(body).await;

    let (status, _, body) = send_streaming(
        s.app.router(),
        chat_request_with_session(&s.cookie, chat_body("combo:failover", true), "sess-a"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = body_text(body).await;
    let rows = log_rows(&s.app).await;
    let log = rows.last().expect("second request log");
    assert_eq!(log.resolved_offering_id.as_deref(), Some(fallback.as_str()));
    let decision = decision_of(log);
    assert_eq!(decision["candidates"][0]["id"], pinned.as_str());
    assert_eq!(decision["candidates"][0]["outcome"], "failed");
    assert_eq!(decision["sticky"]["pinned"], fallback.as_str());
    let stored = pareto_core::combos::load_pin(
        &s.app.state.pool,
        &combo_id,
        "sess-a",
        &pareto_core::catalog::now_ts(),
    )
    .await
    .expect("load pin")
    .expect("pin exists");
    assert_eq!(stored.offering_id, fallback);
}

#[tokio::test]
async fn an_expired_pin_re_picks_and_records_why() {
    let stub = Stub::spawn(vec![Scenario::Stream {
        events: vec![event(0)],
        usage: Some(usage_json(3, 4)),
    }])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let stale = offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let fresh = offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;
    price_offering(&s, &stale, 10.0).await;
    price_offering(&s, &fresh, 1.0).await;
    let combo_id = create_pool_combo(&s, "expiry", Some(50.0), true).await;
    pareto_core::combos::upsert_pin(
        &s.app.state.pool,
        &combo_id,
        "sess-old",
        &stale,
        60,
        "2020-01-01T00:00:00.000Z",
    )
    .await
    .expect("old pin");

    let (status, _, body) = send_streaming(
        s.app.router(),
        chat_request_with_session(&s.cookie, chat_body("combo:expiry", true), "sess-old"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = body_text(body).await;
    let log = &log_rows(&s.app).await[0];
    assert_eq!(log.resolved_offering_id.as_deref(), Some(fresh.as_str()));
    let decision = decision_of(log);
    assert_eq!(decision["sticky"]["replaced_why"], "expired");
    assert_eq!(decision["sticky"]["pinned"], fresh.as_str());
}

#[tokio::test]
async fn a_pin_the_caller_cannot_access_is_ignored() {
    let stub = Stub::spawn(vec![Scenario::Stream {
        events: vec![event(0)],
        usage: Some(usage_json(3, 4)),
    }])
    .await;
    let s = seeded().await;
    let model_id = model(&s.app, &s.uid, "m", None, None).await;
    let (p1, _) = provider_with_credential(&s.app, &s.uid, "p1", &stub.base_url, None).await;
    let (p2, _) = provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let denied = offering(
        &s.app,
        &s.uid,
        &p1,
        &model_id,
        "test-model",
        "2026-01-01T00:00:01.000Z",
        None,
    )
    .await;
    let allowed = offering(
        &s.app,
        &s.uid,
        &p2,
        &model_id,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;
    price_offering(&s, &denied, 1.0).await;
    price_offering(&s, &allowed, 10.0).await;
    let combo_id = create_pool_combo(&s, "grants", Some(50.0), true).await;

    // The caller is denied the first offering (a deny row restricts even
    // an admin, decision D9).
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    crate::access::create_grant(
        &s.app.state.pool,
        &actor,
        &crate::access::GrantInput {
            subject_type: "user".to_string(),
            subject_id: s.uid.clone(),
            resource_type: "offering".to_string(),
            resource_id: denied.clone(),
            mode: "deny".to_string(),
        },
    )
    .await
    .expect("deny grant");

    // Pin the offering the caller may not use.
    pareto_core::combos::upsert_pin(
        &s.app.state.pool,
        &combo_id,
        "sess-grant",
        &denied,
        1800,
        &pareto_core::catalog::now_ts(),
    )
    .await
    .expect("pin");

    let (status, _, body) = send_streaming(
        s.app.router(),
        chat_request_with_session(&s.cookie, chat_body("combo:grants", true), "sess-grant"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = body_text(body).await;
    let log = &log_rows(&s.app).await[0];
    assert_eq!(log.resolved_offering_id.as_deref(), Some(allowed.as_str()));
    let decision = decision_of(log);
    assert_eq!(decision["sticky"]["pinned"], allowed.as_str());
    assert_eq!(decision["sticky"]["replaced_why"], "not_eligible");
}
