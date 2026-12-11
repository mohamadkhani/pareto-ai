//! HTTP tests for `POST /api/providers/{id}/discover-models`: the route, its
//! error bodies, and the catalog rows it writes. The pure payload and identity
//! units stay in `pareto_core::catalog::discovery`.

use axum::http::{Method, StatusCode};
use serde_json::json;

use pareto_core::catalog::discovery::{DiscoveryError, discover_models_with_timeout};

use std::time::Duration;

use crate::auth::Role;
use crate::test_support::{
    self, TestApp, api_request, send, spawn_hanging_server, spawn_static_server,
};
use pareto_core::catalog::{Actor, DiscoveryInput};

struct Seeded {
    app: TestApp,
    router: axum::Router,
    cookie: String,
    csrf: String,
    provider_id: String,
}

async fn seeded(base_url: &str) -> Seeded {
    let app = TestApp::new().await;
    app.create_user("admin@example.com", Role::Admin, true)
        .await;
    let router = app.router();
    let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
    let created = send(
        router.clone(),
        api_request(
            Method::POST,
            "/api/providers",
            Some(json!({ "name": "acme", "base_url": base_url })),
            Some(&cookie),
            Some(&csrf),
        ),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);
    let provider_id = created.body["id"]
        .as_str()
        .expect("provider id")
        .to_string();
    let credential = send(
        router.clone(),
        api_request(
            Method::POST,
            &format!("/api/providers/{provider_id}/credentials"),
            Some(json!({ "label": "primary", "secret": "sk-live-secret",
                             "headers": { "x-tenant": "team-a" } })),
            Some(&cookie),
            Some(&csrf),
        ),
    )
    .await;
    assert_eq!(
        credential.status,
        StatusCode::CREATED,
        "{}",
        credential.body
    );
    Seeded {
        app,
        router,
        cookie,
        csrf,
        provider_id,
    }
}

async fn discover(s: &Seeded, body: serde_json::Value) -> crate::test_support::TestResponse {
    send(
        s.router.clone(),
        api_request(
            Method::POST,
            &format!("/api/providers/{}/discover-models", s.provider_id),
            Some(body),
            Some(&s.cookie),
            Some(&s.csrf),
        ),
    )
    .await
}

async fn counts(s: &Seeded) -> (i64, i64) {
    let models: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM models")
        .fetch_one(&s.app.state.pool)
        .await
        .expect("model count");
    let offerings: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM offerings")
        .fetch_one(&s.app.state.pool)
        .await
        .expect("offering count");
    (models, offerings)
}

