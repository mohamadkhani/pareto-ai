//! Rows, API views, and request inputs for the provider catalog.
//!
//! Row structs are `FromRow` only — they are never `Serialize`, so a row that
//! carries a secret cipher or sealed header values cannot be turned into a
//! response by accident. Responses are built from the `*View` structs, which
//! expose `has_secret` and header *names* only (redaction lives in the
//! conversions). Every type that carries secret material or header values
//! also has a hand-written `Debug` that prints a mask and header names, so a
//! stray `tracing::debug!(?…)` can never leak them.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use utoipa::ToSchema;

use super::headers;

// ---------------------------------------------------------------------------
// Rows (database shape; never serialized)
// ---------------------------------------------------------------------------

/// Prints header input as `Some(["x-api-key"])` / `None`: the names an
/// operator configured, never the values (D17).
fn header_names_debug(
    headers: Option<&BTreeMap<String, serde_json::Value>>,
) -> impl std::fmt::Debug + '_ {
    headers.map(|map| map.keys().collect::<Vec<_>>())
}

/// Prints sealed `headers_json` as `Some(["x-api-key"])` / `None`: the plain
/// names half of the envelope, never the sealed values (D17).
fn sealed_names_debug(raw: Option<&str>) -> impl std::fmt::Debug + '_ {
    let names = headers::names(raw);
    (!names.is_empty()).then_some(names)
}

#[derive(Debug, FromRow)]
pub struct ProviderRow {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub base_url: String,
    pub enabled: i64,
    pub created_at: String,
    pub updated_at: String,
    /// The preset id this provider was created (or later configured) with
    /// (`openrouter`, `generic`), or `None` (D52).
    pub preset: Option<String>,
    /// When the last **applied** discovery finished; `None` before the first.
    pub last_discovery_at: Option<String>,
    /// `models` rows the last applied discovery inserted.
    pub last_discovery_created: Option<i64>,
    /// Offerings the last applied discovery found already matching.
    pub last_discovery_unchanged: Option<i64>,
    /// Per-provider reported-cost mapping (D88), or `None` for the built-in
    /// `usage.cost` / `usage.cost_usd` parser.
    pub reported_cost_json: Option<String>,
}

