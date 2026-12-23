//! Model, offering and price responses.

use pareto_core::catalog::{ModelRow, OfferingRow, PriceRow, headers, parse_modalities};
use serde::Serialize;
use utoipa::ToSchema;

#[derive(Debug, Serialize, ToSchema)]
pub struct ModelView {
    pub id: String,
    pub canonical_name: String,
    pub family: Option<String>,
    pub modalities_input: Option<Vec<String>>,
    pub modalities_output: Option<Vec<String>>,
    pub context_length: Option<i64>,
    pub max_output_tokens: Option<i64>,
    /// Free-form capabilities JSON; synced models keep their display name
    /// under `display_name` (the spec schema has no display-name column).
    pub capabilities: Option<serde_json::Value>,
    /// False when the model is disabled for every provider (D61). Offerings
    /// keep their own `enabled` flag, which this one overrides.
    pub enabled: bool,
    pub created_at: String,
    pub updated_at: String,
}

impl From<&ModelRow> for ModelView {
    fn from(row: &ModelRow) -> Self {
        Self {
            id: row.id.clone(),
            canonical_name: row.canonical_name.clone(),
            family: row.family.clone(),
            modalities_input: parse_modalities(row.modalities_input.as_deref()),
            modalities_output: parse_modalities(row.modalities_output.as_deref()),
            context_length: row.context_length,
            max_output_tokens: row.max_output_tokens,
            capabilities: row
                .capabilities_json
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok()),
            enabled: row.enabled != 0,
            created_at: row.created_at.clone(),
            updated_at: row.updated_at.clone(),
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OfferingView {
    pub id: String,
    pub provider_id: String,
    pub model_id: String,
    /// The model id sent upstream, as the client names it.
    pub upstream_model_id: String,
    pub context_override: Option<i64>,
    pub max_output_override: Option<i64>,
    pub enabled: bool,
    /// The upstream route slug; empty for a direct or aggregated offering
    /// (D71).
    pub route: String,
    /// Non-NULL when the sync marked this route removed (D71). The admin list
    /// shows these rows; the routing and picker paths skip them.
    pub route_removed_at: Option<String>,
    /// Custom header names only; values are never returned or logged.
    pub header_names: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl From<&OfferingRow> for OfferingView {
    fn from(row: &OfferingRow) -> Self {
        Self {
            id: row.id.clone(),
            provider_id: row.provider_id.clone(),
            model_id: row.model_id.clone(),
            upstream_model_id: row.upstream_model_id.clone(),
            context_override: row.context_override,
            max_output_override: row.max_output_override,
            enabled: row.enabled != 0,
            route: row.route.clone(),
            route_removed_at: row.route_removed_at.clone(),
            header_names: headers::names(row.headers_json.as_deref()),
            created_at: row.created_at.clone(),
            updated_at: row.updated_at.clone(),
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PriceView {
    pub offering_id: String,
    /// USD per 1M tokens; unknown components stay null and are never 0.
    pub input_per_m: Option<f64>,
    pub output_per_m: Option<f64>,
    pub cache_read_per_m: Option<f64>,
    pub cache_write_per_m: Option<f64>,
    pub reasoning_per_m: Option<f64>,
    /// Flat USD fee per request, when the source prices per request.
    pub request_fee: Option<f64>,
    /// True when the source could not state a fixed price for a component
    /// (the `"-1"` sentinel): the affected components are NULL and the
    /// offering is treated like an unpriced one for routing and sorting.
    pub variable_price: bool,
    pub currency: String,
    /// `manual`, `openrouter`, `models_dev`, or `custom_api`.
    pub source: String,
    pub source_url: Option<String>,
    pub fetched_at: Option<String>,
    pub updated_by: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl From<&PriceRow> for PriceView {
    fn from(row: &PriceRow) -> Self {
        Self {
            offering_id: row.offering_id.clone(),
            input_per_m: row.input_per_m,
            output_per_m: row.output_per_m,
            cache_read_per_m: row.cache_read_per_m,
            cache_write_per_m: row.cache_write_per_m,
            reasoning_per_m: row.reasoning_per_m,
            request_fee: row.request_fee,
            variable_price: row.variable_price != 0,
            currency: row.currency.clone(),
            source: row.source.clone(),
            source_url: row.source_url.clone(),
            fetched_at: row.fetched_at.clone(),
            updated_by: row.updated_by.clone(),
            created_at: row.created_at.clone(),
            updated_at: row.updated_at.clone(),
        }
    }
}

/// The last "test this offering" result for one (offering, credential) pair.
///
/// The generated answer is never stored: the operator needs the verdict, the
/// latency, and a safe error summary, not provider output. The model and
/// provider ids are denormalized here so the console can label a row without a
/// second lookup.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct OfferingTestView {
    pub offering_id: String,
    pub model_id: String,
    pub provider_id: String,
    pub credential_id: String,
    /// `ok` or `error`.
    pub status: String,
    /// Upstream HTTP status, when a response arrived.
    pub http_status: Option<i64>,
    /// Round-trip time in milliseconds.
    pub latency_ms: u64,
    /// Redacted failure summary; `None` on success.
    pub error: Option<String>,
    pub tested_at: String,
}

/// One `(offering, credential)` cell of `GET /api/models/{id}/tests`: what the
/// drawer lists, including pairs that were never tested.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ModelTestRow {
    pub offering_id: String,
    pub provider_id: String,
    pub provider_name: String,
    pub upstream_model_id: String,
    /// `None` when the provider has no credential yet.
    pub credential_id: Option<String>,
    pub credential_label: Option<String>,
    /// `ok`, `error`, or `None` when the pair was never tested.
    pub status: Option<String>,
    pub http_status: Option<i64>,
    pub latency_ms: Option<i64>,
    pub error: Option<String>,
    pub tested_at: Option<String>,
}
