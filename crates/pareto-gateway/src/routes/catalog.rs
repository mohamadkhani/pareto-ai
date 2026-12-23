//! Admin CRUD for models and offerings, the manual price override, and the
//! OpenAI-compatible `GET /v1/models` listing.
//!
//! Every mutation is admin-only (`RequireAdmin`), CSRF-protected by the
//! `/api` guard, and audited inside the mutation's transaction (`model.*`,
//! `offering.*`, `price.override`). `/v1/models` accepts an API key or a
//! session cookie of any role (D73); the listing is filtered by grants.

use axum::Json;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use serde::Deserialize;

use crate::AppState;
use crate::auth::{ClientIp, RequireAdmin};
use crate::routes::bad_body;
use pareto_core::catalog::{
    self, Actor, ModelInput, ModelPatch, ModelsOverview, OfferingCapabilitiesInput,
    OfferingCapabilitiesView, OfferingInput, OfferingPatch, OverviewQuery, PriceInput, V1ModelList,
};

pub use pareto_admin_types::{ModelTestRow, ModelView, OfferingTestView, OfferingView, PriceView};
use pareto_core::error::{self, ApiError, ErrorBody};

// ---------------------------------------------------------------------------
// Models
// ---------------------------------------------------------------------------

/// Lists all models. Admin only.
#[utoipa::path(
    get,
    path = "/api/models",
    tag = "catalog",
    responses(
        (status = 200, description = "all models", body = [ModelView]),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "not an admin", body = ErrorBody)
    )
)]
pub async fn list_models(
    State(state): State<AppState>,
    RequireAdmin(_admin): RequireAdmin,
    headers: HeaderMap,
) -> Result<Json<Vec<ModelView>>, ApiError> {
    let rid = error::request_id(&headers);
    let rows = catalog::list_models(&state.pool)
        .await
        .map_err(|e| e.into_api_error(rid))?;
    Ok(Json(rows.iter().map(ModelView::from).collect()))
}

/// Creates a model. Admin only, audited as `model.create`.
#[utoipa::path(
    post,
    path = "/api/models",
    tag = "catalog",
    request_body = ModelInput,
    responses(
        (status = 201, description = "model created", body = ModelView),
        (status = 400, description = "invalid request body", body = ErrorBody),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "forbidden or CSRF failure", body = ErrorBody),
        (status = 409, description = "canonical_name already exists", body = ErrorBody)
    )
)]
pub async fn create_model(
    State(state): State<AppState>,
    RequireAdmin(admin): RequireAdmin,
    ip: ClientIp,
    headers: HeaderMap,
    body: Result<Json<ModelInput>, JsonRejection>,
) -> Result<(StatusCode, Json<ModelView>), ApiError> {
    let rid = error::request_id(&headers);
    let Json(input) = bad_body(body, "model create", &rid)?;
    let actor = Actor {
        user_id: &admin.user_id,
        ip: &ip.0,
        audit: state.audit.as_ref(),
    };
    let row = catalog::create_model(&state.pool, &actor, &input)
        .await
        .map_err(|e| e.into_api_error(rid))?;
    Ok((StatusCode::CREATED, Json(ModelView::from(&row))))
}

/// The Models page payload: one merged view of models, prices, quality, and
/// mix prices. Admin only.
///
/// `provider=<id>` scopes to that provider's offerings (one row per
/// offering); `provider=all` or an absent parameter aggregates across
/// providers (one row per model). Price averages/minima exclude unpriced
/// offerings (see [`pareto_core::catalog::overview`]). `mix=<id|name>` selects a
/// token-mix profile; absent means the resolved default (D34). `q=<term>`
/// keeps only offerings whose model name, family, upstream id, or provider
/// name contains the term, case-insensitively (trimmed, at most 200
/// characters); the filter applies before aggregation.
#[utoipa::path(
    get,
    path = "/api/models/overview",
    tag = "catalog",
    params(
        ("provider" = Option<String>, Query, description = "provider id, or all"),
        ("mix" = Option<String>, Query, description = "token-mix profile id or name"),
        ("q" = Option<String>, Query, description = "case-insensitive substring over model name, family, upstream id, or provider name")
    ),
    responses(
        (status = 200, description = "models, prices, quality, and mix prices for the page", body = ModelsOverview),
        (status = 400, description = "invalid query parameters", body = ErrorBody),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "not an admin", body = ErrorBody),
        (status = 404, description = "no such provider or mix profile", body = ErrorBody)
    )
)]
pub async fn models_overview(
    State(state): State<AppState>,
    RequireAdmin(_admin): RequireAdmin,
    headers: HeaderMap,
    query: Result<Query<OverviewQuery>, QueryRejection>,
) -> Result<Json<ModelsOverview>, ApiError> {
    let rid = error::request_id(&headers);
    let Query(query) = query.map_err(|e| {
        tracing::debug!(error = %e, "query string rejected");
        ApiError::bad_request("invalid query parameters").with_request_id(rid.clone())
    })?;
    let overview = catalog::overview::load_with_search(
        &state.pool,
        query.provider.as_deref(),
        query.mix.as_deref(),
        state.config.token_mix_profile.as_deref(),
        query.q.as_deref(),
    )
    .await
    .map_err(|e| e.into_api_error(rid))?;
    Ok(Json(overview))
}

/// Fetches one model. Admin only.
#[utoipa::path(
    get,
    path = "/api/models/{id}",
    tag = "catalog",
    params(("id" = String, Path, description = "model id")),
    responses(
        (status = 200, description = "the model", body = ModelView),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "not an admin", body = ErrorBody),
        (status = 404, description = "no such model", body = ErrorBody)
    )
)]
pub async fn get_model(
    State(state): State<AppState>,
    RequireAdmin(_admin): RequireAdmin,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<ModelView>, ApiError> {
    let rid = error::request_id(&headers);
    let row = catalog::get_model(&state.pool, &id)
        .await
        .map_err(|e| e.into_api_error(rid.clone()))?
        .ok_or_else(|| ApiError::not_found("model").with_request_id(rid))?;
    Ok(Json(ModelView::from(&row)))
}

/// Updates a model. Admin only, audited as `model.update`. The `enabled`
/// field is the model-level kill switch (D61): false excludes every offering
/// of the model, including offerings created later, without rewriting each
/// offering's own flag.
#[utoipa::path(
    patch,
    path = "/api/models/{id}",
    tag = "catalog",
    params(("id" = String, Path, description = "model id")),
    request_body = ModelPatch,
    responses(
        (status = 200, description = "model updated", body = ModelView),
        (status = 400, description = "invalid request body", body = ErrorBody),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "forbidden or CSRF failure", body = ErrorBody),
        (status = 404, description = "no such model", body = ErrorBody),
        (status = 409, description = "canonical_name already exists", body = ErrorBody)
    )
)]
pub async fn update_model(
    State(state): State<AppState>,
    RequireAdmin(admin): RequireAdmin,
    ip: ClientIp,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Result<Json<ModelPatch>, JsonRejection>,
) -> Result<Json<ModelView>, ApiError> {
    let rid = error::request_id(&headers);
    let Json(patch) = bad_body(body, "model update", &rid)?;
    let actor = Actor {
        user_id: &admin.user_id,
        ip: &ip.0,
        audit: state.audit.as_ref(),
    };
    let row = catalog::update_model(&state.pool, &actor, &id, &patch)
        .await
        .map_err(|e| e.into_api_error(rid))?;
    Ok(Json(ModelView::from(&row)))
}

/// Deletes a model and cascades its offerings and prices. Admin only,
/// audited as `model.delete`.
#[utoipa::path(
    delete,
    path = "/api/models/{id}",
    tag = "catalog",
    params(("id" = String, Path, description = "model id")),
    responses(
        (status = 204, description = "model deleted (cascade)"),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "forbidden or CSRF failure", body = ErrorBody),
        (status = 404, description = "no such model", body = ErrorBody)
    )
)]
pub async fn delete_model(
    State(state): State<AppState>,
    RequireAdmin(admin): RequireAdmin,
    ip: ClientIp,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    let rid = error::request_id(&headers);
    let actor = Actor {
        user_id: &admin.user_id,
        ip: &ip.0,
        audit: state.audit.as_ref(),
    };
    catalog::delete_model(&state.pool, &actor, &id)
        .await
        .map_err(|e| e.into_api_error(rid))?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// Offerings
// ---------------------------------------------------------------------------

/// Optional filters for `GET /api/offerings`.
#[derive(Debug, Deserialize)]
pub struct OfferingQuery {
    /// Only offerings of this provider.
    pub provider_id: Option<String>,
    /// Only offerings of this model.
    pub model_id: Option<String>,
}

/// Lists offerings, optionally filtered by provider and/or model. Admin only.
#[utoipa::path(
    get,
    path = "/api/offerings",
    tag = "catalog",
    params(
        ("provider_id" = Option<String>, Query, description = "filter by provider id"),
        ("model_id" = Option<String>, Query, description = "filter by model id")
    ),
    responses(
        (status = 200, description = "offerings", body = [OfferingView]),
        (status = 400, description = "invalid query parameters", body = ErrorBody),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "not an admin", body = ErrorBody)
    )
)]
pub async fn list_offerings(
    State(state): State<AppState>,
    RequireAdmin(_admin): RequireAdmin,
    headers: HeaderMap,
    query: Result<Query<OfferingQuery>, QueryRejection>,
) -> Result<Json<Vec<OfferingView>>, ApiError> {
    let rid = error::request_id(&headers);
    let Query(query) = query.map_err(|e| {
        tracing::debug!(error = %e, "query string rejected");
        ApiError::bad_request("invalid query parameters").with_request_id(rid.clone())
    })?;
    let rows = catalog::list_offerings(
        &state.pool,
        query.provider_id.as_deref(),
        query.model_id.as_deref(),
    )
    .await
    .map_err(|e| e.into_api_error(rid))?;
    Ok(Json(rows.iter().map(OfferingView::from).collect()))
}

