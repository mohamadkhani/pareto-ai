//! Access control (M4, decision D9): the `grants` matrix and its evaluation.
//!
//! A grant binds one subject (`user` or `api_key`) to one rule:
//!
//! * `model` — one model id, or `*` for "all models" (a default that also
//!   covers models added later);
//! * `credential` — one credential id, or `*` for "all credentials";
//! * `offering` — one offering (kept for the backend path that still exposes
//!   it);
//! * `pair` — one `(model, credential)` cell, encoded as
//!   `<model_id>\u{1f}<credential_id>`.
//!
//! The verdict for one subject and one candidate is:
//!
//! 1. any `deny` rule that applies wins;
//! 2. else the model axis must allow (specific row, else `*`, else no) and the
//!    credential axis must allow (specific row, else `*`, else no);
//! 3. a `pair` allow grants that cell even when the axes do not both allow;
//! 4. an `offering` allow still grants its offering (backward compatibility);
//! 5. else the subject's role default: **allow for `admin`, deny for `user`**.
//!
//! The effective verdict: the owner's verdict always applies. A key with no
//! grant rows of its own inherits the owner's verdict (D59), so granting the
//! account covers every key it creates. A key with at least one row is an
//! explicit scope and intersects with the owner: it can narrow the account but
//! never widen it, and a `deny` row on either subject still wins.
//!
//! Every mutation writes its `audit_log` row in the same transaction
//! (`grant.create` / `grant.delete`).

use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqlitePool};
use utoipa::ToSchema;

use crate::auth::Role;
use pareto_core::catalog::{self, Actor};

/// Separator inside a `pair` row's `resource_id`.
/// A unit separator never appears in a ULID, so the split is unambiguous.
pub(crate) const PAIR_SEPARATOR: char = '\u{1f}';

