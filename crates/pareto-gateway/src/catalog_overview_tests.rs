//! HTTP tests for `GET /api/catalog/overview`: admin gating, routing, query
//! handling, and the documented JSON shape. The aggregation units stay in
//! `pareto_core::catalog::overview`.

use axum::http::{Method, StatusCode};

use crate::auth::Role;
use pareto_core::catalog::overview::SEARCH_MAX_CHARS;

use crate::test_support::{TestApp, api_request, send};

const NOW: &str = "2026-11-16T00:00:00.000Z";

async fn insert_provider(app: &TestApp, id: &str, name: &str) {
    sqlx::query(
        "INSERT INTO providers (id, name, base_url, enabled, created_at, updated_at) \
             VALUES (?, ?, 'https://example.test/v1', 1, ?, ?)",
    )
    .bind(id)
    .bind(name)
    .bind(NOW)
    .bind(NOW)
    .execute(&app.state.pool)
    .await
    .expect("provider");
}

async fn insert_offering(
    app: &TestApp,
    offering_id: &str,
    provider_id: &str,
    model_id: &str,
    upstream: &str,
    context_override: Option<i64>,
    price: Option<(Option<f64>, Option<f64>, Option<f64>)>,
) {
    sqlx::query(
        "INSERT INTO offerings \
               (id, provider_id, model_id, upstream_model_id, context_override, enabled, \
                created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 1, ?, ?)",
    )
    .bind(offering_id)
    .bind(provider_id)
    .bind(model_id)
    .bind(upstream)
    .bind(context_override)
    .bind(NOW)
    .bind(NOW)
    .execute(&app.state.pool)
    .await
    .expect("offering");
    if let Some((input, output, cache)) = price {
        sqlx::query(
            "INSERT INTO prices \
                   (id, offering_id, input_per_m, output_per_m, cache_read_per_m, currency, \
                    source, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, 'USD', 'manual', ?, ?)",
        )
        .bind(format!("price-{offering_id}"))
        .bind(offering_id)
        .bind(input)
        .bind(output)
        .bind(cache)
        .bind(NOW)
        .bind(NOW)
        .execute(&app.state.pool)
        .await
        .expect("price");
    }
}

