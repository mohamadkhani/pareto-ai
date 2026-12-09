//! Admin plane for model aliases (D78).
//!
//! `GET/POST/PATCH/DELETE /api/aliases`. Admin only; the `/api` CSRF guard
//! covers the mutations, and every mutation writes one `audit_log` row inside
//! its transaction (`alias.create`, `alias.update`, `alias.delete`). The
//! business rules live in [`pareto_core::aliases`]; the handlers only map.

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::AppState;
use crate::auth::{ClientIp, RequireAdmin};
use crate::routes::bad_body;
use pareto_core::aliases::{self, AliasInput, AliasPatch, AliasView};
use pareto_core::catalog::Actor;
use pareto_core::error::{self, ApiError, ErrorBody};

/// `POST /api/aliases` body.
#[derive(Debug, Deserialize, ToSchema)]
pub struct AliasInputBody {
    /// The public name (`claude-sonnet-4-5`). Unique case-insensitively and
    /// not allowed to shadow a callable id.
    pub name: String,
    /// A model id, upstream model id, canonical name, or `combo:<name>`.
    pub target: String,
    /// Defaults to enabled.
    pub enabled: Option<bool>,
}

/// `PATCH /api/aliases/{id}` body; every field is optional.
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct AliasPatchBody {
    pub name: Option<String>,
    pub target: Option<String>,
    pub enabled: Option<bool>,
}

/// One alias as the console sees it.
#[derive(Debug, Serialize, ToSchema)]
pub struct AliasRowView {
    pub id: String,
    pub name: String,
    pub target: String,
    /// `combo` when the target is a `combo:<name>`, else `model`.
    pub target_kind: String,
    pub enabled: bool,
    /// Computed at read time: whether the target resolves to a routable
    /// candidate right now.
    pub resolves: bool,
    pub created_at: String,
    pub updated_at: String,
}

impl From<AliasView> for AliasRowView {
    fn from(view: AliasView) -> Self {
        Self {
            id: view.id,
            name: view.name,
            target: view.target,
            target_kind: view.target_kind.to_string(),
            enabled: view.enabled,
            resolves: view.resolves,
            created_at: view.created_at,
            updated_at: view.updated_at,
        }
    }
}

/// The alias listing.
#[derive(Debug, Serialize, ToSchema)]
pub struct AliasListResponse {
    pub data: Vec<AliasRowView>,
}

/// Lists every alias, ordered by name (NOCASE). Admin only.
#[utoipa::path(
    get,
    path = "/api/aliases",
    tag = "aliases",
    responses(
        (status = 200, description = "every alias, with its kind and whether it resolves", body = AliasListResponse),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "not an admin", body = ErrorBody)
    )
)]
pub async fn list(
    State(state): State<AppState>,
    RequireAdmin(_admin): RequireAdmin,
    headers: HeaderMap,
) -> Result<Json<AliasListResponse>, ApiError> {
    let rid = error::request_id(&headers);
    let rows = aliases::list(&state.pool)
        .await
        .map_err(|e| e.into_api_error(rid))?;
    Ok(Json(AliasListResponse {
        data: rows.into_iter().map(AliasRowView::from).collect(),
    }))
}

/// Creates an alias. Admin only, audited as `alias.create`.
#[utoipa::path(
    post,
    path = "/api/aliases",
    tag = "aliases",
    request_body = AliasInputBody,
    responses(
        (status = 201, description = "alias created", body = AliasRowView),
        (status = 400, description = "invalid_name or invalid_target", body = ErrorBody),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "forbidden or CSRF failure", body = ErrorBody),
        (status = 409, description = "alias_name_taken", body = ErrorBody)
    )
)]
pub async fn create(
    State(state): State<AppState>,
    RequireAdmin(admin): RequireAdmin,
    ip: ClientIp,
    headers: HeaderMap,
    body: Result<Json<AliasInputBody>, JsonRejection>,
) -> Result<(StatusCode, Json<AliasRowView>), ApiError> {
    let rid = error::request_id(&headers);
    let Json(input) = bad_body(body, "alias create", &rid)?;
    let actor = Actor {
        user_id: &admin.user_id,
        ip: &ip.0,
        audit: state.audit.as_ref(),
    };
    let row = aliases::create(
        &state.pool,
        &actor,
        &AliasInput {
            name: input.name,
            target: input.target,
            enabled: input.enabled,
        },
    )
    .await
    .map_err(|e| e.into_api_error(rid))?;
    Ok((StatusCode::CREATED, Json(AliasRowView::from(row))))
}

/// Applies a partial change to an alias. Admin only, audited as
/// `alias.update`.
#[utoipa::path(
    patch,
    path = "/api/aliases/{id}",
    tag = "aliases",
    params(("id" = String, Path, description = "alias id")),
    request_body = AliasPatchBody,
    responses(
        (status = 200, description = "alias updated", body = AliasRowView),
        (status = 400, description = "invalid_name or invalid_target", body = ErrorBody),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "forbidden or CSRF failure", body = ErrorBody),
        (status = 404, description = "no such alias", body = ErrorBody),
        (status = 409, description = "alias_name_taken", body = ErrorBody)
    )
)]
pub async fn update(
    State(state): State<AppState>,
    RequireAdmin(admin): RequireAdmin,
    ip: ClientIp,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Result<Json<AliasPatchBody>, JsonRejection>,
) -> Result<Json<AliasRowView>, ApiError> {
    let rid = error::request_id(&headers);
    let Json(patch) = bad_body(body, "alias update", &rid)?;
    let actor = Actor {
        user_id: &admin.user_id,
        ip: &ip.0,
        audit: state.audit.as_ref(),
    };
    let row = aliases::update(
        &state.pool,
        &actor,
        &id,
        &AliasPatch {
            name: patch.name,
            target: patch.target,
            enabled: patch.enabled,
        },
    )
    .await
    .map_err(|e| e.into_api_error(rid))?;
    Ok(Json(AliasRowView::from(row)))
}

/// Deletes an alias. Admin only, audited as `alias.delete`.
#[utoipa::path(
    delete,
    path = "/api/aliases/{id}",
    tag = "aliases",
    params(("id" = String, Path, description = "alias id")),
    responses(
        (status = 204, description = "alias deleted"),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "forbidden or CSRF failure", body = ErrorBody),
        (status = 404, description = "no such alias", body = ErrorBody)
    )
)]
pub async fn delete(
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
    aliases::delete(&state.pool, &actor, &id)
        .await
        .map_err(|e| e.into_api_error(rid))?;
    Ok(StatusCode::NO_CONTENT)
}