/// Creates an offering. Admin only, audited as `offering.create`.
#[utoipa::path(
    post,
    path = "/api/offerings",
    tag = "catalog",
    request_body = OfferingInput,
    responses(
        (status = 201, description = "offering created", body = OfferingView),
        (status = 400, description = "invalid request body", body = ErrorBody),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "forbidden or CSRF failure", body = ErrorBody),
        (status = 404, description = "no such provider or model", body = ErrorBody),
        (status = 409, description = "upstream_model_id already offered", body = ErrorBody)
    )
)]
pub async fn create_offering(
    State(state): State<AppState>,
    RequireAdmin(admin): RequireAdmin,
    ip: ClientIp,
    headers: HeaderMap,
    body: Result<Json<OfferingInput>, JsonRejection>,
) -> Result<(StatusCode, Json<OfferingView>), ApiError> {
    let rid = error::request_id(&headers);
    let Json(input) = bad_body(body, "offering create", &rid)?;
    let actor = Actor {
        user_id: &admin.user_id,
        ip: &ip.0,
        audit: state.audit.as_ref(),
    };
    let row = catalog::create_offering(&state.pool, &state.secrets, &actor, &input)
        .await
        .map_err(|e| e.into_api_error(rid))?;
    Ok((StatusCode::CREATED, Json(OfferingView::from(&row))))
}

/// Updates an offering. Admin only, audited as `offering.update`.
#[utoipa::path(
    patch,
    path = "/api/offerings/{id}",
    tag = "catalog",
    params(("id" = String, Path, description = "offering id")),
    request_body = OfferingPatch,
    responses(
        (status = 200, description = "offering updated", body = OfferingView),
        (status = 400, description = "invalid request body", body = ErrorBody),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "forbidden or CSRF failure", body = ErrorBody),
        (status = 404, description = "no such offering", body = ErrorBody),
        (status = 409, description = "upstream_model_id already offered", body = ErrorBody)
    )
)]
pub async fn update_offering(
    State(state): State<AppState>,
    RequireAdmin(admin): RequireAdmin,
    ip: ClientIp,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Result<Json<OfferingPatch>, JsonRejection>,
) -> Result<Json<OfferingView>, ApiError> {
    let rid = error::request_id(&headers);
    let Json(patch) = bad_body(body, "offering update", &rid)?;
    let actor = Actor {
        user_id: &admin.user_id,
        ip: &ip.0,
        audit: state.audit.as_ref(),
    };
    let row = catalog::update_offering(&state.pool, &state.secrets, &actor, &id, &patch)
        .await
        .map_err(|e| e.into_api_error(rid))?;
    Ok(Json(OfferingView::from(&row)))
}

/// Deletes an offering and its price row. Admin only, audited as
/// `offering.delete`.
#[utoipa::path(
    delete,
    path = "/api/offerings/{id}",
    tag = "catalog",
    params(("id" = String, Path, description = "offering id")),
    responses(
        (status = 204, description = "offering deleted"),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "forbidden or CSRF failure", body = ErrorBody),
        (status = 404, description = "no such offering", body = ErrorBody)
    )
)]
pub async fn delete_offering(
    State(state): State<AppState>,
    RequireAdmin(admin): RequireAdmin,
    ip: ClientIp,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    let rid = error::request_id(&headers);
    let actor = Actor {
        user_id: &admin.user_id,
        ip: &ip.0,
        audit: state.audit.as_ref(),
    };
    catalog::delete_offering(&state.pool, &actor, &id)
        .await
        .map_err(|e| e.into_api_error(rid))?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------------------
// Prices
// ---------------------------------------------------------------------------

/// Fetches the price row of an offering, carrying `source` and `fetched_at`
/// provenance. Admin only. `404` until the offering is priced.
#[utoipa::path(
    get,
    path = "/api/offerings/{id}/price",
    tag = "catalog",
    params(("id" = String, Path, description = "offering id")),
    responses(
        (status = 200, description = "the offering's price", body = PriceView),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "not an admin", body = ErrorBody),
        (status = 404, description = "no such offering or no price yet", body = ErrorBody)
    )
)]
pub async fn get_price(
    State(state): State<AppState>,
    RequireAdmin(_admin): RequireAdmin,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<PriceView>, ApiError> {
    let rid = error::request_id(&headers);
    let row = catalog::get_price(&state.pool, &id)
        .await
        .map_err(|e| e.into_api_error(rid.clone()))?
        .ok_or_else(|| ApiError::not_found("price").with_request_id(rid))?;
    Ok(Json(PriceView::from(&row)))
}

/// Sets the manual price of an offering (PUT replaces the row; missing
/// components stay NULL — unknown is never 0). Admin only, audited as
/// `price.override`. The row becomes `source='manual'` and no sync will ever
/// overwrite it.
#[utoipa::path(
    put,
    path = "/api/offerings/{id}/price",
    tag = "catalog",
    params(("id" = String, Path, description = "offering id")),
    request_body = PriceInput,
    responses(
        (status = 200, description = "manual price set", body = PriceView),
        (status = 400, description = "invalid request body or no price fields at all", body = ErrorBody),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "forbidden or CSRF failure", body = ErrorBody),
        (status = 404, description = "no such offering", body = ErrorBody)
    )
)]
pub async fn override_price(
    State(state): State<AppState>,
    RequireAdmin(admin): RequireAdmin,
    ip: ClientIp,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Result<Json<PriceInput>, JsonRejection>,
) -> Result<Json<PriceView>, ApiError> {
    let rid = error::request_id(&headers);
    let Json(input) = bad_body(body, "price override", &rid)?;
    let actor = Actor {
        user_id: &admin.user_id,
        ip: &ip.0,
        audit: state.audit.as_ref(),
    };
    let row = catalog::set_manual_price(&state.pool, &actor, &id, &input)
        .await
        .map_err(|e| e.into_api_error(rid))?;
    Ok(Json(PriceView::from(&row)))
}

// ---------------------------------------------------------------------------
// GET /v1/models
// ---------------------------------------------------------------------------

/// Lists the models the caller can actually use, in OpenAI-compatible shape.
///
/// One visibility rule decides the list (D73): the same serving predicate,
/// aggregate-superseding rule, and credential-aware grant filter the request
/// path applies. Effective limits are override-aware; unknown price components
/// are null — never 0. Several routes of one callable id are merged into one
/// entry. Enabled combos join as `combo:<name>` entries (review m4 —
/// discoverable) with `context_length` set to the minimum effective context
/// over their eligible members (D63), null max-output and price, and the same
/// credential-aware visibility as plain models.
///
/// Auth: an API key (any account) or a session cookie (any role). A non-admin
/// session may read this listing so the console can show an account the ids it
/// can send; the chat data plane still requires an API key (admin sessions
/// excepted).
#[utoipa::path(
    get,
    path = "/v1/models",
    tag = "catalog",
    responses(
        (status = 200, description = "models the caller may use", body = V1ModelList),
        (status = 401, description = "not authenticated", body = ErrorBody)
    )
)]
pub async fn v1_models(
    State(state): State<AppState>,
    crate::auth::ModelsAuth(caller): crate::auth::ModelsAuth,
    headers: HeaderMap,
) -> Result<Json<V1ModelList>, ApiError> {
    let rid = error::request_id(&headers);
    let api_key_id = caller.api_key.as_ref().map(|key| key.key_id.as_str());
    let data = crate::listing::list_for(&state, caller.role, &caller.user_id, api_key_id)
        .await
        .map_err(|e| e.into_api_error(rid))?;
    Ok(Json(V1ModelList { data }))
}

// ---------------------------------------------------------------------------
// GET/PUT /api/offerings/{id}/capabilities  (D67)
// ---------------------------------------------------------------------------

/// The capability claim this offering advertises, and where each part of it
/// came from. `reasoning` is null when no source states anything, which is
/// different from "the offering cannot reason".
#[utoipa::path(
    get,
    path = "/api/offerings/{id}/capabilities",
    tag = "catalog",
    params(("id" = String, Path, description = "offering id")),
    responses(
        (status = 200, description = "the effective capability claim", body = OfferingCapabilitiesView),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "not an admin", body = ErrorBody),
        (status = 404, description = "no such offering", body = ErrorBody)
    )
)]
pub async fn get_offering_capabilities(
    State(state): State<AppState>,
    RequireAdmin(_admin): RequireAdmin,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<OfferingCapabilitiesView>, ApiError> {
    let rid = error::request_id(&headers);
    let exists = catalog::get_offering(&state.pool, &id)
        .await
        .map_err(|e| e.into_api_error(rid.clone()))?;
    if exists.is_none() {
        return Err(ApiError::not_found("offering").with_request_id(rid));
    }
    let mut merged = catalog::reasoning_for_offerings(&state.pool, std::slice::from_ref(&id))
        .await
        .map_err(|e| e.into_api_error(rid.clone()))?;
    Ok(Json(OfferingCapabilitiesView {
        offering_id: id.clone(),
        reasoning: merged.remove(&id),
    }))
}

/// States what this offering accepts, overriding what its provider declared
/// (`source = manual`). Sending `{"reasoning": null}` clears the manual claim
/// and hands the decision back to the other sources.
#[utoipa::path(
    put,
    path = "/api/offerings/{id}/capabilities",
    tag = "catalog",
    params(("id" = String, Path, description = "offering id")),
    request_body = OfferingCapabilitiesInput,
    responses(
        (status = 200, description = "the effective capability claim", body = OfferingCapabilitiesView),
        (status = 400, description = "malformed body", body = ErrorBody),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "not an admin", body = ErrorBody),
        (status = 404, description = "no such offering", body = ErrorBody)
    )
)]
pub async fn set_offering_capabilities(
    State(state): State<AppState>,
    RequireAdmin(admin): RequireAdmin,
    ip: ClientIp,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Result<Json<OfferingCapabilitiesInput>, JsonRejection>,
) -> Result<Json<OfferingCapabilitiesView>, ApiError> {
    let rid = error::request_id(&headers);
    let Json(input) = bad_body(body, "offering capabilities", &rid)?;
    let actor = Actor {
        user_id: &admin.user_id,
        ip: &ip.0,
        audit: state.audit.as_ref(),
    };
    let view = catalog::set_offering_capabilities(&state.pool, &actor, &id, input.reasoning)
        .await
        .map_err(|e| e.into_api_error(rid.clone()))?;
    Ok(Json(view))
}

