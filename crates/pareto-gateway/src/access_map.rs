//! The admin access map: every account and the models it can actually reach,
//! through the credentials that open them.
//!
//! The edges are **not** a second access rule. Each account is resolved by
//! [`crate::access::available_candidates`], the same function the request path
//! and `GET /v1/models` use (serving predicate, aggregate superseding, and the
//! credential-aware grant verdict). The deciding grant comes from
//! [`crate::access::Grants::account_verdict`], the same evaluator behind that
//! verdict. The console page and the user drawer only render this response.
//!
//! The map is account-level by design (D9/D59): it asks what the account can
//! reach, so API-key grants are not consulted; a key may still narrow its
//! owner. An offering with no credential produces no edge because the graph is
//! explicitly "through which credential".

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Serialize;
use utoipa::ToSchema;

use crate::AppState;
use crate::access;
use crate::access::{Verdict, VerdictSource};
use crate::auth::Role;
use crate::users::{self, UserError};
use pareto_core::catalog;
use pareto_core::error::ApiError;

#[derive(Debug, Serialize, ToSchema)]
pub struct AccessMapUser {
    pub id: String,
    pub email: String,
    pub display_name: String,
    /// `admin` or `user`.
    pub role: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AccessMapModel {
    pub id: String,
    pub canonical_name: String,
    pub family: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AccessMapCredential {
    pub id: String,
    pub label: String,
    pub provider_id: String,
    pub provider_name: String,
    /// The deciding rule, e.g. `allow grant on model acme/brain-1`.
    pub reason: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AccessMapEdge {
    pub user_id: String,
    pub model_id: String,
    pub credentials: Vec<AccessMapCredential>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct AccessMapResponse {
    /// Every managed account (or the one selected by `user_id`).
    pub users: Vec<AccessMapUser>,
    /// Only the models that at least one returned account can reach.
    pub models: Vec<AccessMapModel>,
    pub edges: Vec<AccessMapEdge>,
}

#[derive(Debug, thiserror::Error)]
pub enum AccessMapError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("users error: {0}")]
    Users(#[from] UserError),
    #[error("catalog error: {0}")]
    Catalog(#[from] catalog::CatalogError),
    #[error("unknown account role {0:?}")]
    UnknownRole(String),
    #[error("user not found")]
    NotFound,
    #[error("resolving the request path's candidates failed")]
    Chat,
}

impl AccessMapError {
    pub fn into_api_error(self, rid: Option<String>) -> ApiError {
        match self {
            AccessMapError::Catalog(error) => error.into_api_error(rid),
            AccessMapError::Users(error) => error.into_api_error(rid),
            AccessMapError::NotFound => ApiError::not_found("user").with_request_id(rid),
            other => ApiError::internal("access map", other).with_request_id(rid),
        }
    }
}

/// Builds the map for every managed account, or for one when `only_user` is
/// set. Failure mode: [`AccessMapError`] (a `500` except an unknown user).
pub async fn build(
    state: &AppState,
    only_user: Option<&str>,
) -> Result<AccessMapResponse, AccessMapError> {
    let models = catalog::list_models(&state.pool).await?;
    let model_by_id: HashMap<&str, &catalog::ModelRow> = models
        .iter()
        .map(|model| (model.id.as_str(), model))
        .collect();
    let selected: Vec<users::UserView> = users::list_users(&state.pool)
        .await?
        .into_iter()
        .filter(|user| only_user.is_none_or(|id| user.id == id))
        .collect();
    if only_user.is_some() && selected.is_empty() {
        return Err(AccessMapError::NotFound);
    }

    let mut edges = Vec::new();
    let mut reached: HashSet<String> = HashSet::new();
    for user in &selected {
        let role = Role::parse(&user.role)
            .ok_or_else(|| AccessMapError::UnknownRole(user.role.clone()))?;
        // The same candidates the router and `/v1/models` see for this account.
        let candidates = access::available_candidates(state, role, &user.id, None)
            .await
            .map_err(|_| AccessMapError::Chat)?;
        // model_id -> credential_id -> (reason rank, credential). A credential
        // may serve several offerings of one model; the broadest reason wins.
        let mut by_model: BTreeMap<String, BTreeMap<String, (u8, AccessMapCredential)>> =
            BTreeMap::new();
        for candidate in candidates {
            let Some(model) = model_by_id.get(candidate.model_id.as_str()) else {
                continue;
            };
            let entry = by_model.entry(candidate.model_id.clone()).or_default();
            for credential in candidate.credentials {
                let rank = reason_rank(credential.verdict.source);
                let reason = reason_text(
                    &credential.verdict,
                    model,
                    &candidate.provider_name,
                    &credential.label,
                );
                let credential_entry = AccessMapCredential {
                    id: credential.id.clone(),
                    label: credential.label,
                    provider_id: candidate.provider_id.clone(),
                    provider_name: candidate.provider_name.clone(),
                    reason,
                };
                match entry.get(&credential.id) {
                    Some((existing, _)) if *existing <= rank => {}
                    _ => {
                        entry.insert(credential.id, (rank, credential_entry));
                    }
                }
            }
        }
        let mut rows: Vec<(String, Vec<AccessMapCredential>)> = by_model
            .into_iter()
            .map(|(model_id, credentials)| {
                (
                    model_id,
                    credentials
                        .into_values()
                        .map(|(_, entry)| entry)
                        .collect::<Vec<_>>(),
                )
            })
            .filter(|(_, credentials)| !credentials.is_empty())
            .collect();
        rows.sort_by(|left, right| {
            let left = model_by_id
                .get(left.0.as_str())
                .map(|model| model.canonical_name.as_str())
                .unwrap_or_default();
            let right = model_by_id
                .get(right.0.as_str())
                .map(|model| model.canonical_name.as_str())
                .unwrap_or_default();
            left.cmp(right)
        });
        for (model_id, credentials) in rows {
            reached.insert(model_id.clone());
            edges.push(AccessMapEdge {
                user_id: user.id.clone(),
                model_id,
                credentials,
            });
        }
    }

    let mut reachable_models: Vec<AccessMapModel> = model_by_id
        .values()
        .filter(|model| reached.contains(&model.id))
        .map(|model| AccessMapModel {
            id: model.id.clone(),
            canonical_name: model.canonical_name.clone(),
            family: model.family.clone(),
        })
        .collect();
    reachable_models.sort_by(|left, right| {
        left.canonical_name
            .cmp(&right.canonical_name)
            .then(left.id.cmp(&right.id))
    });

    Ok(AccessMapResponse {
        users: selected
            .into_iter()
            .map(|user| AccessMapUser {
                id: user.id,
                email: user.email,
                display_name: user.display_name,
                role: user.role,
            })
            .collect(),
        models: reachable_models,
        edges,
    })
}

/// A lower rank is the broader justification, so a model grant explains an
/// edge before an offering grant and both before a credential grant.
fn reason_rank(source: VerdictSource) -> u8 {
    match source {
        VerdictSource::Model => 0,
        VerdictSource::Pair => 1,
        VerdictSource::Offering => 2,
        VerdictSource::Credential => 3,
        VerdictSource::RoleDefault => 4,
    }
}

fn reason_text(
    verdict: &Verdict,
    model: &catalog::ModelRow,
    provider_name: &str,
    credential_label: &str,
) -> String {
    match (verdict.allowed, verdict.source) {
        (true, VerdictSource::Model) => format!("allow grant on model {}", model.canonical_name),
        (true, VerdictSource::Pair) => "allow grant on this model + credential pair".to_string(),
        (true, VerdictSource::Offering) => {
            format!("allow grant on an offering of {}", model.canonical_name)
        }
        (true, VerdictSource::Credential) => {
            format!("allow grant on credential {provider_name} · {credential_label}")
        }
        (true, VerdictSource::RoleDefault) => "admin default (allowed without a grant)".to_string(),
        (false, VerdictSource::Model) => format!("deny grant on model {}", model.canonical_name),
        (false, VerdictSource::Pair) => "deny grant on this model + credential pair".to_string(),
        (false, VerdictSource::Offering) => {
            format!("deny grant on an offering of {}", model.canonical_name)
        }
        (false, VerdictSource::Credential) => {
            format!("deny grant on credential {provider_name} · {credential_label}")
        }
        (false, VerdictSource::RoleDefault) => "no grant — user default denies".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::{Verdict, VerdictSource};

    fn model() -> catalog::ModelRow {
        catalog::ModelRow {
            id: "m1".to_string(),
            canonical_name: "acme/brain".to_string(),
            family: Some("brain".to_string()),
            modalities_input: None,
            modalities_output: None,
            context_length: None,
            max_output_tokens: None,
            capabilities_json: None,
            enabled: 1,
            created_at: "2026-01-01T00:00:00.000Z".to_string(),
            updated_at: "2026-01-01T00:00:00.000Z".to_string(),
        }
    }

    #[test]
    fn reason_text_names_the_deciding_resource() {
        let model = model();
        let text =
            |allowed, source| reason_text(&Verdict { allowed, source }, &model, "acme", "primary");
        assert_eq!(
            text(true, VerdictSource::Model),
            "allow grant on model acme/brain"
        );
        assert_eq!(
            text(true, VerdictSource::Pair),
            "allow grant on this model + credential pair"
        );
        assert_eq!(
            text(true, VerdictSource::Offering),
            "allow grant on an offering of acme/brain"
        );
        assert_eq!(
            text(true, VerdictSource::Credential),
            "allow grant on credential acme · primary"
        );
        assert_eq!(
            text(true, VerdictSource::RoleDefault),
            "admin default (allowed without a grant)"
        );
        assert_eq!(
            text(false, VerdictSource::Offering),
            "deny grant on an offering of acme/brain"
        );
        assert_eq!(
            text(false, VerdictSource::RoleDefault),
            "no grant — user default denies"
        );
    }

    #[test]
    fn broader_reasons_rank_first() {
        assert!(reason_rank(VerdictSource::Model) < reason_rank(VerdictSource::Pair));
        assert!(reason_rank(VerdictSource::Pair) < reason_rank(VerdictSource::Offering));
        assert!(reason_rank(VerdictSource::Offering) < reason_rank(VerdictSource::Credential));
        assert!(reason_rank(VerdictSource::Credential) < reason_rank(VerdictSource::RoleDefault));
    }
}