#[derive(FromRow)]
pub struct CredentialRow {
    pub id: String,
    pub provider_id: String,
    pub label: String,
    /// AEAD ciphertext (`v1:<nonce>:<ct>`); write-only by contract.
    pub secret_cipher: String,
    /// Sealed `{"names", "values"}` envelope (D17): names are plain, values
    /// are AEAD ciphertext. Write-only by contract.
    pub headers_json: Option<String>,
    pub max_concurrency: Option<i64>,
    pub balance_usd: Option<f64>,
    pub balance_source: String,
    pub balance_updated_at: Option<String>,
    pub balance_updated_by: Option<String>,
    pub balance_low_threshold: Option<f64>,
    /// 1 when the provider said the balance is usable, 0 when it said
    /// unavailable (or the last fetch failed). Never means "balance is zero".
    pub balance_available: Option<i64>,
    pub balance_currency: Option<String>,
    pub balance_error: Option<String>,
    pub balance_fetched_at: Option<String>,
    /// `warn` (advisory, never affects routing) or `block` (skip this
    /// credential once its balance is at or below zero).
    pub balance_gate: String,
    pub status: String,
    pub cooldown_until: Option<String>,
    pub last_tested_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Redacted: prints a mask for the secret cipher and header names only.
impl std::fmt::Debug for CredentialRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialRow")
            .field("id", &self.id)
            .field("provider_id", &self.provider_id)
            .field("label", &self.label)
            .field("secret_cipher", &"********")
            .field(
                "header_names",
                &sealed_names_debug(self.headers_json.as_deref()),
            )
            .field("max_concurrency", &self.max_concurrency)
            .field("balance_usd", &self.balance_usd)
            .field("balance_source", &self.balance_source)
            .field("balance_updated_at", &self.balance_updated_at)
            .field("balance_updated_by", &self.balance_updated_by)
            .field("balance_low_threshold", &self.balance_low_threshold)
            .field("balance_available", &self.balance_available)
            .field("balance_currency", &self.balance_currency)
            .field("balance_error", &self.balance_error)
            .field("balance_fetched_at", &self.balance_fetched_at)
            .field("balance_gate", &self.balance_gate)
            .field("status", &self.status)
            .field("cooldown_until", &self.cooldown_until)
            .field("last_tested_at", &self.last_tested_at)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

#[derive(Debug, FromRow)]
pub struct ModelRow {
    pub id: String,
    pub canonical_name: String,
    pub family: Option<String>,
    pub modalities_input: Option<String>,
    pub modalities_output: Option<String>,
    pub context_length: Option<i64>,
    pub max_output_tokens: Option<i64>,
    pub capabilities_json: Option<String>,
    /// Model-level kill switch (D61): 0 excludes every offering of this model
    /// from routing, including offerings created after the switch was flipped.
    pub enabled: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(FromRow)]
pub struct OfferingRow {
    pub id: String,
    pub provider_id: String,
    pub model_id: String,
    pub upstream_model_id: String,
    pub context_override: Option<i64>,
    pub max_output_override: Option<i64>,
    pub enabled: i64,
    /// The OpenRouter upstream provider slug (`''` when unrouted, D71).
    pub route: String,
    /// The routing fragment the data plane merges into every request body
    /// (D71), so a probe can send the same call production would.
    pub routing_json: Option<String>,
    /// Non-NULL when the sync no longer lists this route (D71); the row is
    /// kept so the admin can still see and manage what telemetry references.
    pub route_removed_at: Option<String>,
    /// Sealed `{"names", "values"}` envelope (D17): names are plain, values
    /// are AEAD ciphertext. Write-only by contract.
    pub headers_json: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Redacted: prints header names only, never the sealed values.
impl std::fmt::Debug for OfferingRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OfferingRow")
            .field("id", &self.id)
            .field("provider_id", &self.provider_id)
            .field("model_id", &self.model_id)
            .field("upstream_model_id", &self.upstream_model_id)
            .field("context_override", &self.context_override)
            .field("max_output_override", &self.max_output_override)
            .field("enabled", &self.enabled)
            .field(
                "header_names",
                &sealed_names_debug(self.headers_json.as_deref()),
            )
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

#[derive(Debug, Clone, FromRow)]
pub struct PriceRow {
    pub offering_id: String,
    pub input_per_m: Option<f64>,
    pub output_per_m: Option<f64>,
    pub cache_read_per_m: Option<f64>,
    pub cache_write_per_m: Option<f64>,
    pub reasoning_per_m: Option<f64>,
    pub request_fee: Option<f64>,
    /// The source published a negative ("variable price") component: it is
    /// stored as NULL and this flag is 1. Never a price, never ranked.
    pub variable_price: i64,
    pub currency: String,
    pub source: String,
    pub source_url: Option<String>,
    pub fetched_at: Option<String>,
    pub updated_by: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl PriceRow {
    /// Whether this row holds a known price at all: not variable, with an
    /// input and an output component present.
    pub fn is_priced(&self) -> bool {
        self.variable_price == 0 && self.input_per_m.is_some() && self.output_per_m.is_some()
    }

    /// The free/paid class of a known price: `Some(true)` for free,
    /// `Some(false)` for paid, and `None` when the row is unpriced or
    /// variable — which is neither free nor paid (D69).
    pub fn free_class(&self) -> Option<bool> {
        self.is_priced().then(|| self.is_free())
    }

    /// Whether this row is a **known zero price**: input and output are both
    /// zero, every cache/reasoning component is zero or inherits a zero
    /// input/output, and `request_fee` is zero or absent.
    ///
    /// A missing core price and a variable price are unknown, never free; so
    /// is any non-zero component.
    pub fn is_free(&self) -> bool {
        let is_zero = |value: Option<f64>| value == Some(0.0);
        self.variable_price == 0
            && is_zero(self.input_per_m)
            && is_zero(self.output_per_m)
            && is_zero(self.cache_read_per_m.or(self.input_per_m))
            && is_zero(self.cache_write_per_m.or(self.input_per_m))
            && is_zero(self.reasoning_per_m.or(self.output_per_m))
            && self.request_fee.is_none_or(|fee| fee == 0.0)
    }
}

/// The capability claim one offering advertises (D67). `reasoning` is null
/// when no source states anything: unknown, not "cannot reason".
#[derive(Debug, Serialize, ToSchema)]
pub struct OfferingCapabilitiesView {
    pub offering_id: String,
    pub reasoning: Option<V1Reasoning>,
}

/// The admin's claim for one offering. `reasoning: null` clears it.
#[derive(Debug, Deserialize, ToSchema)]
pub struct OfferingCapabilitiesInput {
    pub reasoning: Option<V1Reasoning>,
}

/// One callable model as advertised by `GET /v1/models` (routes sharing an id
/// are merged into one entry, D73).
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct V1Model {
    /// The upstream model id a client sends as `model`.
    pub id: String,
    /// Display name (or the canonical name when the model has none).
    pub name: String,
    /// Effective context: the offering's override wins over the model value.
    pub context_length: Option<i64>,
    /// Effective max output: the offering's override wins over the model value.
    pub max_output_tokens: Option<i64>,
    pub modalities: V1Modalities,
    /// Absent when the offering has no priced row yet; unknown components
    /// inside are null and never 0.
    pub price: Option<V1Price>,
    /// Null when nothing is known about the model's reasoning support; never
    /// an empty `efforts` list for a model whose labels are unknown.
    pub reasoning: Option<V1Reasoning>,
    /// Present only on an alias entry (D78): the current callable id of the
    /// target. Absent for a real model or combo.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alias_of: Option<String>,
}

/// The reasoning metadata a model advertises on `GET /v1/models`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct V1Reasoning {
    /// True when the model can produce reasoning tokens (or exposes an
    /// effort parameter the gateway forwards).
    pub supported: bool,
    /// The effort labels the model accepts, when the source stated them.
    /// `off` marks "do not reason" (`reasoning_effort: "none"` or
    /// `reasoning.exclude: true`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<String>,
    /// The label the model uses when a request names none, when the source
    /// stated it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct V1Modalities {
    pub input: Vec<String>,
    pub output: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct V1Price {
    pub input_per_m: Option<f64>,
    pub output_per_m: Option<f64>,
    pub cache_read_per_m: Option<f64>,
    pub cache_write_per_m: Option<f64>,
    pub reasoning_per_m: Option<f64>,
    pub request_fee: Option<f64>,
    pub currency: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct V1ModelList {
    pub data: Vec<V1Model>,
}

// ---------------------------------------------------------------------------
// Request inputs
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, ToSchema)]
pub struct ProviderInput {
    /// Unique provider name (e.g. `openrouter`).
    pub name: String,
    /// OpenAI-compatible base URL (e.g. `https://api.example.com/v1`). May be
    /// omitted when `preset` supplies a default; an explicit value always wins.
    #[serde(default)]
    pub base_url: String,
    /// Omit; only `openai_compatible` exists today.
    pub kind: Option<String>,
    /// Defaults to enabled.
    pub enabled: Option<bool>,
    /// `openrouter` or `generic` (D52). The preset prefills
    /// the base URL and seeds its connectors unless they are supplied here.
    pub preset: Option<String>,
    /// Explicit connector documents; each one wins over the preset's default
    /// for that kind.
    pub connectors: Option<ProviderConnectorInputs>,
    /// Optional reported-cost mapping (D88).
    pub reported_cost: Option<crate::reported_cost::ReportedCostConfig>,
}

/// Per-kind connector documents accepted by `POST /api/providers`.
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct ProviderConnectorInputs {
    pub catalog: Option<crate::connectors::ConnectorConfig>,
    pub balance: Option<crate::connectors::ConnectorConfig>,
    pub health: Option<crate::connectors::ConnectorConfig>,
}

#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct ProviderPatch {
    pub name: Option<String>,
    pub base_url: Option<String>,
    pub enabled: Option<bool>,
    /// Replaces the reported-cost mapping; an empty document clears it.
    pub reported_cost: Option<crate::reported_cost::ReportedCostConfig>,
}

#[derive(Deserialize, ToSchema)]
pub struct CredentialInput {
    /// Human label for the credential (shown in the admin UI).
    pub label: String,
    /// The provider API key. Write-only: it is encrypted at rest and never
    /// returned by any endpoint.
    pub secret: String,
    /// Extra request headers (name -> value). Values are write-only and
    /// returned as names only.
    pub headers: Option<BTreeMap<String, serde_json::Value>>,
    pub max_concurrency: Option<i64>,
    /// Manual balance in USD (decision D8).
    pub balance_usd: Option<f64>,
    /// `manual` (default), `provider_api`, or `unknown`.
    pub balance_source: Option<String>,
    pub balance_low_threshold: Option<f64>,
    /// `warn` (default) or `block`; see decision D42.
    pub balance_gate: Option<String>,
}

/// Redacted: the secret is a mask and headers print names only.
impl std::fmt::Debug for CredentialInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialInput")
            .field("label", &self.label)
            .field("secret", &"********")
            .field("headers", &header_names_debug(self.headers.as_ref()))
            .field("max_concurrency", &self.max_concurrency)
            .field("balance_usd", &self.balance_usd)
            .field("balance_source", &self.balance_source)
            .field("balance_low_threshold", &self.balance_low_threshold)
            .field("balance_gate", &self.balance_gate)
            .finish()
    }
}