/// One grant as the API returns it.
#[derive(Debug, Clone, Serialize, FromRow, ToSchema)]
pub struct GrantView {
    pub id: String,
    /// `user` or `api_key`.
    pub subject_type: String,
    pub subject_id: String,
    /// `model`, `offering`, `credential`, or `pair`.
    pub resource_type: String,
    /// A model id, a credential id, an offering id, a `pair` key, or `*`.
    pub resource_id: String,
    /// `allow` or `deny`.
    pub mode: String,
    pub created_by: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct GrantInput {
    /// `user` or `api_key`.
    pub subject_type: String,
    pub subject_id: String,
    /// `model`, `offering`, `credential`, or `pair`.
    pub resource_type: String,
    /// A model id, a credential id, an offering id, a `pair` key, or `*`.
    pub resource_id: String,
    /// `allow` or `deny`.
    pub mode: String,
}

#[derive(Debug, thiserror::Error)]
pub enum AccessError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("audit write failed: {0}")]
    Audit(#[from] catalog::CatalogError),
    #[error("{0}")]
    Invalid(String),
    #[error("{0} not found")]
    NotFound(&'static str),
    #[error("a grant for this subject and resource already exists")]
    Conflict,
}

impl AccessError {
    /// Maps the domain error onto the uniform API error shape.
    pub fn into_api_error(self, rid: Option<String>) -> pareto_core::error::ApiError {
        use pareto_core::error::ApiError;
        match self {
            AccessError::Invalid(message) => ApiError::bad_request(message).with_request_id(rid),
            AccessError::NotFound(what) => ApiError::not_found(what).with_request_id(rid),
            AccessError::Conflict => {
                ApiError::conflict("a grant for this subject and resource already exists")
                    .with_request_id(rid)
            }
            other => ApiError::internal("grants", other).with_request_id(rid),
        }
    }
}

/// Lists grants, optionally filtered by subject.
pub async fn list_grants(
    pool: &SqlitePool,
    subject_type: Option<&str>,
    subject_id: Option<&str>,
) -> Result<Vec<GrantView>, AccessError> {
    Ok(sqlx::query_as::<_, GrantView>(
        "SELECT id, subject_type, subject_id, resource_type, resource_id, mode, created_by, created_at \
         FROM grants \
         WHERE (?1 IS NULL OR subject_type = ?1) \
           AND (?2 IS NULL OR subject_id = ?2) \
         ORDER BY created_at, id",
    )
    .bind(subject_type)
    .bind(subject_id)
    .fetch_all(pool)
    .await?)
}

/// Creates one grant, audited as `grant.create`.
///
/// Failure mode: [`AccessError::Invalid`] for unknown enum values,
/// [`AccessError::NotFound`] for an unknown subject or resource,
/// [`AccessError::Conflict`] when the (subject, resource) pair already has a
/// grant (update it by deleting and re-creating).
pub async fn create_grant(
    pool: &SqlitePool,
    actor: &Actor<'_>,
    input: &GrantInput,
) -> Result<GrantView, AccessError> {
    let subject_type = match input.subject_type.as_str() {
        "user" | "api_key" => input.subject_type.clone(),
        _ => {
            return Err(AccessError::Invalid(
                "subject_type must be `user` or `api_key`".to_string(),
            ));
        }
    };
    let resource_type = match input.resource_type.as_str() {
        "model" | "offering" | "credential" | "pair" => input.resource_type.clone(),
        _ => {
            return Err(AccessError::Invalid(
                "resource_type must be `model`, `offering`, `credential`, or `pair`".to_string(),
            ));
        }
    };
    let mode = match input.mode.as_str() {
        "allow" | "deny" => input.mode.clone(),
        _ => {
            return Err(AccessError::Invalid(
                "mode must be `allow` or `deny`".to_string(),
            ));
        }
    };

    let now = catalog::now_ts();
    let id = pareto_core::ulid::new_id();
    let mut tx = pool.begin().await?;

    // Write-first (review m3): the INSERT is the transaction's first
    // statement so it takes SQLite's write lock up front; the existence
    // checks run after it and roll the insert back when they fail.
    let result = sqlx::query(
        "INSERT INTO grants (id, subject_type, subject_id, resource_type, resource_id, mode, \
                             created_by, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&subject_type)
    .bind(&input.subject_id)
    .bind(&resource_type)
    .bind(&input.resource_id)
    .bind(&mode)
    .bind(actor.user_id)
    .bind(&now)
    .execute(&mut *tx)
    .await;
    if let Err(sqlx::Error::Database(ref db)) = result
        && db.is_unique_violation()
    {
        return Err(AccessError::Conflict);
    }
    result?;

    let subject_table = match subject_type.as_str() {
        "user" => "users",
        _ => "api_keys",
    };
    let subject: Option<i64> =
        sqlx::query_scalar(&format!("SELECT 1 FROM {subject_table} WHERE id = ?"))
            .bind(&input.subject_id)
            .fetch_optional(&mut *tx)
            .await?;
    if subject.is_none() {
        return Err(AccessError::NotFound("subject"));
    }
    let resource_exists = match resource_type.as_str() {
        "model" | "credential" => {
            if input.resource_id == "*" {
                // The axis default ("all models" / "all credentials"); there is
                // no catalog row to validate.
                true
            } else {
                let table = if resource_type == "model" {
                    "models"
                } else {
                    "provider_credentials"
                };
                sqlx::query_scalar::<_, i64>(&format!("SELECT 1 FROM {table} WHERE id = ?"))
                    .bind(&input.resource_id)
                    .fetch_optional(&mut *tx)
                    .await?
                    .is_some()
            }
        }
        "offering" => sqlx::query_scalar::<_, i64>("SELECT 1 FROM offerings WHERE id = ?")
            .bind(&input.resource_id)
            .fetch_optional(&mut *tx)
            .await?
            .is_some(),
        "pair" => {
            let Some((model_id, credential_id)) = input.resource_id.split_once(PAIR_SEPARATOR)
            else {
                return Err(AccessError::Invalid(
                    "pair resource_id must be `<model_id>` + U+001F + `<credential_id>`"
                        .to_string(),
                ));
            };
            let model: Option<i64> = sqlx::query_scalar("SELECT 1 FROM models WHERE id = ?")
                .bind(model_id)
                .fetch_optional(&mut *tx)
                .await?;
            let credential: Option<i64> =
                sqlx::query_scalar("SELECT 1 FROM provider_credentials WHERE id = ?")
                    .bind(credential_id)
                    .fetch_optional(&mut *tx)
                    .await?;
            model.is_some() && credential.is_some()
        }
        _ => false,
    };
    if !resource_exists {
        return Err(AccessError::NotFound("resource"));
    }

    let detail = serde_json::json!({
        "subject_type": subject_type,
        "subject_id": input.subject_id,
        "resource_type": resource_type,
        "resource_id": input.resource_id,
        "mode": mode,
    });
    catalog::audit(&mut tx, actor, "grant.create", "grant", &id, &detail).await?;
    tx.commit().await?;

    let row = sqlx::query_as::<_, GrantView>(
        "SELECT id, subject_type, subject_id, resource_type, resource_id, mode, created_by, created_at \
         FROM grants WHERE id = ?",
    )
    .bind(&id)
    .fetch_one(pool)
    .await?;
    Ok(row)
}

/// Deletes one grant, audited as `grant.delete`. Returns whether it existed.
/// Write-first (review m3): the `DELETE ... RETURNING` is both the mutation
/// and the existence check.
pub async fn delete_grant(
    pool: &SqlitePool,
    actor: &Actor<'_>,
    grant_id: &str,
) -> Result<bool, AccessError> {
    let mut tx = pool.begin().await?;
    let existing: Option<GrantView> = sqlx::query_as::<_, GrantView>(
        "DELETE FROM grants WHERE id = ? \
         RETURNING id, subject_type, subject_id, resource_type, resource_id, mode, created_by, \
                   created_at",
    )
    .bind(grant_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(existing) = existing else {
        return Ok(false);
    };
    let detail = serde_json::json!({
        "subject_type": existing.subject_type,
        "subject_id": existing.subject_id,
        "resource_type": existing.resource_type,
        "resource_id": existing.resource_id,
        "mode": existing.mode,
    });
    catalog::audit(&mut tx, actor, "grant.delete", "grant", grant_id, &detail).await?;
    tx.commit().await?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Evaluation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, sqlx::FromRow)]
struct GrantRow {
    subject_type: String,
    subject_id: String,
    resource_type: String,
    resource_id: String,
    mode: String,
}

/// Which resource a grant verdict matched. `RoleDefault` means no row matched
/// and the role decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VerdictSource {
    Model,
    Offering,
    Credential,
    Pair,
    RoleDefault,
}

/// Whether a `pair` row's id is exactly this model and credential.
fn pair_matches(resource_id: &str, model_id: &str, credential_id: &str) -> bool {
    resource_id
        .split_once(PAIR_SEPARATOR)
        .is_some_and(|(model, credential)| model == model_id && credential == credential_id)
}

/// The specific-row-first default: an explicit row decides the axis, otherwise
/// the `*` master does, otherwise the axis does not allow.
fn axis_allows(item: Option<&GrantRow>, master: Option<&GrantRow>) -> bool {
    match item {
        Some(row) => row.mode == "allow",
        None => master.is_some_and(|row| row.mode == "allow"),
    }
}

/// One subject's verdict over a candidate's resources, with the deciding
/// source so an admin view can explain it without re-deriving the rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Verdict {
    pub allowed: bool,
    pub source: VerdictSource,
}