#[tokio::test]
async fn discovery_round_trip_is_audited_idempotent_and_preserves_manual_work() {
    let (addr, seen) = spawn_static_server(
        "200 OK",
        r#"{"data":[{"id":"alpha"},{"id":"beta"},{"id":"alpha"}]}"#,
    )
    .await;
    let s = seeded(&format!("http://{addr}/v1")).await;

    let first = discover(&s, json!({})).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    assert_eq!(first.body["discovered"], 2);
    assert_eq!(first.body["created_models"], 2);
    assert_eq!(first.body["created_offerings"], 2);
    assert_eq!(first.body["unchanged"], 0);
    assert_eq!(first.body["dry_run"], false);
    assert!(first.body["credential_id"].as_str().is_some());
    assert_eq!(counts(&s).await, (2, 2));

    // Discovery authenticated with the sealed header and the secret.
    let request = seen.lock().unwrap_or_else(|e| e.into_inner())[0].to_ascii_lowercase();
    assert!(
        request.contains("authorization: bearer sk-live-secret"),
        "{request}"
    );
    assert!(request.contains("x-tenant: team-a"), "{request}");
    assert!(request.starts_with("get /v1/models"), "{request}");

    // Manual work on an offering: overrides, headers, and price.
    let offering_id: String =
        sqlx::query_scalar("SELECT id FROM offerings WHERE upstream_model_id = 'alpha'")
            .fetch_one(&s.app.state.pool)
            .await
            .expect("offering");
    let patched = send(
        s.router.clone(),
        api_request(
            Method::PATCH,
            &format!("/api/offerings/{offering_id}"),
            Some(
                json!({ "context_override": 123456, "max_output_override": 4096,
                             "enabled": false, "headers": { "x-route": "fast" } }),
            ),
            Some(&s.cookie),
            Some(&s.csrf),
        ),
    )
    .await;
    assert_eq!(patched.status, StatusCode::OK, "{}", patched.body);
    let priced = send(
        s.router.clone(),
        api_request(
            Method::PUT,
            &format!("/api/offerings/{offering_id}/price"),
            Some(json!({ "input_per_m": 1.5 })),
            Some(&s.cookie),
            Some(&s.csrf),
        ),
    )
    .await;
    assert_eq!(priced.status, StatusCode::OK, "{}", priced.body);

    // A later run changes nothing: same summary, same rows, manual fields
    // and the manual price intact, and the model row was not rewritten.
    let second = discover(&s, json!({})).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.body);
    assert_eq!(second.body["created_models"], 0);
    assert_eq!(second.body["created_offerings"], 0);
    assert_eq!(second.body["unchanged"], 2);
    let (offering, enabled, headers_json): (String, i64, Option<String>) =
        sqlx::query_as("SELECT id, enabled, headers_json FROM offerings WHERE id = ?")
            .bind(&offering_id)
            .fetch_one(&s.app.state.pool)
            .await
            .expect("offering row");
    assert_eq!(offering, offering_id);
    assert_eq!(enabled, 0, "admin-disabled offerings stay disabled");
    assert!(
        headers_json
            .as_deref()
            .is_some_and(|raw| raw.contains("x-route")),
        "offering headers survive: {headers_json:?}"
    );
    let overrides: (Option<i64>, Option<i64>) =
        sqlx::query_as("SELECT context_override, max_output_override FROM offerings WHERE id = ?")
            .bind(&offering_id)
            .fetch_one(&s.app.state.pool)
            .await
            .expect("overrides");
    assert_eq!(overrides, (Some(123456), Some(4096)));
    let source: String = sqlx::query_scalar("SELECT source FROM prices WHERE offering_id = ?")
        .bind(&offering_id)
        .fetch_one(&s.app.state.pool)
        .await
        .expect("manual price");
    assert_eq!(source, "manual");

    let audits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE action = 'provider.discover_models'",
    )
    .fetch_one(&s.app.state.pool)
    .await
    .expect("audit count");
    assert_eq!(audits, 2, "one audit row per run");
}