// ---------------------------------------------------------------------------
// Offering tests: one real, tiny completion per (offering, credential) (D86)
// ---------------------------------------------------------------------------

/// Body of `POST /api/offerings/{id}/test`.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct OfferingTestInput {
    /// Credential to test with; must belong to the offering's provider.
    pub credential_id: String,
}

/// Tests one offering with one credential: a real, tiny chat completion sent
/// straight upstream (no routing, grants, breaker, or telemetry effects) and
/// recorded as that pair's last result. Admin only, audited as `offering.test`.
///
/// The test costs provider money: the prompt and output cap are fixed and
/// small. A failed provider answer is still `200`, like the credential probe.
#[utoipa::path(
    post,
    path = "/api/offerings/{id}/test",
    tag = "catalog",
    params(("id" = String, Path, description = "offering id")),
    request_body = OfferingTestInput,
    responses(
        (status = 200, description = "test outcome (also recorded for the pair)", body = OfferingTestView),
        (status = 400, description = "malformed body, or the credential belongs to another provider", body = ErrorBody),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "forbidden or CSRF failure", body = ErrorBody),
        (status = 404, description = "no such offering or credential", body = ErrorBody)
    )
)]
pub async fn test_offering(
    State(state): State<AppState>,
    RequireAdmin(admin): RequireAdmin,
    ip: ClientIp,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Result<Json<OfferingTestInput>, JsonRejection>,
) -> Result<Json<OfferingTestView>, ApiError> {
    let rid = error::request_id(&headers);
    let Json(input) = bad_body(body, "offering test", &rid)?;
    let result = pareto_core::offering_test::test_offering(
        &state.pool,
        &state.secrets,
        &state.upstream,
        &id,
        &input.credential_id,
    )
    .await
    .map_err(|e| match e {
        pareto_core::offering_test::OfferingTestError::Catalog(error) => {
            error.into_api_error(rid.clone())
        }
        wrong @ pareto_core::offering_test::OfferingTestError::WrongProvider(_) => {
            ApiError::bad_request(wrong.to_string()).with_request_id(rid.clone())
        }
    })?;
    let actor = Actor {
        user_id: &admin.user_id,
        ip: &ip.0,
        audit: state.audit.as_ref(),
    };
    let row =
        catalog::record_offering_test(&state.pool, &actor, &id, &input.credential_id, &result)
            .await
            .map_err(|e| e.into_api_error(rid))?;
    Ok(Json(OfferingTestView {
        offering_id: row.offering_id,
        credential_id: row.credential_id,
        status: row.status,
        http_status: row.http_status,
        latency_ms: row.latency_ms,
        error: row.error,
        tested_at: row.tested_at,
    }))
}

