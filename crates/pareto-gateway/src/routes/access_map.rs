//! `GET /api/access-map`: the admin view of which account reaches which model
//! through which credential.
//!
//! The computation lives in [`crate::access_map`] and reuses the request
//! path's candidate resolution and grant evaluator. This handler only parses
//! the optional account filter and maps errors.

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use utoipa::ToSchema;

use crate::AppState;
use crate::access_map::{self, AccessMapResponse};
use crate::auth::RequireAdmin;
use pareto_core::error::{self, ApiError, ErrorBody};

#[derive(Debug, Deserialize, ToSchema)]
pub struct AccessMapQuery {
    /// Limit the response to one managed account.
    pub user_id: Option<String>,
}

/// Returns every account and the models it can actually reach, with the
/// credentials that open them (`user_id` narrows it to one account). Admin
/// only. Failure mode: `404` for an unknown `user_id`, `500` otherwise.
#[utoipa::path(
    get,
    path = "/api/access-map",
    tag = "access",
    params(("user_id" = Option<String>, Query, description = "limit the map to one account")),
    responses(
        (status = 200, description = "accounts, reachable models, and the credentials that open them", body = AccessMapResponse),
        (status = 400, description = "invalid query", body = ErrorBody),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "not an admin", body = ErrorBody),
        (status = 404, description = "no such account", body = ErrorBody)
    )
)]
pub async fn get(
    State(state): State<AppState>,
    RequireAdmin(_admin): RequireAdmin,
    headers: HeaderMap,
    query: Result<Query<AccessMapQuery>, QueryRejection>,
) -> Result<Json<AccessMapResponse>, ApiError> {
    let rid = error::request_id(&headers);
    let Query(query) =
        query.map_err(|_| ApiError::bad_request("invalid query").with_request_id(rid.clone()))?;
    let map = access_map::build(&state, query.user_id.as_deref())
        .await
        .map_err(|e| e.into_api_error(rid))?;
    Ok(Json(map))
}

#[cfg(test)]
mod tests {
    use crate::auth::Role;
    use crate::test_support::{self, TestApp, api_request, send};
    use axum::http::{Method, StatusCode};
    use pareto_core::catalog::Actor;
    use serde_json::json;

    struct Seeded {
        provider_id: String,
        credential_id: String,
        model_id: String,
        offering_id: String,
    }

