//! HTTP-level tests for the Anthropic-compatible surface (D77) and model
//! aliases (D78).
//!
//! Fixture-driven: every upstream is the scripted [`Stub`], so no test touches
//! the network. The aliases tests exercise the admin API and both data-plane
//! surfaces through the real router.

use axum::body::Body;
use axum::http::{Method, StatusCode, header};
use serde_json::{Value, json};

use pareto_core::catalog::{self, Actor};
use pareto_core::upstream::stub::{Scenario, Stub};

use crate::auth::Role;
use crate::test_support::{TestApp, api_request, body_text, login, send, send_streaming};

use crate::chat_tests::{
    Seeded, combo, completion, model, offering, provider_with_credential, seeded, seeded_with,
    usage_json,
};

// -----------------------------------------------------------------------
// Helpers
// -----------------------------------------------------------------------

fn messages_body(model: &str, stream: bool) -> Value {
    json!({
        "model": model,
        "max_tokens": 64,
        "messages": [{"role": "user", "content": "hi"}],
        "stream": stream,
    })
}

fn post_messages(cookie: &str, body: Value) -> axum::http::Request<Body> {
    api_request(Method::POST, "/v1/messages", Some(body), Some(cookie), None)
}

fn chat_request_for(cookie: &str, body: Value) -> axum::http::Request<Body> {
    api_request(
        Method::POST,
        "/v1/chat/completions",
        Some(body),
        Some(cookie),
        None,
    )
}

fn response_header(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .map(|value| value.to_str().expect("ASCII header").to_string())
}

fn event_names(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| line.strip_prefix("event: ").map(str::to_owned))
        .collect()
}

fn event_data(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|line| serde_json::from_str(line).expect("JSON event data"))
        .collect()
}

async fn api_key_for(
    app: &TestApp,
    admin: &str,
    owner: &str,
    rpm: Option<i64>,
    tpm: Option<i64>,
) -> String {
    let actor = Actor {
        user_id: admin,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    crate::api_keys::create_key(
        &app.state.pool,
        &actor,
        owner,
        &crate::api_keys::ApiKeyInput {
            name: "sdk".to_string(),
            expires_at: None,
            scopes: None,
            rate_limit_rpm: rpm,
            rate_limit_tpm: tpm,
        },
    )
    .await
    .expect("api key")
    .key
}

async fn seeded_model(s: &Seeded, stub: &Stub) -> (String, String, String) {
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
    (model_id, offering_id, credential_id)
}

fn rendered_scenario() -> Scenario {
    Scenario::Json {
        body: json!({
            "id": "cmpl-1",
            "object": "chat.completion",
            "model": "test-model",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "let me check",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 11, "completion_tokens": 7}
        })
        .to_string(),
    }
}

// -----------------------------------------------------------------------
// Translation and non-streaming rendering
// -----------------------------------------------------------------------

#[tokio::test]
async fn a_full_request_is_translated_and_rendered_as_a_message() {
    let stub = Stub::spawn(vec![rendered_scenario()]).await;
    let s = seeded().await;
    seeded_model(&s, &stub).await;

    let body = json!({
        "model": "m",
        "max_tokens": 64,
        "system": [{"type": "text", "text": "be brief"}],
        "messages": [{"role": "user", "content": "hi"}],
        "tools": [{"name": "get_weather", "description": "weather",
                   "input_schema": {"type": "object"}}],
        "tool_choice": {"type": "any"},
        "stop_sequences": ["END"],
        "stream": false
    });
    let response = send(s.app.router(), post_messages(&s.cookie, body)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    assert_eq!(response.body["type"], "message");
    assert_eq!(response.body["role"], "assistant");
    assert_eq!(response.body["model"], "m");
    assert_eq!(response.body["stop_reason"], "tool_use");
    assert_eq!(
        response.body["content"],
        json!([
            {"type": "text", "text": "let me check"},
            {"type": "tool_use", "id": "call_1", "name": "get_weather",
             "input": {"city": "Paris"}}
        ])
    );
    assert_eq!(response.body["usage"]["input_tokens"], 11);
    assert_eq!(response.body["usage"]["cache_read_input_tokens"], 0);
    assert!(
        response.body["id"]
            .as_str()
            .expect("message id")
            .starts_with("msg_")
    );
    assert_eq!(
        response_header(&response.headers, "request-id"),
        response_header(&response.headers, "x-request-id"),
        "request-id mirrors the server id"
    );

    let upstream = &stub.requests()[0].body;
    assert_eq!(
        *upstream,
        json!({
            "model": "test-model",
            "messages": [
                {"role": "system", "content": "be brief"},
                {"role": "user", "content": "hi"}
            ],
            "stream": false,
            "max_tokens": 64,
            "stop": ["END"],
            "tools": [{"type": "function", "function": {
                "name": "get_weather", "description": "weather",
                "parameters": {"type": "object"}
            }}],
            "tool_choice": "required"
        })
    );
}

#[tokio::test]
async fn an_image_inside_a_tool_result_reaches_the_upstream_in_the_user_message() {
    let stub = Stub::spawn(vec![rendered_scenario()]).await;
    let s = seeded().await;
    seeded_model(&s, &stub).await;

    let body = json!({
        "model": "m",
        "max_tokens": 64,
        "messages": [
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {"path": "a.png"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": [
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAA"}}
                ]},
                {"type": "text", "text": "what is it?"}
            ]}
        ]
    });
    let response = send(s.app.router(), post_messages(&s.cookie, body)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);

    let upstream = &stub.requests()[0].body;
    assert_eq!(
        upstream["messages"],
        json!([
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "toolu_1", "type": "function",
                 "function": {"name": "read", "arguments": "{\"path\":\"a.png\"}"}}
            ]},
            {"role": "tool", "tool_call_id": "toolu_1", "content": ""},
            {"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}},
                {"type": "text", "text": "what is it?"}
            ]}
        ])
    );
}

