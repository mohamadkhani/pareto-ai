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
    /// The owner's subject id; `null` for a global alias.
    pub owner: Option<String>,
    /// The owner's email for the administrator's table; `null` for a global
    /// alias or a deleted account.
    pub owner_email: Option<String>,
    pub enabled: bool,
    /// Computed at read time: whether the target resolves to a routable
    /// candidate right now.
    pub resolves: bool,
    /// Whether the caller may edit or delete this row.
    pub editable: bool,
    pub created_at: String,
    pub updated_at: String,
}

impl AliasRowView {
    /// Marks the row editable for the caller that produced it.
    pub fn with_editable(mut self, editable: bool) -> Self {
        self.editable = editable;
        self
    }

    /// Attaches the owner's email for the administrator's table.
    pub fn with_owner_email(mut self, owner_email: Option<String>) -> Self {
        self.owner_email = owner_email;
        self
    }
}

impl From<AliasView> for AliasRowView {
    fn from(view: AliasView) -> Self {
        Self {
            id: view.id,
            name: view.name,
            target: view.target,
            target_kind: view.target_kind.to_string(),
            owner: view.owner,
            owner_email: None,
            enabled: view.enabled,
            resolves: view.resolves,
            editable: false,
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