#[derive(Default, Deserialize, ToSchema)]
pub struct CredentialPatch {
    pub label: Option<String>,
    /// Replaces the stored secret (audited as `credential.rotate`).
    pub secret: Option<String>,
    /// Replaces the stored headers wholesale; `{}` clears them.
    pub headers: Option<BTreeMap<String, serde_json::Value>>,
    pub max_concurrency: Option<i64>,
    pub balance_usd: Option<f64>,
    pub balance_source: Option<String>,
    pub balance_low_threshold: Option<f64>,
    /// `warn` (default) or `block`; see decision D42.
    pub balance_gate: Option<String>,
}

/// Redacted: the secret is a mask and headers print names only.
impl std::fmt::Debug for CredentialPatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialPatch")
            .field("label", &self.label)
            .field("secret", &self.secret.as_ref().map(|_| "********"))
            .field("headers", &header_names_debug(self.headers.as_ref()))
            .field("max_concurrency", &self.max_concurrency)
            .field("balance_usd", &self.balance_usd)
            .field("balance_source", &self.balance_source)
            .field("balance_low_threshold", &self.balance_low_threshold)
            .field("balance_gate", &self.balance_gate)
            .finish()
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ModelInput {
    /// Canonical model name shared across providers (e.g. `openai/gpt-4o`).
    pub canonical_name: String,
    pub family: Option<String>,
    pub modalities_input: Option<Vec<String>>,
    pub modalities_output: Option<Vec<String>>,
    pub context_length: Option<i64>,
    pub max_output_tokens: Option<i64>,
    /// Free-form capabilities JSON (e.g. `{"supported_parameters": [...]}`).
    pub capabilities: Option<serde_json::Value>,
}