#[tokio::test]
async fn a_discovered_model_does_not_overwrite_an_existing_model_row() {
    let (addr, _) = spawn_static_server("200 OK", r#"{"data":[{"id":"alpha"}]}"#).await;
    let s = seeded(&format!("http://{addr}")).await;
    let model = send(
        s.router.clone(),
        api_request(
            Method::POST,
            "/api/models",
            Some(json!({ "canonical_name": "alpha", "family": "alpha-family",
                             "context_length": 999_999 })),
            Some(&s.cookie),
            Some(&s.csrf),
        ),
    )
    .await;
    assert_eq!(model.status, StatusCode::CREATED, "{}", model.body);
    let model_id = model.body["id"].as_str().expect("model id").to_string();

    let result = discover(&s, json!({})).await;
    assert_eq!(result.status, StatusCode::OK, "{}", result.body);
    assert_eq!(result.body["created_models"], 0);
    assert_eq!(result.body["created_offerings"], 1);
    let row: (String, Option<String>, Option<i64>) =
        sqlx::query_as("SELECT canonical_name, family, context_length FROM models WHERE id = ?")
            .bind(&model_id)
            .fetch_one(&s.app.state.pool)
            .await
            .expect("model row");
    assert_eq!(
        row,
        (
            "alpha".to_string(),
            Some("alpha-family".to_string()),
            Some(999_999)
        )
    );
}

#[tokio::test]
async fn a_case_only_name_reuses_the_existing_model_and_keeps_its_spelling() {
    let (addr, _) = spawn_static_server("200 OK", r#"{"data":[{"id":"vendor/Model"}]}"#).await;
    let s = seeded(&format!("http://{addr}")).await;
    let existing = send(
        s.router.clone(),
        api_request(
            Method::POST,
            "/api/models",
            Some(json!({ "canonical_name": "vendor/model", "family": "vendor" })),
            Some(&s.cookie),
            Some(&s.csrf),
        ),
    )
    .await;
    assert_eq!(existing.status, StatusCode::CREATED, "{}", existing.body);
    let existing_id = existing.body["id"].as_str().expect("model id").to_string();

    let result = discover(&s, json!({})).await;
    assert_eq!(result.status, StatusCode::OK, "{}", result.body);
    assert_eq!(
        result.body["created_models"], 0,
        "the case-only duplicate is not a new model: {}",
        result.body
    );
    assert_eq!(result.body["created_offerings"], 1);
    assert_eq!(counts(&s).await, (1, 1));

    // The stored spelling belongs to the existing row and is untouched.
    let (id, name): (String, String) = sqlx::query_as("SELECT id, canonical_name FROM models")
        .fetch_one(&s.app.state.pool)
        .await
        .expect("model row");
    assert_eq!(id, existing_id);
    assert_eq!(name, "vendor/model");
    let linked: String = sqlx::query_scalar(
        "SELECT model_id FROM offerings WHERE upstream_model_id = 'vendor/Model'",
    )
    .fetch_one(&s.app.state.pool)
    .await
    .expect("offering link");
    assert_eq!(linked, existing_id, "the offering points at the one model");
}

#[tokio::test]
async fn last_discovery_is_persisted_on_apply_only() {
    let (addr, _) = spawn_static_server("200 OK", r#"{"data":[{"id":"alpha"}]}"#).await;
    let s = seeded(&format!("http://{addr}")).await;

    // Nothing yet.
    let providers = send(
        s.router.clone(),
        api_request(Method::GET, "/api/providers", None, Some(&s.cookie), None),
    )
    .await;
    assert_eq!(providers.status, StatusCode::OK, "{}", providers.body);
    assert!(providers.body[0]["last_discovery_at"].is_null());

    // A dry run writes nothing, not even the summary.
    let preview = discover(&s, json!({ "dry_run": true })).await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.body);
    let after_preview = send(
        s.router.clone(),
        api_request(Method::GET, "/api/providers", None, Some(&s.cookie), None),
    )
    .await;
    assert!(after_preview.body[0]["last_discovery_at"].is_null());

    // An apply persists the timestamp and the counts on the provider, so a
    // page reload renders them instead of "never".
    let applied = discover(&s, json!({})).await;
    assert_eq!(applied.status, StatusCode::OK, "{}", applied.body);
    let reloaded = send(
        s.router.clone(),
        api_request(Method::GET, "/api/providers", None, Some(&s.cookie), None),
    )
    .await;
    let provider = &reloaded.body[0];
    assert!(provider["last_discovery_at"].as_str().is_some());
    assert_eq!(provider["last_discovery_created"], 1);
    assert_eq!(provider["last_discovery_unchanged"], 0);
    let stored: Option<String> = sqlx::query_scalar("SELECT last_discovery_at FROM providers")
        .fetch_one(&s.app.state.pool)
        .await
        .expect("stored timestamp");
    assert!(stored.is_some());
}

#[tokio::test]
async fn dry_run_reports_counts_writes_no_catalog_rows_but_audits_the_flag() {
    let (addr, _) =
        spawn_static_server("200 OK", r#"{"models":[{"id":"one"},{"id":"two"}]}"#).await;
    let s = seeded(&format!("http://{addr}")).await;

    let result = discover(&s, json!({ "dry_run": true })).await;
    assert_eq!(result.status, StatusCode::OK, "{}", result.body);
    assert_eq!(result.body["dry_run"], true);
    assert_eq!(result.body["discovered"], 2);
    assert_eq!(result.body["created_models"], 2);
    assert_eq!(result.body["created_offerings"], 2);
    assert_eq!(counts(&s).await, (0, 0), "a dry run writes no catalog rows");

    let detail: String = sqlx::query_scalar(
        "SELECT detail_json FROM audit_log WHERE action = 'provider.discover_models'",
    )
    .fetch_one(&s.app.state.pool)
    .await
    .expect("audit detail");
    assert!(detail.contains("\"dry_run\":true"), "{detail}");
    assert!(detail.contains("\"created_offerings\":2"), "{detail}");
}

#[tokio::test]
async fn upstream_auth_failures_are_502_and_write_nothing() {
    for (status_line, status) in [("401 Unauthorized", 401), ("403 Forbidden", 403)] {
        let (addr, _) = spawn_static_server(status_line, r#"{"error":"nope"}"#).await;
        let s = seeded(&format!("http://{addr}")).await;
        let result = discover(&s, json!({})).await;
        assert_eq!(result.status, StatusCode::BAD_GATEWAY, "{}", result.body);
        assert_eq!(result.body["error"]["code"], "upstream_error");
        assert!(
            result.body["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains(&status.to_string())),
            "{}",
            result.body
        );
        assert_eq!(counts(&s).await, (0, 0));
        let audits: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE action = 'provider.discover_models'",
        )
        .fetch_one(&s.app.state.pool)
        .await
        .expect("audit count");
        assert_eq!(audits, 0, "a failed run is not audited as a discovery");
    }
}

#[tokio::test]
async fn malformed_payload_is_502_and_writes_nothing() {
    let (addr, _) = spawn_static_server("200 OK", r#"{"nope":[{"id":"alpha"}]}"#).await;
    let s = seeded(&format!("http://{addr}")).await;
    let result = discover(&s, json!({})).await;
    assert_eq!(result.status, StatusCode::BAD_GATEWAY, "{}", result.body);
    assert_eq!(result.body["error"]["code"], "upstream_error");
    assert_eq!(counts(&s).await, (0, 0));
}

#[tokio::test]
async fn a_silent_provider_times_out_without_writing() {
    let addr = spawn_hanging_server().await;
    let s = seeded(&format!("http://{addr}")).await;
    let credential_id: String = sqlx::query_scalar("SELECT id FROM provider_credentials LIMIT 1")
        .fetch_one(&s.app.state.pool)
        .await
        .expect("credential");
    let actor = Actor {
        user_id: "admin",
        ip: "127.0.0.1",
        audit: &crate::test_support::TestAudit,
    };
    let error = discover_models_with_timeout(
        &s.app.state.pool,
        &s.app.state.secrets,
        &actor,
        &s.provider_id,
        &DiscoveryInput {
            credential_id: Some(credential_id),
            dry_run: None,
        },
        Duration::from_millis(100),
    )
    .await
    .expect_err("silent provider");
    assert!(matches!(error, DiscoveryError::Upstream(_)), "{error}");
    assert_eq!(counts(&s).await, (0, 0));
}

#[tokio::test]
async fn an_explicit_credential_must_belong_to_the_provider() {
    let (addr, _) = spawn_static_server("200 OK", r#"{"data":[]}"#).await;
    let s = seeded(&format!("http://{addr}")).await;
    let other = send(
        s.router.clone(),
        api_request(
            Method::POST,
            "/api/providers",
            Some(json!({ "name": "other", "base_url": "https://other.example/v1" })),
            Some(&s.cookie),
            Some(&s.csrf),
        ),
    )
    .await;
    let other_id = other.body["id"].as_str().expect("other id");
    let other_credential = send(
        s.router.clone(),
        api_request(
            Method::POST,
            &format!("/api/providers/{other_id}/credentials"),
            Some(json!({ "label": "other", "secret": "sk-other" })),
            Some(&s.cookie),
            Some(&s.csrf),
        ),
    )
    .await;
    let foreign = other_credential.body["id"].as_str().expect("credential id");

    let result = discover(&s, json!({ "credential_id": foreign })).await;
    assert_eq!(result.status, StatusCode::NOT_FOUND, "{}", result.body);
    assert_eq!(result.body["error"]["code"], "not_found");
    assert_eq!(counts(&s).await, (0, 0));
}

#[tokio::test]
async fn provider_spellings_with_one_identity_share_a_model() {
    // Two providers publish the same weights under their own spelling;
    // discovery must create one model with two offerings, not two models.
    let (addr_a, _) = spawn_static_server(
        "200 OK",
        r#"{"data":[{"id":"deepseek-ai/DeepSeek-V4.1-Flash-1017"}]}"#,
    )
    .await;
    let s = seeded(&format!("http://{addr_a}")).await;
    let first = discover(&s, json!({})).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    assert_eq!(first.body["created_models"], 1);

    let (addr_b, _) = spawn_static_server(
        "200 OK",
        r#"{"data":[{"id":"deepseek/deepseek-v4.1-flash-1017"}]}"#,
    )
    .await;
    let created = send(
        s.router.clone(),
        api_request(
            Method::POST,
            "/api/providers",
            Some(json!({ "name": "other", "base_url": format!("http://{addr_b}") })),
            Some(&s.cookie),
            Some(&s.csrf),
        ),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);
    let other_id = created.body["id"].as_str().expect("provider id");
    let credential = send(
        s.router.clone(),
        api_request(
            Method::POST,
            &format!("/api/providers/{other_id}/credentials"),
            Some(json!({ "label": "primary", "secret": "sk-other" })),
            Some(&s.cookie),
            Some(&s.csrf),
        ),
    )
    .await;
    assert_eq!(
        credential.status,
        StatusCode::CREATED,
        "{}",
        credential.body
    );

    let second = send(
        s.router.clone(),
        api_request(
            Method::POST,
            &format!("/api/providers/{other_id}/discover-models"),
            Some(json!({})),
            Some(&s.cookie),
            Some(&s.csrf),
        ),
    )
    .await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.body);
    assert_eq!(
        second.body["created_models"], 0,
        "the identity joins the existing model: {}",
        second.body
    );
    assert_eq!(second.body["created_offerings"], 1);
    assert_eq!(counts(&s).await, (1, 2));
    let canonical: String = sqlx::query_scalar("SELECT canonical_name FROM models")
        .fetch_one(&s.app.state.pool)
        .await
        .expect("model");
    assert_eq!(
        canonical, "deepseek-ai/DeepSeek-V4.1-Flash-1017",
        "the first spelling stays"
    );
}

#[tokio::test]
async fn an_ambiguous_identity_creates_a_new_model_instead_of_guessing() {
    let (addr, _) = spawn_static_server("200 OK", r#"{"data":[{"id":"vendor/family-7b"}]}"#).await;
    let s = seeded(&format!("http://{addr}")).await;
    // Two rows the operator keeps apart already share the identity.
    for (id, name) in [("keep-a", "alpha/family-7b"), ("keep-b", "beta/family-7b")] {
        sqlx::query(
            "INSERT INTO models (id, canonical_name, created_at, updated_at) \
                 VALUES (?, ?, '2026-11-01T00:00:00.000Z', '2026-11-01T00:00:00.000Z')",
        )
        .bind(id)
        .bind(name)
        .execute(&s.app.state.pool)
        .await
        .expect("model");
    }

    let result = discover(&s, json!({})).await;
    assert_eq!(result.status, StatusCode::OK, "{}", result.body);
    assert_eq!(
        result.body["created_models"], 1,
        "several candidates is never a guess: {}",
        result.body
    );
    assert_eq!(counts(&s).await, (3, 1));
}

#[tokio::test]
async fn an_ambiguous_discovery_keeps_an_existing_offering_and_creates_no_model() {
    let (addr, _) = spawn_static_server("200 OK", r#"{"data":[{"id":"vendor/family-7b"}]}"#).await;
    let s = seeded(&format!("http://{addr}")).await;
    let now = "2026-11-01T00:00:00.000Z";
    for (id, name) in [("keep-a", "alpha/family-7b"), ("keep-b", "beta/family-7b")] {
        sqlx::query(
            "INSERT INTO models (id, canonical_name, created_at, updated_at) VALUES (?, ?, ?, ?)",
        )
        .bind(id)
        .bind(name)
        .bind(now)
        .bind(now)
        .execute(&s.app.state.pool)
        .await
        .expect("model");
    }
    sqlx::query(
        "INSERT INTO offerings \
               (id, provider_id, model_id, upstream_model_id, enabled, created_at, updated_at) \
             VALUES ('off-x', ?, 'keep-a', 'vendor/family-7b', 1, ?, ?)",
    )
    .bind(&s.provider_id)
    .bind(now)
    .bind(now)
    .execute(&s.app.state.pool)
    .await
    .expect("offering");

    let result = discover(&s, json!({})).await;
    assert_eq!(result.status, StatusCode::OK, "{}", result.body);
    assert_eq!(
        result.body["created_models"], 0,
        "an existing offering blocks the guess: {}",
        result.body
    );
    assert_eq!(result.body["unchanged"], 1);
    assert_eq!(counts(&s).await, (2, 1));
    let linked: String = sqlx::query_scalar("SELECT model_id FROM offerings WHERE id = 'off-x'")
        .fetch_one(&s.app.state.pool)
        .await
        .expect("offering");
    assert_eq!(linked, "keep-a", "the offering is not repointed");
}

#[tokio::test]
async fn the_external_registry_joins_spellings_that_do_not_normalize_alike() {
    let (addr, _) = spawn_static_server("200 OK", r#"{"data":[{"id":"vendor/new-id-9x"}]}"#).await;
    let s = seeded(&format!("http://{addr}")).await;
    let now = "2026-11-01T00:00:00.000Z";
    // A model discovered earlier under a spelling with no shared tail.
    sqlx::query(
        "INSERT INTO models (id, canonical_name, created_at, updated_at) \
             VALUES ('keeper', 'vendor/old-spelling-7b', ?, ?)",
    )
    .bind(now)
    .bind(now)
    .execute(&s.app.state.pool)
    .await
    .expect("model");
    // The registry says both spellings are one model.
    sqlx::query(
        "INSERT INTO model_registry (source, alias, canonical, fetched_at) VALUES \
             ('models_dev', 'vendor/old-spelling-7b', 'canonical-key', ?), \
             ('models_dev', 'vendor/new-id-9x', 'canonical-key', ?)",
    )
    .bind(now)
    .bind(now)
    .execute(&s.app.state.pool)
    .await
    .expect("registry");

    let result = discover(&s, json!({})).await;
    assert_eq!(result.status, StatusCode::OK, "{}", result.body);
    assert_eq!(
        result.body["created_models"], 0,
        "the registry joins the existing row: {}",
        result.body
    );
    assert_eq!(result.body["created_offerings"], 1);
    let linked: String =
        sqlx::query_scalar("SELECT model_id FROM offerings WHERE upstream_model_id = ?")
            .bind("vendor/new-id-9x")
            .fetch_one(&s.app.state.pool)
            .await
            .expect("offering");
    assert_eq!(linked, "keeper");
}

#[tokio::test]
async fn a_provider_without_credentials_is_a_clear_400() {
    let app = TestApp::new().await;
    app.create_user("admin@example.com", Role::Admin, true)
        .await;
    let router = app.router();
    let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
    let created = send(
        router.clone(),
        api_request(
            Method::POST,
            "/api/providers",
            Some(json!({ "name": "bare", "base_url": "https://bare.example/v1" })),
            Some(&cookie),
            Some(&csrf),
        ),
    )
    .await;
    let provider_id = created.body["id"].as_str().expect("provider id");
    let result = send(
        router,
        api_request(
            Method::POST,
            &format!("/api/providers/{provider_id}/discover-models"),
            Some(json!({})),
            Some(&cookie),
            Some(&csrf),
        ),
    )
    .await;
    assert_eq!(result.status, StatusCode::BAD_REQUEST, "{}", result.body);
    assert!(
        result.body["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("no credentials")),
        "{}",
        result.body
    );
}