/// One model's test cells: every offering of it × every credential of that
/// offering's provider, with the last result per pair.
#[utoipa::path(
    get,
    path = "/api/models/{id}/tests",
    tag = "catalog",
    params(("id" = String, Path, description = "model id")),
    responses(
        (status = 200, description = "one cell per offering × credential", body = [ModelTestRow]),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "not an admin", body = ErrorBody),
        (status = 404, description = "no such model", body = ErrorBody)
    )
)]
pub async fn model_test_rows(
    State(state): State<AppState>,
    RequireAdmin(_admin): RequireAdmin,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Vec<ModelTestRow>>, ApiError> {
    let rid = error::request_id(&headers);
    let rows = catalog::model_test_cells(&state.pool, &id)
        .await
        .map_err(|e| e.into_api_error(rid))?;
    Ok(Json(
        rows.into_iter()
            .map(|row| ModelTestRow {
                offering_id: row.offering_id,
                provider_id: row.provider_id,
                provider_name: row.provider_name,
                upstream_model_id: row.upstream_model_id,
                credential_id: row.credential_id,
                credential_label: row.credential_label,
                status: row.status,
                http_status: row.http_status,
                latency_ms: row.latency_ms,
                error: row.error,
                tested_at: row.tested_at,
            })
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use crate::auth::Role;
    use crate::test_support::{self, TestApp, api_request, send};
    use axum::body::Body;
    use axum::http::{Method, StatusCode};
    use serde_json::json;

    /// Arranges provider + model over HTTP and returns their ids.
    async fn provider_and_model(
        router: &axum::Router,
        cookie: &str,
        csrf: &str,
    ) -> (String, String) {
        let provider = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/providers",
                Some(json!({ "name": "acme", "base_url": "https://api.acme.example/v1" })),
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

        let model = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/models",
                Some(json!({
                    "canonical_name": "acme/brain-1",
                    "family": "brain",
                    "modalities_input": ["text", "image"],
                    "modalities_output": ["text"],
                    "context_length": 200000,
                    "max_output_tokens": 8192,
                    "capabilities": { "supported_parameters": ["tools"] },
                })),
                Some(cookie),
                Some(csrf),
            ),
        )
        .await;
        assert_eq!(model.status, StatusCode::CREATED, "{}", model.body);
        let model_id = model.body["id"].as_str().expect("model id").to_string();
        // `GET /v1/models` describes combos from the offerings the router would
        // really pick, and an offering without a credential is never one of
        // them.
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
        (provider_id, model_id)
    }

    /// Creates an offering over HTTP and returns its id.
    async fn create_offering(
        router: &axum::Router,
        cookie: &str,
        csrf: &str,
        provider_id: &str,
        model_id: &str,
        upstream: &str,
    ) -> String {
        let response = send(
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
        assert_eq!(response.status, StatusCode::CREATED, "{}", response.body);
        response.body["id"]
            .as_str()
            .expect("offering id")
            .to_string()
    }

    #[tokio::test]
    async fn model_crud_round_trip_writes_one_audit_row_per_mutation() {
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;

        let created = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/models",
                Some(json!({
                    "canonical_name": "openai/gpt-4o",
                    "family": "gpt",
                    "modalities_input": ["text", "image"],
                    "modalities_output": ["text"],
                    "context_length": 128000,
                    "max_output_tokens": 16384,
                    "capabilities": { "supported_parameters": ["tools"] },
                })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);
        let id = created.body["id"].as_str().expect("model id").to_string();
        assert_eq!(created.body["modalities_input"], json!(["text", "image"]));
        assert_eq!(created.body["context_length"], 128000);

        let fetched = send(
            router.clone(),
            api_request(
                Method::GET,
                &format!("/api/models/{id}"),
                None,
                Some(&cookie),
                None,
            ),
        )
        .await;
        assert_eq!(fetched.status, StatusCode::OK);
        assert_eq!(fetched.body["canonical_name"], "openai/gpt-4o");
        assert_eq!(
            fetched.body["capabilities"]["supported_parameters"],
            json!(["tools"])
        );

        let updated = send(
            router.clone(),
            api_request(
                Method::PATCH,
                &format!("/api/models/{id}"),
                Some(json!({ "context_length": 64000, "family": "gpt-4" })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(updated.status, StatusCode::OK, "{}", updated.body);
        assert_eq!(updated.body["context_length"], 64000);
        assert_eq!(updated.body["family"], "gpt-4");
        assert_eq!(
            updated.body["max_output_tokens"], 16384,
            "unpatched fields keep their values"
        );

        // Duplicate canonical names conflict.
        let duplicate = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/models",
                Some(json!({ "canonical_name": "openai/gpt-4o" })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(duplicate.status, StatusCode::CONFLICT);

        let deleted = send(
            router.clone(),
            api_request(
                Method::DELETE,
                &format!("/api/models/{id}"),
                None,
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT);

        for action in ["model.create", "model.update", "model.delete"] {
            let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE action = ?")
                .bind(action)
                .fetch_one(&app.state.pool)
                .await
                .expect("audit count");
            assert_eq!(rows, 1, "one audit row for {action}");
        }
    }

    #[tokio::test]
    async fn offering_crud_round_trip_and_conflicts() {
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        let (provider_id, model_id) = provider_and_model(&router, &cookie, &csrf).await;

        let created = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/offerings",
                Some(json!({
                    "provider_id": provider_id,
                    "model_id": model_id,
                    "upstream_model_id": "brain-1-latest",
                    "context_override": 100000,
                    "headers": { "x-route": "fast" },
                })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);
        let id = created.body["id"]
            .as_str()
            .expect("offering id")
            .to_string();
        assert_eq!(created.body["context_override"], 100000);
        assert_eq!(created.body["header_names"], json!(["x-route"]));

        // Header values are sealed at rest (D17): the name stays plain, the
        // value is AEAD ciphertext.
        let headers_json: String =
            sqlx::query_scalar("SELECT headers_json FROM offerings WHERE id = ?")
                .bind(&id)
                .fetch_one(&app.state.pool)
                .await
                .expect("headers_json");
        assert!(
            !headers_json.contains("fast"),
            "the header value is plaintext: {headers_json}"
        );
        assert!(headers_json.contains("x-route"), "names stay plain");

        let updated = send(
            router.clone(),
            api_request(
                Method::PATCH,
                &format!("/api/offerings/{id}"),
                Some(json!({ "enabled": false, "max_output_override": 4096 })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(updated.status, StatusCode::OK, "{}", updated.body);
        assert_eq!(updated.body["enabled"], false);
        assert_eq!(updated.body["max_output_override"], 4096);

        // Filtering by provider works and finds the offering.
        let filtered = send(
            router.clone(),
            api_request(
                Method::GET,
                &format!("/api/offerings?provider_id={provider_id}"),
                None,
                Some(&cookie),
                None,
            ),
        )
        .await;
        assert_eq!(filtered.body.as_array().expect("list").len(), 1);
        let empty = send(
            router.clone(),
            api_request(
                Method::GET,
                "/api/offerings?provider_id=other",
                None,
                Some(&cookie),
                None,
            ),
        )
        .await;
        assert_eq!(empty.body.as_array().expect("list").len(), 0);

        // The same upstream id cannot be offered twice by one provider.
        let duplicate = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/offerings",
                Some(json!({
                    "provider_id": provider_id,
                    "model_id": model_id,
                    "upstream_model_id": "brain-1-latest",
                })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(duplicate.status, StatusCode::CONFLICT);

        // Unknown provider or model is a 404 naming the missing entity.
        let unknown_provider = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/offerings",
                Some(json!({
                    "provider_id": "nope",
                    "model_id": model_id,
                    "upstream_model_id": "x",
                })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(unknown_provider.status, StatusCode::NOT_FOUND);
        assert_eq!(
            unknown_provider.body["error"]["message"],
            "provider not found"
        );

        let deleted = send(
            router.clone(),
            api_request(
                Method::DELETE,
                &format!("/api/offerings/{id}"),
                None,
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT);

        for action in ["offering.create", "offering.update", "offering.delete"] {
            let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE action = ?")
                .bind(action)
                .fetch_one(&app.state.pool)
                .await
                .expect("audit count");
            assert_eq!(rows, 1, "one audit row for {action}");
        }
    }

    #[tokio::test]
    async fn deleting_a_model_cascades_its_offerings_and_prices() {
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        let (provider_id, model_id) = provider_and_model(&router, &cookie, &csrf).await;
        let offering_id =
            create_offering(&router, &cookie, &csrf, &provider_id, &model_id, "brain-1").await;

        let priced = send(
            router.clone(),
            api_request(
                Method::PUT,
                &format!("/api/offerings/{offering_id}/price"),
                Some(json!({ "input_per_m": 1.0, "output_per_m": 2.0 })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(priced.status, StatusCode::OK, "{}", priced.body);

        let deleted = send(
            router.clone(),
            api_request(
                Method::DELETE,
                &format!("/api/models/{model_id}"),
                None,
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT);

        for table in ["offerings", "prices"] {
            let rows: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(&app.state.pool)
                .await
                .expect("count");
            assert_eq!(rows, 0, "{table} cascade with the model");
        }
        let detail: String =
            sqlx::query_scalar("SELECT detail_json FROM audit_log WHERE action = 'model.delete'")
                .fetch_one(&app.state.pool)
                .await
                .expect("delete detail");
        assert!(detail.contains("\"cascaded_offerings\":1"), "{detail}");
        assert!(detail.contains("\"cascaded_prices\":1"), "{detail}");
    }

    #[tokio::test]
    async fn price_override_replaces_the_row_and_marks_it_manual() {
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        let (provider_id, model_id) = provider_and_model(&router, &cookie, &csrf).await;
        let offering_id =
            create_offering(&router, &cookie, &csrf, &provider_id, &model_id, "brain-1").await;

        let first = send(
            router.clone(),
            api_request(
                Method::PUT,
                &format!("/api/offerings/{offering_id}/price"),
                Some(json!({ "input_per_m": 3.5, "output_per_m": 7.0 })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(first.status, StatusCode::OK, "{}", first.body);
        assert_eq!(first.body["input_per_m"], 3.5);
        assert_eq!(first.body["source"], "manual");
        assert_eq!(first.body["currency"], "USD");
        assert_eq!(
            first.body["cache_read_per_m"],
            json!(null),
            "unknown components stay null, never 0"
        );
        let admin_id: String =
            sqlx::query_scalar("SELECT id FROM users WHERE email = 'admin@example.com'")
                .fetch_one(&app.state.pool)
                .await
                .expect("admin id");
        assert_eq!(first.body["updated_by"], json!(admin_id));

        // The read endpoint exposes the same row with its provenance.
        let fetched = send(
            router.clone(),
            api_request(
                Method::GET,
                &format!("/api/offerings/{offering_id}/price"),
                None,
                Some(&cookie),
                None,
            ),
        )
        .await;
        assert_eq!(fetched.status, StatusCode::OK, "{}", fetched.body);
        assert_eq!(fetched.body["source"], "manual");
        assert_eq!(fetched.body["input_per_m"], 3.5);
        assert!(
            fetched.body.get("fetched_at").is_some(),
            "provenance fields exist"
        );

        // PUT replaces: components missing this time become null.
        let second = send(
            router.clone(),
            api_request(
                Method::PUT,
                &format!("/api/offerings/{offering_id}/price"),
                Some(json!({ "output_per_m": 9.0, "request_fee": 0.001 })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(second.status, StatusCode::OK);
        assert_eq!(second.body["input_per_m"], json!(null));
        assert_eq!(second.body["output_per_m"], 9.0);
        assert_eq!(second.body["request_fee"], 0.001);

        // Exactly one price row per offering.
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM prices")
            .fetch_one(&app.state.pool)
            .await
            .expect("price count");
        assert_eq!(rows, 1);

        // The override is audited once per PUT.
        let audits: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE action = 'price.override'")
                .fetch_one(&app.state.pool)
                .await
                .expect("audit count");
        assert_eq!(audits, 2);
    }

    /// A request with a raw JSON body string (for numbers `serde_json::Value`
    /// cannot represent, like `1e999` or a `NaN` literal).
    fn raw_request(
        method: Method,
        uri: &str,
        raw: &str,
        cookie: &str,
        csrf: &str,
    ) -> axum::http::Request<axum::body::Body> {
        axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header(axum::http::header::COOKIE, cookie)
            .header(crate::auth::CSRF_HEADER, csrf)
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(raw.to_string()))
            .expect("request")
    }

    #[tokio::test]
    async fn price_override_rejects_negative_and_non_finite_amounts() {
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        let (provider_id, model_id) = provider_and_model(&router, &cookie, &csrf).await;
        let offering_id =
            create_offering(&router, &cookie, &csrf, &provider_id, &model_id, "brain-1").await;
        let uri = format!("/api/offerings/{offering_id}/price");

        // A negative price is a clean 400 naming the field.
        let negative = send(
            router.clone(),
            api_request(
                Method::PUT,
                &uri,
                Some(json!({ "input_per_m": -1.0 })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(
            negative.status,
            StatusCode::BAD_REQUEST,
            "{}",
            negative.body
        );
        assert!(
            negative.body["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("must not be negative")),
            "{}",
            negative.body
        );

        // Non-finite numbers never reach the price row: `1e999` overflows to
        // infinity and a `NaN` literal is not valid JSON — both are 400.
        for raw in [r#"{"input_per_m": 1e999}"#, r#"{"input_per_m": NaN}"#] {
            let response = send(
                router.clone(),
                raw_request(Method::PUT, &uri, raw, &cookie, &csrf),
            )
            .await;
            assert_eq!(
                response.status,
                StatusCode::BAD_REQUEST,
                "{raw}: {}",
                response.body
            );
        }

        // None of the rejected inputs wrote a price row.
        let prices: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM prices")
            .fetch_one(&app.state.pool)
            .await
            .expect("price count");
        assert_eq!(prices, 0);
    }

    /// Alignment finding 2: a body without any price field must not store an
    /// all-NULL price row (every request through the offering would count as
    /// unpriced) — it is a 400 like any all-null patch (D20), while one
    /// field is enough.
    #[tokio::test]
    async fn price_override_requires_at_least_one_price_field() {
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        let (provider_id, model_id) = provider_and_model(&router, &cookie, &csrf).await;
        let offering_id =
            create_offering(&router, &cookie, &csrf, &provider_id, &model_id, "brain-1").await;
        let uri = format!("/api/offerings/{offering_id}/price");

        // An empty body, an empty object, and a currency-only body price
        // nothing: each is a clean 400 `invalid_request`.
        for raw in ["", "{}", r#"{"currency": "EUR"}"#] {
            let response = send(
                router.clone(),
                raw_request(Method::PUT, &uri, raw, &cookie, &csrf),
            )
            .await;
            assert_eq!(
                response.status,
                StatusCode::BAD_REQUEST,
                "{raw:?}: {}",
                response.body
            );
            assert_eq!(
                response.body["error"]["code"], "invalid_request",
                "{raw:?}: {}",
                response.body
            );
        }
        let prices: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM prices")
            .fetch_one(&app.state.pool)
            .await
            .expect("price count");
        assert_eq!(prices, 0, "no all-NULL price row was stored");

        // One price field is enough; the rest stay unknown (NULL).
        let one = send(
            router.clone(),
            api_request(
                Method::PUT,
                &uri,
                Some(json!({ "input_per_m": 1.5 })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(one.status, StatusCode::OK, "{}", one.body);
        assert_eq!(one.body["input_per_m"], 1.5);
        assert_eq!(
            one.body["output_per_m"],
            json!(null),
            "unknown components stay null, never 0"
        );
    }

    #[tokio::test]
    async fn offering_patch_rejects_provider_id_and_model_id_instead_of_dropping_them() {
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        let (provider_id, model_id) = provider_and_model(&router, &cookie, &csrf).await;
        let offering_id =
            create_offering(&router, &cookie, &csrf, &provider_id, &model_id, "brain-1").await;

        // Alignment finding B3: the identity fields are not patchable and are
        // never silently dropped — each is an explicit 400 naming the field.
        for (field, value) in [("provider_id", "other"), ("model_id", "other")] {
            let response = send(
                router.clone(),
                api_request(
                    Method::PATCH,
                    &format!("/api/offerings/{offering_id}"),
                    Some(json!({ field: value })),
                    Some(&cookie),
                    Some(&csrf),
                ),
            )
            .await;
            assert_eq!(response.status, StatusCode::BAD_REQUEST, "{field}");
            assert!(
                response.body["error"]["message"]
                    .as_str()
                    .is_some_and(|m| m.contains(field)),
                "{field}: {}",
                response.body
            );
        }

        // A patch bundling an identity field with real changes applies
        // nothing: the whole request is rejected.
        let bundled = send(
            router.clone(),
            api_request(
                Method::PATCH,
                &format!("/api/offerings/{offering_id}"),
                Some(json!({ "model_id": "other", "enabled": false })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(bundled.status, StatusCode::BAD_REQUEST);
        let view = send(
            router.clone(),
            api_request(
                Method::GET,
                &format!("/api/offerings?provider_id={provider_id}"),
                None,
                Some(&cookie),
                None,
            ),
        )
        .await;
        let offering = &view.body.as_array().expect("offerings")[0];
        assert_eq!(offering["enabled"], true, "nothing was applied");
        assert_eq!(offering["model_id"], model_id);
    }

    #[tokio::test]
    async fn v1_models_lists_only_enabled_offerings_with_effective_limits_and_prices() {
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        let (provider_id, model_id) = provider_and_model(&router, &cookie, &csrf).await;

        // One enabled offering with overrides and a manual price, one
        // disabled offering that must not appear.
        let enabled = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/offerings",
                Some(json!({
                    "provider_id": provider_id,
                    "model_id": model_id,
                    "upstream_model_id": "brain-1-latest",
                    "context_override": 100000,
                    "max_output_override": 2048,
                })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        let offering_id = enabled.body["id"].as_str().expect("id").to_string();
        let disabled = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/offerings",
                Some(json!({
                    "provider_id": provider_id,
                    "model_id": model_id,
                    "upstream_model_id": "brain-1-old",
                    "enabled": false,
                })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(disabled.status, StatusCode::CREATED);
        send(
            router.clone(),
            api_request(
                Method::PUT,
                &format!("/api/offerings/{offering_id}/price"),
                Some(json!({
                    "input_per_m": 1.25,
                    "output_per_m": 2.5,
                    "cache_read_per_m": 0.5,
                    "request_fee": 0.0002,
                    "currency": "USD",
                })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;

        let listing = send(
            router.clone(),
            api_request(Method::GET, "/v1/models", None, Some(&cookie), None),
        )
        .await;
        assert_eq!(listing.status, StatusCode::OK, "{}", listing.body);
        let data = listing.body["data"].as_array().expect("data");
        assert_eq!(data.len(), 1, "disabled offerings are not advertised");
        let entry = &data[0];

        assert_eq!(entry["id"], "brain-1-latest");
        assert_eq!(
            entry["name"], "acme/brain-1",
            "display name falls back to the canonical name"
        );
        assert_eq!(entry["context_length"], 100000, "the override wins");
        assert_eq!(entry["max_output_tokens"], 2048, "the override wins");
        assert_eq!(
            entry["modalities"],
            json!({ "input": ["text", "image"], "output": ["text"] })
        );
        assert_eq!(
            entry["price"],
            json!({
                "input_per_m": 1.25,
                "output_per_m": 2.5,
                "cache_read_per_m": 0.5,
                "cache_write_per_m": null,
                "reasoning_per_m": null,
                "request_fee": 0.0002,
                "currency": "USD",
            })
        );

        // The shape is the spec's: id, name, limits, modalities, price, plus
        // the reasoning metadata (null when nothing is known).
        let mut keys: Vec<&str> = entry
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "context_length",
                "id",
                "max_output_tokens",
                "modalities",
                "name",
                "price",
                "reasoning"
            ]
        );
        assert!(
            entry["reasoning"].is_null(),
            "a model with no stated capabilities reports unknown reasoning"
        );

        // Disabling the provider removes the offering too.
        send(
            router.clone(),
            api_request(
                Method::PATCH,
                &format!("/api/providers/{provider_id}"),
                Some(json!({ "enabled": false })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        let empty = send(
            router.clone(),
            api_request(Method::GET, "/v1/models", None, Some(&cookie), None),
        )
        .await;
        assert_eq!(empty.body["data"].as_array().expect("data").len(), 0);
    }

    #[tokio::test]
    async fn a_removed_route_is_absent_from_v1_models_but_listed_for_admins() {
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        let (provider_id, model_id) = provider_and_model(&router, &cookie, &csrf).await;
        let kept =
            create_offering(&router, &cookie, &csrf, &provider_id, &model_id, "brain-1").await;
        let removed = create_offering(
            &router,
            &cookie,
            &csrf,
            &provider_id,
            &model_id,
            "brain-1-old",
        )
        .await;
        // The price sync marks a route OpenRouter no longer lists removed.
        sqlx::query("UPDATE offerings SET route_removed_at = ?, route = ? WHERE id = ?")
            .bind("2026-11-27T00:00:00.000Z")
            .bind("removed-provider")
            .bind(&removed)
            .execute(&app.state.pool)
            .await
            .expect("mark removed");

        let listing = send(
            router.clone(),
            api_request(Method::GET, "/v1/models", None, Some(&cookie), None),
        )
        .await;
        assert_eq!(listing.status, StatusCode::OK, "{}", listing.body);
        let ids: Vec<&str> = listing.body["data"]
            .as_array()
            .expect("data")
            .iter()
            .filter_map(|entry| entry["id"].as_str())
            .collect();
        assert_eq!(ids, ["brain-1"], "the removed route is not advertised");
        assert!(!ids.contains(&"brain-1-old"));

        // The admin offering list keeps the removed route, with
        // `route_removed_at` set, so an operator can still disable or delete a
        // row that telemetry references. The member picker in the admin UI
        // filters those rows out itself.
        let offerings = send(
            router.clone(),
            api_request(Method::GET, "/api/offerings", None, Some(&cookie), None),
        )
        .await;
        assert_eq!(offerings.status, StatusCode::OK, "{}", offerings.body);
        let rows = offerings.body.as_array().expect("offerings");
        let listed: Vec<&str> = rows.iter().filter_map(|row| row["id"].as_str()).collect();
        assert_eq!(listed.len(), 2, "both offerings stay in the admin list");
        assert!(listed.contains(&kept.as_str()));
        assert!(listed.contains(&removed.as_str()));
        let removed_row = rows
            .iter()
            .find(|row| row["id"] == removed)
            .expect("removed row");
        assert_eq!(removed_row["route"], "removed-provider");
        assert_eq!(removed_row["route_removed_at"], "2026-11-27T00:00:00.000Z");
    }

    #[tokio::test]
    async fn routes_of_one_model_share_a_single_v1_models_entry() {
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        let (provider_id, model_id) = provider_and_model(&router, &cookie, &csrf).await;
        let aggregate =
            create_offering(&router, &cookie, &csrf, &provider_id, &model_id, "brain-1").await;

        // Two pinned routes of the same upstream id (D71), each with its own
        // context override. The aggregate they supersede is still in the
        // catalog but must not be advertised.
        sqlx::query(
            "UPDATE offerings SET route = 'route-a', context_override = 64000 WHERE id = ?",
        )
        .bind(&aggregate)
        .execute(&app.state.pool)
        .await
        .expect("route a");
        let route_b = pareto_core::ulid::new_id();
        sqlx::query(
            "INSERT INTO offerings \
               (id, provider_id, model_id, upstream_model_id, route, routing_json, \
                context_override, enabled, created_at, updated_at) \
             VALUES (?, ?, ?, 'brain-1', 'route-b', '{}', 128000, 1, ?, ?)",
        )
        .bind(&route_b)
        .bind(&provider_id)
        .bind(&model_id)
        .bind("2026-01-01T00:00:02.000Z")
        .bind("2026-01-01T00:00:02.000Z")
        .execute(&app.state.pool)
        .await
        .expect("route b");

        let listing = send(
            router.clone(),
            api_request(Method::GET, "/v1/models", None, Some(&cookie), None),
        )
        .await;
        assert_eq!(listing.status, StatusCode::OK, "{}", listing.body);
        let data = listing.body["data"].as_array().expect("data");
        assert_eq!(data.len(), 1, "one entry per callable id: {}", listing.body);
        assert_eq!(data[0]["id"], "brain-1");
        assert_eq!(
            data[0]["context_length"], 128000,
            "the widest route the caller may be sent to"
        );
    }

    #[tokio::test]
    async fn a_model_disabled_for_all_providers_stays_out_of_v1_models_after_a_new_offering() {
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        let (provider_id, model_id) = provider_and_model(&router, &cookie, &csrf).await;
        create_offering(&router, &cookie, &csrf, &provider_id, &model_id, "brain-1").await;

        // Disabling the model is the cross-provider switch (D61): it is set on
        // the model row, not on each offering.
        let disabled = send(
            router.clone(),
            api_request(
                Method::PATCH,
                &format!("/api/models/{model_id}"),
                Some(json!({ "enabled": false })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(disabled.status, StatusCode::OK, "{}", disabled.body);
        assert_eq!(disabled.body["enabled"], false);

        let listing = send(
            router.clone(),
            api_request(Method::GET, "/v1/models", None, Some(&cookie), None),
        )
        .await;
        assert_eq!(listing.status, StatusCode::OK);
        assert_eq!(
            listing.body["data"].as_array().expect("data").len(),
            0,
            "a model disabled for all providers is not advertised"
        );

        // A provider added later creates a new offering for the same model.
        // The offering defaults to enabled, but the model switch must keep it
        // off: that is why the flag lives on the model entity.
        let second = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/providers",
                Some(json!({ "name": "second", "base_url": "https://api.second.example/v1" })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(second.status, StatusCode::CREATED, "{}", second.body);
        let second_provider = second.body["id"].as_str().expect("provider id").to_string();
        // A provider without a credential cannot serve, and the listing now
        // reflects that; give this one a credential so the assertion is about
        // the model switch, not about a missing secret.
        let second_credential = send(
            router.clone(),
            api_request(
                Method::POST,
                &format!("/api/providers/{second_provider}/credentials"),
                Some(json!({ "label": "primary", "secret": "sk-live-second" })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(
            second_credential.status,
            StatusCode::CREATED,
            "{}",
            second_credential.body
        );
        create_offering(
            &router,
            &cookie,
            &csrf,
            &second_provider,
            &model_id,
            "brain-1-copy",
        )
        .await;

        let listing = send(
            router.clone(),
            api_request(Method::GET, "/v1/models", None, Some(&cookie), None),
        )
        .await;
        assert_eq!(
            listing.body["data"].as_array().expect("data").len(),
            0,
            "new offerings inherit the disabled model"
        );

        // The per-offering flags were never rewritten, so enabling the model
        // restores both offerings.
        let enabled = send(
            router.clone(),
            api_request(
                Method::PATCH,
                &format!("/api/models/{model_id}"),
                Some(json!({ "enabled": true })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(enabled.status, StatusCode::OK, "{}", enabled.body);
        assert_eq!(enabled.body["enabled"], true);

        let listing = send(
            router.clone(),
            api_request(Method::GET, "/v1/models", None, Some(&cookie), None),
        )
        .await;
        let data = listing.body["data"].as_array().expect("data");
        assert_eq!(data.len(), 2, "both offerings are routable again");
        assert!(
            data.iter().any(|entry| entry["id"] == "brain-1")
                && data.iter().any(|entry| entry["id"] == "brain-1-copy")
        );
    }

    #[tokio::test]
    async fn v1_models_gives_null_prices_for_unpriced_offerings_and_serves_user_sessions() {
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        app.create_user("user@example.com", Role::User, true).await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        let (provider_id, model_id) = provider_and_model(&router, &cookie, &csrf).await;
        create_offering(&router, &cookie, &csrf, &provider_id, &model_id, "brain-1").await;

        let anonymous = send(
            router.clone(),
            api_request(Method::GET, "/v1/models", None, None, None),
        )
        .await;
        assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);

        // A non-admin session may read the discovery listing (the console
        // shows it), but the account has no grants, so it sees nothing. The
        // chat data plane still needs an API key for that account.
        let (user_cookie, _) = test_support::login(&router, "user@example.com").await;
        let non_admin = send(
            router.clone(),
            api_request(Method::GET, "/v1/models", None, Some(&user_cookie), None),
        )
        .await;
        assert_eq!(non_admin.status, StatusCode::OK, "{}", non_admin.body);
        assert_eq!(
            non_admin.body["data"].as_array().expect("data").len(),
            0,
            "a user session sees the same grant-filtered list"
        );

        let listing = send(
            router.clone(),
            api_request(Method::GET, "/v1/models", None, Some(&cookie), None),
        )
        .await;
        assert_eq!(listing.status, StatusCode::OK);
        let entry = &listing.body["data"].as_array().expect("data")[0];
        assert_eq!(
            entry["price"],
            json!(null),
            "an offering without a price row has no price object"
        );

        // And the price read endpoint says 404 until the offering is priced.
        let offering_id: String = sqlx::query_scalar("SELECT id FROM offerings LIMIT 1")
            .fetch_one(&app.state.pool)
            .await
            .expect("offering id");
        let unpriced = send(
            router.clone(),
            api_request(
                Method::GET,
                &format!("/api/offerings/{offering_id}/price"),
                None,
                Some(&cookie),
                None,
            ),
        )
        .await;
        assert_eq!(unpriced.status, StatusCode::NOT_FOUND);
        assert_eq!(unpriced.body["error"]["code"], "not_found");
    }

    #[tokio::test]
    async fn catalog_mutations_are_csrf_protected() {
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, _csrf) = test_support::login(&router, "admin@example.com").await;

        for (method, uri) in [
            (Method::POST, "/api/models"),
            (Method::POST, "/api/offerings"),
        ] {
            let response = send(
                router.clone(),
                api_request(method.clone(), uri, Some(json!({})), Some(&cookie), None),
            )
            .await;
            assert_eq!(response.status, StatusCode::FORBIDDEN, "{uri}");
            assert_eq!(response.body["error"]["code"], "csrf_failed", "{uri}");
        }
    }

    #[tokio::test]
    async fn v1_models_advertises_enabled_combos_as_combo_entries() {
        // Review m4: the `combo:` namespace used to be undiscoverable —
        // GET /v1/models must list enabled combos as `combo:<name>`.
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        let (provider_id, model_id) = provider_and_model(&router, &cookie, &csrf).await;
        let offering_id =
            create_offering(&router, &cookie, &csrf, &provider_id, &model_id, "brain-1").await;

        let created = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/combos",
                Some(json!({
                    "name": "smart",
                    "strategy": "ordered",
                    "members": [{"offering_id": offering_id}],
                })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);
        let combo_id = created.body["id"].as_str().expect("id").to_string();

        let listing = send(
            router.clone(),
            api_request(Method::GET, "/v1/models", None, Some(&cookie), None),
        )
        .await;
        assert_eq!(listing.status, StatusCode::OK);
        let data = listing.body["data"].as_array().expect("data");
        let combo = data
            .iter()
            .find(|entry| entry["id"] == "combo:smart")
            .expect("combo entry");
        assert_eq!(combo["name"], "smart");
        assert!(combo["price"].is_null(), "members price their own calls");
        assert_eq!(
            combo["context_length"], 200000,
            "the combo advertises the smallest eligible member context"
        );

        // A disabled combo is not advertised.
        let disabled = send(
            router.clone(),
            api_request(
                Method::PUT,
                &format!("/api/combos/{combo_id}"),
                Some(json!({
                    "name": "smart",
                    "strategy": "ordered",
                    "members": [{"offering_id": offering_id}],
                    "enabled": false,
                })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(disabled.status, StatusCode::OK);
        let listing = send(
            router.clone(),
            api_request(Method::GET, "/v1/models", None, Some(&cookie), None),
        )
        .await;
        assert!(
            listing.body["data"]
                .as_array()
                .expect("data")
                .iter()
                .all(|entry| entry["id"] != "combo:smart"),
            "disabled combos disappear from the listing"
        );
    }

    #[tokio::test]
    async fn v1_models_advertises_catalog_pool_combos_to_api_keys() {
        // D35: a `pool = "all"` combo has no explicit members. It must still
        // show up in GET /v1/models — the visibility check used to look only
        // at members and hid every whole-catalog combo from API-key callers.
        let app = TestApp::new().await;
        let admin_id = app
            .create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        let (provider_id, model_id) = provider_and_model(&router, &cookie, &csrf).await;
        create_offering(&router, &cookie, &csrf, &provider_id, &model_id, "brain-1").await;

        let created = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/combos",
                Some(json!({
                    "name": "pro",
                    "strategy": "weighted",
                    "pool": "all",
                    "min_quality": 0.5,
                    "members": [],
                })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);

        let key = send(
            router.clone(),
            api_request(
                Method::POST,
                &format!("/api/users/{admin_id}/keys"),
                Some(json!({ "name": "sdk", "rate_limit_rpm": 30 })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(key.status, StatusCode::CREATED, "{}", key.body);
        let key = key.body["key"].as_str().expect("plaintext key").to_string();

        let listing = send(
            router.clone(),
            axum::http::Request::builder()
                .method(Method::GET)
                .uri("/v1/models")
                .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(listing.status, StatusCode::OK, "{}", listing.body);
        let data = listing.body["data"].as_array().expect("data");
        let combo = data
            .iter()
            .find(|entry| entry["id"] == "combo:pro")
            .expect("whole-catalog combo entry");
        assert_eq!(combo["name"], "pro");
        assert!(combo["price"].is_null(), "the pool prices its own calls");
        assert!(
            combo["context_length"].is_null(),
            "a catalog pool has no explicit members to take a minimum over"
        );
        assert_eq!(
            combo["modalities"],
            json!({ "input": ["text", "image"], "output": ["text"] }),
            "the single visible offering's modalities carry over"
        );
    }

    #[tokio::test]
    async fn v1_models_advertises_reasoning_from_the_offering_capabilities() {
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        let (provider_id, model_id) = provider_and_model(&router, &cookie, &csrf).await;
        let offering_id =
            create_offering(&router, &cookie, &csrf, &provider_id, &model_id, "brain-1").await;

        let before = send(
            router.clone(),
            api_request(Method::GET, "/v1/models", None, Some(&cookie), None),
        )
        .await;
        assert!(
            before.body["data"][0]["reasoning"].is_null(),
            "an offering nobody described stays unknown: {}",
            before.body
        );

        // D67: the claim is stated for the offering, not the model row.
        let patched = send(
            router.clone(),
            api_request(
                Method::PUT,
                &format!("/api/offerings/{offering_id}/capabilities"),
                Some(json!({ "reasoning": { "supported": true, "efforts": ["off"] } })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(patched.status, StatusCode::OK, "{}", patched.body);

        let after = send(
            router.clone(),
            api_request(Method::GET, "/v1/models", None, Some(&cookie), None),
        )
        .await;
        assert_eq!(
            after.body["data"][0]["reasoning"],
            json!({ "supported": true, "efforts": ["off"] }),
            "{}",
            after.body
        );
    }

    #[tokio::test]
    async fn a_combo_only_claims_reasoning_every_member_supports() {
        // A combo may route to any member, so it advertises a reasoning
        // capability only when all of them have it. The disabled member's
        // missing reasoning capability must not sink the combo after it is
        // switched off.
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        let (cookie, csrf) = (cookie.as_str(), csrf.as_str());
        let provider = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/providers",
                Some(json!({ "name": "acme", "base_url": "https://api.acme.example/v1" })),
                Some(cookie),
                Some(csrf),
            ),
        )
        .await;
        let provider_id = provider.body["id"]
            .as_str()
            .expect("provider id")
            .to_string();
        // The router only picks offerings whose provider has a credential.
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

        let mut offering_ids = Vec::new();
        let mut model_ids = Vec::new();
        for (name, reasoning) in [
            (
                "acme/reasoner",
                Some(json!({ "supported": true, "efforts": ["off"] })),
            ),
            ("acme/plain", None),
        ] {
            let model = send(
                router.clone(),
                api_request(
                    Method::POST,
                    "/api/models",
                    Some(json!({
                        "canonical_name": name,
                        "modalities_input": ["text"],
                        "modalities_output": ["text"],
                    })),
                    Some(cookie),
                    Some(csrf),
                ),
            )
            .await;
            assert_eq!(model.status, StatusCode::CREATED, "{}", model.body);
            let model_id = model.body["id"].as_str().expect("model id").to_string();
            let offering_id =
                create_offering(&router, cookie, csrf, &provider_id, &model_id, name).await;
            // D67: the reasoning claim belongs to the offering.
            let stated = send(
                router.clone(),
                api_request(
                    Method::PUT,
                    &format!("/api/offerings/{offering_id}/capabilities"),
                    Some(json!({ "reasoning": reasoning })),
                    Some(cookie),
                    Some(csrf),
                ),
            )
            .await;
            assert_eq!(stated.status, StatusCode::OK, "{}", stated.body);
            offering_ids.push(offering_id);
            model_ids.push(model_id);
        }

        let created = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/combos",
                Some(json!({
                    "name": "mix",
                    "strategy": "ordered",
                    "members": [
                        { "offering_id": offering_ids[0] },
                        { "offering_id": offering_ids[1] },
                    ],
                })),
                Some(cookie),
                Some(csrf),
            ),
        )
        .await;
        assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);

        async fn combo(router: &axum::Router, cookie: &str) -> serde_json::Value {
            let listing = send(
                router.clone(),
                api_request(Method::GET, "/v1/models", None, Some(cookie), None),
            )
            .await;
            assert_eq!(listing.status, StatusCode::OK, "{}", listing.body);
            listing.body["data"]
                .as_array()
                .expect("data")
                .iter()
                .find(|entry| entry["id"] == "combo:mix")
                .expect("combo entry")
                .clone()
        }

        let entry = combo(&router, cookie).await;
        assert!(
            entry["reasoning"].is_null(),
            "one non-reasoning member makes the combo advertise none: {entry}"
        );
        assert_eq!(
            entry["modalities"],
            json!({ "input": ["text"], "output": ["text"] }),
            "modalities every member shares are advertised"
        );

        // Once the non-reasoning member is ineligible, the remaining member
        // decides: the combo now advertises its reasoning support.
        let disabled = send(
            router.clone(),
            api_request(
                Method::PATCH,
                &format!("/api/models/{}", model_ids[1]),
                Some(json!({ "enabled": false })),
                Some(cookie),
                Some(csrf),
            ),
        )
        .await;
        assert_eq!(disabled.status, StatusCode::OK, "{}", disabled.body);
        assert_eq!(
            combo(&router, cookie).await["reasoning"],
            json!({ "supported": true, "efforts": ["off"] }),
            "an ineligible member does not restrict the combo"
        );
    }

    #[tokio::test]
    async fn a_catalog_combo_advertises_reasoning_from_its_surviving_members() {
        // The case the operator hit: a `pool = all` combo whose `min_quality`
        // and `max_mix_price` cut the catalog down to a single reasoning
        // model. The combo must report that model's reasoning instead of
        // hiding it because the offerings the constraints excluded do not
        // reason.
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        let (cookie, csrf) = (cookie.as_str(), csrf.as_str());

        let provider = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/providers",
                Some(json!({ "name": "acme", "base_url": "https://api.acme.example/v1" })),
                Some(cookie),
                Some(csrf),
            ),
        )
        .await;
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

        // One reasoning model and one plain model, both priced and enabled.
        let mut reasoner_model_id = String::new();
        for (name, reasoning) in [
            (
                "acme/reasoner",
                Some(json!({ "supported": true, "efforts": ["off"] })),
            ),
            ("acme/plain", None),
        ] {
            let model = send(
                router.clone(),
                api_request(
                    Method::POST,
                    "/api/models",
                    Some(json!({
                        "canonical_name": name,
                        "modalities_input": ["text"],
                        "modalities_output": ["text"],
                    })),
                    Some(cookie),
                    Some(csrf),
                ),
            )
            .await;
            assert_eq!(model.status, StatusCode::CREATED, "{}", model.body);
            let model_id = model.body["id"].as_str().expect("model id").to_string();
            if name == "acme/reasoner" {
                reasoner_model_id = model_id.clone();
            }
            let offering_id =
                create_offering(&router, cookie, csrf, &provider_id, &model_id, name).await;
            // D67: reasoning is a claim about the offering.
            let stated = send(
                router.clone(),
                api_request(
                    Method::PUT,
                    &format!("/api/offerings/{offering_id}/capabilities"),
                    Some(json!({ "reasoning": reasoning })),
                    Some(cookie),
                    Some(csrf),
                ),
            )
            .await;
            assert_eq!(stated.status, StatusCode::OK, "{}", stated.body);
            let priced = send(
                router.clone(),
                api_request(
                    Method::PUT,
                    &format!("/api/offerings/{offering_id}/price"),
                    Some(json!({
                        "input_per_m": 0.1,
                        "output_per_m": 0.2,
                        "currency": "USD",
                    })),
                    Some(cookie),
                    Some(csrf),
                ),
            )
            .await;
            assert_eq!(priced.status, StatusCode::OK, "{}", priced.body);
        }

        // A quality only the reasoning model meets: the plain model falls
        // below `min_quality`, so it must not decide what the combo advertises.
        let override_score = send(
            router.clone(),
            api_request(
                Method::PUT,
                &format!("/api/models/{reasoner_model_id}/quality-override"),
                Some(json!({ "score": 1650.0 })),
                Some(cookie),
                Some(csrf),
            ),
        )
        .await;
        assert_eq!(
            override_score.status,
            StatusCode::OK,
            "{}",
            override_score.body
        );

        let created = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/combos",
                Some(json!({
                    "name": "pro",
                    "strategy": "weighted",
                    "pool": "all",
                    "min_quality": 1600,
                    "max_mix_price_per_m": 1.0,
                    "members": [],
                })),
                Some(cookie),
                Some(csrf),
            ),
        )
        .await;
        assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);

        let listing = send(
            router.clone(),
            api_request(Method::GET, "/v1/models", None, Some(cookie), None),
        )
        .await;
        assert_eq!(listing.status, StatusCode::OK, "{}", listing.body);
        let entries = listing.body["data"].as_array().expect("data");
        let combo = entries
            .iter()
            .find(|entry| entry["id"] == "combo:pro")
            .unwrap_or_else(|| panic!("the combo is advertised: {}", listing.body));
        assert_eq!(
            combo["reasoning"],
            json!({ "supported": true, "efforts": ["off"] }),
            "the surviving reasoning member decides: {}",
            listing.body
        );
        assert_eq!(
            combo["modalities"],
            json!({ "input": ["text"], "output": ["text"] })
        );

        // The plain model is still enabled, so the difference comes only from
        // `min_quality`: without it, both members count and the combo claims no
        // reasoning. This is the regression the old rule would also pass, so
        // it proves the assertion above is not vacuous.
        let loosened = send(
            router.clone(),
            api_request(
                Method::PUT,
                &format!(
                    "/api/combos/{}",
                    created.body["id"].as_str().expect("combo id")
                ),
                Some(json!({
                    "name": "pro",
                    "strategy": "weighted",
                    "pool": "all",
                    "min_quality": 0.0,
                    "max_mix_price_per_m": 1.0,
                    "members": [],
                })),
                Some(cookie),
                Some(csrf),
            ),
        )
        .await;
        assert_eq!(loosened.status, StatusCode::OK, "{}", loosened.body);
        let listing = send(
            router.clone(),
            api_request(Method::GET, "/v1/models", None, Some(cookie), None),
        )
        .await;
        assert_eq!(listing.status, StatusCode::OK, "{}", listing.body);
        let entries = listing.body["data"].as_array().expect("data");
        let combo = entries
            .iter()
            .find(|entry| entry["id"] == "combo:pro")
            .expect("combo entry");
        assert!(
            combo["reasoning"].is_null(),
            "with both members eligible one lacks reasoning, so the combo claims none: {}",
            listing.body
        );
    }

    #[tokio::test]
    async fn v1_models_combo_context_is_the_minimum_of_eligible_members() {
        // A combo may be routed to any eligible member, so the advertised
        // context window is the smallest one a client could land on; a member
        // that is not eligible (here a disabled model) must not lower it, and
        // an offering override wins over the model value.
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;

        let provider = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/providers",
                Some(json!({ "name": "acme", "base_url": "https://api.acme.example/v1" })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(provider.status, StatusCode::CREATED, "{}", provider.body);
        let provider_id = provider.body["id"]
            .as_str()
            .expect("provider id")
            .to_string();
        // The router only picks offerings whose provider has a credential.
        let credential = send(
            router.clone(),
            api_request(
                Method::POST,
                &format!("/api/providers/{provider_id}/credentials"),
                Some(json!({ "label": "primary", "secret": "sk-live-secret" })),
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

        let mut offering_ids = Vec::new();
        let mut model_ids = Vec::new();
        for (name, context) in [("acme/large", 200000), ("acme/small", 128000)] {
            let model = send(
                router.clone(),
                api_request(
                    Method::POST,
                    "/api/models",
                    Some(json!({ "canonical_name": name, "context_length": context })),
                    Some(&cookie),
                    Some(&csrf),
                ),
            )
            .await;
            assert_eq!(model.status, StatusCode::CREATED, "{}", model.body);
            let model_id = model.body["id"].as_str().expect("model id").to_string();
            let offering_id =
                create_offering(&router, &cookie, &csrf, &provider_id, &model_id, name).await;
            model_ids.push(model_id);
            offering_ids.push(offering_id);
        }

        let created = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/combos",
                Some(json!({
                    "name": "min",
                    "strategy": "ordered",
                    "members": [
                        { "offering_id": offering_ids[0] },
                        { "offering_id": offering_ids[1] },
                    ],
                })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);

        async fn combo_context(router: &axum::Router, cookie: &str) -> serde_json::Value {
            let listing = send(
                router.clone(),
                api_request(Method::GET, "/v1/models", None, Some(cookie), None),
            )
            .await;
            assert_eq!(listing.status, StatusCode::OK, "{}", listing.body);
            listing.body["data"]
                .as_array()
                .expect("data")
                .iter()
                .find(|entry| entry["id"] == "combo:min")
                .expect("combo entry")["context_length"]
                .clone()
        }

        assert_eq!(
            combo_context(&router, &cookie).await,
            json!(128000),
            "the smallest eligible member sets the combo context"
        );

        // The model-level kill switch (D61) makes the small member ineligible:
        // it must no longer lower the advertised window.
        let disabled = send(
            router.clone(),
            api_request(
                Method::PATCH,
                &format!("/api/models/{}", model_ids[1]),
                Some(json!({ "enabled": false })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(disabled.status, StatusCode::OK, "{}", disabled.body);
        assert_eq!(
            combo_context(&router, &cookie).await,
            json!(200000),
            "an ineligible member does not count toward the minimum"
        );

        // A smaller window on the remaining member lowers the minimum again.
        let shrunk = send(
            router.clone(),
            api_request(
                Method::PATCH,
                &format!("/api/models/{}", model_ids[0]),
                Some(json!({ "context_length": 64000 })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(shrunk.status, StatusCode::OK, "{}", shrunk.body);
        assert_eq!(
            combo_context(&router, &cookie).await,
            json!(64000),
            "the remaining member's window is the effective context"
        );
    }

    /// Builds one provider with one credential, a model, and an offering, over
    /// HTTP, against a local server standing in for the provider.
    async fn offering_test_fixture(
        router: &axum::Router,
        cookie: &str,
        csrf: &str,
        name: &str,
        base_url: &str,
    ) -> (String, String, String) {
        let provider = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/providers",
                Some(json!({ "name": name, "base_url": base_url })),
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
                Some(json!({ "canonical_name": format!("{name}/brain-1"), "family": "brain" })),
                Some(cookie),
                Some(csrf),
            ),
        )
        .await;
        let model_id = model.body["id"].as_str().expect("model id").to_string();
        let offering_id = create_offering(
            router,
            cookie,
            csrf,
            &provider_id,
            &model_id,
            &format!("{name}/brain-1"),
        )
        .await;
        (provider_id, credential_id, offering_id)
    }

    #[tokio::test]
    async fn offering_test_failure_is_recorded_without_leaking_the_secret() {
        let (addr, _) = test_support::spawn_static_server("401 Unauthorized", "{}").await;
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        let (_provider_id, credential_id, offering_id) = offering_test_fixture(
            &router,
            &cookie,
            &csrf,
            "acme",
            &format!("http://{addr}/v1"),
        )
        .await;

        let tested = send(
            router.clone(),
            api_request(
                Method::POST,
                &format!("/api/offerings/{offering_id}/test"),
                Some(json!({ "credential_id": credential_id })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        // A provider refusal is recorded, not an error of the gateway.
        assert_eq!(tested.status, StatusCode::OK, "{}", tested.body);
        assert_eq!(tested.body["status"], "error");
        assert_eq!(tested.body["http_status"], 401);
        assert!(!tested.body.to_string().contains("sk-live-secret"));

        let stored: String = sqlx::query_scalar(
            "SELECT status FROM offering_tests WHERE offering_id = ? AND credential_id = ?",
        )
        .bind(&offering_id)
        .bind(&credential_id)
        .fetch_one(&app.state.pool)
        .await
        .expect("recorded test");
        assert_eq!(stored, "error", "the failure is the recorded state");
    }

    #[tokio::test]
    async fn offering_test_rejects_a_credential_from_another_provider() {
        let (addr, _) = test_support::spawn_static_server(
            "200 OK",
            r#"{"choices":[{"message":{"content":"OK"}}]}"#,
        )
        .await;
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        // The offering belongs to `acme`; the credential to a second provider.
        let (_acme, _acme_credential, offering_id) = offering_test_fixture(
            &router,
            &cookie,
            &csrf,
            "acme",
            &format!("http://{addr}/v1"),
        )
        .await;
        let (_other, other_credential, _) = offering_test_fixture(
            &router,
            &cookie,
            &csrf,
            "other",
            &format!("http://{addr}/v1"),
        )
        .await;

        let tested = send(
            router.clone(),
            api_request(
                Method::POST,
                &format!("/api/offerings/{offering_id}/test"),
                Some(json!({ "credential_id": other_credential })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(tested.status, StatusCode::BAD_REQUEST, "{}", tested.body);
        assert_eq!(tested.body["error"]["code"], "invalid_request");

        let recorded: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM offering_tests")
            .fetch_one(&app.state.pool)
            .await
            .expect("count");
        assert_eq!(recorded, 0, "a rejected pair records nothing");
    }

    #[tokio::test]
    async fn offering_test_sends_the_same_routing_fragment_as_production() {
        let (addr, seen) = test_support::spawn_static_server(
            "200 OK",
            r#"{"choices":[{"message":{"content":"OK"}}]}"#,
        )
        .await;
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;
        let (_provider, credential_id, offering_id) = offering_test_fixture(
            &router,
            &cookie,
            &csrf,
            "acme",
            &format!("http://{addr}/v1"),
        )
        .await;
        // D71: an OpenRouter sync pins the upstream provider per offering. The
        // probe must ask the same route, or its verdict is about another call.
        sqlx::query("UPDATE offerings SET routing_json = ? WHERE id = ?")
            .bind(r#"{"provider":{"order":["azure"],"allow_fallbacks":false}}"#)
            .bind(&offering_id)
            .execute(&app.state.pool)
            .await
            .expect("set routing");

        let tested = send(
            router.clone(),
            api_request(
                Method::POST,
                &format!("/api/offerings/{offering_id}/test"),
                Some(json!({ "credential_id": credential_id })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(tested.status, StatusCode::OK, "{}", tested.body);
        assert_eq!(tested.body["status"], "ok");

        let captured = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(captured.len(), 1);
        let body = captured[0]
            .split("\r\n\r\n")
            .nth(1)
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .expect("a JSON request body");
        assert_eq!(
            body["provider"],
            json!({ "order": ["azure"], "allow_fallbacks": false }),
            "the probe must send the offering's routing fragment"
        );
    }

    #[tokio::test]
    async fn offering_test_sends_one_completion_and_records_the_pair() {
        let (addr, seen) = test_support::spawn_static_server(
            "200 OK",
            r#"{"choices":[{"message":{"content":"OK"}}]}"#,
        )
        .await;
        let app = TestApp::new().await;
        app.create_user("admin@example.com", Role::Admin, true)
            .await;
        let router = app.router();
        let (cookie, csrf) = test_support::login(&router, "admin@example.com").await;

        let provider = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/providers",
                Some(json!({ "name": "acme", "base_url": format!("http://{addr}/v1") })),
                Some(&cookie),
                Some(&csrf),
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
        let credential_id = credential.body["id"]
            .as_str()
            .expect("credential id")
            .to_string();

        let model = send(
            router.clone(),
            api_request(
                Method::POST,
                "/api/models",
                Some(json!({ "canonical_name": "acme/brain-1", "family": "brain" })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        let model_id = model.body["id"].as_str().expect("model id").to_string();
        let offering_id = create_offering(
            &router,
            &cookie,
            &csrf,
            &provider_id,
            &model_id,
            "acme/brain-1",
        )
        .await;

        let tested = send(
            router.clone(),
            api_request(
                Method::POST,
                &format!("/api/offerings/{offering_id}/test"),
                Some(json!({ "credential_id": credential_id })),
                Some(&cookie),
                Some(&csrf),
            ),
        )
        .await;
        assert_eq!(tested.status, StatusCode::OK, "{}", tested.body);
        assert_eq!(tested.body["status"], "ok");
        assert_eq!(tested.body["http_status"], 200);
        assert_eq!(tested.body["offering_id"], offering_id);
        assert_eq!(tested.body["credential_id"], credential_id);
        assert!(tested.body["tested_at"].is_string());

        // One real completion, with the offering's upstream id and a token cap.
        let captured = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(captured.len(), 1);
        let request = captured[0].to_ascii_lowercase();
        assert!(
            request.starts_with("post /v1/chat/completions http/1.1"),
            "{request}"
        );
        assert!(
            request.contains("authorization: bearer sk-live-secret"),
            "{request}"
        );
        assert!(request.contains("\"model\":\"acme/brain-1\""), "{request}");
        assert!(request.contains("\"max_tokens\":16"), "{request}");

        // The drawer read: model-level cells, including untested pairs.
        let cells = send(
            router.clone(),
            api_request(
                Method::GET,
                &format!("/api/models/{model_id}/tests"),
                None,
                Some(&cookie),
                None,
            ),
        )
        .await;
        assert_eq!(cells.status, StatusCode::OK, "{}", cells.body);
        assert_eq!(cells.body.as_array().map(Vec::len), Some(1));
        assert_eq!(cells.body[0]["offering_id"], offering_id);
        assert_eq!(cells.body[0]["provider_name"], "acme");
        assert_eq!(cells.body[0]["credential_label"], "primary");
        assert_eq!(cells.body[0]["status"], "ok");
        assert_eq!(cells.body[0]["latency_ms"], tested.body["latency_ms"]);

        let (audit_count, detail): (i64, String) = sqlx::query_as(
            "SELECT COUNT(*), COALESCE(MAX(detail_json), '') FROM audit_log \
             WHERE action = 'offering.test'",
        )
        .fetch_one(&app.state.pool)
        .await
        .expect("audit row");
        assert_eq!(audit_count, 1, "one audit row per test");
        assert!(detail.contains(&credential_id), "{detail}");
    }
}