#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct ModelPatch {
    pub canonical_name: Option<String>,
    pub family: Option<String>,
    pub modalities_input: Option<Vec<String>>,
    pub modalities_output: Option<Vec<String>>,
    pub context_length: Option<i64>,
    pub max_output_tokens: Option<i64>,
    pub capabilities: Option<serde_json::Value>,
    /// Model-level kill switch (D61). `false` disables every provider's
    /// offering of this model, including offerings created later; `true`
    /// restores each offering's own `enabled` value.
    pub enabled: Option<bool>,
}

#[derive(Deserialize, ToSchema)]
pub struct OfferingInput {
    pub provider_id: String,
    pub model_id: String,
    /// The model id sent upstream (e.g. `anthropic/claude-3.5-sonnet`).
    pub upstream_model_id: String,
    pub context_override: Option<i64>,
    pub max_output_override: Option<i64>,
    /// Defaults to enabled.
    pub enabled: Option<bool>,
    /// Per-offering headers; they override the credential's at request time.
    pub headers: Option<BTreeMap<String, serde_json::Value>>,
}

/// Redacted: headers print names only, never values.
impl std::fmt::Debug for OfferingInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OfferingInput")
            .field("provider_id", &self.provider_id)
            .field("model_id", &self.model_id)
            .field("upstream_model_id", &self.upstream_model_id)
            .field("context_override", &self.context_override)
            .field("max_output_override", &self.max_output_override)
            .field("enabled", &self.enabled)
            .field("headers", &header_names_debug(self.headers.as_ref()))
            .finish()
    }
}

