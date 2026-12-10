//! Model aliases (D78, D80): `GET/POST/PATCH/DELETE /api/aliases`.
//!
//! Any authenticated session may read: an administrator sees every alias, a
//! user sees their own aliases plus the global ones. A user creates and edits
//! only their own aliases; an administrator creates globals or an alias for a
//! chosen user. The `/api` CSRF guard covers the mutations, and every mutation
//! writes one `audit_log` row inside its transaction (`alias.create`,
//! `alias.update`, `alias.delete`). The business rules live in
//! [`pareto_core::aliases`]; the handlers only resolve the owner, check the
//! owner's access, and map.

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use serde::Deserialize;
use utoipa::ToSchema;

use crate::AppState;
use crate::auth::{AuthUser, ClientIp, Role};
use crate::routes::bad_body;
use pareto_core::aliases::{self, AliasInput, AliasPatch};
use pareto_core::catalog::Actor;
use pareto_core::error::{self, ApiError, ErrorBody};

pub use pareto_admin_types::{AliasListResponse, AliasRowView};

/// `POST /api/aliases` body.
#[derive(Debug, Deserialize, ToSchema)]
pub struct AliasInputBody {
    /// The public name. Unique case-insensitively within its scope; a personal
    /// alias may reuse a callable id or a global name.
    pub name: String,
    /// A model id, upstream model id, canonical name, or `combo:<name>`.
    pub target: String,
    /// Defaults to enabled.
    pub enabled: Option<bool>,
    /// Administrator only: `null`/absent creates a global alias; a user id
    /// creates a personal alias for that account. A non-admin session always
    /// creates an alias for itself.
    pub owner_user_id: Option<String>,
}

/// `PATCH /api/aliases/{id}` body; every field is optional. The owner never
/// changes here.
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct AliasPatchBody {
    pub name: Option<String>,
    pub target: Option<String>,
    pub enabled: Option<bool>,
}

/// Lists the aliases visible to the caller, ordered with personal aliases
/// first and each group by name (NOCASE).
#[utoipa::path(
    get,
    path = "/api/aliases",
    tag = "aliases",
    responses(
        (status = 200, description = "the aliases visible to the caller, with their owner and editability", body = AliasListResponse),
        (status = 401, description = "not authenticated", body = ErrorBody)
    )
)]
pub async fn list(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
) -> Result<Json<AliasListResponse>, ApiError> {
    let rid = error::request_id(&headers);
    let scope = (!user.role.is_admin()).then_some(user.user_id.as_str());
    let rows = aliases::list(&state.pool, scope)
        .await
        .map_err(|e| e.into_api_error(rid))?;
    // The administrator's table shows the owner; one map covers every row.
    let emails: std::collections::HashMap<String, String> = if user.role.is_admin() {
        crate::users::list_users(&state.pool)
            .await
            .map_err(|e| e.into_api_error(error::request_id(&headers)))?
            .into_iter()
            .map(|row| (row.id, row.email))
            .collect()
    } else {
        std::collections::HashMap::new()
    };
    let data = rows
        .into_iter()
        .map(|view| {
            let owner_email = view.owner.as_ref().and_then(|id| {
                if user.role.is_admin() {
                    emails.get(id).cloned()
                } else {
                    Some(user.email.clone())
                }
            });
            row_view(view, &user, owner_email)
        })
        .collect();
    Ok(Json(AliasListResponse { data }))
}