/// The grants of the user and (when present) the key, loaded once per
/// request and evaluated in memory.
#[derive(Debug, Clone, Default)]
pub struct Grants {
    rows: Vec<GrantRow>,
}

impl Grants {
    /// Loads every grant of `user_id` and of `api_key_id` (when given).
    /// Failure mode: [`sqlx::Error`].
    pub async fn load(
        pool: &SqlitePool,
        user_id: &str,
        api_key_id: Option<&str>,
    ) -> Result<Self, sqlx::Error> {
        let rows = sqlx::query_as::<_, GrantRow>(
            "SELECT subject_type, subject_id, resource_type, resource_id, mode \
             FROM grants \
             WHERE (subject_type = 'user' AND subject_id = ?1) \
                OR (?2 IS NOT NULL AND subject_type = 'api_key' AND subject_id = ?2)",
        )
        .bind(user_id)
        .bind(api_key_id)
        .fetch_all(pool)
        .await?;
        Ok(Self { rows })
    }

    /// Whether the caller may use one candidate.
    ///
    /// A key with no grants of its own inherits its owner's verdict (D59): the
    /// owner is the principal, so every key the account creates works without a
    /// separate grant set. A key with at least one grant is an explicit scope
    /// and still intersects with the owner's verdict — a key may narrow the
    /// owner's access but never widen it.
    ///
    /// `credential_id` is `None` when the candidate has no credential (the
    /// credential and pair axes are then not evaluated; model and offering
    /// rules still apply).
    pub fn allows(
        &self,
        role: Role,
        user_id: &str,
        api_key_id: Option<&str>,
        model_id: &str,
        offering_id: &str,
        credential_id: Option<&str>,
    ) -> bool {
        let user_ok = self
            .subject_decision("user", user_id, role, model_id, offering_id, credential_id)
            .allowed;
        let key_ok = match api_key_id {
            Some(key_id) if !self.subject_has_rows("api_key", key_id) => true,
            Some(key_id) => {
                self.subject_decision(
                    "api_key",
                    key_id,
                    role,
                    model_id,
                    offering_id,
                    credential_id,
                )
                .allowed
            }
            None => true,
        };
        user_ok && key_ok
    }

    /// The **account-level** verdict for one candidate.
    /// API-key grants are deliberately not consulted: the access map answers
    /// "what can this account reach", the same question [`Self::allows`]
    /// answers with `api_key_id = None`.
    pub(crate) fn account_verdict(
        &self,
        role: Role,
        user_id: &str,
        model_id: &str,
        offering_id: &str,
        credential_id: Option<&str>,
    ) -> Verdict {
        self.subject_decision("user", user_id, role, model_id, offering_id, credential_id)
    }

    /// Whether the caller may use a candidate through **at least one** of the
    /// credentials the router could pick. A candidate with no credential is
    /// judged on its model and offering alone, exactly as the request path
    /// does. This is the listing's one access question; it never widens what
    /// [`Self::allows`] decides because it only iterates the same calls.
    pub fn allows_with_credentials(
        &self,
        role: Role,
        user_id: &str,
        api_key_id: Option<&str>,
        model_id: &str,
        offering_id: &str,
        credential_ids: &[String],
    ) -> bool {
        if credential_ids.is_empty() {
            return self.allows(role, user_id, api_key_id, model_id, offering_id, None);
        }
        credential_ids.iter().any(|credential_id| {
            self.allows(
                role,
                user_id,
                api_key_id,
                model_id,
                offering_id,
                Some(credential_id.as_str()),
            )
        })
    }

    /// Whether this grant set holds at least one row for one subject.
    fn subject_has_rows(&self, subject_type: &str, subject_id: &str) -> bool {
        self.rows
            .iter()
            .any(|row| row.subject_type == subject_type && row.subject_id == subject_id)
    }