#[derive(Default, Deserialize, ToSchema)]
pub struct OfferingPatch {
    pub upstream_model_id: Option<String>,
    pub context_override: Option<i64>,
    pub max_output_override: Option<i64>,
    pub enabled: Option<bool>,
    /// Replaces the stored headers wholesale; `{}` clears them.
    pub headers: Option<BTreeMap<String, serde_json::Value>>,
    /// Not patchable: an offering's identity is fixed at creation. Accepted
    /// only to be rejected with a clear `400` instead of silently dropped
    /// (alignment finding B3).
    pub provider_id: Option<serde_json::Value>,
    /// Not patchable: see `provider_id`.
    pub model_id: Option<serde_json::Value>,
}

/// Redacted: headers print names only, never values.
impl std::fmt::Debug for OfferingPatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OfferingPatch")
            .field("upstream_model_id", &self.upstream_model_id)
            .field("context_override", &self.context_override)
            .field("max_output_override", &self.max_output_override)
            .field("enabled", &self.enabled)
            .field("headers", &header_names_debug(self.headers.as_ref()))
            .field("provider_id", &self.provider_id)
            .field("model_id", &self.model_id)
            .finish()
    }
}

/// Manual price override (`PUT`, source becomes `manual` and is never
/// overwritten by a sync). Missing components are stored as NULL — unknown is
/// unknown, never 0. At least one price field must be set: an all-NULL body
/// is rejected with `400` instead of storing an all-NULL price row.
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct PriceInput {
    pub input_per_m: Option<f64>,
    pub output_per_m: Option<f64>,
    pub cache_read_per_m: Option<f64>,
    pub cache_write_per_m: Option<f64>,
    pub reasoning_per_m: Option<f64>,
    pub request_fee: Option<f64>,
    /// Defaults to `USD`.
    pub currency: Option<String>,
}

/// Response to `POST /api/sync/openrouter`: the run now continues in the
/// background. The client polls the status endpoint until `running` is false,
/// then confirms `last_run.id` matches `run_id`.
#[derive(Debug, Serialize, ToSchema)]
pub struct SyncStartView {
    /// The id the background run will record.
    pub run_id: String,
    /// The trigger answers before the run finishes, so this is always
    /// `running`.
    pub status: SyncStartStatus,
    pub started_at: String,
}

/// The only state a start response can report: the run has not finished yet.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
pub enum SyncStartStatus {
    #[serde(rename = "running")]
    Running,
}

/// One recorded sync run, as returned by the status endpoint.
#[derive(Debug, Serialize, ToSchema)]
pub struct SyncRunView {
    pub id: String,
    pub source: String,
    pub started_at: String,
    pub finished_at: String,
    /// `success`, `error`, or `stale-if-error`.
    pub status: String,
    pub model_count: i64,
    /// Run detail (raw source prices, error summary). Never secret material.
    pub detail: Option<serde_json::Value>,
}

