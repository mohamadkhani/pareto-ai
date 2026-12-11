//! Model aliases (D78, D80): operator-chosen public names for a catalog model
//! or a `combo:<name>`.
//!
//! An enabled alias replaces the request's `model` before normal resolution on
//! both data-plane surfaces, so access and spend stay keyed to the target. A
//! global alias (`owner_subject IS NULL`) is managed by an administrator and
//! applies to everyone; a personal alias belongs to one subject and wins over
//! a global alias with the same name. A personal alias may reuse a callable id
//! or a global name (D80); a global alias still may not shadow a callable id.
//!
//! The module owns the table and its rules: case-insensitive uniqueness per
//! scope, `combo:` names rejected, and a target that must resolve to at least
//! one routable candidate at write time. A target that stops resolving is not
//! repaired here; resolution reports it to the caller, which answers the
//! explicit `404 model_not_found`.
//!
//! Mutations write exactly one `audit_log` row in their own transaction.

use sqlx::{SqliteConnection, SqlitePool};

use crate::catalog::{self, Actor};

/// The `combo:<name>` namespace shared with [`crate::combos`].
const COMBO_PREFIX: &str = "combo:";

/// The longest accepted alias name, in characters.
const NAME_MAX_CHARS: usize = 200;

/// The rows one subject may see: its own aliases plus the global ones. The
/// caller binds its subject to the `?` placeholder.
const OWNER_SCOPE: &str = "(owner_subject = ? OR owner_subject IS NULL)";

/// The stored alias row.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AliasRow {
    pub id: String,
    pub name: String,
    pub target: String,
    /// The owner's opaque subject id; `None` is a global alias.
    pub owner_subject: Option<String>,
    pub enabled: i64,
    pub created_at: String,
    pub updated_at: String,
}

/// One alias as the admin API returns it. `resolves` is computed at read time
/// against the request path's own candidate resolution.
#[derive(Debug, Clone)]
pub struct AliasView {
    pub id: String,
    pub name: String,
    pub target: String,
    /// `combo` when the target is a `combo:<name>`, else `model`.
    pub target_kind: &'static str,
    /// The owner's subject id; `None` is a global alias.
    pub owner: Option<String>,
    pub enabled: bool,
    pub resolves: bool,
    pub created_at: String,
    pub updated_at: String,
}

/// `POST /api/aliases` body. The owner is separate from the body: the host
/// decides it from the session and role.
#[derive(Debug, Clone)]
pub struct AliasInput {
    pub name: String,
    pub target: String,
    pub enabled: Option<bool>,
}

/// `PATCH /api/aliases/{id}` body; every field is optional. The owner never
/// changes here.
#[derive(Debug, Clone, Default)]
pub struct AliasPatch {
    pub name: Option<String>,
    pub target: Option<String>,
    pub enabled: Option<bool>,
}

/// Why an alias operation failed; maps to the uniform API shape at the
/// boundary. `AliasError::NameTaken` is `409 alias_name_taken`, the two
/// validation variants are `400`, `Forbidden` is `403`, and everything else is
/// a logged `500`.
#[derive(Debug, thiserror::Error)]
pub enum AliasError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("catalog error: {0}")]
    Catalog(#[from] crate::catalog::CatalogError),
    #[error("alias not found")]
    NotFound,
    #[error("{0}")]
    InvalidName(String),
    #[error("{0}")]
    InvalidTarget(String),
    #[error("{0}")]
    NameTaken(String),
    #[error("this alias belongs to another subject")]
    Forbidden,
    #[error("{0}")]
    Engine(String),
}

impl AliasError {
    /// Maps the domain error onto the uniform API error shape.
    pub fn into_api_error(self, rid: Option<String>) -> crate::error::ApiError {
        use crate::error::ApiError;
        match self {
            AliasError::NotFound => ApiError::not_found("alias").with_request_id(rid),
            AliasError::InvalidName(message) => {
                ApiError::custom(axum::http::StatusCode::BAD_REQUEST, "invalid_name", message)
                    .with_request_id(rid)
            }
            AliasError::InvalidTarget(message) => ApiError::custom(
                axum::http::StatusCode::BAD_REQUEST,
                "invalid_target",
                message,
            )
            .with_request_id(rid),
            AliasError::NameTaken(message) => ApiError::custom(
                axum::http::StatusCode::CONFLICT,
                "alias_name_taken",
                message,
            )
            .with_request_id(rid),
            AliasError::Forbidden => ApiError::forbidden().with_request_id(rid),
            other => ApiError::internal("model aliases", other).with_request_id(rid),
        }
    }
}