#[tokio::test]
async fn a_stop_sequence_and_a_plain_stop_are_reported_correctly() {
    let stub = Stub::spawn(vec![
        Scenario::Json {
            body: json!({
                "choices": [{
                    "message": {"role": "assistant", "content": "done END"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 4, "completion_tokens": 2}
            })
            .to_string(),
        },
        completion(usage_json(4, 2)),
    ])
    .await;
    let s = seeded().await;
    seeded_model(&s, &stub).await;

    let mut body = messages_body("m", false);
    body["stop_sequences"] = json!(["END"]);
    let response = send(s.app.router(), post_messages(&s.cookie, body)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    assert_eq!(response.body["stop_reason"], "stop_sequence");
    assert_eq!(response.body["stop_sequence"], "END");

    let response = send(
        s.app.router(),
        post_messages(&s.cookie, messages_body("m", false)),
    )
    .await;
    assert_eq!(response.body["stop_reason"], "end_turn");
    assert_eq!(response.body["stop_sequence"], Value::Null);
}

// -----------------------------------------------------------------------
// Streaming
// -----------------------------------------------------------------------

#[tokio::test]
async fn a_text_stream_uses_the_anthropic_event_sequence() {
    let stub = Stub::spawn(vec![Scenario::Stream {
        events: vec![
            json!({"choices": [{"delta": {"role": "assistant"}}]}).to_string(),
            json!({"choices": [{"delta": {"content": "Hel"}}]}).to_string(),
            json!({"choices": [{"delta": {"content": "lo"}}]}).to_string(),
            json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}).to_string(),
        ],
        usage: Some(json!({"prompt_tokens": 5, "completion_tokens": 2})),
    }])
    .await;
    let s = seeded().await;
    seeded_model(&s, &stub).await;

    let (status, headers, body) = send_streaming(
        s.app.router(),
        post_messages(&s.cookie, messages_body("m", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CONTENT_TYPE],
        "text/event-stream; charset=utf-8"
    );
    let text = body_text(body).await;
    assert_eq!(
        event_names(&text),
        [
            "message_start",
            "content_block_start",
            "content_block_delta",
            "content_block_delta",
            "content_block_stop",
            "message_delta",
            "message_stop"
        ],
        "{text}"
    );
    assert!(!text.contains("[DONE]"), "no [DONE] terminator: {text}");
    assert!(!text.contains("event: ping"), "no ping in v1: {text}");
    let data = event_data(&text);
    assert_eq!(data[0]["message"]["model"], "m");
    assert_eq!(data[0]["message"]["content"], json!([]));
    assert_eq!(
        data[2]["delta"],
        json!({"type": "text_delta", "text": "Hel"})
    );
    assert_eq!(data[5]["delta"]["stop_reason"], "end_turn");
    assert_eq!(data[5]["usage"]["input_tokens"], 5);
    assert_eq!(data[5]["usage"]["output_tokens"], 2);
    assert_eq!(
        response_header(&headers, "request-id"),
        response_header(&headers, "x-request-id")
    );
}

#[tokio::test]
async fn text_and_tool_calls_stream_with_stable_block_indices() {
    let stub = Stub::spawn(vec![Scenario::Stream {
        events: vec![
            json!({"choices": [{"delta": {"content": "Sure"}}]}).to_string(),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_1",
                "function": {"name": "get_weather", "arguments": "{\"city\":"}}]}}]})
            .to_string(),
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0,
                "function": {"arguments": "\"Paris\"}"}}]}}]})
            .to_string(),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}).to_string(),
        ],
        usage: Some(json!({"prompt_tokens": 3, "completion_tokens": 5})),
    }])
    .await;
    let s = seeded().await;
    seeded_model(&s, &stub).await;

    let (status, _headers, body) = send_streaming(
        s.app.router(),
        post_messages(&s.cookie, messages_body("m", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = body_text(body).await;
    assert_eq!(
        event_names(&text),
        [
            "message_start",
            "content_block_start",
            "content_block_delta",
            "content_block_stop",
            "content_block_start",
            "content_block_delta",
            "content_block_stop",
            "message_delta",
            "message_stop"
        ],
        "{text}"
    );
    let data = event_data(&text);
    assert_eq!(data[1]["index"], 0, "the text block is first");
    assert_eq!(data[4]["index"], 1, "the tool block follows the text");
    assert_eq!(data[4]["content_block"]["id"], "call_1");
    assert_eq!(data[4]["content_block"]["input"], json!({}));
    assert_eq!(
        data[5]["delta"],
        json!({"type": "input_json_delta", "partial_json": "{\"city\":\"Paris\"}"})
    );
    assert_eq!(data[7]["delta"]["stop_reason"], "tool_use");
    assert!(!text.contains("[DONE]"), "{text}");
}

#[tokio::test]
async fn a_tool_only_stream_starts_at_index_zero() {
    let stub = Stub::spawn(vec![Scenario::Stream {
        events: vec![
            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_9",
                "function": {"name": "noop", "arguments": "{}"}}]},
                "finish_reason": "tool_calls"}]})
            .to_string(),
        ],
        usage: None,
    }])
    .await;
    let s = seeded().await;
    seeded_model(&s, &stub).await;

    let (status, _headers, body) = send_streaming(
        s.app.router(),
        post_messages(&s.cookie, messages_body("m", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = body_text(body).await;
    let data = event_data(&text);
    let start = data
        .iter()
        .find(|event| event["type"] == "content_block_start")
        .expect("a block start");
    assert_eq!(start["index"], 0);
    assert_eq!(start["content_block"]["type"], "tool_use");
    assert_eq!(start["content_block"]["name"], "noop");
}

#[tokio::test]
async fn a_mid_stream_failure_emits_an_error_and_no_message_stop() {
    let stub = Stub::spawn(vec![Scenario::Truncate { after: 1 }]).await;
    let s = seeded().await;
    seeded_model(&s, &stub).await;

    let (status, _headers, body) = send_streaming(
        s.app.router(),
        post_messages(&s.cookie, messages_body("m", true)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = body_text(body).await;
    let names = event_names(&text);
    assert_eq!(names.last().map(String::as_str), Some("error"), "{text}");
    assert!(
        !names.iter().any(|name| name == "message_stop"),
        "no message_stop after an error: {text}"
    );
    assert!(!text.contains("[DONE]"), "{text}");
}

// -----------------------------------------------------------------------
// Errors
// -----------------------------------------------------------------------

#[tokio::test]
async fn a_missing_max_tokens_is_a_400_in_the_anthropic_envelope() {
    let s = seeded().await;
    let mut body = messages_body("m", false);
    body.as_object_mut().expect("object").remove("max_tokens");
    let response = send(s.app.router(), post_messages(&s.cookie, body)).await;
    assert_eq!(
        response.status,
        StatusCode::BAD_REQUEST,
        "{}",
        response.body
    );
    assert_eq!(response.body["type"], "error");
    assert_eq!(response.body["error"]["type"], "invalid_request_error");
    assert!(response.body["error"]["message"].as_str().is_some());
    assert!(response_header(&response.headers, "request-id").is_some());
    assert!(response_header(&response.headers, "x-request-id").is_some());
}

#[tokio::test]
async fn an_oversized_body_is_request_too_large() {
    let s = seeded_with(|config| config.max_body_bytes = 512).await;
    let body = json!({
        "model": "m",
        "max_tokens": 16,
        "messages": [{"role": "user", "content": "x".repeat(4096)}],
    });
    let response = send(s.app.router(), post_messages(&s.cookie, body)).await;
    assert_eq!(
        response.status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "{}",
        response.body
    );
    assert_eq!(response.body["type"], "error");
    assert_eq!(response.body["error"]["type"], "request_too_large");
}

#[tokio::test]
async fn an_unknown_model_is_a_404_in_the_anthropic_envelope() {
    let s = seeded().await;
    let response = send(
        s.app.router(),
        post_messages(&s.cookie, messages_body("missing", false)),
    )
    .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND, "{}", response.body);
    assert_eq!(response.body["error"]["type"], "not_found_error");
}

#[tokio::test]
async fn a_bad_key_is_an_authentication_error() {
    let s = seeded().await;
    let request = axum::http::Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-api-key", "pk_live_bogus")
        .body(Body::from(messages_body("m", false).to_string()))
        .expect("request");
    let response = send(s.app.router(), request).await;
    assert_eq!(
        response.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        response.body
    );
    assert_eq!(response.body["error"]["type"], "authentication_error");
    assert!(response_header(&response.headers, "request-id").is_some());
}

#[tokio::test]
async fn an_upstream_5xx_is_an_api_error_with_the_same_envelope() {
    let stub = Stub::spawn(vec![Scenario::Status {
        code: 500,
        headers: Vec::new(),
        body: r#"{"error":{"message":"upstream boom"}}"#.to_string(),
    }])
    .await;
    let s = seeded().await;
    seeded_model(&s, &stub).await;
    let response = send(
        s.app.router(),
        post_messages(&s.cookie, messages_body("m", false)),
    )
    .await;
    assert_eq!(
        response.status,
        StatusCode::BAD_GATEWAY,
        "{}",
        response.body
    );
    assert_eq!(response.body["error"]["type"], "api_error");
}

#[tokio::test]
async fn a_rate_limited_key_is_a_rate_limit_error() {
    let stub = Stub::spawn(vec![rendered_scenario()]).await;
    let s = seeded().await;
    seeded_model(&s, &stub).await;
    // The request's estimate cannot fit a one-token-per-minute budget.
    let key = api_key_for(&s.app, &s.uid, &s.uid, None, Some(1)).await;
    let request = axum::http::Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .body(Body::from(messages_body("m", false).to_string()))
        .expect("request");
    let response = send(s.app.router(), request).await;
    assert_eq!(
        response.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        response.body
    );
    assert_eq!(response.body["error"]["type"], "rate_limit_error");
    assert!(response_header(&response.headers, "retry-after").is_some());
}

#[tokio::test]
async fn both_authentication_headers_reach_the_pipeline() {
    let stub = Stub::spawn(vec![
        completion(usage_json(1, 1)),
        completion(usage_json(1, 1)),
    ])
    .await;
    let s = seeded().await;
    seeded_model(&s, &stub).await;
    let key = api_key_for(&s.app, &s.uid, &s.uid, None, None).await;

    for header_name in ["x-api-key", "authorization"] {
        let value = match header_name {
            "x-api-key" => key.clone(),
            _ => format!("Bearer {key}"),
        };
        let request = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/v1/messages")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header_name, value)
            .body(Body::from(messages_body("m", false).to_string()))
            .expect("request");
        let response = send(s.app.router(), request).await;
        assert_eq!(
            response.status,
            StatusCode::OK,
            "{header_name}: {}",
            response.body
        );
        assert_eq!(response.body["type"], "message");
    }
    assert_eq!(stub.request_count(), 2);
}

// -----------------------------------------------------------------------
// count_tokens
// -----------------------------------------------------------------------

#[tokio::test]
async fn count_tokens_returns_the_estimate_without_calling_upstream() {
    let stub = Stub::spawn(vec![]).await;
    let s = seeded().await;
    seeded_model(&s, &stub).await;

    let body = json!({
        "model": "m",
        "messages": [{"role": "user", "content": "0123456789abcdef"}]
    });
    let response = send(
        s.app.router(),
        api_request(
            Method::POST,
            "/v1/messages/count_tokens",
            Some(body),
            Some(&s.cookie),
            None,
        ),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    assert_eq!(response.body, json!({"input_tokens": 4}));
    assert_eq!(stub.request_count(), 0, "count_tokens never calls upstream");
    assert!(response_header(&response.headers, "request-id").is_some());
}

// -----------------------------------------------------------------------
// Aliases
// -----------------------------------------------------------------------

fn alias_request(
    method: Method,
    uri: &str,
    cookie: &str,
    csrf: &str,
    body: Option<Value>,
) -> axum::http::Request<Body> {
    api_request(method, uri, body, Some(cookie), Some(csrf))
}

async fn audit_actions(app: &TestApp) -> Vec<String> {
    sqlx::query_scalar("SELECT action FROM audit_log WHERE action LIKE 'alias.%' ORDER BY id")
        .fetch_all(&app.state.pool)
        .await
        .expect("audit rows")
}

#[tokio::test]
async fn alias_crud_enforces_the_documented_rules() {
    let stub = Stub::spawn(vec![]).await;
    let s = seeded().await;
    seeded_model(&s, &stub).await;
    let router = s.app.router();

    let created = send(
        router.clone(),
        alias_request(
            Method::POST,
            "/api/aliases",
            &s.cookie,
            &s.csrf,
            Some(json!({"name": "claude-sonnet-4-5", "target": "m"})),
        ),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);
    assert_eq!(created.body["name"], "claude-sonnet-4-5");
    assert_eq!(created.body["target_kind"], "model");
    assert_eq!(created.body["resolves"], true);
    let alias_id = created.body["id"].as_str().expect("alias id").to_string();

    // NOCASE uniqueness.
    let duplicate = send(
        router.clone(),
        alias_request(
            Method::POST,
            "/api/aliases",
            &s.cookie,
            &s.csrf,
            Some(json!({"name": "CLAUDE-SONNET-4-5", "target": "m"})),
        ),
    )
    .await;
    assert_eq!(duplicate.status, StatusCode::CONFLICT, "{}", duplicate.body);
    assert_eq!(duplicate.body["error"]["code"], "alias_name_taken");

    // Shadowing a callable id: upstream id and canonical name (NOCASE).
    for name in ["test-model", "M"] {
        let shadow = send(
            router.clone(),
            alias_request(
                Method::POST,
                "/api/aliases",
                &s.cookie,
                &s.csrf,
                Some(json!({"name": name, "target": "m"})),
            ),
        )
        .await;
        assert_eq!(
            shadow.status,
            StatusCode::CONFLICT,
            "{name}: {}",
            shadow.body
        );
        assert_eq!(shadow.body["error"]["code"], "alias_name_taken");
    }

    // The combo namespace is reserved.
    let combo_name = send(
        router.clone(),
        alias_request(
            Method::POST,
            "/api/aliases",
            &s.cookie,
            &s.csrf,
            Some(json!({"name": "combo:fast", "target": "m"})),
        ),
    )
    .await;
    assert_eq!(
        combo_name.status,
        StatusCode::BAD_REQUEST,
        "{}",
        combo_name.body
    );
    assert_eq!(combo_name.body["error"]["code"], "invalid_name");

    // A target that does not resolve is refused.
    let invalid_target = send(
        router.clone(),
        alias_request(
            Method::POST,
            "/api/aliases",
            &s.cookie,
            &s.csrf,
            Some(json!({"name": "other", "target": "no-such-model"})),
        ),
    )
    .await;
    assert_eq!(
        invalid_target.status,
        StatusCode::BAD_REQUEST,
        "{}",
        invalid_target.body
    );
    assert_eq!(invalid_target.body["error"]["code"], "invalid_target");

    // Renaming onto a callable id is the same 409.
    let rename = send(
        router.clone(),
        alias_request(
            Method::PATCH,
            &format!("/api/aliases/{alias_id}"),
            &s.cookie,
            &s.csrf,
            Some(json!({"name": "test-model"})),
        ),
    )
    .await;
    assert_eq!(rename.status, StatusCode::CONFLICT, "{}", rename.body);

    // Disabling keeps the row but the listing shows the flag.
    let disabled = send(
        router.clone(),
        alias_request(
            Method::PATCH,
            &format!("/api/aliases/{alias_id}"),
            &s.cookie,
            &s.csrf,
            Some(json!({"enabled": false})),
        ),
    )
    .await;
    assert_eq!(disabled.status, StatusCode::OK, "{}", disabled.body);
    assert_eq!(disabled.body["enabled"], false);

    let listing = send(
        router.clone(),
        alias_request(Method::GET, "/api/aliases", &s.cookie, &s.csrf, None),
    )
    .await;
    assert_eq!(listing.status, StatusCode::OK, "{}", listing.body);
    assert_eq!(listing.body["data"].as_array().expect("data").len(), 1);
    assert_eq!(listing.body["data"][0]["name"], "claude-sonnet-4-5");
    assert_eq!(listing.body["data"][0]["enabled"], false);

    let deleted = send(
        router.clone(),
        alias_request(
            Method::DELETE,
            &format!("/api/aliases/{alias_id}"),
            &s.cookie,
            &s.csrf,
            None,
        ),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let listing = send(
        router.clone(),
        alias_request(Method::GET, "/api/aliases", &s.cookie, &s.csrf, None),
    )
    .await;
    assert_eq!(listing.body["data"].as_array().expect("data").len(), 0);

    assert_eq!(
        audit_actions(&s.app).await,
        ["alias.create", "alias.update", "alias.delete"]
    );
}

#[tokio::test]
async fn an_alias_routes_on_both_surfaces_and_keeps_the_requested_name_in_the_log() {
    let stub = Stub::spawn(vec![
        completion(usage_json(3, 2)),
        completion(usage_json(3, 2)),
    ])
    .await;
    let s = seeded().await;
    let (model_id, offering_id, _credential_id) = seeded_model(&s, &stub).await;
    let router = s.app.router();

    let created = send(
        router.clone(),
        alias_request(
            Method::POST,
            "/api/aliases",
            &s.cookie,
            &s.csrf,
            Some(json!({"name": "claude-sonnet-4-5", "target": "m"})),
        ),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);

    // OpenAI surface.
    let chat = send(
        router.clone(),
        chat_request_for(
            &s.cookie,
            json!({
                "model": "claude-sonnet-4-5",
                "messages": [{"role": "user", "content": "hi"}],
                "max_tokens": 8
            }),
        ),
    )
    .await;
    assert_eq!(chat.status, StatusCode::OK, "{}", chat.body);
    assert_eq!(stub.requests()[0].body["model"], "test-model");

    // Anthropic surface echoes the alias and routes the target.
    let message = send(
        router.clone(),
        post_messages(&s.cookie, messages_body("claude-sonnet-4-5", false)),
    )
    .await;
    assert_eq!(message.status, StatusCode::OK, "{}", message.body);
    assert_eq!(message.body["model"], "claude-sonnet-4-5");
    assert_eq!(stub.requests()[1].body["model"], "test-model");

    let requested: Vec<Option<String>> =
        sqlx::query_scalar("SELECT requested_model FROM request_logs ORDER BY rowid")
            .fetch_all(&s.app.state.pool)
            .await
            .expect("request logs");
    assert_eq!(
        requested,
        [
            Some("claude-sonnet-4-5".to_string()),
            Some("claude-sonnet-4-5".to_string())
        ],
        "the log keeps what the client sent"
    );

    // A disabled alias is absent: the usual model_not_found.
    let alias_id: String = sqlx::query_scalar("SELECT id FROM model_aliases")
        .fetch_one(&s.app.state.pool)
        .await
        .expect("alias id");
    sqlx::query("UPDATE model_aliases SET enabled = 0 WHERE id = ?")
        .bind(&alias_id)
        .execute(&s.app.state.pool)
        .await
        .expect("disable alias");
    let missing = send(
        router.clone(),
        post_messages(&s.cookie, messages_body("claude-sonnet-4-5", false)),
    )
    .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND, "{}", missing.body);
    assert_eq!(missing.body["error"]["type"], "not_found_error");

    // A target removed after creation gives the explicit alias 404.
    sqlx::query("UPDATE model_aliases SET enabled = 1 WHERE id = ?")
        .bind(&alias_id)
        .execute(&s.app.state.pool)
        .await
        .expect("enable alias");
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    catalog::delete_offering(&s.app.state.pool, &actor, &offering_id)
        .await
        .expect("delete the target");
    let broken = send(
        router.clone(),
        post_messages(&s.cookie, messages_body("claude-sonnet-4-5", false)),
    )
    .await;
    assert_eq!(broken.status, StatusCode::NOT_FOUND, "{}", broken.body);
    let message = broken.body["error"]["message"]
        .as_str()
        .expect("error message");
    assert!(message.contains("claude-sonnet-4-5"), "{message}");
    assert!(message.contains("\"m\""), "names the target too: {message}");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM offerings WHERE model_id = ?")
            .bind(&model_id)
            .fetch_one(&s.app.state.pool)
            .await
            .expect("offering count"),
        0
    );
}

#[tokio::test]
async fn the_model_listing_shows_an_alias_only_to_a_caller_who_can_see_the_target() {
    let stub = Stub::spawn(vec![]).await;
    let s = seeded().await;
    let (model_id, _offering_id, credential_id) = seeded_model(&s, &stub).await;
    let router = s.app.router();

    let created = send(
        router.clone(),
        alias_request(
            Method::POST,
            "/api/aliases",
            &s.cookie,
            &s.csrf,
            Some(json!({"name": "claude-sonnet-4-5", "target": "m"})),
        ),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);

    let admin = send(
        router.clone(),
        api_request(Method::GET, "/v1/models", None, Some(&s.cookie), None),
    )
    .await;
    assert_eq!(admin.status, StatusCode::OK, "{}", admin.body);
    let alias_entry = admin.body["data"]
        .as_array()
        .expect("data")
        .iter()
        .find(|entry| entry["id"] == "claude-sonnet-4-5")
        .expect("the alias entry");
    assert_eq!(alias_entry["name"], "claude-sonnet-4-5");
    assert_eq!(alias_entry["alias_of"], "test-model");
    assert!(
        admin.body["data"]
            .as_array()
            .expect("data")
            .iter()
            .any(|entry| entry["id"] == "test-model" && entry.get("alias_of").is_none()),
        "the target's own entry stays and real models carry no alias_of: {}",
        admin.body
    );

    // A user with no grants cannot see the target, so the alias is hidden.
    let user_id = s
        .app
        .create_user("user@example.test", Role::User, true)
        .await;
    let (user_cookie, _csrf) = login(&router, "user@example.test").await;
    let denied = send(
        router.clone(),
        api_request(Method::GET, "/v1/models", None, Some(&user_cookie), None),
    )
    .await;
    assert_eq!(denied.status, StatusCode::OK, "{}", denied.body);
    assert_eq!(
        denied.body["data"].as_array().expect("data").len(),
        0,
        "no target visibility, no alias: {}",
        denied.body
    );

    // Granting the target and its credential makes the alias visible.
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    for (resource_type, resource_id) in [
        ("model", model_id.clone()),
        ("credential", credential_id.clone()),
    ] {
        crate::access::create_grant(
            &s.app.state.pool,
            &actor,
            &crate::access::GrantInput {
                subject_type: "user".to_string(),
                subject_id: user_id.clone(),
                resource_type: resource_type.to_string(),
                resource_id,
                mode: "allow".to_string(),
            },
        )
        .await
        .expect("grant");
    }
    let allowed = send(
        router.clone(),
        api_request(Method::GET, "/v1/models", None, Some(&user_cookie), None),
    )
    .await;
    assert_eq!(allowed.status, StatusCode::OK, "{}", allowed.body);
    let entry = allowed.body["data"]
        .as_array()
        .expect("data")
        .iter()
        .find(|entry| entry["id"] == "claude-sonnet-4-5")
        .expect("the alias is visible with the target");
    assert_eq!(entry["alias_of"], "test-model");
}

#[tokio::test]
async fn a_model_discovered_later_keeps_the_alias_out_of_the_listing() {
    let stub = Stub::spawn(vec![]).await;
    let s = seeded().await;
    let _seeded = seeded_model(&s, &stub).await;
    let router = s.app.router();

    let created = send(
        router.clone(),
        alias_request(
            Method::POST,
            "/api/aliases",
            &s.cookie,
            &s.csrf,
            Some(json!({"name": "claude-sonnet-4-5", "target": "m"})),
        ),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);

    // A later discovery creates a model whose upstream id is the alias name.
    let (provider_id, _credential_id) =
        provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let late_model = model(&s.app, &s.uid, "claude-sonnet-4-5", None, Some(128)).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &late_model,
        "claude-sonnet-4-5",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;

    let listing = send(
        router,
        api_request(Method::GET, "/v1/models", None, Some(&s.cookie), None),
    )
    .await;
    assert_eq!(listing.status, StatusCode::OK, "{}", listing.body);
    let matching: Vec<&Value> = listing.body["data"]
        .as_array()
        .expect("data")
        .iter()
        .filter(|entry| entry["id"] == "claude-sonnet-4-5")
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "one entry per id, the alias is hidden: {}",
        listing.body
    );
    assert!(
        matching[0].get("alias_of").is_none(),
        "the real model keeps the id: {}",
        listing.body
    );
}

#[tokio::test]
async fn a_combo_target_alias_is_listed_with_its_combo_id() {
    let stub = Stub::spawn(vec![]).await;
    let s = seeded().await;
    let (_model_id, offering_id, _credential_id) = seeded_model(&s, &stub).await;
    combo(&s, "fast", "ordered", None, &[(&offering_id, None)]).await;
    let router = s.app.router();

    let created = send(
        router.clone(),
        alias_request(
            Method::POST,
            "/api/aliases",
            &s.cookie,
            &s.csrf,
            Some(json!({"name": "claude-opus-5", "target": "combo:fast"})),
        ),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);

    let listing = send(
        router,
        api_request(Method::GET, "/v1/models", None, Some(&s.cookie), None),
    )
    .await;
    assert_eq!(listing.status, StatusCode::OK, "{}", listing.body);
    let entry = listing.body["data"]
        .as_array()
        .expect("data")
        .iter()
        .find(|entry| entry["id"] == "claude-opus-5")
        .expect("the combo alias entry");
    assert_eq!(entry["alias_of"], "combo:fast");
}

#[tokio::test]
async fn a_user_manages_only_personal_aliases_and_needs_target_access() {
    let stub = Stub::spawn(vec![]).await;
    let s = seeded().await;
    let (model_id, _offering_id, credential_id) = seeded_model(&s, &stub).await;
    let router = s.app.router();

    let global = send(
        router.clone(),
        alias_request(
            Method::POST,
            "/api/aliases",
            &s.cookie,
            &s.csrf,
            Some(json!({"name": "global-name", "target": "m"})),
        ),
    )
    .await;
    assert_eq!(global.status, StatusCode::CREATED, "{}", global.body);
    let global_id = global.body["id"].as_str().expect("id").to_string();

    let user_id = s
        .app
        .create_user("user@example.test", Role::User, true)
        .await;
    let (cookie, csrf) = login(&router, "user@example.test").await;

    // Without a model grant the owner cannot point an alias at it.
    let denied = send(
        router.clone(),
        alias_request(
            Method::POST,
            "/api/aliases",
            &cookie,
            &csrf,
            Some(json!({"name": "mine", "target": "m"})),
        ),
    )
    .await;
    assert_eq!(denied.status, StatusCode::BAD_REQUEST, "{}", denied.body);
    assert_eq!(denied.body["error"]["code"], "invalid_target");

    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    for (resource_type, resource_id) in [
        ("model", model_id.clone()),
        ("credential", credential_id.clone()),
    ] {
        crate::access::create_grant(
            &s.app.state.pool,
            &actor,
            &crate::access::GrantInput {
                subject_type: "user".to_string(),
                subject_id: user_id.clone(),
                resource_type: resource_type.to_string(),
                resource_id,
                mode: "allow".to_string(),
            },
        )
        .await
        .expect("grant");
    }

    let mine = send(
        router.clone(),
        alias_request(
            Method::POST,
            "/api/aliases",
            &cookie,
            &csrf,
            Some(json!({"name": "mine", "target": "m"})),
        ),
    )
    .await;
    assert_eq!(mine.status, StatusCode::CREATED, "{}", mine.body);
    assert_eq!(mine.body["owner"], user_id);
    assert_eq!(mine.body["editable"], true);
    let mine_id = mine.body["id"].as_str().expect("id").to_string();

    // The user sees the global row read-only and the personal row editable.
    let listing = send(
        router.clone(),
        api_request(Method::GET, "/api/aliases", None, Some(&cookie), None),
    )
    .await;
    assert_eq!(listing.status, StatusCode::OK, "{}", listing.body);
    let data = listing.body["data"].as_array().expect("data");
    let global_row = data
        .iter()
        .find(|row| row["name"] == "global-name")
        .expect("global visible");
    assert_eq!(global_row["owner"], Value::Null);
    assert_eq!(global_row["editable"], false);
    let personal = data
        .iter()
        .find(|row| row["name"] == "mine")
        .expect("personal visible");
    assert_eq!(personal["owner"], user_id);
    assert_eq!(personal["editable"], true);

    // A personal alias is not another user's to edit or delete.
    for method in [Method::PATCH, Method::DELETE] {
        let denied = send(
            router.clone(),
            alias_request(
                method,
                &format!("/api/aliases/{global_id}"),
                &cookie,
                &csrf,
                Some(json!({"enabled": false})),
            ),
        )
        .await;
        assert_eq!(denied.status, StatusCode::FORBIDDEN, "{}", denied.body);
    }
    let patched = send(
        router.clone(),
        alias_request(
            Method::PATCH,
            &format!("/api/aliases/{mine_id}"),
            &cookie,
            &csrf,
            Some(json!({"enabled": false})),
        ),
    )
    .await;
    assert_eq!(patched.status, StatusCode::OK, "{}", patched.body);
    assert_eq!(patched.body["enabled"], false);
    let deleted = send(
        router,
        alias_request(
            Method::DELETE,
            &format!("/api/aliases/{mine_id}"),
            &cookie,
            &csrf,
            None,
        ),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.body);
}

#[tokio::test]
async fn an_admin_creates_an_alias_for_another_user() {
    let stub = Stub::spawn(vec![]).await;
    let s = seeded().await;
    let (model_id, _offering_id, credential_id) = seeded_model(&s, &stub).await;
    let router = s.app.router();
    let user_id = s
        .app
        .create_user("user@example.test", Role::User, true)
        .await;
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    for (resource_type, resource_id) in [("model", model_id), ("credential", credential_id)] {
        crate::access::create_grant(
            &s.app.state.pool,
            &actor,
            &crate::access::GrantInput {
                subject_type: "user".to_string(),
                subject_id: user_id.clone(),
                resource_type: resource_type.to_string(),
                resource_id,
                mode: "allow".to_string(),
            },
        )
        .await
        .expect("grant");
    }

    let created = send(
        router.clone(),
        alias_request(
            Method::POST,
            "/api/aliases",
            &s.cookie,
            &s.csrf,
            Some(json!({"name": "theirs", "target": "m", "owner_user_id": user_id})),
        ),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);
    assert_eq!(created.body["owner"], user_id);

    let missing = send(
        router.clone(),
        alias_request(
            Method::POST,
            "/api/aliases",
            &s.cookie,
            &s.csrf,
            Some(json!({"name": "nowhere", "target": "m", "owner_user_id": "missing"})),
        ),
    )
    .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND, "{}", missing.body);

    let (cookie, csrf) = login(&router, "user@example.test").await;
    let forbidden = send(
        router.clone(),
        alias_request(
            Method::POST,
            "/api/aliases",
            &cookie,
            &csrf,
            Some(json!({"name": "other", "target": "m", "owner_user_id": s.uid})),
        ),
    )
    .await;
    assert_eq!(
        forbidden.status,
        StatusCode::FORBIDDEN,
        "{}",
        forbidden.body
    );

    let listing = send(
        router,
        api_request(Method::GET, "/api/aliases", None, Some(&cookie), None),
    )
    .await;
    assert_eq!(listing.status, StatusCode::OK, "{}", listing.body);
    let row = listing.body["data"]
        .as_array()
        .expect("data")
        .iter()
        .find(|row| row["name"] == "theirs")
        .expect("the admin-created alias is visible to its owner");
    assert_eq!(row["owner"], user_id);
    assert_eq!(row["owner_email"], "user@example.test");
    assert_eq!(row["editable"], true);
}

#[tokio::test]
async fn a_personal_alias_wins_over_a_global_alias_and_shadows_a_real_id() {
    let stub = Stub::spawn(vec![]).await;
    let s = seeded().await;
    let (model_id, _offering_id, first_credential_id) = seeded_model(&s, &stub).await;
    let (provider_id, credential_id) =
        provider_with_credential(&s.app, &s.uid, "p2", &stub.base_url, None).await;
    let second_model = model(&s.app, &s.uid, "m2", None, Some(128)).await;
    offering(
        &s.app,
        &s.uid,
        &provider_id,
        &second_model,
        "test-model-2",
        "2026-01-01T00:00:02.000Z",
        None,
    )
    .await;
    let router = s.app.router();

    let user_id = s
        .app
        .create_user("user@example.test", Role::User, true)
        .await;
    let (cookie, csrf) = login(&router, "user@example.test").await;
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    for (resource_type, resource_id) in [
        ("model", model_id.clone()),
        ("credential", first_credential_id.clone()),
        ("model", second_model.clone()),
        ("credential", credential_id),
    ] {
        crate::access::create_grant(
            &s.app.state.pool,
            &actor,
            &crate::access::GrantInput {
                subject_type: "user".to_string(),
                subject_id: user_id.clone(),
                resource_type: resource_type.to_string(),
                resource_id,
                mode: "allow".to_string(),
            },
        )
        .await
        .expect("grant");
    }

    let global = send(
        router.clone(),
        alias_request(
            Method::POST,
            "/api/aliases",
            &s.cookie,
            &s.csrf,
            Some(json!({"name": "shared", "target": "m"})),
        ),
    )
    .await;
    assert_eq!(global.status, StatusCode::CREATED, "{}", global.body);
    let personal = send(
        router.clone(),
        alias_request(
            Method::POST,
            "/api/aliases",
            &cookie,
            &csrf,
            Some(json!({"name": "shared", "target": "m2"})),
        ),
    )
    .await;
    assert_eq!(personal.status, StatusCode::CREATED, "{}", personal.body);
    let personal_id = personal.body["id"].as_str().expect("id").to_string();

    assert_eq!(
        pareto_core::aliases::resolve(&s.app.state.pool, "shared", &user_id)
            .await
            .expect("resolve"),
        Some("m2".to_string())
    );
    assert_eq!(
        pareto_core::aliases::resolve(&s.app.state.pool, "shared", &s.uid)
            .await
            .expect("resolve"),
        Some("m".to_string())
    );

    // The personal name may shadow a real callable id: the listing keeps one
    // entry with that id and points it at the personal target.
    let shadow = send(
        router.clone(),
        alias_request(
            Method::POST,
            "/api/aliases",
            &cookie,
            &csrf,
            Some(json!({"name": "test-model", "target": "m2"})),
        ),
    )
    .await;
    assert_eq!(shadow.status, StatusCode::CREATED, "{}", shadow.body);
    let listing = send(
        router.clone(),
        api_request(Method::GET, "/v1/models", None, Some(&cookie), None),
    )
    .await;
    assert_eq!(listing.status, StatusCode::OK, "{}", listing.body);
    let matching: Vec<&Value> = listing.body["data"]
        .as_array()
        .expect("data")
        .iter()
        .filter(|entry| entry["id"] == "test-model")
        .collect();
    assert_eq!(matching.len(), 1, "one entry per id: {}", listing.body);
    assert_eq!(matching[0]["alias_of"], "test-model-2");

    // The target can disappear after the alias was created; the alias still
    // owns the name, so the real entry must not stay in the list.
    let deleted = send(
        router.clone(),
        api_request(
            Method::DELETE,
            &format!("/api/models/{second_model}"),
            None,
            Some(&s.cookie),
            Some(&s.csrf),
        ),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT, "{}", deleted.body);
    let after = send(
        router.clone(),
        api_request(Method::GET, "/v1/models", None, Some(&cookie), None),
    )
    .await;
    assert_eq!(after.status, StatusCode::OK, "{}", after.body);
    assert!(
        !after.body["data"]
            .as_array()
            .expect("data")
            .iter()
            .any(|entry| entry["id"] == "test-model"),
        "the real id stays shadowed: {}",
        after.body
    );

    // Disabling the personal alias falls back to the global one.
    let disabled = send(
        router,
        alias_request(
            Method::PATCH,
            &format!("/api/aliases/{personal_id}"),
            &cookie,
            &csrf,
            Some(json!({"enabled": false})),
        ),
    )
    .await;
    assert_eq!(disabled.status, StatusCode::OK, "{}", disabled.body);
    assert_eq!(
        pareto_core::aliases::resolve(&s.app.state.pool, "shared", &user_id)
            .await
            .expect("resolve"),
        Some("m".to_string())
    );
}

#[tokio::test]
async fn a_personal_alias_needs_an_account_grant_not_a_key_grant() {
    let stub = Stub::spawn(vec![]).await;
    let s = seeded().await;
    let (model_id, _offering_id, credential_id) = seeded_model(&s, &stub).await;
    let router = s.app.router();
    let user_id = s
        .app
        .create_user("user@example.test", Role::User, true)
        .await;
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    let key = crate::api_keys::create_key(
        &s.app.state.pool,
        &actor,
        &user_id,
        &crate::api_keys::ApiKeyInput {
            name: "sdk".to_string(),
            expires_at: None,
            scopes: None,
            rate_limit_rpm: None,
            rate_limit_tpm: None,
        },
    )
    .await
    .expect("api key");
    // The key may reach the model and the credential; the account has no
    // grants at all. A personal alias is the account's to own, so the key's
    // grants must not count.
    for (resource_type, resource_id) in [("model", model_id), ("credential", credential_id)] {
        crate::access::create_grant(
            &s.app.state.pool,
            &actor,
            &crate::access::GrantInput {
                subject_type: "api_key".to_string(),
                subject_id: key.view.id.clone(),
                resource_type: resource_type.to_string(),
                resource_id,
                mode: "allow".to_string(),
            },
        )
        .await
        .expect("grant");
    }

    let (cookie, csrf) = login(&router, "user@example.test").await;
    let created = send(
        router,
        alias_request(
            Method::POST,
            "/api/aliases",
            &cookie,
            &csrf,
            Some(json!({"name": "key-only", "target": "m"})),
        ),
    )
    .await;
    assert_eq!(created.status, StatusCode::BAD_REQUEST, "{}", created.body);
    assert_eq!(created.body["error"]["code"], "invalid_target");
}

#[tokio::test]
async fn a_key_deny_blocks_a_personal_alias_request() {
    let stub = Stub::spawn(vec![rendered_scenario()]).await;
    let s = seeded().await;
    let (model_id, _offering_id, credential_id) = seeded_model(&s, &stub).await;
    let router = s.app.router();
    let user_id = s
        .app
        .create_user("user@example.test", Role::User, true)
        .await;
    let actor = Actor {
        user_id: &s.uid,
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    for (resource_type, resource_id) in [("model", model_id.clone()), ("credential", credential_id)]
    {
        crate::access::create_grant(
            &s.app.state.pool,
            &actor,
            &crate::access::GrantInput {
                subject_type: "user".to_string(),
                subject_id: user_id.clone(),
                resource_type: resource_type.to_string(),
                resource_id,
                mode: "allow".to_string(),
            },
        )
        .await
        .expect("grant");
    }
    let created = send(
        router.clone(),
        alias_request(
            Method::POST,
            "/api/aliases",
            &s.cookie,
            &s.csrf,
            Some(json!({"name": "personal", "target": "m", "owner_user_id": user_id})),
        ),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);

    let key = crate::api_keys::create_key(
        &s.app.state.pool,
        &actor,
        &user_id,
        &crate::api_keys::ApiKeyInput {
            name: "sdk".to_string(),
            expires_at: None,
            scopes: None,
            rate_limit_rpm: None,
            rate_limit_tpm: None,
        },
    )
    .await
    .expect("api key");
    // The account allows the model; the key denies it. A deny narrows the
    // owner's access, so the alias resolves but the request is refused.
    crate::access::create_grant(
        &s.app.state.pool,
        &actor,
        &crate::access::GrantInput {
            subject_type: "api_key".to_string(),
            subject_id: key.view.id.clone(),
            resource_type: "model".to_string(),
            resource_id: model_id,
            mode: "deny".to_string(),
        },
    )
    .await
    .expect("key deny");

    let request = axum::http::Request::builder()
        .method(Method::POST)
        .uri("/v1/messages")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {}", key.key))
        .body(Body::from(messages_body("personal", false).to_string()))
        .expect("request");
    let response = send(router, request).await;
    assert_eq!(response.status, StatusCode::FORBIDDEN, "{}", response.body);
    assert_eq!(response.body["type"], "error");
    assert_eq!(response.body["error"]["type"], "permission_error");
}