    /// One subject's verdict on the candidate.
    ///
    /// Both axes must allow, or a `pair` allow supplies the cell directly.
    /// A `deny` at any matching level wins. With nothing matching, the role
    /// default decides (admin allow, user deny). The deciding source is kept so
    /// the access map explains an edge with the same evaluation.
    fn subject_decision(
        &self,
        subject_type: &str,
        subject_id: &str,
        role: Role,
        model_id: &str,
        offering_id: &str,
        credential_id: Option<&str>,
    ) -> Verdict {
        let mut model_master: Option<&GrantRow> = None;
        let mut model_item: Option<&GrantRow> = None;
        let mut offering_item: Option<&GrantRow> = None;
        let mut credential_master: Option<&GrantRow> = None;
        let mut credential_item: Option<&GrantRow> = None;
        let mut pair_item: Option<&GrantRow> = None;

        for row in &self.rows {
            if row.subject_type != subject_type || row.subject_id != subject_id {
                continue;
            }
            match row.resource_type.as_str() {
                "model" => {
                    if row.resource_id == "*" {
                        model_master = Some(row);
                    } else if row.resource_id == model_id {
                        model_item = Some(row);
                    }
                }
                "offering" => {
                    if row.resource_id == offering_id {
                        offering_item = Some(row);
                    }
                }
                "credential" => {
                    let Some(credential_id) = credential_id else {
                        continue;
                    };
                    if row.resource_id == "*" {
                        credential_master = Some(row);
                    } else if row.resource_id == credential_id {
                        credential_item = Some(row);
                    }
                }
                "pair" => {
                    let Some(credential_id) = credential_id else {
                        continue;
                    };
                    if pair_matches(&row.resource_id, model_id, credential_id) {
                        pair_item = Some(row);
                    }
                }
                _ => {}
            }
        }

        // `deny` at any matching level wins, most specific first.
        for (row, source) in [
            (pair_item, VerdictSource::Pair),
            (model_item, VerdictSource::Model),
            (offering_item, VerdictSource::Offering),
            (credential_item, VerdictSource::Credential),
            (model_master, VerdictSource::Model),
            (credential_master, VerdictSource::Credential),
        ] {
            if row.is_some_and(|row| row.mode == "deny") {
                return Verdict {
                    allowed: false,
                    source,
                };
            }
        }

        let model_allows = axis_allows(model_item, model_master);
        let credential_allows = match credential_id {
            Some(_) => axis_allows(credential_item, credential_master),
            None => true,
        };
        let pair_allows = pair_item.is_some_and(|row| row.mode == "allow");

        if pair_allows {
            return Verdict {
                allowed: true,
                source: VerdictSource::Pair,
            };
        }
        if model_allows && credential_allows {
            return Verdict {
                allowed: true,
                source: VerdictSource::Model,
            };
        }
        if offering_item.is_some_and(|row| row.mode == "allow") {
            return Verdict {
                allowed: true,
                source: VerdictSource::Offering,
            };
        }
        Verdict {
            allowed: role.is_admin(),
            source: VerdictSource::RoleDefault,
        }
    }
}

/// One credential the caller may use for an available candidate, with the
/// account-level grant verdict that allowed it. The access map explains each
/// edge from this verdict instead of re-evaluating grants in the browser.
#[derive(Debug, Clone)]
pub(crate) struct AvailableCredential {
    pub id: String,
    pub label: String,
    pub verdict: Verdict,
}

/// One plain-model candidate the caller may actually be routed to, as the
/// console, `GET /v1/models`, and the access map see it. It deliberately
/// carries no header or secret material.
#[derive(Debug, Clone)]
pub(crate) struct AvailableCandidate {
    pub offering_id: String,
    pub model_id: String,
    pub upstream_model_id: String,
    pub canonical_name: String,
    pub provider_id: String,
    pub provider_name: String,
    /// Only the credentials the caller may use, in router preference order.
    pub credentials: Vec<AvailableCredential>,
}

/// The gateway's [`ModelAccess`](pareto_core::engine::ModelAccess) implementation
/// over `grants` and `Role`.
///
/// The grant rows are loaded once per request; the trait evaluation is then
/// in-memory, the same rule the request path always used.
#[derive(Debug, Clone)]
pub struct GrantsAccess {
    grants: Grants,
    role: Role,
    user_id: String,
    api_key_id: Option<String>,
}

impl GrantsAccess {
    /// Builds the policy from grant rows the caller already loaded.
    pub fn from_grants(
        grants: &Grants,
        role: Role,
        user_id: &str,
        api_key_id: Option<&str>,
    ) -> Self {
        Self {
            grants: grants.clone(),
            role,
            user_id: user_id.to_string(),
            api_key_id: api_key_id.map(str::to_string),
        }
    }

    /// Loads the caller's grant rows and wraps them in the policy.
    pub async fn load(
        pool: &SqlitePool,
        role: Role,
        user_id: &str,
        api_key_id: Option<&str>,
    ) -> Result<Self, sqlx::Error> {
        let grants = Grants::load(pool, user_id, api_key_id).await?;
        Ok(Self::from_grants(&grants, role, user_id, api_key_id))
    }
}

impl pareto_core::engine::ModelAccess for GrantsAccess {
    fn allows(&self, candidate: &pareto_core::engine::CandidateRef<'_>) -> bool {
        self.grants.allows(
            self.role,
            &self.user_id,
            self.api_key_id.as_deref(),
            candidate.model_id,
            candidate.offering_id,
            candidate.credential_id,
        )
    }

    fn reason(&self, candidate: &pareto_core::engine::CandidateRef<'_>) -> String {
        let verdict = self.grants.account_verdict(
            self.role,
            &self.user_id,
            candidate.model_id,
            candidate.offering_id,
            candidate.credential_id,
        );
        format!(
            "{} ({:?})",
            if verdict.allowed { "allowed" } else { "denied" },
            verdict.source
        )
    }
}