/// The kind label the admin API shows for a target.
pub fn target_kind(target: &str) -> &'static str {
    match target.trim().starts_with(COMBO_PREFIX) {
        true => "combo",
        false => "model",
    }
}

/// The target of the enabled alias named `requested` for `subject`
/// (case-insensitive), when one exists. A personal alias wins over a global
/// one; a disabled alias is treated as absent.
///
/// Failure mode: [`AliasError::Db`].
pub async fn resolve(
    pool: &SqlitePool,
    requested: &str,
    subject: &str,
) -> Result<Option<String>, AliasError> {
    let sql = format!(
        "SELECT target FROM model_aliases \
         WHERE name = ? COLLATE NOCASE AND enabled = 1 \
           AND {OWNER_SCOPE} \
         ORDER BY owner_subject IS NULL LIMIT 1"
    );
    let target = sqlx::query_scalar::<_, String>(&sql)
        .bind(requested)
        .bind(subject)
        .fetch_optional(pool)
        .await?;
    Ok(target)
}

/// Every alias `subject` can resolve: its own first, then the global ones,
/// ordered by name (NOCASE). Used by `GET /v1/models`.
///
/// Failure mode: [`AliasError::Db`].
pub async fn list_enabled_for(
    pool: &SqlitePool,
    subject: &str,
) -> Result<Vec<AliasRow>, AliasError> {
    let sql = format!(
        "SELECT id, name, target, owner_subject, enabled, created_at, updated_at \
         FROM model_aliases \
         WHERE enabled = 1 AND {OWNER_SCOPE} \
         ORDER BY owner_subject IS NULL, name COLLATE NOCASE"
    );
    let rows = sqlx::query_as::<_, AliasRow>(&sql)
        .bind(subject)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

/// Every alias the caller may see: all of them for an administrator
/// (`scope = None`), otherwise the subject's own aliases plus the globals.
///
/// Failure mode: [`AliasError::Db`], [`AliasError::Engine`] when a target
/// check fails.
pub async fn list(pool: &SqlitePool, scope: Option<&str>) -> Result<Vec<AliasView>, AliasError> {
    let rows = match scope {
        None => {
            sqlx::query_as::<_, AliasRow>(
                "SELECT id, name, target, owner_subject, enabled, created_at, updated_at \
                 FROM model_aliases ORDER BY owner_subject IS NULL, name COLLATE NOCASE",
            )
            .fetch_all(pool)
            .await?
        }
        Some(subject) => {
            let sql = format!(
                "SELECT id, name, target, owner_subject, enabled, created_at, updated_at \
                 FROM model_aliases \
                 WHERE {OWNER_SCOPE} \
                 ORDER BY owner_subject IS NULL, name COLLATE NOCASE"
            );
            sqlx::query_as::<_, AliasRow>(&sql)
                .bind(subject)
                .fetch_all(pool)
                .await?
        }
    };
    let mut views = Vec::with_capacity(rows.len());
    for row in rows {
        let resolves = target_resolves(pool, &row.target).await?;
        views.push(view(row, resolves));
    }
    Ok(views)
}

/// One alias row by id, without computing `resolves`. The caller decides what
/// to do with the owner scope.
///
/// Failure mode: [`AliasError::Db`].
pub async fn find(pool: &SqlitePool, id: &str) -> Result<Option<AliasRow>, AliasError> {
    let row = sqlx::query_as::<_, AliasRow>(
        "SELECT id, name, target, owner_subject, enabled, created_at, updated_at \
         FROM model_aliases WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Creates a global or personal alias after validating its name and target.
/// A global name may not shadow a callable id; a personal name may (D80).
/// Audited as `alias.create`.
///
/// Failure mode: [`AliasError::InvalidName`], [`AliasError::InvalidTarget`],
/// [`AliasError::NameTaken`], [`AliasError::Db`], [`AliasError::Catalog`],
/// [`AliasError::Engine`].
pub async fn create(
    pool: &SqlitePool,
    actor: &Actor<'_>,
    input: &AliasInput,
    owner: Option<&str>,
) -> Result<AliasView, AliasError> {
    let name = validate_name(&input.name)?;
    let target = validate_target(pool, &input.target).await?;
    let mut tx = pool.begin().await?;
    if owner.is_none() {
        reject_global_shadowing(&mut tx, &name, None).await?;
    }
    let id = crate::ulid::new_id();
    let now = catalog::now_ts();
    sqlx::query(
        "INSERT INTO model_aliases (id, name, target, owner_subject, enabled, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&name)
    .bind(&target)
    .bind(owner)
    .bind(i64::from(input.enabled.unwrap_or(true)))
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await
    .map_err(unique_as_taken(&name))?;
    catalog::audit(
        &mut tx,
        actor,
        "alias.create",
        "alias",
        &id,
        &serde_json::json!({ "name": name, "target": target, "owner": owner }),
    )
    .await?;
    tx.commit().await?;
    Ok(AliasView {
        id,
        name,
        target_kind: target_kind(&target),
        target,
        owner: owner.map(str::to_owned),
        enabled: input.enabled.unwrap_or(true),
        resolves: true,
        created_at: now.clone(),
        updated_at: now,
    })
}

/// Applies a partial change to one alias, re-validating the name and the
/// patched target. Audited as `alias.update`.
///
/// Failure mode: [`AliasError::NotFound`], [`AliasError::Forbidden`] when the
/// scope does not own the row, plus every [`create`] failure mode.
pub async fn update(
    pool: &SqlitePool,
    actor: &Actor<'_>,
    id: &str,
    patch: &AliasPatch,
    scope: Option<&str>,
) -> Result<AliasView, AliasError> {
    let mut tx = pool.begin().await?;
    let existing: Option<AliasRow> = sqlx::query_as::<_, AliasRow>(
        "SELECT id, name, target, owner_subject, enabled, created_at, updated_at \
         FROM model_aliases WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(existing) = existing else {
        return Err(AliasError::NotFound);
    };
    if scope.is_some_and(|subject| existing.owner_subject.as_deref() != Some(subject)) {
        return Err(AliasError::Forbidden);
    }

    let name = match &patch.name {
        Some(name) => validate_name(name)?,
        None => existing.name.clone(),
    };
    let target = match &patch.target {
        Some(target) => validate_target(pool, target).await?,
        None => existing.target.clone(),
    };
    if existing.owner_subject.is_none() && (patch.name.is_some() || patch.target.is_some()) {
        reject_global_shadowing(&mut tx, &name, Some(id)).await?;
    }
    let enabled = patch.enabled.unwrap_or(existing.enabled == 1);
    let now = catalog::now_ts();
    sqlx::query(
        "UPDATE model_aliases SET name = ?, target = ?, enabled = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&name)
    .bind(&target)
    .bind(i64::from(enabled))
    .bind(&now)
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(unique_as_taken(&name))?;
    catalog::audit(
        &mut tx,
        actor,
        "alias.update",
        "alias",
        id,
        &serde_json::json!({
            "name": name,
            "target": target,
            "enabled": enabled,
            "owner": existing.owner_subject,
        }),
    )
    .await?;
    tx.commit().await?;

    let resolves = target_resolves(pool, &target).await?;
    Ok(AliasView {
        id: id.to_string(),
        name,
        target_kind: target_kind(&target),
        target,
        owner: existing.owner_subject,
        enabled,
        resolves,
        created_at: existing.created_at,
        updated_at: now,
    })
}

/// Deletes one alias. Audited as `alias.delete`.
///
/// Failure mode: [`AliasError::NotFound`], [`AliasError::Forbidden`] when the
/// scope does not own the row, [`AliasError::Db`], [`AliasError::Catalog`].
pub async fn delete(
    pool: &SqlitePool,
    actor: &Actor<'_>,
    id: &str,
    scope: Option<&str>,
) -> Result<(), AliasError> {
    let mut tx = pool.begin().await?;
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT name, owner_subject FROM model_aliases WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((name, owner_subject)) = row else {
        return Err(AliasError::NotFound);
    };
    if scope.is_some_and(|subject| owner_subject.as_deref() != Some(subject)) {
        return Err(AliasError::Forbidden);
    }
    sqlx::query("DELETE FROM model_aliases WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    catalog::audit(
        &mut tx,
        actor,
        "alias.delete",
        "alias",
        id,
        &serde_json::json!({ "name": name, "owner": owner_subject }),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Whether `target` currently resolves to at least one routable candidate (a
/// model id, upstream id, canonical name, or `combo:<name>`). This is the same
/// resolution the request path runs before access filtering.
///
/// Failure mode: [`AliasError::Db`], [`AliasError::Engine`].
pub async fn target_resolves(pool: &SqlitePool, target: &str) -> Result<bool, AliasError> {
    crate::chat::target_resolves(pool, target)
        .await
        .map_err(|_| AliasError::Engine(format!("resolving target {target:?} failed")))
}

/// Trims and validates an alias name; rejects the `combo:` namespace and
/// empty or oversized names.
fn validate_name(raw: &str) -> Result<String, AliasError> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(AliasError::InvalidName(
            "the alias name must not be empty".to_string(),
        ));
    }
    if name.chars().count() > NAME_MAX_CHARS {
        return Err(AliasError::InvalidName(format!(
            "the alias name must be at most {NAME_MAX_CHARS} characters"
        )));
    }
    if name.to_ascii_lowercase().starts_with(COMBO_PREFIX) {
        return Err(AliasError::InvalidName(
            "an alias name may not begin with \"combo:\"".to_string(),
        ));
    }
    Ok(name.to_string())
}

/// Trims the target, rejects a malformed `combo:` target, and requires it to
/// resolve to at least one routable candidate right now.
async fn validate_target(pool: &SqlitePool, raw: &str) -> Result<String, AliasError> {
    let target = raw.trim();
    if target.is_empty() {
        return Err(AliasError::InvalidTarget(
            "the target must not be empty".to_string(),
        ));
    }
    if let Some(name) = target.strip_prefix(COMBO_PREFIX)
        && name.trim().is_empty()
    {
        return Err(AliasError::InvalidTarget(
            "a combo target must name a combo".to_string(),
        ));
    }
    if !target_resolves(pool, target).await? {
        return Err(AliasError::InvalidTarget(format!(
            "target {target:?} does not resolve to a routable model or combo"
        )));
    }
    Ok(target.to_string())
}

/// Rejects a **global** name that is already a callable id or another global
/// alias. Personal aliases may shadow anything (D80) and skip this check. Runs
/// in the mutation's transaction so a concurrent create cannot pass both
/// checks.
async fn reject_global_shadowing(
    conn: &mut SqliteConnection,
    name: &str,
    except_id: Option<&str>,
) -> Result<(), AliasError> {
    let upstream: Option<String> = sqlx::query_scalar(
        "SELECT upstream_model_id FROM offerings WHERE upstream_model_id = ? LIMIT 1",
    )
    .bind(name)
    .fetch_optional(&mut *conn)
    .await?;
    if upstream.is_some() {
        return Err(shadow_taken(name, "an upstream model id"));
    }
    let model: Option<String> = sqlx::query_scalar(
        "SELECT id FROM models WHERE id = ? OR canonical_name = ? COLLATE NOCASE LIMIT 1",
    )
    .bind(name)
    .bind(name)
    .fetch_optional(&mut *conn)
    .await?;
    if model.is_some() {
        return Err(shadow_taken(name, "a model id or canonical name"));
    }
    // A combo is callable as `combo:<name>`, and `validate_name` already
    // rejects that prefix, so no combo row can be shadowed here.
    let alias: Option<String> = sqlx::query_scalar(
        "SELECT name FROM model_aliases \
         WHERE name = ? COLLATE NOCASE AND owner_subject IS NULL AND id != ? LIMIT 1",
    )
    .bind(name)
    .bind(except_id.unwrap_or(""))
    .fetch_optional(&mut *conn)
    .await?;
    if alias.is_some() {
        return Err(shadow_taken(name, "another global alias"));
    }
    Ok(())
}

/// The `409 alias_name_taken` failure used by every shadowing check.
fn shadow_taken(name: &str, what: &str) -> AliasError {
    AliasError::NameTaken(format!("the name {name:?} is already in use by {what}"))
}

/// Turns the unique-index race into the same `409` the explicit check uses.
fn unique_as_taken(name: &str) -> impl FnOnce(sqlx::Error) -> AliasError + '_ {
    move |error| match &error {
        sqlx::Error::Database(db) if db.is_unique_violation() => {
            shadow_taken(name, "another alias")
        }
        _ => AliasError::Db(error),
    }
}

/// Builds the admin view for one row.
fn view(row: AliasRow, resolves: bool) -> AliasView {
    AliasView {
        target_kind: target_kind(&row.target),
        id: row.id,
        name: row.name,
        target: row.target,
        owner: row.owner_subject,
        enabled: row.enabled == 1,
        resolves,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combo_targets_are_labelled_combo_and_the_rest_model() {
        assert_eq!(target_kind("combo:fast"), "combo");
        assert_eq!(target_kind(" combo:fast "), "combo");
        assert_eq!(target_kind("claude-sonnet-4-5"), "model");
        assert_eq!(target_kind("upstream/id"), "model");
    }

    #[test]
    fn alias_names_cannot_use_the_combo_namespace() {
        assert!(matches!(
            validate_name("combo:fast"),
            Err(AliasError::InvalidName(_))
        ));
        assert!(matches!(
            validate_name("   "),
            Err(AliasError::InvalidName(_))
        ));
        let long = "a".repeat(NAME_MAX_CHARS + 1);
        assert!(matches!(
            validate_name(&long),
            Err(AliasError::InvalidName(_))
        ));
        assert_eq!(
            validate_name("  claude-sonnet-4-5  ").expect("valid"),
            "claude-sonnet-4-5"
        );
    }
}