/// Creates an alias, audited as `alias.create`.
#[utoipa::path(
    post,
    path = "/api/aliases",
    tag = "aliases",
    request_body = AliasInputBody,
    responses(
        (status = 201, description = "alias created", body = AliasRowView),
        (status = 400, description = "invalid_name, invalid_target, or the target is not visible to the owner", body = ErrorBody),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "forbidden or CSRF failure", body = ErrorBody),
        (status = 404, description = "the owner account does not exist", body = ErrorBody),
        (status = 409, description = "alias_name_taken", body = ErrorBody)
    )
)]
pub async fn create(
    State(state): State<AppState>,
    user: AuthUser,
    ip: ClientIp,
    headers: HeaderMap,
    body: Result<Json<AliasInputBody>, JsonRejection>,
) -> Result<(StatusCode, Json<AliasRowView>), ApiError> {
    let rid = error::request_id(&headers);
    let Json(input) = bad_body(body, "alias create", &rid)?;
    let (owner, owner_role, owner_id, owner_email) =
        resolve_owner(&state, &user, input.owner_user_id.as_deref(), rid.clone()).await?;
    ensure_owner_can_use(&state, &owner_id, owner_role, &input.target, rid.clone()).await?;
    let actor = Actor {
        user_id: &user.user_id,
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
        owner.as_deref(),
    )
    .await
    .map_err(|e| e.into_api_error(rid))?;
    Ok((
        StatusCode::CREATED,
        Json(row_view(row, &user, owner_email.clone())),
    ))
}

/// Applies a partial change to an alias. Audited as `alias.update`.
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
        (status = 403, description = "forbidden, another subject's alias, or CSRF failure", body = ErrorBody),
        (status = 404, description = "no such alias", body = ErrorBody),
        (status = 409, description = "alias_name_taken", body = ErrorBody)
    )
)]
pub async fn update(
    State(state): State<AppState>,
    user: AuthUser,
    ip: ClientIp,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Result<Json<AliasPatchBody>, JsonRejection>,
) -> Result<Json<AliasRowView>, ApiError> {
    let rid = error::request_id(&headers);
    let Json(patch) = bad_body(body, "alias update", &rid)?;
    let scope = (!user.role.is_admin()).then_some(user.user_id.as_str());

    let existing = aliases::find(&state.pool, &id)
        .await
        .map_err(|e| e.into_api_error(rid.clone()))?
        .ok_or_else(|| ApiError::not_found("alias").with_request_id(rid.clone()))?;
    if scope.is_some_and(|subject| existing.owner_subject.as_deref() != Some(subject)) {
        return Err(ApiError::forbidden().with_request_id(rid));
    }
    if let (Some(target), Some(owner_id)) =
        (patch.target.as_deref(), existing.owner_subject.as_deref())
    {
        let owner_role = owner_role(&state, &user, owner_id, rid.clone()).await?;
        ensure_owner_can_use(&state, owner_id, owner_role, target, rid.clone()).await?;
    }

    let actor = Actor {
        user_id: &user.user_id,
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
        scope,
    )
    .await
    .map_err(|e| e.into_api_error(rid))?;
    let owner_email = match row.owner.as_deref() {
        Some(owner) if owner == user.user_id => Some(user.email.clone()),
        Some(owner) => crate::users::get_user(&state.pool, owner)
            .await
            .ok()
            .map(|row| row.email),
        None => None,
    };
    Ok(Json(row_view(row, &user, owner_email)))
}

/// Deletes an alias. Audited as `alias.delete`.
#[utoipa::path(
    delete,
    path = "/api/aliases/{id}",
    tag = "aliases",
    params(("id" = String, Path, description = "alias id")),
    responses(
        (status = 204, description = "alias deleted"),
        (status = 401, description = "not authenticated", body = ErrorBody),
        (status = 403, description = "forbidden, another subject's alias, or CSRF failure", body = ErrorBody),
        (status = 404, description = "no such alias", body = ErrorBody)
    )
)]
pub async fn delete(
    State(state): State<AppState>,
    user: AuthUser,
    ip: ClientIp,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    let rid = error::request_id(&headers);
    let scope = (!user.role.is_admin()).then_some(user.user_id.as_str());
    let actor = Actor {
        user_id: &user.user_id,
        ip: &ip.0,
        audit: state.audit.as_ref(),
    };
    aliases::delete(&state.pool, &actor, &id, scope)
        .await
        .map_err(|e| e.into_api_error(rid))?;
    Ok(StatusCode::NO_CONTENT)
}