    async fn seed(
        router: &axum::Router,
        cookie: &str,
        csrf: &str,
        name: &str,
        upstream: &str,
    ) -> Seeded {
        let provider = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/providers",
                Some(json!({ "name": name, "base_url": "https://api.acme.example/v1" })),
                Some(cookie),
                Some(csrf),
            ),
        )
        .await;
        assert_eq!(provider.status, StatusCode::CREATED, "{}", provider.body);
        let provider_id = provider.body["id"]
            .as_str()
            .expect("provider id")
            .to_string();
        let credential = send(
            router.clone(),
            api_request(
                Method::POST,
                &format!("/api/providers/{provider_id}/credentials"),
                Some(json!({ "label": "primary", "secret": "sk-live-secret" })),
                Some(cookie),
                Some(csrf),
            ),
        )
        .await;
        assert_eq!(
            credential.status,
            StatusCode::CREATED,
            "{}",
            credential.body
        );
        let credential_id = credential.body["id"]
            .as_str()
            .expect("credential id")
            .to_string();
        let model = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/models",
                Some(json!({
                    "canonical_name": format!("acme/{name}"),
                    "family": name,
                    "modalities_input": ["text"],
                    "modalities_output": ["text"],
                    "context_length": 128000,
                    "max_output_tokens": 4096,
                })),
                Some(cookie),
                Some(csrf),
            ),
        )
        .await;
        assert_eq!(model.status, StatusCode::CREATED, "{}", model.body);
        let model_id = model.body["id"].as_str().expect("model id").to_string();
        let offering = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/offerings",
                Some(json!({
                    "provider_id": provider_id,
                    "model_id": model_id,
                    "upstream_model_id": upstream,
                })),
                Some(cookie),
                Some(csrf),
            ),
        )
        .await;
        assert_eq!(offering.status, StatusCode::CREATED, "{}", offering.body);
        let offering_id = offering.body["id"]
            .as_str()
            .expect("offering id")
            .to_string();
        Seeded {
            provider_id,
            credential_id,
            model_id,
            offering_id,
        }
    }

    async fn grant(
        pool: &sqlx::SqlitePool,
        admin_id: &str,
        subject_id: &str,
        resource_type: &str,
        resource_id: &str,
    ) {
        crate::access::create_grant(
            pool,
            &Actor {
                user_id: admin_id,
                ip: "127.0.0.1",
                audit: &crate::test_support::TestAudit,
            },
            &crate::access::GrantInput {
                subject_type: "user".to_string(),
                subject_id: subject_id.to_string(),
                resource_type: resource_type.to_string(),
                resource_id: resource_id.to_string(),
                mode: "allow".to_string(),
            },
        )
        .await
        .expect("grant");
    }

    fn edge<'a>(
        body: &'a serde_json::Value,
        user_id: &str,
        model_id: &str,
    ) -> Option<&'a serde_json::Value> {
        body["edges"]
            .as_array()?
            .iter()
            .find(|edge| edge["user_id"] == user_id && edge["model_id"] == model_id)
    }

    #[tokio::test]
    async fn a_pair_grant_creates_one_edge_with_the_deciding_rule() {
        let app = TestApp::new().await;
        let admin_id = app
            .create_user("admin@example.com", Role::Admin, true)
            .await;
        let user_id = app.create_user("user@example.com", Role::User, true).await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        let seeded = seed(&router, &cookie, &csrf, "brain", "brain-1").await;
        // Grant one (model, credential) pair: the axes stay at the user
        // default, and the pair is what opens this one cell.
        grant(
            &app.state.pool,
            &admin_id,
            &user_id,
            "pair",
            &format!(
                "{}{}{}",
                seeded.model_id,
                crate::access::PAIR_SEPARATOR,
                seeded.credential_id
            ),
        )
        .await;

        let response = send(
            router.clone(),
            api_request(Method::GET, "/api/access-map", None, Some(&cookie), None),
        )
        .await;
        assert_eq!(response.status, StatusCode::OK, "{}", response.body);

        let user_edge = edge(&response.body, &user_id, &seeded.model_id).expect("user edge");
        assert_eq!(
            user_edge["credentials"][0]["id"], seeded.credential_id,
            "the credential that opened the triple is named"
        );
        assert!(
            user_edge["credentials"][0]["reason"]
                .as_str()
                .expect("reason")
                .contains("pair"),
            "{}",
            user_edge
        );
        // The admin has the role default, not a grant.
        let admin_edge = edge(&response.body, &admin_id, &seeded.model_id).expect("admin edge");
        assert_eq!(
            admin_edge["credentials"][0]["reason"],
            "admin default (allowed without a grant)"
        );
        // Only the reachable model is returned, with its catalog name.
        let models = response.body["models"].as_array().expect("models");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["canonical_name"], "acme/brain");
        // Provider and credential labels travel with the edge.
        assert_eq!(
            user_edge["credentials"][0]["provider_id"],
            seeded.provider_id
        );
        assert_eq!(user_edge["credentials"][0]["label"], "primary");
    }

    #[tokio::test]
    async fn removed_routes_and_superseded_aggregates_never_create_edges() {
        let app = TestApp::new().await;
        let admin_id = app
            .create_user("admin@example.com", Role::Admin, true)
            .await;
        let user_id = app.create_user("user@example.com", Role::User, true).await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;

        // Model A: the only offering's route was removed by the sync.
        let removed = seed(&router, &cookie, &csrf, "removed", "removed-1").await;
        sqlx::query("UPDATE offerings SET route = 'gone', route_removed_at = ? WHERE id = ?")
            .bind("2026-01-01T00:00:00.000Z")
            .bind(&removed.offering_id)
            .execute(&app.state.pool)
            .await
            .expect("remove route");
        grant(
            &app.state.pool,
            &admin_id,
            &user_id,
            "model",
            &removed.model_id,
        )
        .await;

        // Model B: a routed sibling supersedes the route-less aggregate. The
        // grant is on the aggregate only, which the router drops.
        let aggregate = seed(&router, &cookie, &csrf, "aggregate", "aggregate-1").await;
        let routed_id = pareto_core::ulid::new_id();
        sqlx::query(
            "INSERT INTO offerings \
               (id, provider_id, model_id, upstream_model_id, route, routing_json, \
                enabled, created_at, updated_at) \
             VALUES (?, ?, ?, 'aggregate-1', 'route-b', '{}', 1, ?, ?)",
        )
        .bind(&routed_id)
        .bind(&aggregate.provider_id)
        .bind(&aggregate.model_id)
        .bind("2026-01-01T00:00:02.000Z")
        .bind("2026-01-01T00:00:02.000Z")
        .execute(&app.state.pool)
        .await
        .expect("routed sibling");
        grant(
            &app.state.pool,
            &admin_id,
            &user_id,
            "offering",
            &aggregate.offering_id,
        )
        .await;

        let response = send(
            router.clone(),
            api_request(Method::GET, "/api/access-map", None, Some(&cookie), None),
        )
        .await;
        assert_eq!(response.status, StatusCode::OK, "{}", response.body);
        assert!(
            edge(&response.body, &user_id, &removed.model_id).is_none(),
            "a route the sync removed never appears: {}",
            response.body
        );
        assert!(
            edge(&response.body, &user_id, &aggregate.model_id).is_none(),
            "a grant on a superseded aggregate cannot open the routed sibling: {}",
            response.body
        );
        // The admin still reaches the aggregate's model through the routed
        // sibling by role default, so the model itself is not hidden: only
        // the removed route and the denied aggregate are.
        assert!(edge(&response.body, &admin_id, &aggregate.model_id).is_some());
    }

    #[tokio::test]
    async fn the_map_is_admin_only_and_user_filter_narrows_the_users() {
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let user_id = app.create_user("user@example.com", Role::User, true).await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        seed(&router, &cookie, &csrf, "brain", "brain-1").await;

        let anonymous = send(
            router.clone(),
            api_request(Method::GET, "/api/access-map", None, None, None),
        )
        .await;
        assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);

        let (user_cookie, _) = test_support::login(&router, "user@example.com").await;
        let non_admin = send(
            router.clone(),
            api_request(
                Method::GET,
                "/api/access-map",
                None,
                Some(&user_cookie),
                None,
            ),
        )
        .await;
        assert_eq!(non_admin.status, StatusCode::FORBIDDEN);

        let filtered = send(
            router.clone(),
            api_request(
                Method::GET,
                &format!("/api/access-map?user_id={user_id}"),
                None,
                Some(&cookie),
                None,
            ),
        )
        .await;
        assert_eq!(filtered.status, StatusCode::OK, "{}", filtered.body);
        let users = filtered.body["users"].as_array().expect("users");
        assert_eq!(users.len(), 1);
        assert_eq!(users[0]["id"], user_id);

        let missing = send(
            router.clone(),
            api_request(
                Method::GET,
                "/api/access-map?user_id=no-such-user",
                None,
                Some(&cookie),
                None,
            ),
        )
        .await;
        assert_eq!(missing.status, StatusCode::NOT_FOUND);
    }
}