/// Every plain-model candidate the caller may be routed to right now: the
/// same serving predicate, the same aggregate-superseding rule, and the same
/// credential-aware access filter the request path applies.
///
/// Failure mode: `500 internal` on database errors.
pub(crate) async fn available_candidates(
    state: &crate::AppState,
    role: Role,
    user_id: &str,
    api_key_id: Option<&str>,
) -> Result<Vec<AvailableCandidate>, pareto_core::chat::ChatFailure> {
    let grants = Grants::load(&state.pool, user_id, api_key_id)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "loading grants failed");
            pareto_core::chat::ChatFailure::internal()
        })?;
    available_candidates_with_grants(state, role, user_id, api_key_id, &grants).await
}

/// The same candidate set, with the grant rows the caller already loaded. The
/// listing needs the same rows for its combo visibility check, so it loads
/// them once and passes them here instead of running the query twice.
pub(crate) async fn available_candidates_with_grants(
    state: &crate::AppState,
    role: Role,
    user_id: &str,
    api_key_id: Option<&str>,
    grants: &Grants,
) -> Result<Vec<AvailableCandidate>, pareto_core::chat::ChatFailure> {
    let mut candidates = pareto_core::chat::serving_candidates(&state.pool, &state.breaker).await?;
    let access = GrantsAccess::from_grants(grants, role, user_id, api_key_id);
    candidates.retain_mut(|candidate| {
        pareto_core::chat::narrow_to_allowed_credentials(&access, candidate)
    });
    Ok(candidates
        .into_iter()
        .map(|candidate| AvailableCandidate {
            credentials: candidate
                .credentials
                .iter()
                .map(|credential| AvailableCredential {
                    id: credential.id.clone(),
                    label: credential.label.clone(),
                    // The candidate survived both verdicts; this is the
                    // account-level reason the map explains the edge with.
                    verdict: grants.account_verdict(
                        role,
                        user_id,
                        &candidate.model_id,
                        &candidate.offering_id,
                        Some(&credential.id),
                    ),
                })
                .collect(),
            offering_id: candidate.offering_id,
            model_id: candidate.model_id,
            upstream_model_id: candidate.upstream_model_id,
            canonical_name: candidate.canonical_name,
            provider_id: candidate.provider_id,
            provider_name: candidate.provider_name,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A grants set built straight from rows, for matrix tests.
    fn grants(rows: &[(&str, &str, &str, &str, &str)]) -> Grants {
        Grants {
            rows: rows
                .iter()
                .map(
                    |(subject_type, subject_id, resource_type, resource_id, mode)| GrantRow {
                        subject_type: (*subject_type).to_string(),
                        subject_id: (*subject_id).to_string(),
                        resource_type: (*resource_type).to_string(),
                        resource_id: (*resource_id).to_string(),
                        mode: (*mode).to_string(),
                    },
                )
                .collect(),
        }
    }

    #[test]
    fn admin_default_allows_and_user_default_denies() {
        let empty = Grants::default();
        assert!(empty.allows(Role::Admin, "u", None, "m", "o", Some("c")));
        assert!(!empty.allows(Role::User, "u", None, "m", "o", Some("c")));
    }

    #[test]
    fn both_axes_must_allow_for_a_user() {
        let g = grants(&[
            ("user", "u", "model", "m", "allow"),
            ("user", "u", "credential", "c", "allow"),
        ]);
        assert!(g.allows(Role::User, "u", None, "m", "o", Some("c")));
        assert!(
            !g.allows(Role::User, "u", None, "other", "o", Some("c")),
            "the model axis must allow"
        );
        assert!(
            !g.allows(Role::User, "u", None, "m", "o", Some("other")),
            "the credential axis must allow"
        );

        // One axis alone does not grant a cell.
        let g = grants(&[("user", "u", "model", "m", "allow")]);
        assert!(!g.allows(Role::User, "u", None, "m", "o", Some("c")));
        let g = grants(&[("user", "u", "credential", "c", "allow")]);
        assert!(!g.allows(Role::User, "u", None, "m", "o", Some("c")));
    }

    #[test]
    fn wildcards_cover_future_items() {
        // `*` is the axis default, so catalog additions stay covered without
        // another grant.
        let g = grants(&[
            ("user", "u", "model", "*", "allow"),
            ("user", "u", "credential", "*", "allow"),
        ]);
        assert!(g.allows(
            Role::User,
            "u",
            None,
            "any-model",
            "o",
            Some("any-credential")
        ));
        assert!(g.allows(
            Role::User,
            "u",
            None,
            "future-model",
            "o",
            Some("future-credential")
        ));
    }

    #[test]
    fn a_pair_grants_one_cell_outside_the_axes() {
        let pair = format!("m{PAIR_SEPARATOR}c");
        let g = grants(&[("user", "u", "pair", pair.as_str(), "allow")]);
        assert!(g.allows(Role::User, "u", None, "m", "o", Some("c")));
        assert!(!g.allows(Role::User, "u", None, "m", "o", Some("c2")));
        assert!(!g.allows(Role::User, "u", None, "m2", "o", Some("c")));
    }

    #[test]
    fn a_specific_row_beats_the_wildcard() {
        let g = grants(&[
            ("user", "u", "model", "m", "allow"),
            ("user", "u", "credential", "*", "allow"),
            ("user", "u", "credential", "c2", "deny"),
        ]);
        assert!(g.allows(Role::User, "u", None, "m", "o", Some("c1")));
        assert!(!g.allows(Role::User, "u", None, "m", "o", Some("c2")));
    }

    #[test]
    fn deny_wins_at_every_level() {
        let pair = format!("m{PAIR_SEPARATOR}c");

        // A pair deny beats both axis allows.
        let g = grants(&[
            ("user", "u", "model", "m", "allow"),
            ("user", "u", "credential", "c", "allow"),
            ("user", "u", "pair", pair.as_str(), "deny"),
        ]);
        assert!(!g.allows(Role::User, "u", None, "m", "o", Some("c")));

        // A credential deny beats the wildcard and the model allow.
        let g = grants(&[
            ("user", "u", "model", "m", "allow"),
            ("user", "u", "credential", "*", "allow"),
            ("user", "u", "credential", "c", "deny"),
        ]);
        assert!(!g.allows(Role::User, "u", None, "m", "o", Some("c")));

        // A master deny is strict: a narrower pair allow cannot reopen it.
        let g = grants(&[
            ("user", "u", "model", "*", "deny"),
            ("user", "u", "credential", "*", "allow"),
            ("user", "u", "pair", pair.as_str(), "allow"),
        ]);
        assert!(!g.allows(Role::User, "u", None, "m", "o", Some("c")));
    }

    #[test]
    fn no_credential_judges_model_and_offering_only() {
        let g = grants(&[("user", "u", "model", "m", "allow")]);
        assert!(g.allows(Role::User, "u", None, "m", "o", None));
        assert!(!g.allows(Role::User, "u", None, "other", "o", None));

        // Credential and pair rows do not apply without a credential.
        let pair = format!("m{PAIR_SEPARATOR}c");
        let g = grants(&[
            ("user", "u", "credential", "c", "deny"),
            ("user", "u", "pair", pair.as_str(), "deny"),
        ]);
        assert!(!g.allows(Role::User, "u", None, "m", "o", None));
        assert!(g.allows(Role::Admin, "u", None, "m", "o", None));
    }

    #[test]
    fn deny_beats_allow() {
        let g = grants(&[
            ("user", "u", "model", "m", "allow"),
            ("user", "u", "credential", "c", "deny"),
            ("user", "u", "credential", "c2", "allow"),
        ]);
        assert!(
            !g.allows(Role::User, "u", None, "m", "o", Some("c")),
            "a deny anywhere wins over an allow"
        );
        assert!(
            g.allows(Role::User, "u", None, "m", "o", Some("c2")),
            "only the denied credential is blocked"
        );
    }

    #[test]
    fn key_without_grants_inherits_its_owner() {
        // Granting the account is enough: every key the user creates works
        // without a key-level grant set (D59).
        let g = grants(&[
            ("user", "u", "model", "m", "allow"),
            ("user", "u", "credential", "c", "allow"),
        ]);
        assert!(g.allows(Role::User, "u", Some("k"), "m", "o", Some("c")));
        assert!(
            !g.allows(Role::User, "u", Some("k"), "other", "o", Some("c")),
            "the key inherits the owner's limits, not more"
        );

        // Inheritance never widens the owner's verdict: the owner's deny still
        // blocks the key.
        let g = grants(&[
            ("user", "u", "model", "m", "allow"),
            ("user", "u", "credential", "c", "deny"),
        ]);
        assert!(!g.allows(Role::User, "u", Some("k"), "m", "o", Some("c")));

        // A user-role key of an account with no grants still denies.
        assert!(!Grants::default().allows(Role::User, "u", Some("k"), "m", "o", None));
    }

    #[test]
    fn user_and_key_grants_intersect_when_the_key_has_grants() {
        // Both subjects allow: effective allow.
        let g = grants(&[
            ("user", "u", "model", "m", "allow"),
            ("user", "u", "credential", "c", "allow"),
            ("api_key", "k", "model", "m", "allow"),
            ("api_key", "k", "credential", "c", "allow"),
        ]);
        assert!(g.allows(Role::User, "u", Some("k"), "m", "o", Some("c")));

        // The key's own grants do not cover this model: the explicit scope
        // denies even though the owner allows.
        let g = grants(&[
            ("user", "u", "model", "m", "allow"),
            ("user", "u", "credential", "c", "allow"),
            ("api_key", "k", "model", "other", "allow"),
            ("api_key", "k", "credential", "c", "allow"),
        ]);
        assert!(!g.allows(Role::User, "u", Some("k"), "m", "o", Some("c")));

        // The key allows, the user does not: denied as well.
        let g = grants(&[
            ("api_key", "k", "model", "m", "allow"),
            ("api_key", "k", "credential", "c", "allow"),
        ]);
        assert!(!g.allows(Role::User, "u", Some("k"), "m", "o", Some("c")));

        // A key-level deny blocks even when the user is allowed.
        let g = grants(&[
            ("user", "u", "model", "m", "allow"),
            ("user", "u", "credential", "c", "allow"),
            ("api_key", "k", "model", "m", "deny"),
            ("api_key", "k", "credential", "c", "allow"),
        ]);
        assert!(!g.allows(Role::User, "u", Some("k"), "m", "o", Some("c")));
    }

    #[test]
    fn key_verdict_follows_the_owners_role_default() {
        // An admin's key with no grants inherits the admin default.
        let empty = Grants::default();
        assert!(empty.allows(Role::Admin, "u", Some("k"), "m", "o", None));

        // An explicit allow on the key is enough alongside the role default
        // of the user (admin).
        let g = grants(&[("api_key", "k", "offering", "o", "allow")]);
        assert!(g.allows(Role::Admin, "u", Some("k"), "m", "o", None));
    }

    #[test]
    fn a_deny_only_key_denies_everything_for_a_user_owner() {
        // A user-owned key with a `deny` row is an explicit scope without
        // `allow` rows, so it loses the owner's other grants too (D59).
        let g = grants(&[
            ("user", "u", "model", "a", "allow"),
            ("user", "u", "model", "b", "allow"),
            ("api_key", "k", "model", "b", "deny"),
        ]);
        assert!(!g.allows(Role::User, "u", Some("k"), "a", "o", None));
        assert!(!g.allows(Role::User, "u", Some("k"), "b", "o", None));
    }

    #[test]
    fn allow_rows_do_not_narrow_an_admins_key() {
        // The role default is allow, so an admin-owned key is scoped only by
        // `deny` rows; `allow` rows change nothing (D59).
        let g = grants(&[("api_key", "k", "model", "m", "allow")]);
        assert!(g.allows(Role::Admin, "u", Some("k"), "other", "o", None));

        let g = grants(&[("api_key", "k", "model", "m", "deny")]);
        assert!(!g.allows(Role::Admin, "u", Some("k"), "m", "o", None));
        assert!(g.allows(Role::Admin, "u", Some("k"), "other", "o", None));
    }

    #[test]
    fn resource_types_match_independently() {
        // An offering grant allows that offering regardless of the model and
        // credential rows (allow-by-any, deny-by-any).
        let g = grants(&[("user", "u", "offering", "o", "allow")]);
        assert!(g.allows(Role::User, "u", None, "m", "o", Some("c")));
        assert!(!g.allows(Role::User, "u", None, "m", "other", Some("c")));

        // Without a credential to check, credential rows cannot match and the
        // verdict falls back to the role default.
        let g = grants(&[("user", "u", "credential", "c", "deny")]);
        assert!(
            !g.allows(Role::User, "u", None, "m", "o", None),
            "user default deny"
        );
        assert!(
            g.allows(Role::Admin, "u", None, "m", "o", None),
            "admin default allow"
        );
    }

    #[test]
    fn account_verdict_names_the_broadest_allow_and_the_denying_row() {
        // A model allow is the broader reason even when a credential allow
        // also matches.
        let g = grants(&[
            ("user", "u", "credential", "c", "allow"),
            ("user", "u", "model", "m", "allow"),
        ]);
        assert_eq!(
            g.account_verdict(Role::User, "u", "m", "o", Some("c")),
            Verdict {
                allowed: true,
                source: VerdictSource::Model,
            }
        );

        // An offering allow is the next broadest.
        let g = grants(&[
            ("user", "u", "credential", "c", "allow"),
            ("user", "u", "offering", "o", "allow"),
        ]);
        assert_eq!(
            g.account_verdict(Role::User, "u", "m", "o", Some("c"))
                .source,
            VerdictSource::Offering
        );

        // A deny reports the resource that denied it.
        let g = grants(&[("user", "u", "offering", "o", "deny")]);
        assert_eq!(
            g.account_verdict(Role::User, "u", "m", "o", Some("c")),
            Verdict {
                allowed: false,
                source: VerdictSource::Offering,
            }
        );

        // A pair allow decides the cell when the axes do not both allow.
        let pair = format!("m{PAIR_SEPARATOR}c");
        let g = grants(&[("user", "u", "pair", pair.as_str(), "allow")]);
        assert_eq!(
            g.account_verdict(Role::User, "u", "m", "o", Some("c")),
            Verdict {
                allowed: true,
                source: VerdictSource::Pair,
            }
        );

        // With no matching row the role default decides.
        let empty = Grants::default();
        assert_eq!(
            empty.account_verdict(Role::Admin, "u", "m", "o", Some("c")),
            Verdict {
                allowed: true,
                source: VerdictSource::RoleDefault,
            }
        );
        assert_eq!(
            empty.account_verdict(Role::User, "u", "m", "o", Some("c")),
            Verdict {
                allowed: false,
                source: VerdictSource::RoleDefault,
            }
        );
    }

    async fn pool() -> (std::path::PathBuf, SqlitePool) {
        let dir =
            std::env::temp_dir().join(format!("gateway-grants-{}", pareto_core::ulid::new_id()));
        let pool = crate::db::open(&dir.join("gateway.db"), &crate::test_support::TestAudit)
            .await
            .expect("open");
        (dir, pool)
    }

    async fn seed_user(pool: &SqlitePool) -> String {
        let id = pareto_core::ulid::new_id();
        sqlx::query(
            "INSERT INTO users (id, email, display_name, password_hash, role, is_active) \
             VALUES (?, ?, 'G', 'x', 'user', 1)",
        )
        .bind(&id)
        .bind(format!("{id}@example.com"))
        .execute(pool)
        .await
        .expect("insert user");
        id
    }

    async fn seed_model(pool: &SqlitePool) -> String {
        let id = pareto_core::ulid::new_id();
        sqlx::query("INSERT INTO models (id, canonical_name) VALUES (?, ?)")
            .bind(&id)
            .bind(format!("m-{id}"))
            .execute(pool)
            .await
            .expect("insert model");
        id
    }

    async fn seed_credential(pool: &SqlitePool) -> String {
        let provider = pareto_core::ulid::new_id();
        sqlx::query("INSERT INTO providers (id, name, base_url) VALUES (?, ?, 'http://local')")
            .bind(&provider)
            .bind(format!("p-{provider}"))
            .execute(pool)
            .await
            .expect("insert provider");
        let id = pareto_core::ulid::new_id();
        sqlx::query(
            "INSERT INTO provider_credentials (id, provider_id, label, secret_cipher) \
             VALUES (?, ?, 'test', 'sealed')",
        )
        .bind(&id)
        .bind(&provider)
        .execute(pool)
        .await
        .expect("insert credential");
        id
    }

    fn grant_input(
        subject_type: &str,
        subject_id: &str,
        resource_type: &str,
        resource_id: &str,
        mode: &str,
    ) -> GrantInput {
        GrantInput {
            subject_type: subject_type.to_string(),
            subject_id: subject_id.to_string(),
            resource_type: resource_type.to_string(),
            resource_id: resource_id.to_string(),
            mode: mode.to_string(),
        }
    }

    #[tokio::test]
    async fn grant_crud_validates_references_and_audits() {
        let (dir, pool) = pool().await;
        let admin = seed_user(&pool).await;
        let user = seed_user(&pool).await;
        let model = seed_model(&pool).await;
        let actor = Actor {
            user_id: &admin,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };

        let grant = create_grant(
            &pool,
            &actor,
            &GrantInput {
                subject_type: "user".to_string(),
                subject_id: user.clone(),
                resource_type: "model".to_string(),
                resource_id: model.clone(),
                mode: "allow".to_string(),
            },
        )
        .await
        .expect("create grant");
        assert_eq!(grant.mode, "allow");
        assert_eq!(grant.created_by.as_deref(), Some(admin.as_str()));

        // The pair is unique; the same (subject, resource) cannot be granted
        // twice.
        let err = create_grant(
            &pool,
            &actor,
            &GrantInput {
                subject_type: "user".to_string(),
                subject_id: user.clone(),
                resource_type: "model".to_string(),
                resource_id: model.clone(),
                mode: "deny".to_string(),
            },
        )
        .await
        .expect_err("duplicate");
        assert!(matches!(err, AccessError::Conflict), "{err:?}");

        // Unknown subjects, resources, and enum values are refused.
        for bad in [
            GrantInput {
                subject_type: "robot".to_string(),
                subject_id: user.clone(),
                resource_type: "model".to_string(),
                resource_id: model.clone(),
                mode: "allow".to_string(),
            },
            GrantInput {
                subject_type: "user".to_string(),
                subject_id: "nobody".to_string(),
                resource_type: "model".to_string(),
                resource_id: model.clone(),
                mode: "allow".to_string(),
            },
            GrantInput {
                subject_type: "user".to_string(),
                subject_id: user.clone(),
                resource_type: "model".to_string(),
                resource_id: "nothing".to_string(),
                mode: "allow".to_string(),
            },
            GrantInput {
                subject_type: "user".to_string(),
                subject_id: user.clone(),
                resource_type: "model".to_string(),
                resource_id: model.clone(),
                mode: "maybe".to_string(),
            },
        ] {
            assert!(create_grant(&pool, &actor, &bad).await.is_err());
        }

        assert!(
            delete_grant(&pool, &actor, &grant.id)
                .await
                .expect("delete")
        );
        assert!(
            !delete_grant(&pool, &actor, &grant.id)
                .await
                .expect("second delete")
        );

        let actions: Vec<String> = sqlx::query_scalar("SELECT action FROM audit_log ORDER BY id")
            .fetch_all(&pool)
            .await
            .expect("audit");
        assert_eq!(actions, ["grant.create", "grant.delete"]);

        // Loaded evaluation matches the matrix: the deleted grant is gone.
        let loaded = Grants::load(&pool, &user, None).await.expect("load");
        assert!(!loaded.allows(Role::User, &user, None, &model, "o", None));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn grant_crud_accepts_wildcards_and_pairs() {
        let (dir, pool) = pool().await;
        let admin = seed_user(&pool).await;
        let user = seed_user(&pool).await;
        let model = seed_model(&pool).await;
        let credential = seed_credential(&pool).await;
        let actor = Actor {
            user_id: &admin,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };
        let pair = format!("{model}{PAIR_SEPARATOR}{credential}");

        for input in [
            grant_input("user", &user, "model", "*", "allow"),
            grant_input("user", &user, "credential", "*", "allow"),
            grant_input("user", &user, "pair", &pair, "allow"),
        ] {
            create_grant(&pool, &actor, &input)
                .await
                .expect("create grant");
        }

        // A pair must name a real model and credential, and must carry the
        // separator.
        for resource_id in [
            format!("{model}{PAIR_SEPARATOR}nope"),
            "malformed".to_string(),
        ] {
            let err = create_grant(
                &pool,
                &actor,
                &grant_input("user", &user, "pair", &resource_id, "allow"),
            )
            .await
            .expect_err("bad pair");
            assert!(
                matches!(
                    err,
                    AccessError::NotFound("resource") | AccessError::Invalid(_)
                ),
                "{err:?}"
            );
        }

        std::fs::remove_dir_all(&dir).ok();
    }
}