/// The row shape for this caller: an administrator edits every row; a user
/// edits only a personal alias.
fn row_view(
    view: aliases::AliasView,
    user: &AuthUser,
    owner_email: Option<String>,
) -> AliasRowView {
    let editable = user.role.is_admin() || view.owner.as_deref() == Some(user.user_id.as_str());
    AliasRowView::from(view)
        .with_editable(editable)
        .with_owner_email(owner_email)
}

/// Resolves who owns the alias being created: `None` is a global alias.
async fn resolve_owner(
    state: &AppState,
    caller: &AuthUser,
    requested: Option<&str>,
    rid: Option<String>,
) -> Result<(Option<String>, Role, String, Option<String>), ApiError> {
    if !caller.role.is_admin() {
        if requested.is_some_and(|id| id != caller.user_id) {
            return Err(ApiError::forbidden().with_request_id(rid));
        }
        return Ok((
            Some(caller.user_id.clone()),
            caller.role,
            caller.user_id.clone(),
            Some(caller.email.clone()),
        ));
    }
    match requested {
        None => Ok((None, caller.role, caller.user_id.clone(), None)),
        Some(id) => {
            let owner = crate::users::get_user(&state.pool, id)
                .await
                .map_err(|e| e.into_api_error(rid.clone()))?;
            if !owner.is_active {
                return Err(
                    ApiError::bad_request("the alias owner is inactive").with_request_id(rid)
                );
            }
            let role = Role::parse(&owner.role)
                .ok_or_else(|| ApiError::internal("parsing the owner role", &owner.role))?;
            Ok((Some(owner.id), role, id.to_string(), Some(owner.email)))
        }
    }
}

/// The role of an existing alias's owner, for the access check on an update.
async fn owner_role(
    state: &AppState,
    caller: &AuthUser,
    owner_id: &str,
    rid: Option<String>,
) -> Result<Role, ApiError> {
    if owner_id == caller.user_id {
        return Ok(caller.role);
    }
    let owner = crate::users::get_user(&state.pool, owner_id)
        .await
        .map_err(|e| e.into_api_error(rid))?;
    Role::parse(&owner.role)
        .ok_or_else(|| ApiError::internal("parsing the owner role", &owner.role))
}

/// A personal alias may only point at a target its owner can reach. An
/// administrator's own aliases see the whole catalog; a user's see their
/// grants, exactly as the request path would.
async fn ensure_owner_can_use(
    state: &AppState,
    subject: &str,
    role: Role,
    target: &str,
    rid: Option<String>,
) -> Result<(), ApiError> {
    let grants = crate::access::Grants::load(&state.pool, subject, None)
        .await
        .map_err(|e| {
            ApiError::internal("loading the owner's grants", e).with_request_id(rid.clone())
        })?;
    let candidates =
        crate::access::available_candidates_with_grants(state, role, subject, None, &grants)
            .await
            .map_err(|_| {
                ApiError::internal("checking the owner's access", "candidate resolution failed")
                    .with_request_id(rid.clone())
            })?;
    let visible = match target.strip_prefix(pareto_core::combos::NAMESPACE) {
        Some(name) => match pareto_core::combos::load_by_name(&state.pool, name).await {
            Ok(Some(combo)) if combo.enabled => {
                pareto_core::chat::combo_effective_members(&state.engine, &combo)
                    .await
                    .unwrap_or_default()
                    .iter()
                    .any(|member| {
                        candidates
                            .iter()
                            .any(|candidate| candidate.offering_id == member.offering_id)
                    })
            }
            _ => false,
        },
        None => candidates.iter().any(|candidate| {
            candidate.upstream_model_id == target
                || candidate.model_id == target
                || candidate.canonical_name.eq_ignore_ascii_case(target)
        }),
    };
    if !visible {
        return Err(ApiError::custom(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            "the target is not visible to the alias owner",
        )
        .with_request_id(rid));
    }
    Ok(())
}
