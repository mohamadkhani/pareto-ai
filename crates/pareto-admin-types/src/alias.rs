//! Alias responses.

use pareto_core::aliases::AliasView;
use serde::Serialize;
use utoipa::ToSchema;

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