async fn insert_model(
    app: &TestApp,
    id: &str,
    name: &str,
    context: Option<i64>,
    max_output: Option<i64>,
) {
    sqlx::query(
            "INSERT INTO models \
               (id, canonical_name, family, context_length, max_output_tokens, created_at, updated_at) \
             VALUES (?, ?, 'test-family', ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(name)
        .bind(context)
        .bind(max_output)
        .bind(NOW)
        .bind(NOW)
        .execute(&app.state.pool)
        .await
        .expect("model");
}

async fn fixture(app: &TestApp) {
    insert_provider(app, "prov-a", "alpha").await;
    insert_provider(app, "prov-b", "beta").await;
    insert_model(app, "model-a", "a-model", Some(128_000), Some(8_192)).await;
    insert_model(app, "model-b", "b-model", Some(64_000), None).await;
    // a-model across two providers, with one offering per provider plus a
    // third unpriced offering on the first provider.
    insert_offering(
        app,
        "off-a1",
        "prov-a",
        "model-a",
        "a-1",
        Some(200_000),
        Some((Some(1.0), Some(2.0), None)),
    )
    .await;
    insert_offering(
        app,
        "off-a2",
        "prov-b",
        "model-a",
        "a-2",
        None,
        Some((Some(3.0), None, Some(4.0))),
    )
    .await;
    insert_offering(app, "off-a3", "prov-a", "model-a", "a-3", None, None).await;
    // b-model: one unpriced offering.
    insert_offering(app, "off-b1", "prov-a", "model-b", "b-1", None, None).await;
}

async fn admin(app: &TestApp) -> (axum::Router, String, String) {
    app.create_user("admin@example.com", Role::Admin, true)
        .await;
    let router = app.router();
    let (cookie, csrf) = crate::test_support::login(&router, "admin@example.com").await;
    (router, cookie, csrf)
}

#[tokio::test]
async fn overview_http_route_is_admin_only_and_deterministic() {
    let app = TestApp::new().await;
    let (router, cookie, _csrf) = admin(&app).await;
    fixture(&app).await;

    let response = send(
        router.clone(),
        api_request(
            Method::GET,
            "/api/models/overview?provider=all",
            None,
            Some(&cookie),
            None,
        ),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    assert_eq!(response.body["scope"], "all");
    let names: Vec<&str> = response.body["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .map(|row| row["canonical_name"].as_str().expect("name"))
        .collect();
    assert_eq!(names, ["a-model", "b-model"], "canonical_name order");
    assert_eq!(response.body["mix"]["profile_name"], "code-agent");
    assert_eq!(response.body["mix"]["profile_id"], "mix-code-agent");

    let chat = send(
        router.clone(),
        api_request(
            Method::GET,
            "/api/models/overview?provider=prov-a&mix=chat",
            None,
            Some(&cookie),
            None,
        ),
    )
    .await;
    assert_eq!(chat.status, StatusCode::OK, "{}", chat.body);
    assert_eq!(chat.body["mix"]["profile_name"], "chat");
    assert_eq!(chat.body["rows"][0]["mix_price"]["profile_name"], "chat");
    assert_eq!(chat.body["rows"][0]["mix_price"]["basis"], "blended");

    let unknown_mix = send(
        router.clone(),
        api_request(
            Method::GET,
            "/api/models/overview?mix=missing",
            None,
            Some(&cookie),
            None,
        ),
    )
    .await;
    assert_eq!(
        unknown_mix.status,
        StatusCode::NOT_FOUND,
        "{}",
        unknown_mix.body
    );
    assert_eq!(unknown_mix.body["error"]["code"], "not_found");

    let scoped = send(
        router.clone(),
        api_request(
            Method::GET,
            "/api/models/overview?provider=prov-b",
            None,
            Some(&cookie),
            None,
        ),
    )
    .await;
    assert_eq!(scoped.status, StatusCode::OK, "{}", scoped.body);
    assert_eq!(scoped.body["scope"], "provider");
    assert_eq!(scoped.body["rows"].as_array().expect("rows").len(), 1);

    let missing = send(
        router.clone(),
        api_request(
            Method::GET,
            "/api/models/overview?provider=missing",
            None,
            Some(&cookie),
            None,
        ),
    )
    .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND, "{}", missing.body);
    assert_eq!(missing.body["error"]["code"], "not_found");

    let anonymous = send(
        router,
        api_request(Method::GET, "/api/models/overview", None, None, None),
    )
    .await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn overview_static_route_wins_over_the_model_id_route() {
    // `/api/models/overview` must not be treated as `GET /api/models/{id}`
    // (which would answer 404 for a model literally named "overview").
    let app = TestApp::new().await;
    let (router, cookie, _csrf) = admin(&app).await;
    let response = send(
        router,
        api_request(
            Method::GET,
            "/api/models/overview",
            None,
            Some(&cookie),
            None,
        ),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    assert_eq!(response.body["scope"], "all");
    assert!(response.body["rows"].as_array().expect("rows").is_empty());
}

#[tokio::test]
async fn overview_route_applies_q_and_rejects_an_overlong_term() {
    let app = TestApp::new().await;
    let (router, cookie, _csrf) = admin(&app).await;
    fixture(&app).await;

    let matched = send(
        router.clone(),
        api_request(
            Method::GET,
            "/api/models/overview?q=ALPHA",
            None,
            Some(&cookie),
            None,
        ),
    )
    .await;
    assert_eq!(matched.status, StatusCode::OK, "{}", matched.body);
    assert_eq!(matched.body["rows"].as_array().expect("rows").len(), 2);

    let missing = send(
        router.clone(),
        api_request(
            Method::GET,
            "/api/models/overview?provider=prov-a&q=zzz",
            None,
            Some(&cookie),
            None,
        ),
    )
    .await;
    assert_eq!(missing.status, StatusCode::OK, "{}", missing.body);
    assert!(missing.body["rows"].as_array().expect("rows").is_empty());

    let too_long = "x".repeat(SEARCH_MAX_CHARS + 1);
    let rejected = send(
        router,
        api_request(
            Method::GET,
            &format!("/api/models/overview?q={too_long}"),
            None,
            Some(&cookie),
            None,
        ),
    )
    .await;
    assert_eq!(
        rejected.status,
        StatusCode::BAD_REQUEST,
        "{}",
        rejected.body
    );
    assert_eq!(rejected.body["error"]["code"], "invalid_request");
}
