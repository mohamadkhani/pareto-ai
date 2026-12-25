//! Provider and credential responses.

use pareto_core::catalog::{CredentialRow, ProviderRow, headers};
use pareto_core::connectors::ConnectorSummary;
use pareto_core::reported_cost::ReportedCostConfig;
use serde::Serialize;
use utoipa::ToSchema;

#[derive(Debug, Serialize, ToSchema)]
pub struct ProviderView {
    pub id: String,
    pub name: String,
    /// Currently always `openai_compatible`.
    pub kind: String,
    pub base_url: String,
    pub enabled: bool,
    /// The preset this provider was created with, when any (D52). Additive:
    /// older providers and hand-configured ones carry `null`.
    pub preset: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// The last applied model discovery, or `null` before the first one
    /// (a dry run never writes these).
    pub last_discovery_at: Option<String>,
    pub last_discovery_created: Option<i64>,
    pub last_discovery_unchanged: Option<i64>,
    /// Configured connectors, newest kinds first (`catalog`, `balance`,
    /// `health`). Empty when none is configured; additive field for D42.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connectors: Vec<ConnectorSummary>,
    /// Per-provider reported-cost mapping (D88); `null` uses the built-in
    /// `usage.cost` / `usage.cost_usd` parser.
    #[serde(default)]
    pub reported_cost: Option<ReportedCostConfig>,
}

impl ProviderView {
    /// Attaches the provider's connector summaries to the view.
    pub fn with_connectors(mut self, connectors: Vec<ConnectorSummary>) -> Self {
        self.connectors = connectors;
        self
    }
}

impl From<&ProviderRow> for ProviderView {
    fn from(row: &ProviderRow) -> Self {
        Self {
            id: row.id.clone(),
            name: row.name.clone(),
            kind: row.kind.clone(),
            base_url: row.base_url.clone(),
            enabled: row.enabled != 0,
            preset: row.preset.clone(),
            created_at: row.created_at.clone(),
            updated_at: row.updated_at.clone(),
            last_discovery_at: row.last_discovery_at.clone(),
            last_discovery_created: row.last_discovery_created,
            last_discovery_unchanged: row.last_discovery_unchanged,
            connectors: Vec::new(),
            reported_cost: pareto_core::reported_cost::parse(row.reported_cost_json.as_deref()),
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CredentialView {
    pub id: String,
    pub provider_id: String,
    pub label: String,
    /// True when a secret is stored. The secret itself is write-only.
    pub has_secret: bool,
    /// Fixed mask shown instead of the secret; it reveals no secret bytes.
    pub secret_masked: String,
    /// Custom header names only; values are never returned or logged.
    pub header_names: Vec<String>,
    pub max_concurrency: Option<i64>,
    pub balance_usd: Option<f64>,
    /// `manual`, `provider_api`, or `unknown`.
    pub balance_source: String,
    pub balance_updated_at: Option<String>,
    pub balance_updated_by: Option<String>,
    pub balance_low_threshold: Option<f64>,
    /// Last provider-reported availability: `true` usable, `false`
    /// unavailable, `null` unknown. Unavailable is never a zero balance.
    pub balance_available: Option<bool>,
    pub balance_currency: Option<String>,
    /// Why the last provider balance fetch failed; cleared on success.
    pub balance_error: Option<String>,
    pub balance_fetched_at: Option<String>,
    /// `warn` (advisory) or `block` (routing skips an exhausted credential).
    pub balance_gate: String,
    /// Last health-probe result: `unknown`, `ok`, or `error`.
    pub status: String,
    pub cooldown_until: Option<String>,
    pub last_tested_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl From<&CredentialRow> for CredentialView {
    fn from(row: &CredentialRow) -> Self {
        Self {
            id: row.id.clone(),
            provider_id: row.provider_id.clone(),
            label: row.label.clone(),
            has_secret: !row.secret_cipher.is_empty(),
            secret_masked: "********".to_string(),
            header_names: headers::names(row.headers_json.as_deref()),
            max_concurrency: row.max_concurrency,
            balance_usd: row.balance_usd,
            balance_source: row.balance_source.clone(),
            balance_updated_at: row.balance_updated_at.clone(),
            balance_updated_by: row.balance_updated_by.clone(),
            balance_low_threshold: row.balance_low_threshold,
            balance_available: row.balance_available.map(|value| value != 0),
            balance_currency: row.balance_currency.clone(),
            balance_error: row.balance_error.clone(),
            balance_fetched_at: row.balance_fetched_at.clone(),
            balance_gate: row.balance_gate.clone(),
            status: row.status.clone(),
            cooldown_until: row.cooldown_until.clone(),
            last_tested_at: row.last_tested_at.clone(),
            created_at: row.created_at.clone(),
            updated_at: row.updated_at.clone(),
        }
    }
}

/// Response of `POST /api/credentials/{id}/test`.
#[derive(Debug, Serialize, ToSchema)]
pub struct CredentialTestView {
    /// `ok` or `error`; also recorded on the credential row.
    pub status: String,
    pub ok: bool,
    /// Upstream HTTP status, when a response arrived.
    pub http_status: Option<i64>,
    /// Probe round-trip time in milliseconds.
    pub latency_ms: u64,
    /// Transport-level failure summary (never contains secret material).
    pub error: Option<String>,
    pub tested_at: String,
}