/// `GET /api/sync/openrouter/status`.
#[derive(Debug, Serialize, ToSchema)]
pub struct SyncStatusView {
    /// The most recent completed run, when one exists.
    pub last_run: Option<SyncRunView>,
    /// True while the background sync started by the trigger is in flight.
    pub running: bool,
    /// When the in-flight run started; `None` when nothing is running.
    pub running_since: Option<String>,
    /// True when the last successful snapshot is older than the 24h TTL or
    /// does not exist.
    pub snapshot_stale: bool,
    pub ttl_hours: i64,
}

/// Parses a stored JSON array of strings; malformed storage degrades to
/// `None` rather than failing a response.
pub fn parse_modalities(raw: Option<&str>) -> Option<Vec<String>> {
    raw.and_then(|text| serde_json::from_str::<Vec<String>>(text).ok())
}

/// The display name a synced model keeps in `capabilities_json`, if any.
pub(crate) fn display_name(capabilities_json: Option<&str>) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(capabilities_json?).ok()?;
    value
        .get("display_name")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "sk-live-super-secret";
    const HEADER_VALUE: &str = "header-value-that-is-secret";

    fn header_input() -> BTreeMap<String, serde_json::Value> {
        [(
            "x-api-key".to_string(),
            serde_json::Value::String(HEADER_VALUE.to_string()),
        )]
        .into_iter()
        .collect()
    }

    /// A sealed-looking envelope: plain names, opaque values ciphertext.
    fn sealed_headers_json() -> String {
        serde_json::json!({
            "names": ["x-api-key"],
            "values": "v1:AAAAAAAAAAAAAAAA:BBBBBBBB",
        })
        .to_string()
    }

    #[test]
    fn credential_debug_prints_no_secret_or_header_values() {
        let input = CredentialInput {
            label: "primary".to_string(),
            secret: SECRET.to_string(),
            headers: Some(header_input()),
            max_concurrency: None,
            balance_usd: None,
            balance_source: None,
            balance_low_threshold: None,
            balance_gate: None,
        };
        let printed = format!("{input:?}");
        assert!(!printed.contains(SECRET), "{printed}");
        assert!(!printed.contains(HEADER_VALUE), "{printed}");
        assert!(
            printed.contains("x-api-key"),
            "names stay visible: {printed}"
        );

        let patch = CredentialPatch {
            secret: Some(SECRET.to_string()),
            headers: Some(header_input()),
            ..CredentialPatch::default()
        };
        let printed = format!("{patch:?}");
        assert!(!printed.contains(SECRET), "{printed}");
        assert!(!printed.contains(HEADER_VALUE), "{printed}");

        let row = CredentialRow {
            id: "cred-1".to_string(),
            provider_id: "prov-1".to_string(),
            label: "primary".to_string(),
            secret_cipher: "v1:AAAAAAAAAAAAAAAA:BBBBBBBB".to_string(),
            headers_json: Some(sealed_headers_json()),
            max_concurrency: None,
            balance_usd: None,
            balance_source: "manual".to_string(),
            balance_updated_at: None,
            balance_updated_by: None,
            balance_low_threshold: None,
            balance_available: None,
            balance_currency: None,
            balance_error: None,
            balance_fetched_at: None,
            balance_gate: "warn".to_string(),
            status: "unknown".to_string(),
            cooldown_until: None,
            last_tested_at: None,
            created_at: "2026-11-16T00:00:00.000Z".to_string(),
            updated_at: "2026-11-16T00:00:00.000Z".to_string(),
        };
        let printed = format!("{row:?}");
        assert!(
            !printed.contains("BBBBBBBB"),
            "no cipher material: {printed}"
        );
        assert!(!printed.contains(HEADER_VALUE), "{printed}");
        assert!(
            printed.contains("x-api-key"),
            "names stay visible: {printed}"
        );
    }

    #[test]
    fn offering_debug_prints_no_header_values() {
        let input = OfferingInput {
            provider_id: "prov-1".to_string(),
            model_id: "model-1".to_string(),
            upstream_model_id: "brain-1".to_string(),
            context_override: None,
            max_output_override: None,
            enabled: None,
            headers: Some(header_input()),
        };
        let printed = format!("{input:?}");
        assert!(!printed.contains(HEADER_VALUE), "{printed}");
        assert!(
            printed.contains("x-api-key"),
            "names stay visible: {printed}"
        );

        let patch = OfferingPatch {
            headers: Some(header_input()),
            ..OfferingPatch::default()
        };
        let printed = format!("{patch:?}");
        assert!(!printed.contains(HEADER_VALUE), "{printed}");

        let row = OfferingRow {
            id: "off-1".to_string(),
            provider_id: "prov-1".to_string(),
            model_id: "model-1".to_string(),
            upstream_model_id: "brain-1".to_string(),
            context_override: None,
            max_output_override: None,
            enabled: 1,
            route: String::new(),
            routing_json: None,
            route_removed_at: None,
            headers_json: Some(sealed_headers_json()),
            created_at: "2026-11-16T00:00:00.000Z".to_string(),
            updated_at: "2026-11-16T00:00:00.000Z".to_string(),
        };
        let printed = format!("{row:?}");
        assert!(
            !printed.contains("BBBBBBBB"),
            "no cipher material: {printed}"
        );
        assert!(!printed.contains(HEADER_VALUE), "{printed}");
    }

    #[test]
    fn empty_reasoning_lists_are_not_serialized() {
        let text = serde_json::to_string(&V1Reasoning {
            supported: true,
            efforts: Vec::new(),
            default_effort: None,
        })
        .expect("serialize");
        assert_eq!(text, r#"{"supported":true}"#);
    }

    fn price_row(
        input_per_m: Option<f64>,
        output_per_m: Option<f64>,
        request_fee: Option<f64>,
    ) -> PriceRow {
        PriceRow {
            offering_id: "off-1".to_string(),
            input_per_m,
            output_per_m,
            cache_read_per_m: None,
            cache_write_per_m: None,
            reasoning_per_m: None,
            request_fee,
            variable_price: 0,
            currency: "USD".to_string(),
            source: "manual".to_string(),
            source_url: None,
            fetched_at: None,
            updated_by: None,
            created_at: "2026-11-16T00:00:00.000Z".to_string(),
            updated_at: "2026-11-16T00:00:00.000Z".to_string(),
        }
    }

    #[test]
    fn only_a_known_zero_price_is_free() {
        assert!(price_row(Some(0.0), Some(0.0), Some(0.0)).is_free());
        assert!(price_row(Some(0.0), Some(0.0), None).is_free(), "no fee");

        assert!(
            !price_row(Some(0.0), Some(0.0), Some(0.01)).is_free(),
            "a per-request fee is a cost"
        );
        assert!(
            !price_row(None, Some(0.0), Some(0.0)).is_free(),
            "unknown input is not free"
        );
        assert!(
            !price_row(Some(0.0), None, Some(0.0)).is_free(),
            "unknown output is not free"
        );
        assert!(
            !price_row(Some(0.0), Some(0.1), Some(0.0)).is_free(),
            "a non-zero component is not free"
        );

        let mut cache = price_row(Some(0.0), Some(0.0), Some(0.0));
        cache.cache_read_per_m = Some(0.5);
        assert!(!cache.is_free(), "an explicit cache price is a cost");
        cache.cache_read_per_m = None;
        assert!(cache.is_free(), "a missing cache price inherits zero input");

        let mut variable = price_row(Some(0.0), Some(0.0), Some(0.0));
        variable.variable_price = 1;
        assert!(!variable.is_free(), "a variable price is unknown");
    }

    #[test]
    fn the_free_class_separates_free_paid_and_unknown() {
        assert_eq!(
            price_row(Some(0.0), Some(0.0), None).free_class(),
            Some(true)
        );
        assert_eq!(
            price_row(Some(2.0), Some(8.0), Some(0.1)).free_class(),
            Some(false)
        );
        assert_eq!(
            price_row(None, Some(0.0), None).free_class(),
            None,
            "unpriced is neither free nor paid"
        );

        let mut variable = price_row(Some(0.0), Some(0.0), None);
        variable.variable_price = 1;
        assert_eq!(
            variable.free_class(),
            None,
            "a variable price is neither free nor paid"
        );
    }
}
