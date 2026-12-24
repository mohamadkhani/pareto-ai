//! Provider connectors (decision D42): one declarative profile per provider
//! and kind.
//!
//! * `catalog` — fetch a URL (usually `{base}/models`) and map its entries to
//!   prices (D41) and discovery metadata.
//! * `balance` — fetch a provider-specific usage/balance URL and store the
//!   result **per credential**. Balance is advisory (`warn`, the default) with
//!   an opt-in hard gate (`block`).
//! * `health` — the endpoint the credential "Test" action calls instead of
//!   `{base}/models`.
//!
//! # Configuration
//!
//! One JSON document is stored per `(provider, kind)` in
//! `provider_connectors.config_json`. The top level carries `url`, `headers`
//! (values may reference the credential secret as `{{secret}}`),
//! `allow_private`, `follow_redirects` (off by default), and the kind-specific
//! section (`catalog`, `balance`, or `health`). Header *values* are
//! configuration, not a secret store: the
//! secret stays in `provider_credentials.secret_cipher`. The one exception is
//! the literal `{{secret}}` placeholder, which is substituted at fetch time
//! and never written anywhere else.
//!
//! # Safety rules (D42)
//!
//! * Only `http`/`https`. A redirect is refused unless the connector sets
//!   `follow_redirects: true`; then at most [`MAX_REDIRECT_HOPS`] hops are
//!   followed by hand, every hop goes through the same address guard, and the
//!   cookie jar carries the provider's gate cookie across the hops. Credential
//!   headers are only re-sent to the original host. A JavaScript browser check
//!   (`513`/`517`) is reported as `challenge` and ends the fetch; following the
//!   redirect chain again cannot pass it.
//! * Loopback (`127.0.0.0/8`, `::1`), private (`10/8`, `172.16/12`,
//!   `192.168/16`, `fc00::/7`, CGNAT), and IPv4-mapped addresses are rejected
//!   unless the connector sets `allow_private: true`.
//! * Link-local (`169.254/16`, `fe80::/10`, including the `169.254.169.254`
//!   and `fd00:ec2::254` metadata endpoints), unspecified, broadcast, and
//!   multicast addresses are always rejected.
//! * Per-kind time and size budget (D87): `balance` and `health` answer small
//!   documents under 15 s and a 1 MiB body cap; `catalog` is a whole model
//!   list, so it gets 120 s and 64 MiB. Both send `User-Agent:
//!   pareto-ai/<version>` and `Accept-Encoding: identity`.
//! * Response bodies are never logged or persisted. Errors are layer-named
//!   (`url`, `ssrf`, `resolve`, `connect`, `status`, `redirect`, `challenge`,
//!   `body`) and never carry a header value or the credential secret.
//! * A connector failure never changes prices or routing: catalog/balance work
//!   runs in its own transaction and a failed fetch writes only a
//!   `connector_runs` row.
//!
//! # Field expressions (D70)
//!
//! Every field that used to be a bare JSON Pointer is now a small numeric
//! expression: a lone path (`$.pricing.prompt`, `$.data[0].input`) or
//! arithmetic over paths and constants (`$.pricing.prompt * 1000000`,
//! `$.total_credits - $.total_usage`, `max($.balance, 0)`). [`crate::expression`]
//! owns the grammar. Fields that read a string, an array, or a boolean
//! (`entries`, `model_id`, `modalities_*`, `available`, `ok_pointer`, and the
//! read-only `context_length`/`max_output`) accept a lone path only, because
//! arithmetic on a string has no meaning. The retired `/path` JSON-Pointer
//! syntax is refused; migration `0027_expression_fields` rewrote stored
//! documents. Numeric strings are normalised (`"2$"` → `2`), and `null` or
//! unparseable text is an error, never zero (D10).

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{SqliteConnection, SqlitePool};
use utoipa::ToSchema;

use crate::catalog::{self, Actor, CatalogError, SyncPrice, SyncPriceOutcome, headers};
use crate::events;
use crate::expression::{self, Expression, ExpressionError};
use crate::secrets::SecretBox;

/// What one fetch may spend and receive, in upstream bytes (D87).
///
/// The budget is per kind because a catalog is a whole model list while a
/// balance and a health check are small documents. The cap counts upstream
/// bytes, and the sample endpoint returns the document whole: a body cut
/// mid-array or mid-string is not JSON and the dialog that picks paths from it
/// parses what it receives. The JSON response carrying that body is larger than
/// the cap, because every quote and backslash is escaped again, so a sample
/// response can approach twice the cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FetchLimits {
    /// Wall-clock budget from connect to the last body byte.
    pub timeout: Duration,
    /// Largest upstream body accepted, in bytes.
    pub max_bytes: usize,
}

impl FetchLimits {
    /// Time and size budget of one connector kind.
    pub fn for_kind(kind: ConnectorKind) -> Self {
        match kind {
            ConnectorKind::Catalog => Self {
                timeout: CATALOG_TIMEOUT,
                max_bytes: MAX_RESPONSE_BYTES,
            },
            ConnectorKind::Balance | ConnectorKind::Health => Self {
                timeout: FETCH_TIMEOUT,
                max_bytes: SMALL_RESPONSE_BYTES,
            },
        }
    }
}

/// Budget of a balance or health fetch, from connect to body: those documents
/// are a few KiB, so a slow answer is a failure worth retrying on the next tick.
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Body cap of a balance or health fetch (D87).
pub const SMALL_RESPONSE_BYTES: usize = 1024 * 1024;
/// Budget of a catalog fetch (D87). A model list is a whole document that grows
/// with the provider's catalogue: OpenRouter's measured 984 KB on 2026-12-24 and
/// models.dev's 7.4 MB, so a 15 s total deadline would fail a multi-megabyte
/// catalog on a slow link before the body arrived.
pub const CATALOG_TIMEOUT: Duration = Duration::from_secs(120);
/// Body cap of a catalog fetch (D87). Matches the other whole-document fetches
/// in this crate ([`crate::catalog::registry`], [`crate::benchmark_sync`],
/// [`crate::pricing::openrouter`]).
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
/// Balance refresh interval when the connector does not set one.
pub const DEFAULT_REFRESH_SECONDS: u64 = 900;
pub const MIN_REFRESH_SECONDS: u64 = 60;
pub const MAX_REFRESH_SECONDS: u64 = 86_400;
/// Rows kept per `(provider, kind)` in `connector_runs`.
pub const MAX_RUNS: i64 = 30;
/// The background balance job's wake-up cadence.
pub const BALANCE_TICK: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// Kinds
// ---------------------------------------------------------------------------

/// The three connector families.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectorKind {
    Catalog,
    Balance,
    Health,
}

impl ConnectorKind {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "catalog" => Some(Self::Catalog),
            "balance" => Some(Self::Balance),
            "health" => Some(Self::Health),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Catalog => "catalog",
            Self::Balance => "balance",
            Self::Health => "health",
        }
    }
}

// ---------------------------------------------------------------------------
// Configuration shapes
// ---------------------------------------------------------------------------

/// The document stored in `provider_connectors.config_json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct ConnectorConfig {
    /// Absolute `http(s)` URL, or a path beginning with `/` resolved against
    /// the provider's `base_url` origin.
    pub url: String,
    /// Extra headers merged over the credential's headers. Values may contain
    /// `{{secret}}`.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Allow loopback and private destinations (local test providers only).
    #[serde(default)]
    pub allow_private: bool,
    /// Opt in to following redirects, keeping cookies across the hops of one
    /// fetch (D42). Off by default: redirects are refused, as before. This
    /// carries the redirect-and-cookie handshake some WAFs require; it cannot
    /// pass a JavaScript browser check (513/517), which is reported as its own
    /// error and never retried.
    #[serde(default)]
    pub follow_redirects: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog: Option<CatalogConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance: Option<BalanceConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<HealthConfig>,
}

/// Price mapping plus discovery metadata (D41).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct CatalogConfig {
    /// JSON Pointer to the array of model entries.
    pub entries: String,
    /// Pointer to the upstream model id inside each entry.
    pub model_id: String,
    #[serde(default)]
    pub input: Option<String>,
    #[serde(default)]
    pub output: Option<String>,
    #[serde(default)]
    pub cache_read: Option<String>,
    #[serde(default)]
    pub cache_write: Option<String>,
    #[serde(default)]
    pub reasoning: Option<String>,
    /// How the published numbers are expressed (D44). One unit object applies
    /// to every price component of this connector.
    #[serde(default)]
    pub unit: PriceUnit,
    #[serde(default)]
    pub modalities_input: Option<String>,
    #[serde(default)]
    pub modalities_output: Option<String>,
    #[serde(default)]
    pub context_length: Option<String>,
    #[serde(default)]
    pub max_output: Option<String>,
    /// Pointer to the accepted-parameter names of an entry (an array such as
    /// `supported_parameters`; D67). Its presence on an offering is what a
    /// provider *declares* about reasoning; absent means it declares nothing.
    #[serde(default)]
    pub supported_parameters: Option<String>,
    /// Run the price refresh after a successful discovery **apply**.
    #[serde(default)]
    pub apply_on_discovery: bool,
    /// Optional catalog refresh cadence; absent means on demand only.
    #[serde(default)]
    pub refresh_seconds: Option<u64>,
}

/// How a provider expresses its numbers, and what the UI should show (D44).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PriceUnit {
    /// `per_million_tokens`, `per_token`, or `custom`.
    #[serde(default)]
    pub source: UnitSource,
    /// Applied only when `source = custom`; e.g. `0.01` for prices quoted in
    /// cents. A non-positive or non-finite value makes the entry unpriced and
    /// raises a preview warning.
    #[serde(default = "one")]
    pub multiplier: f64,
    /// ISO currency of the raw numbers. Non-USD values only feed routing when
    /// `fx_to_usd` is supplied.
    #[serde(default = "usd")]
    pub currency: String,
    /// Static conversion to USD; no live FX feed exists.
    #[serde(default)]
    pub fx_to_usd: Option<f64>,
    /// Symbol and decimals for the price table.
    #[serde(default)]
    pub display: PriceDisplay,
    /// Free-text reminder shown by the UI (e.g. "quoted in cents — verify
    /// against an invoice").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl Default for PriceUnit {
    fn default() -> Self {
        Self {
            source: UnitSource::PerMillionTokens,
            multiplier: 1.0,
            currency: "USD".to_string(),
            fx_to_usd: None,
            display: PriceDisplay::default(),
            note: None,
        }
    }
}

/// The base unit before the optional multiplier.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnitSource {
    PerToken,
    #[default]
    PerMillionTokens,
    Custom,
}

/// Display hints for the price table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct PriceDisplay {
    #[serde(default = "dollar")]
    pub symbol: String,
    #[serde(default = "four")]
    pub decimals: u8,
}

impl Default for PriceDisplay {
    fn default() -> Self {
        Self {
            symbol: "$".to_string(),
            decimals: 4,
        }
    }
}

fn one() -> f64 {
    1.0
}

/// `multiplier` only means something for `custom`; saying so beats silently
/// ignoring an operator's number.
fn non_custom_multiplier_warning(multiplier: f64) -> Option<String> {
    (multiplier != 1.0)
        .then(|| format!("unit.multiplier {multiplier} is ignored unless unit.source is custom"))
}

fn usd() -> String {
    "USD".to_string()
}

fn dollar() -> String {
    "$".to_string()
}

fn four() -> u8 {
    4
}

/// Balance document pointers (all relative to the response root).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct BalanceConfig {
    /// Numeric expression for the remaining balance; required. A lone path
    /// (`$.balance`) is the common case; `$.total_credits - $.total_usage`
    /// replaces the old `subtract` field (D70).
    pub balance: String,
    #[serde(default)]
    pub available: Option<String>,
    /// Literal currency or a pointer to a currency string. When absent the
    /// unit's `currency` applies. Default `USD`.
    #[serde(default)]
    pub currency: Option<String>,
    #[serde(default)]
    pub period_spend: Option<String>,
    #[serde(default)]
    pub burn_rate: Option<String>,
    #[serde(default)]
    pub days_remaining: Option<String>,
    /// How the published balance/spend numbers are expressed (D52). The
    /// multiplier applies to `balance`, `period_spend`, and `burn_rate`;
    /// `days_remaining` is a count of days and is never scaled.
    #[serde(default)]
    pub unit: BalanceUnit,
    /// Refresh cadence; default 900, bounded to 60…86 400.
    #[serde(default)]
    pub refresh_seconds: Option<u64>,
}

/// A balance unit: the catalog's [`PriceUnit`] without the token base, because
/// a balance is a plain amount of money rather than a price per token.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct BalanceUnit {
    /// Applied to `balance`, `period_spend`, and `burn_rate`; e.g. `0.01` for
    /// an amount quoted in cents. A non-positive or non-finite value makes the
    /// balance unavailable and raises a warning.
    #[serde(default = "one")]
    pub multiplier: f64,
    /// ISO currency of the published numbers (used when the `currency`
    /// pointer/literal is absent). Non-USD values only feed routing and the
    /// balance gate when `fx_to_usd` is supplied.
    #[serde(default = "usd")]
    pub currency: String,
    /// Static conversion to USD; no live FX feed exists.
    #[serde(default)]
    pub fx_to_usd: Option<f64>,
    /// Symbol and decimals for the balance display.
    #[serde(default)]
    pub display: PriceDisplay,
    /// Free-text reminder shown by the UI (e.g. "quoted in cents — verify
    /// against an invoice").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl Default for BalanceUnit {
    fn default() -> Self {
        Self {
            multiplier: 1.0,
            currency: "USD".to_string(),
            fx_to_usd: None,
            display: PriceDisplay {
                symbol: "$".to_string(),
                decimals: 2,
            },
            note: None,
        }
    }
}

/// Health connector options.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct HealthConfig {
    /// Optional pointer whose truthy value means healthy. A 2xx response is
    /// healthy when the pointer is absent.
    #[serde(default)]
    pub ok_pointer: Option<String>,
}

impl ConnectorConfig {
    /// Validates the document for its kind and normalizes nothing else.
    /// Failure mode: [`ConnectorError::Invalid`] naming the offending field.
    pub fn validate(&self, kind: ConnectorKind) -> Result<(), ConnectorError> {
        self.validate_connection()?;
        match kind {
            ConnectorKind::Catalog => {
                let catalog = self.catalog.as_ref().ok_or_else(|| {
                    ConnectorError::Invalid("a catalog connector needs a catalog section".into())
                })?;
                validate_path(&catalog.entries, "catalog.entries")?;
                validate_path(&catalog.model_id, "catalog.model_id")?;
                for (value, field) in [
                    (&catalog.input, "catalog.input"),
                    (&catalog.output, "catalog.output"),
                    (&catalog.cache_read, "catalog.cache_read"),
                    (&catalog.cache_write, "catalog.cache_write"),
                    (&catalog.reasoning, "catalog.reasoning"),
                ] {
                    if let Some(pointer) = value {
                        validate_numeric(pointer, field)?;
                    }
                }
                for (value, field) in [
                    (&catalog.modalities_input, "catalog.modalities_input"),
                    (&catalog.modalities_output, "catalog.modalities_output"),
                    (&catalog.context_length, "catalog.context_length"),
                    (&catalog.max_output, "catalog.max_output"),
                ] {
                    if let Some(pointer) = value {
                        validate_path(pointer, field)?;
                    }
                }
                if catalog.input.is_none() && catalog.output.is_none() {
                    return Err(ConnectorError::Invalid(
                        "catalog mapping needs at least one of input or output".to_string(),
                    ));
                }
                if catalog.unit.currency.trim().is_empty() {
                    return Err(ConnectorError::Invalid(
                        "catalog.unit.currency must not be empty".to_string(),
                    ));
                }
                if catalog.unit.display.symbol.trim().is_empty() {
                    return Err(ConnectorError::Invalid(
                        "catalog.unit.display.symbol must not be empty".to_string(),
                    ));
                }
                if catalog.unit.display.decimals > 8 {
                    return Err(ConnectorError::Invalid(
                        "catalog.unit.display.decimals must be at most 8".to_string(),
                    ));
                }
                if let Some(seconds) = catalog.refresh_seconds {
                    validate_refresh_seconds(seconds, "catalog.refresh_seconds")?;
                }
            }
            ConnectorKind::Balance => {
                let balance = self.balance.as_ref().ok_or_else(|| {
                    ConnectorError::Invalid("a balance connector needs a balance section".into())
                })?;
                validate_numeric(&balance.balance, "balance.balance")?;
                if let Some(pointer) = balance.available.as_deref() {
                    validate_path(pointer, "balance.available")?;
                }
                for (value, field) in [
                    (&balance.period_spend, "balance.period_spend"),
                    (&balance.burn_rate, "balance.burn_rate"),
                    (&balance.days_remaining, "balance.days_remaining"),
                ] {
                    if let Some(pointer) = value {
                        validate_numeric(pointer, field)?;
                    }
                }
                if balance.unit.currency.trim().is_empty() {
                    return Err(ConnectorError::Invalid(
                        "balance.unit.currency must not be empty".to_string(),
                    ));
                }
                if balance.unit.display.symbol.trim().is_empty() {
                    return Err(ConnectorError::Invalid(
                        "balance.unit.display.symbol must not be empty".to_string(),
                    ));
                }
                if balance.unit.display.decimals > 8 {
                    return Err(ConnectorError::Invalid(
                        "balance.unit.display.decimals must be at most 8".to_string(),
                    ));
                }
                if let Some(pointer) = balance.currency.as_deref()
                    && pointer.trim_start().starts_with('$')
                {
                    validate_path(pointer, "balance.currency")?;
                }
                if let Some(seconds) = balance.refresh_seconds {
                    validate_refresh_seconds(seconds, "balance.refresh_seconds")?;
                }
            }
            ConnectorKind::Health => {
                if let Some(pointer) = self
                    .health
                    .as_ref()
                    .and_then(|health| health.ok_pointer.as_deref())
                {
                    validate_path(pointer, "health.ok_pointer")?;
                }
            }
        }
        Ok(())
    }

    /// URL, headers, and nothing else. `sample` fetches the raw document and
    /// never applies the mapping, so an empty mapping must still be sampleable.
    /// Failure mode: [`ConnectorError::Invalid`] naming the field.
    pub fn validate_for_sample(&self) -> Result<(), ConnectorError> {
        self.validate_connection()
    }

    /// Lenient validation for `test`/preview: present fields must be
    /// well-formed, while missing required fields come back as warnings for
    /// the operator instead of a global error. Failure mode:
    /// [`ConnectorError::Invalid`] only for a malformed present field.
    pub fn validate_present(&self, kind: ConnectorKind) -> Result<Vec<String>, ConnectorError> {
        self.validate_connection()?;
        let mut warnings = Vec::new();
        match kind {
            ConnectorKind::Catalog => {
                let Some(catalog) = self.catalog.as_ref() else {
                    return Ok(vec![
                        "this document has no catalog mapping; add one to preview prices"
                            .to_string(),
                    ]);
                };
                for (value, field) in [
                    (Some(catalog.entries.to_string()), "catalog.entries"),
                    (Some(catalog.model_id.to_string()), "catalog.model_id"),
                ] {
                    match value.filter(|value| !value.trim().is_empty()) {
                        Some(pointer) => validate_path(&pointer, field)?,
                        None => warnings.push(format!(
                            "set {field} before previewing; it is required for an extraction"
                        )),
                    }
                }
                for (value, field, numeric) in [
                    (catalog.input.as_deref(), "catalog.input", Some(true)),
                    (catalog.output.as_deref(), "catalog.output", Some(true)),
                    (
                        catalog.cache_read.as_deref(),
                        "catalog.cache_read",
                        Some(true),
                    ),
                    (
                        catalog.cache_write.as_deref(),
                        "catalog.cache_write",
                        Some(true),
                    ),
                    (
                        catalog.reasoning.as_deref(),
                        "catalog.reasoning",
                        Some(true),
                    ),
                    (
                        catalog.modalities_input.as_deref(),
                        "catalog.modalities_input",
                        Some(false),
                    ),
                    (
                        catalog.modalities_output.as_deref(),
                        "catalog.modalities_output",
                        Some(false),
                    ),
                    (
                        catalog.context_length.as_deref(),
                        "catalog.context_length",
                        Some(false),
                    ),
                    (
                        catalog.max_output.as_deref(),
                        "catalog.max_output",
                        Some(false),
                    ),
                ] {
                    match value {
                        Some(pointer) if pointer.trim().is_empty() => {
                            warnings.push(format!(
                                "set {field} before previewing; it is required for an extraction"
                            ));
                        }
                        Some(pointer) => match numeric {
                            Some(true) => validate_numeric(pointer, field)?,
                            _ => validate_path(pointer, field)?,
                        },
                        None => {}
                    }
                }
                if catalog.input.is_none() && catalog.output.is_none() {
                    warnings.push(
                        "set input or output to preview prices; without one the extracted prices stay empty"
                            .to_string(),
                    );
                }
                // A price pointer that repeats the entries path was probably
                // picked before `entries` was set. It is read inside one entry,
                // so it can never resolve; name the relative form instead of
                // letting every entry fail on its own.
                for (value, field) in [
                    (catalog.input.as_deref(), "catalog.input"),
                    (catalog.output.as_deref(), "catalog.output"),
                    (catalog.cache_read.as_deref(), "catalog.cache_read"),
                    (catalog.cache_write.as_deref(), "catalog.cache_write"),
                    (catalog.reasoning.as_deref(), "catalog.reasoning"),
                    (
                        catalog.modalities_input.as_deref(),
                        "catalog.modalities_input",
                    ),
                    (
                        catalog.modalities_output.as_deref(),
                        "catalog.modalities_output",
                    ),
                    (catalog.context_length.as_deref(), "catalog.context_length"),
                    (catalog.max_output.as_deref(), "catalog.max_output"),
                ] {
                    if let Some(pointer) = value
                        && let Some(relative) = entry_relative_hint(&catalog.entries, pointer)
                    {
                        warnings.push(format!(
                            "{field} repeats the entries path ({}); each entry is read on its own, so use {relative}",
                            catalog.entries.trim()
                        ));
                    }
                }
                if !catalog.unit.currency.trim().is_empty()
                    && catalog.unit.display.symbol.trim().is_empty()
                {
                    warnings.push(
                        "set catalog.unit.display.symbol so converted prices are readable"
                            .to_string(),
                    );
                }
                if let Some(seconds) = catalog.refresh_seconds {
                    validate_refresh_seconds(seconds, "catalog.refresh_seconds")?;
                }
            }
            ConnectorKind::Balance => {
                let Some(balance) = self.balance.as_ref() else {
                    return Ok(vec![
                        "this document has no balance section; add one to preview a balance"
                            .to_string(),
                    ]);
                };
                match Some(balance.balance.trim()).filter(|value| !value.is_empty()) {
                    Some(pointer) => validate_numeric(pointer, "balance.balance")?,
                    None => warnings.push(
                        "set balance.balance before previewing; it is required for an extraction"
                            .to_string(),
                    ),
                }
                for (value, field, numeric) in [
                    (
                        balance.available.as_deref(),
                        "balance.available",
                        Some(false),
                    ),
                    (
                        balance.period_spend.as_deref(),
                        "balance.period_spend",
                        Some(true),
                    ),
                    (
                        balance.burn_rate.as_deref(),
                        "balance.burn_rate",
                        Some(true),
                    ),
                    (
                        balance.days_remaining.as_deref(),
                        "balance.days_remaining",
                        Some(true),
                    ),
                ] {
                    match value {
                        Some(pointer) if pointer.trim().is_empty() => {
                            warnings.push(format!(
                                "set {field} before previewing; it is required for an extraction"
                            ));
                        }
                        Some(pointer) => match numeric {
                            Some(true) => validate_numeric(pointer, field)?,
                            _ => validate_path(pointer, field)?,
                        },
                        None => {}
                    }
                }
                if let Some(seconds) = balance.refresh_seconds {
                    validate_refresh_seconds(seconds, "balance.refresh_seconds")?;
                }
            }
            ConnectorKind::Health => {
                if let Some(pointer) = self
                    .health
                    .as_ref()
                    .and_then(|health| health.ok_pointer.as_deref())
                    && !pointer.trim().is_empty()
                {
                    validate_path(pointer, "health.ok_pointer")?;
                }
            }
        }
        Ok(warnings)
    }

    /// URL and header checks shared by every entry point.
    fn validate_connection(&self) -> Result<(), ConnectorError> {
        if self.url.trim().is_empty() {
            return Err(ConnectorError::Invalid("url must not be empty".to_string()));
        }
        for (name, value) in &self.headers {
            let map = BTreeMap::from([(name.clone(), Value::String(value.clone()))]);
            headers::normalize(&map).map_err(|error| ConnectorError::Invalid(error.to_string()))?;
        }
        Ok(())
    }

    /// The configured refresh cadence for a kind (balance default 900 s;
    /// catalog is disabled unless configured).
    pub fn refresh_seconds(&self, kind: ConnectorKind) -> Option<u64> {
        match kind {
            ConnectorKind::Balance => Some(
                self.balance
                    .as_ref()
                    .and_then(|balance| balance.refresh_seconds)
                    .unwrap_or(DEFAULT_REFRESH_SECONDS),
            ),
            ConnectorKind::Catalog => self.catalog.as_ref().and_then(|c| c.refresh_seconds),
            ConnectorKind::Health => None,
        }
    }
}

fn validate_refresh_seconds(seconds: u64, field: &str) -> Result<(), ConnectorError> {
    if (MIN_REFRESH_SECONDS..=MAX_REFRESH_SECONDS).contains(&seconds) {
        Ok(())
    } else {
        Err(ConnectorError::Invalid(format!(
            "{field} must be between {MIN_REFRESH_SECONDS} and {MAX_REFRESH_SECONDS} seconds (got {seconds})"
        )))
    }
}

/// Rejects a field that must be a lone path (`$.id`, `$.data[0].input`).
fn validate_path(pointer: &str, field: &str) -> Result<(), ConnectorError> {
    FieldExpr::path(pointer, field).map(|_| ())
}

/// Rejects a field that must be a numeric expression; paths inside it are
/// checked when the document is evaluated.
fn validate_numeric(pointer: &str, field: &str) -> Result<(), ConnectorError> {
    FieldExpr::numeric(pointer, field).map(|_| ())
}

/// The entry-relative form of a pointer that wrongly repeats the `entries`
/// path: entries `$.models` and pointer `$.models[1].input` give `$.input`.
/// `None` when the pointer does not repeat the prefix.
fn entry_relative_hint(entries: &str, pointer: &str) -> Option<String> {
    let entries = entries.trim();
    let pointer = pointer.trim();
    if entries.is_empty() || pointer == entries {
        return None;
    }
    let rest = pointer.strip_prefix(entries)?;
    let rest = if let Some(rest) = rest.strip_prefix('[') {
        let close = rest.find(']')?;
        &rest[close + 1..]
    } else {
        rest.strip_prefix('.')?
    };
    if rest.is_empty() {
        return None;
    }
    Some(format!("${rest}"))
}

// ---------------------------------------------------------------------------
// Templates
// ---------------------------------------------------------------------------

/// One selectable connector template: plain configuration, fully editable.
/// A template carries one config per kind because the catalog and balance
/// endpoints usually differ (OpenRouter: `/models` vs `/api/v1/credits`).
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ConnectorTemplate {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub configs: ConnectorTemplateConfigs,
}

/// The per-kind documents a template prefills.
#[derive(Debug, Clone, Default, Serialize, ToSchema)]
pub struct ConnectorTemplateConfigs {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog: Option<ConnectorConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance: Option<ConnectorConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<ConnectorConfig>,
}

fn catalog_only(config: ConnectorConfig) -> ConnectorTemplateConfigs {
    ConnectorTemplateConfigs {
        catalog: Some(config),
        balance: None,
        health: None,
    }
}

/// The shipped templates. They are configuration documents, never code.
pub fn templates() -> Vec<ConnectorTemplate> {
    let openrouter = ConnectorConfig {
        url: "https://openrouter.ai/api/v1/models".to_string(),
        headers: BTreeMap::new(),
        allow_private: false,
        follow_redirects: false,
        catalog: Some(CatalogConfig {
            entries: "$.data".to_string(),
            model_id: "$.id".to_string(),
            input: Some("$.pricing.prompt".to_string()),
            output: Some("$.pricing.completion".to_string()),
            cache_read: Some("$.pricing.input_cache_read".to_string()),
            cache_write: Some("$.pricing.input_cache_write".to_string()),
            reasoning: Some("$.pricing.internal_reasoning".to_string()),
            unit: PriceUnit {
                source: UnitSource::PerToken,
                multiplier: 1.0,
                currency: "USD".to_string(),
                fx_to_usd: None,
                display: PriceDisplay {
                    symbol: "$".to_string(),
                    decimals: 4,
                },
                note: None,
            },
            modalities_input: Some("$.architecture.input_modalities".to_string()),
            modalities_output: Some("$.architecture.output_modalities".to_string()),
            context_length: Some("$.context_length".to_string()),
            max_output: Some("$.top_provider.max_completion_tokens".to_string()),
            supported_parameters: None,
            apply_on_discovery: false,
            refresh_seconds: None,
        }),
        balance: None,
        health: None,
    };
    let openrouter_balance = ConnectorConfig {
        // `/api/v1/credits` reports purchased credits and lifetime usage, not a
        // remaining balance: remaining = total_credits − total_usage.
        url: "/api/v1/credits".to_string(),
        headers: BTreeMap::new(),
        allow_private: false,
        follow_redirects: false,
        catalog: None,
        balance: Some(BalanceConfig {
            balance: "$.data.total_credits - $.data.total_usage".to_string(),
            available: None,
            currency: Some("USD".to_string()),
            period_spend: Some("$.data.total_usage".to_string()),
            burn_rate: None,
            days_remaining: None,
            unit: BalanceUnit::default(),
            refresh_seconds: Some(DEFAULT_REFRESH_SECONDS),
        }),
        health: None,
    };
    let generic = ConnectorConfig {
        url: "/models".to_string(),
        headers: BTreeMap::new(),
        allow_private: false,
        follow_redirects: false,
        catalog: Some(CatalogConfig {
            entries: "$.data".to_string(),
            model_id: "$.id".to_string(),
            input: Some("$.pricing.input".to_string()),
            output: Some("$.pricing.output".to_string()),
            cache_read: None,
            cache_write: None,
            reasoning: None,
            unit: PriceUnit::default(),
            modalities_input: None,
            modalities_output: None,
            context_length: None,
            max_output: None,
            supported_parameters: None,
            apply_on_discovery: false,
            refresh_seconds: None,
        }),
        balance: None,
        health: None,
    };
    vec![
        ConnectorTemplate {
            id: "openrouter_per_token",
            label: "OpenRouter (per token)",
            description: "OpenRouter publishes USD strings per token; the engine multiplies by 1e6. Balance comes from /api/v1/credits: remaining = total_credits − total_usage.",
            configs: ConnectorTemplateConfigs {
                catalog: Some(openrouter),
                balance: Some(openrouter_balance),
                health: None,
            },
        },
        ConnectorTemplate {
            id: "generic_pricing_object",
            label: "Generic pricing object",
            description: "Best-effort default for `/data[].pricing.{input,output}` in USD per million tokens.",
            configs: catalog_only(generic),
        },
    ]
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum ConnectorError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    #[error("{0} not found")]
    NotFound(&'static str),
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Upstream(String),
}

impl ConnectorError {
    pub fn into_api_error(self, rid: Option<String>) -> crate::error::ApiError {
        use crate::error::ApiError;
        use axum::http::StatusCode;
        match self {
            Self::Catalog(error) => error.into_api_error(rid),
            Self::NotFound(what) => ApiError::not_found(what).with_request_id(rid),
            Self::Invalid(message) => ApiError::bad_request(message).with_request_id(rid),
            Self::Upstream(message) => {
                ApiError::custom(StatusCode::BAD_GATEWAY, "upstream_error", message)
                    .with_request_id(rid)
            }
            Self::Db(error) => ApiError::internal("provider connector", error).with_request_id(rid),
        }
    }
}

/// Why a fetch failed. Every message names only the layer.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FetchError {
    #[error("url: {0}")]
    InvalidUrl(String),
    #[error("ssrf: {0}")]
    Blocked(String),
    #[error("resolve: the host could not be resolved")]
    Resolve,
    #[error("connect: the provider could not be reached")]
    Connect,
    /// The fetch used its whole budget without finishing. Carries the budget so
    /// the message reports the one that applied (D87: the catalog budget is
    /// `CATALOG_TIMEOUT`, the others `FETCH_TIMEOUT`).
    #[error("timeout: the provider did not answer within {} seconds", .0.as_secs())]
    Timeout(Duration),
    #[error("status: the provider returned HTTP {0}")]
    Status(u16),
    /// A WAF browser check (513/517). Distinct from [`Self::Status`] so the
    /// operator sees what the page asked for, and never retried: following the
    /// redirect chain again cannot pass a JavaScript challenge.
    #[error(
        "challenge: the provider returned HTTP {status}{}; it requires a JavaScript browser \
         check the connector cannot pass",
        title_note(.title)
    )]
    Challenge { status: u16, title: Option<String> },
    #[error("redirect: the chain exceeds the {0}-hop cap or loops")]
    RedirectLimit(usize),
    /// The body passed the fetch's cap. The cap is per kind (D87), so the
    /// message reports the one that applied.
    #[error("body: the response exceeds the {} MiB cap", .0 / (1024 * 1024))]
    TooLarge(usize),
    #[error("body: the response could not be read")]
    Body,
    #[error("header: {0}")]
    Header(String),
}

/// Formats the optional HTML page title for [`FetchError::Challenge`], bounded
/// by [`html_title`] so a message stays one line.
fn title_note(title: &Option<String>) -> String {
    match title {
        Some(title) => format!(" (page title: {title})"),
        None => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Rows and views
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ConnectorRow {
    pub kind: String,
    pub config_json: String,
    pub enabled: i64,
    pub updated_by: Option<String>,
    pub updated_at: String,
}

impl ConnectorRow {
    pub fn config(&self) -> Result<ConnectorConfig, ConnectorError> {
        serde_json::from_str(&self.config_json).map_err(|_| {
            ConnectorError::Invalid(format!("stored {} connector config is corrupt", self.kind))
        })
    }
}

/// A compact connector entry on `GET /api/providers`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ConnectorSummary {
    pub kind: String,
    pub enabled: bool,
    pub updated_at: String,
}

/// `GET /api/providers/{id}/connectors/{kind}`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ConnectorView {
    pub provider_id: String,
    pub kind: String,
    pub configured: bool,
    pub enabled: bool,
    pub config: Option<ConnectorConfig>,
    pub updated_at: Option<String>,
    pub updated_by: Option<String>,
}

/// Input of `PUT /api/providers/{id}/connectors/{kind}`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ConnectorPut {
    pub config: ConnectorConfig,
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// `POST .../sample` and `.../test` accept an optional draft config.
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct ConnectorDraft {
    #[serde(default)]
    pub config: Option<ConnectorConfig>,
    #[serde(default)]
    pub credential_id: Option<String>,
}

/// `POST .../sample` response: the raw document. It is bounded by
/// [`MAX_RESPONSE_BYTES`] of upstream bytes, and the serialized response is
/// larger once those bytes are escaped into the `body` string, so this view is
/// not capped at [`MAX_RESPONSE_BYTES`] on the wire.
#[derive(Debug, Serialize, ToSchema)]
pub struct SampleView {
    pub kind: String,
    pub url: String,
    pub status: u16,
    pub bytes: usize,
    pub body: String,
    pub fetched_at: String,
}

/// One resolved catalog entry in the test preview.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CatalogSample {
    pub model_id: Option<String>,
    pub input_per_m: Option<f64>,
    pub output_per_m: Option<f64>,
    pub cache_read_per_m: Option<f64>,
    pub cache_write_per_m: Option<f64>,
    pub reasoning_per_m: Option<f64>,
    /// The provider's own numbers, before unit conversion (D44).
    pub raw: PriceSet,
    /// The numbers after the unit conversion, in the unit's currency.
    pub converted_per_m: PriceSet,
    /// Per-entry conversion warnings ("check the unit", non-USD without FX).
    pub warnings: Vec<String>,
    /// The stored currency: `USD` when routable, otherwise the source code.
    pub currency: String,
    /// False for a non-USD currency without a usable `fx_to_usd`.
    pub routable: bool,
    pub variable_price: bool,
    pub error: Option<String>,
}

/// `POST .../test` response. Writes nothing.
#[derive(Debug, Serialize, ToSchema)]
pub struct ConnectorTestView {
    pub kind: String,
    pub ok: bool,
    pub url: String,
    pub entries_seen: Option<usize>,
    pub matched: Option<usize>,
    pub skipped: Option<usize>,
    pub samples: Vec<CatalogSample>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    /// The unit's (or balance's) currency, echoed for the UI (D44).
    pub currency: Option<String>,
    pub balance: Option<ExtractedBalance>,
    pub health: Option<ExtractedHealth>,
}

/// `POST /api/providers/{id}/prices/refresh`.
#[derive(Debug, Serialize, ToSchema)]
pub struct PriceRefreshView {
    pub ok: bool,
    pub provider_id: String,
    pub run_id: Option<String>,
    pub entries_seen: usize,
    pub created: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub skipped_manual: usize,
    pub skipped_unresolved: usize,
    pub source_url: String,
    pub fetched_at: String,
    pub error: Option<String>,
}

/// `POST .../balance/refresh`.
#[derive(Debug, Serialize, ToSchema)]
pub struct BalanceRefreshView {
    pub ok: bool,
    pub credential_id: String,
    pub available: bool,
    pub balance_usd: Option<f64>,
    pub currency: String,
    /// The number the balance expression produced, before the unit
    /// multiplier (D52).
    pub raw: Option<f64>,
    /// `raw × unit.multiplier`, in the source currency.
    pub converted: Option<f64>,
    /// False for a non-USD balance without FX; routing and the gate ignore it.
    pub routable: bool,
    pub period_spend: Option<f64>,
    pub burn_rate: Option<f64>,
    pub days_remaining: Option<f64>,
    pub warnings: Vec<String>,
    pub error: Option<String>,
    pub fetched_at: String,
}

/// `POST /api/providers/{id}/balances/refresh`.
#[derive(Debug, Serialize, ToSchema)]
pub struct ProviderBalancesView {
    pub provider_id: String,
    pub refreshed: usize,
    pub failed: usize,
    pub results: Vec<BalanceRefreshView>,
}

// ---------------------------------------------------------------------------
// Field expressions (D70)
// ---------------------------------------------------------------------------

/// One configured field, parsed once per document and evaluated per entry.
///
/// The operator writes either a lone path (`$.id`, `$.pricing.prompt`) or a
/// numeric expression around one or more paths. Compiling at validation time
/// means a malformed field is refused by `PUT`, never discovered mid-refresh.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldExpr {
    source: String,
    parsed: Expression,
}

impl FieldExpr {
    /// Compiles `source` as a lone path. Failure mode:
    /// [`ConnectorError::Invalid`] naming `field` and the offending column.
    fn path(source: &str, field: &str) -> Result<Self, ConnectorError> {
        let parsed =
            expression::parse(source).map_err(|error| invalid_field(field, source, &error))?;
        if !expression::is_single_path(&parsed) {
            return Err(ConnectorError::Invalid(format!(
                "{field} must be a single path such as $.id, not a calculation (got {source:?})"
            )));
        }
        Ok(Self {
            source: source.to_string(),
            parsed,
        })
    }

    /// Compiles `source` as a numeric expression. Failure mode:
    /// [`ConnectorError::Invalid`] naming `field` and the offending column.
    fn numeric(source: &str, field: &str) -> Result<Self, ConnectorError> {
        let parsed =
            expression::parse(source).map_err(|error| invalid_field(field, source, &error))?;
        Ok(Self {
            source: source.to_string(),
            parsed,
        })
    }

    /// The configured text, for error messages and the preview table.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Evaluates the field against `document` as a finite number.
    fn evaluate(&self, document: &Value) -> Result<f64, ExpressionError> {
        expression::evaluate(&self.parsed, document)
    }

    /// Resolves a lone path to the raw JSON value.
    fn value<'a>(&self, document: &'a Value) -> Option<&'a Value> {
        expression::resolve_value(&self.parsed, document).ok()
    }
}

fn invalid_field(field: &str, source: &str, error: &ExpressionError) -> ConnectorError {
    ConnectorError::Invalid(format!("{field} {source:?}: {error}"))
}

/// A number or integer read from an already resolved JSON value.
fn integer(value: &Value) -> Option<i64> {
    let number = expression::number_from_value(value).ok()?;
    // `i64::MAX as f64` rounds up to 2^63, which is outside `i64`, so a value
    // of exactly 2^63 used to pass and then saturate. Compare against 2^63
    // itself, exclusive.
    const LIMIT: f64 = 9_223_372_036_854_775_808.0; // 2^63
    if number.fract() != 0.0 || !(-LIMIT..LIMIT).contains(&number) {
        return None;
    }
    Some(number as i64)
}

fn boolean(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(value) => Some(*value),
        Value::Number(number) => number.as_f64().map(|value| value != 0.0),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" | "available" => Some(true),
            "false" | "no" | "0" | "unavailable" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn string_of(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// A list of non-empty strings from an array (D67: the accepted-parameter
/// names an entry declares). A non-array is `None`.
fn strings_of(value: &Value) -> Option<Vec<String>> {
    let Value::Array(items) = value else {
        return None;
    };
    let list: Vec<String> = items
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect();
    (!list.is_empty()).then_some(list)
}

fn modalities_of(value: &Value) -> Option<Vec<String>> {
    match value {
        Value::Array(items) => {
            let list: Vec<String> = items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_string)
                .collect();
            (!list.is_empty()).then_some(list)
        }
        Value::String(text) if !text.trim().is_empty() => Some(vec![text.trim().to_string()]),
        _ => None,
    }
}

/// One resolved price component, before unit conversion. Copy so a single
/// resolution can feed both the error list and the sample row; the message is
/// built from the field's own [`FieldExpr::source`] at the use site.
#[derive(Debug, Clone, Copy, PartialEq)]
enum PriceField {
    NotConfigured,
    Missing,
    NonNumeric,
    Number(f64),
    Variable,
}

fn price_field(entry: &Value, expression: Option<&FieldExpr>) -> PriceField {
    let Some(expression) = expression else {
        return PriceField::NotConfigured;
    };
    match expression.evaluate(entry) {
        Ok(value) if value < 0.0 => PriceField::Variable,
        Ok(value) => PriceField::Number(value),
        Err(ExpressionError::MissingPath { .. }) => PriceField::Missing,
        Err(_) => PriceField::NonNumeric,
    }
}

/// The reason a price field failed, for the preview. `None` when the field
/// produced a number (or was not configured).
fn price_field_error(
    entry: &Value,
    expression: Option<&FieldExpr>,
    field: &str,
    model_id: &str,
) -> Option<String> {
    let expression = expression?;
    match expression.evaluate(entry) {
        Ok(_) => None,
        Err(ExpressionError::MissingPath { path }) => Some(format!(
            "{model_id}: {field} {path} is missing from the response"
        )),
        Err(error) => Some(format!(
            "{model_id}: {field} {:?}: {error}",
            expression.source()
        )),
    }
}

/// The prices a connector published, in the provider's own numbers and unit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, ToSchema)]
pub struct PriceSet {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

/// The conversion a `PriceUnit` declares, resolved once per document.
struct UnitConversion {
    /// Multiplier applied after the base unit (`1e6`, `1`, or `custom`).
    factor: f64,
    /// Source currency, upper-cased.
    currency: String,
    /// True when the converted number is USD and may feed routing.
    routable: bool,
    warnings: Vec<String>,
}

impl UnitConversion {
    fn new(unit: &PriceUnit) -> Self {
        // D44: per-token × 1e6, per-million × 1, custom × multiplier. The
        // multiplier is what expresses a per-million feed quoted in cents
        // (`custom` + 0.01); it is ignored for the two standard sources.
        let currency = unit.currency.trim().to_ascii_uppercase();
        let (base, multiplier_warning) = match unit.source {
            UnitSource::PerToken => (1_000_000.0, non_custom_multiplier_warning(unit.multiplier)),
            UnitSource::PerMillionTokens => (1.0, non_custom_multiplier_warning(unit.multiplier)),
            UnitSource::Custom => {
                if unit.multiplier.is_finite() && unit.multiplier > 0.0 {
                    (unit.multiplier, None)
                } else {
                    return Self {
                        factor: 0.0,
                        currency,
                        routable: false,
                        warnings: vec![format!(
                            "unit.multiplier {} is not a positive number; prices are unavailable",
                            unit.multiplier
                        )],
                    };
                }
            }
        };
        let mut warnings = Vec::new();
        if let Some(warning) = multiplier_warning {
            warnings.push(warning);
        }
        let (factor, routable) = if currency == "USD" {
            (base, true)
        } else {
            match unit.fx_to_usd {
                Some(fx) if fx.is_finite() && fx > 0.0 => (base * fx, true),
                Some(fx) => {
                    warnings.push(format!(
                        "currency {currency} has an invalid fx_to_usd {fx}; prices are excluded from routing"
                    ));
                    (base, false)
                }
                None => {
                    warnings.push(format!(
                        "currency {currency} has no fx_to_usd; prices are stored but excluded from routing"
                    ));
                    (base, false)
                }
            }
        };
        Self {
            factor,
            currency,
            routable,
            warnings,
        }
    }

    fn convert(&self, field: PriceField) -> PriceField {
        match field {
            PriceField::Number(value) if self.factor > 0.0 => {
                PriceField::Number(value * self.factor)
            }
            PriceField::Number(_) => PriceField::Variable,
            other => other,
        }
    }
}

fn raw_of(field: PriceField) -> Option<f64> {
    match field {
        PriceField::Number(value) => Some(value),
        _ => None,
    }
}

fn number_of(field: PriceField) -> Option<f64> {
    match field {
        PriceField::Number(value) => Some(value),
        _ => None,
    }
}

/// A resolved catalog entry ready to be applied.
#[derive(Debug, Clone)]
pub struct CatalogEntry {
    pub model_id: String,
    pub input_per_m: Option<f64>,
    pub output_per_m: Option<f64>,
    pub cache_read_per_m: Option<f64>,
    pub cache_write_per_m: Option<f64>,
    pub reasoning_per_m: Option<f64>,
    pub variable_price: bool,
    /// `USD` when the values are routable; otherwise the source currency,
    /// stored for display only (D44: non-USD without FX is unpriced).
    pub currency: String,
}

/// The result of applying a catalog mapping to one document.
#[derive(Debug, Clone, Default)]
pub struct CatalogExtraction {
    pub entries_seen: usize,
    pub matched: usize,
    pub skipped: usize,
    pub entries: Vec<CatalogEntry>,
    pub samples: Vec<CatalogSample>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

/// The catalog mapping compiled once per document. `entries` is root-relative;
/// every other field is relative to one entry.
struct CatalogExprs {
    entries: FieldExpr,
    model_id: FieldExpr,
    input: Option<FieldExpr>,
    output: Option<FieldExpr>,
    cache_read: Option<FieldExpr>,
    cache_write: Option<FieldExpr>,
    reasoning: Option<FieldExpr>,
    modalities_input: Option<FieldExpr>,
    modalities_output: Option<FieldExpr>,
    context_length: Option<FieldExpr>,
    max_output: Option<FieldExpr>,
    supported_parameters: Option<FieldExpr>,
}

impl CatalogExprs {
    /// Failure mode: [`ConnectorError::Invalid`] naming the field and column.
    fn compile(config: &CatalogConfig) -> Result<Self, ConnectorError> {
        let optional_path = |value: &Option<String>, field: &str| -> Result<_, ConnectorError> {
            value
                .as_deref()
                .map(|source| FieldExpr::path(source, field))
                .transpose()
        };
        let optional_numeric = |value: &Option<String>, field: &str| -> Result<_, ConnectorError> {
            value
                .as_deref()
                .map(|source| FieldExpr::numeric(source, field))
                .transpose()
        };
        Ok(Self {
            entries: FieldExpr::path(&config.entries, "catalog.entries")?,
            model_id: FieldExpr::path(&config.model_id, "catalog.model_id")?,
            input: optional_numeric(&config.input, "catalog.input")?,
            output: optional_numeric(&config.output, "catalog.output")?,
            cache_read: optional_numeric(&config.cache_read, "catalog.cache_read")?,
            cache_write: optional_numeric(&config.cache_write, "catalog.cache_write")?,
            reasoning: optional_numeric(&config.reasoning, "catalog.reasoning")?,
            modalities_input: optional_path(&config.modalities_input, "catalog.modalities_input")?,
            modalities_output: optional_path(
                &config.modalities_output,
                "catalog.modalities_output",
            )?,
            context_length: optional_path(&config.context_length, "catalog.context_length")?,
            max_output: optional_path(&config.max_output, "catalog.max_output")?,
            supported_parameters: optional_path(
                &config.supported_parameters,
                "catalog.supported_parameters",
            )?,
        })
    }
}

/// Applies a catalog mapping to a parsed document.
///
/// A missing or non-numeric required price expression skips **that entry only**
/// and is counted; a negative component becomes `variable` (D37) with a NULL
/// value. A missing optional component is just absent. Unit conversion follows
/// D44: `per_token` × 1e6, `per_million` × 1, `custom` × multiplier, then
/// × `fx_to_usd` only for a non-USD currency with a static rate.
pub fn extract_catalog(
    document: &Value,
    config: &CatalogConfig,
) -> Result<CatalogExtraction, ConnectorError> {
    let exprs = CatalogExprs::compile(config)?;
    let entries = exprs
        .entries
        .value(document)
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ConnectorError::Invalid(format!(
                "catalog.entries {} did not resolve to an array",
                exprs.entries.source()
            ))
        })?;

    let conversion = UnitConversion::new(&config.unit);
    let unit_warnings = conversion.warnings.clone();
    let mut out = CatalogExtraction::default();
    out.warnings.extend(unit_warnings.iter().cloned());

    for (index, entry) in entries.iter().enumerate() {
        out.entries_seen += 1;
        let model_id = exprs.model_id.value(entry).and_then(string_of);
        let Some(model_id) = model_id else {
            out.skipped += 1;
            let error = format!(
                "entry {index}: model_id {} did not resolve to a non-empty string",
                exprs.model_id.source()
            );
            out.errors.push(error.clone());
            out.samples.push(CatalogSample {
                model_id: None,
                input_per_m: None,
                output_per_m: None,
                cache_read_per_m: None,
                cache_write_per_m: None,
                reasoning_per_m: None,
                raw: PriceSet::default(),
                converted_per_m: PriceSet::default(),
                warnings: unit_warnings.clone(),
                currency: conversion.currency.clone(),
                routable: conversion.routable,
                variable_price: false,
                error: Some(error),
            });
            continue;
        };

        let raw_input = price_field(entry, exprs.input.as_ref());
        let raw_output = price_field(entry, exprs.output.as_ref());
        let mut required_error: Option<String> = None;
        for (field, value, expression) in [
            ("input", raw_input, exprs.input.as_ref()),
            ("output", raw_output, exprs.output.as_ref()),
        ] {
            if matches!(value, PriceField::Missing | PriceField::NonNumeric)
                && let Some(expression) = expression
            {
                required_error = price_field_error(entry, Some(expression), field, &model_id);
            }
            if required_error.is_some() {
                break;
            }
        }
        if let Some(error) = required_error {
            out.skipped += 1;
            out.errors.push(error.clone());
            out.samples.push(CatalogSample {
                model_id: Some(model_id),
                input_per_m: None,
                output_per_m: None,
                cache_read_per_m: None,
                cache_write_per_m: None,
                reasoning_per_m: None,
                raw: PriceSet {
                    input: raw_of(raw_input),
                    output: raw_of(raw_output),
                    cache_read: None,
                    cache_write: None,
                },
                converted_per_m: PriceSet::default(),
                warnings: unit_warnings.clone(),
                currency: conversion.currency.clone(),
                routable: conversion.routable,
                variable_price: false,
                error: Some(error),
            });
            continue;
        }

        let raw_cache_read = price_field(entry, exprs.cache_read.as_ref());
        let raw_cache_write = price_field(entry, exprs.cache_write.as_ref());
        let raw_reasoning = price_field(entry, exprs.reasoning.as_ref());
        let input = conversion.convert(raw_input);
        let output = conversion.convert(raw_output);
        let cache_read = conversion.convert(raw_cache_read);
        let cache_write = conversion.convert(raw_cache_write);
        let reasoning = conversion.convert(raw_reasoning);

        let mut entry_warnings = unit_warnings.clone();
        for (field, value, expression) in [
            ("cache_read", raw_cache_read, exprs.cache_read.as_ref()),
            ("cache_write", raw_cache_write, exprs.cache_write.as_ref()),
            ("reasoning", raw_reasoning, exprs.reasoning.as_ref()),
        ] {
            if matches!(value, PriceField::Missing | PriceField::NonNumeric)
                && let Some(error) = price_field_error(entry, expression, field, &model_id)
            {
                entry_warnings.push(format!("optional {error}"));
            }
        }

        // D44: the converted input price is the unit sanity check.
        if conversion.routable
            && let Some(value) = number_of(input)
            && !(0.001..=1000.0).contains(&value)
        {
            entry_warnings.push(format!(
                "{model_id}: input converts to {}{}/M (outside 0.001–1000 USD/M); check the unit",
                config.unit.display.symbol, value
            ));
        }

        let raw_variable = [
            raw_input,
            raw_output,
            raw_cache_read,
            raw_cache_write,
            raw_reasoning,
        ]
        .iter()
        .any(|field| matches!(field, PriceField::Variable));
        let variable_price = raw_variable
            || !conversion.routable
            || [input, output, cache_read, cache_write, reasoning]
                .iter()
                .any(|field| matches!(field, PriceField::Variable));

        // Non-routable (non-USD without FX) keeps no numbers: NULL means
        // unpriced, never a fake USD amount.
        let (input_per_m, output_per_m, cache_read_per_m, cache_write_per_m, reasoning_per_m) =
            if conversion.routable {
                (
                    number_of(input),
                    number_of(output),
                    number_of(cache_read),
                    number_of(cache_write),
                    number_of(reasoning),
                )
            } else {
                (None, None, None, None, None)
            };

        let stored_currency = if conversion.routable {
            "USD".to_string()
        } else {
            conversion.currency.clone()
        };
        out.matched += 1;
        let resolved = CatalogEntry {
            model_id: model_id.clone(),
            input_per_m,
            output_per_m,
            cache_read_per_m,
            cache_write_per_m,
            reasoning_per_m,
            variable_price,
            currency: stored_currency.clone(),
        };
        out.samples.push(CatalogSample {
            model_id: Some(model_id),
            input_per_m,
            output_per_m,
            cache_read_per_m,
            cache_write_per_m,
            reasoning_per_m,
            raw: PriceSet {
                input: raw_of(raw_input),
                output: raw_of(raw_output),
                cache_read: raw_of(raw_cache_read),
                cache_write: raw_of(raw_cache_write),
            },
            converted_per_m: PriceSet {
                input: number_of(input),
                output: number_of(output),
                cache_read: number_of(cache_read),
                cache_write: number_of(cache_write),
            },
            warnings: entry_warnings,
            currency: stored_currency,
            routable: conversion.routable,
            variable_price,
            error: None,
        });
        out.entries.push(resolved);
    }
    Ok(out)
}

/// A catalog entry as discovery needs it: the upstream id plus optional
/// metadata. Prices are resolved separately by [`extract_catalog`], so a
/// mapping whose price expression is missing still discovers the model.
#[derive(Debug, Clone, PartialEq)]
pub struct DiscoveryEntry {
    pub model_id: String,
    pub modalities_input: Option<Vec<String>>,
    pub modalities_output: Option<Vec<String>>,
    pub context_length: Option<i64>,
    pub max_output_tokens: Option<i64>,
    /// The entry's accepted-parameter names, when the connector points at
    /// them (D67). `None` means the provider stated nothing.
    pub supported_parameters: Option<Vec<String>>,
}

/// Reads the catalog entries discovery should create, ignoring prices.
pub fn extract_discovery_entries(
    document: &Value,
    config: &CatalogConfig,
) -> Result<Vec<DiscoveryEntry>, ConnectorError> {
    let exprs = CatalogExprs::compile(config)?;
    let entries = exprs
        .entries
        .value(document)
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ConnectorError::Invalid(format!(
                "catalog.entries {} did not resolve to an array",
                exprs.entries.source()
            ))
        })?;
    let mut out = Vec::new();
    for entry in entries {
        let Some(model_id) = exprs.model_id.value(entry).and_then(string_of) else {
            continue;
        };
        if !catalog::is_discoverable_model_id(&model_id) {
            continue;
        }
        let value_of = |expression: &Option<FieldExpr>| -> Option<Value> {
            expression
                .as_ref()
                .and_then(|expression| expression.value(entry))
                .cloned()
        };
        out.push(DiscoveryEntry {
            model_id,
            modalities_input: value_of(&exprs.modalities_input)
                .and_then(|value| modalities_of(&value)),
            modalities_output: value_of(&exprs.modalities_output)
                .and_then(|value| modalities_of(&value)),
            context_length: value_of(&exprs.context_length).and_then(|value| integer(&value)),
            max_output_tokens: value_of(&exprs.max_output).and_then(|value| integer(&value)),
            supported_parameters: value_of(&exprs.supported_parameters)
                .and_then(|value| strings_of(&value)),
        });
    }
    Ok(out)
}

/// A converted balance above this many USD is assumed to be a unit mistake
/// (for example a cents feed left without its `0.01` multiplier).
pub const IMPLAUSIBLE_BALANCE_USD: f64 = 10_000_000.0;

/// A resolved provider balance.
#[derive(Debug, Clone, Serialize, ToSchema, PartialEq)]
pub struct ExtractedBalance {
    /// The provider said the balance is usable.
    pub available: bool,
    /// The stored amount: USD when routable, otherwise the source currency.
    /// `None` when the provider reported unavailable or the unit multiplier is
    /// not a positive number. Never 0 as a stand-in.
    pub balance_usd: Option<f64>,
    /// The stored currency: `USD` when routable, otherwise the source code.
    pub currency: String,
    /// The number the balance expression produced, before the unit
    /// multiplier.
    pub raw: Option<f64>,
    /// `raw × unit.multiplier`, in the source currency.
    pub converted: Option<f64>,
    /// False for a non-USD currency without a usable `fx_to_usd`; the balance
    /// gate and routing ignore such a value.
    pub routable: bool,
    /// Period spend and burn rate follow the same multiplier/FX as the
    /// balance; `days_remaining` is copied as-is.
    pub period_spend: Option<f64>,
    pub burn_rate: Option<f64>,
    pub days_remaining: Option<f64>,
    /// Unit and plausibility warnings ("check the multiplier").
    pub warnings: Vec<String>,
}

/// Reads the balance expressions from a document.
///
/// `balance` is a numeric expression (`$.balance`, or
/// `$.total_credits - $.total_usage` for a payload that publishes a total and
/// a usage separately); its result is scaled by `× unit.multiplier`, then
/// `× fx_to_usd` for a non-USD currency. The multiplier and FX apply to
/// `period_spend` and `burn_rate` too; `days_remaining` is never scaled.
///
/// Failure modes: [`ConnectorError::Invalid`] when the balance expression is
/// missing or not numeric, or when `available` is present but not a boolean.
/// A negative balance is refused: it cannot be a remaining amount. A
/// non-positive `unit.multiplier` makes the value unavailable with a warning
/// instead of failing the whole refresh.
pub fn extract_balance(
    document: &Value,
    config: &BalanceConfig,
) -> Result<ExtractedBalance, ConnectorError> {
    let balance_expr = FieldExpr::numeric(&config.balance, "balance.balance")?;
    let balance = balance_expr
        .evaluate(document)
        .map_err(|error| invalid_field("balance.balance", balance_expr.source(), &error))?;
    if balance < 0.0 {
        return Err(ConnectorError::Invalid(format!(
            "balance.balance {:?} produced a negative number ({balance}); a remaining balance cannot be negative",
            balance_expr.source()
        )));
    }
    let available = match config.available.as_deref() {
        None => true,
        Some(source) => {
            let expression = FieldExpr::path(source, "balance.available")?;
            let value = expression.value(document).ok_or_else(|| {
                ConnectorError::Invalid(format!(
                    "balance.available {source:?} is missing from the response"
                ))
            })?;
            boolean(value).ok_or_else(|| {
                ConnectorError::Invalid(format!("balance.available {source:?} is not a boolean"))
            })?
        }
    };
    // D70: a literal currency code stays literal; a value starting with `$`
    // is a path into the same response.
    let reported_currency = match config.currency.as_deref() {
        None | Some("") => config.unit.currency.clone(),
        Some(source) if source.trim_start().starts_with('$') => {
            FieldExpr::path(source, "balance.currency")?
                .value(document)
                .and_then(string_of)
                .unwrap_or_else(|| config.unit.currency.clone())
        }
        Some(literal) => literal.to_string(),
    };
    let currency = reported_currency.trim().to_ascii_uppercase();
    let mut warnings = Vec::new();
    let multiplier = config.unit.multiplier;
    let multiplier_ok = multiplier.is_finite() && multiplier > 0.0;
    if !multiplier_ok {
        warnings.push(format!(
            "balance.unit.multiplier {multiplier} is not a positive number; the balance is unavailable"
        ));
    }
    let (fx, routable) = if currency == "USD" {
        (1.0, true)
    } else {
        match config.unit.fx_to_usd {
            Some(fx) if fx.is_finite() && fx > 0.0 => (fx, true),
            Some(fx) => {
                warnings.push(format!(
                    "currency {currency} has an invalid fx_to_usd {fx}; the balance is excluded from routing and the balance gate"
                ));
                (0.0, false)
            }
            None => {
                warnings.push(format!(
                    "currency {currency} has no fx_to_usd; the balance is stored but excluded from routing and the balance gate"
                ));
                (0.0, false)
            }
        }
    };
    let raw = balance;
    let converted = multiplier_ok.then_some(raw * multiplier);
    let usd = converted.map(|value| value * fx);
    if routable
        && multiplier_ok
        && let Some(value) = usd
        && !(0.0..=IMPLAUSIBLE_BALANCE_USD).contains(&value)
    {
        let display = &config.unit.display;
        warnings.push(format!(
            "converted balance is {}{value:.decimals$} (raw {raw}); check the unit multiplier and the balance expression",
            display.symbol,
            decimals = usize::from(display.decimals.min(8)),
        ));
    }
    let scale = |value: f64| -> Option<f64> {
        if !multiplier_ok {
            return None;
        }
        Some(value * multiplier * fx)
    };
    let optional = |source: Option<&str>, field: &str| -> Result<Option<f64>, ConnectorError> {
        let Some(source) = source else {
            return Ok(None);
        };
        let expression = FieldExpr::numeric(source, field)?;
        match expression.evaluate(document) {
            Ok(value) if value >= 0.0 => Ok(Some(value)),
            // A negative, missing, or non-numeric optional value leaves the
            // field empty: the old `number()` was just as lenient. A syntax
            // error or a real evaluation failure (division by zero, a
            // non-finite result) still names the field.
            Ok(_) => Ok(None),
            Err(ExpressionError::MissingPath { .. } | ExpressionError::NotANumber { .. }) => {
                Ok(None)
            }
            Err(error) => Err(invalid_field(field, expression.source(), &error)),
        }
    };
    let days_remaining = optional(config.days_remaining.as_deref(), "balance.days_remaining")?;
    let stored_currency = if routable {
        "USD".to_string()
    } else {
        currency
    };
    // A non-routable balance keeps its own currency amount for display; a
    // routable one is already USD.
    let stored_amount = if routable { usd } else { converted };
    Ok(ExtractedBalance {
        available,
        balance_usd: available.then_some(stored_amount).flatten(),
        currency: stored_currency,
        raw: Some(raw),
        converted,
        routable,
        period_spend: optional(config.period_spend.as_deref(), "balance.period_spend")?
            .and_then(scale),
        burn_rate: optional(config.burn_rate.as_deref(), "balance.burn_rate")?.and_then(scale),
        days_remaining,
        warnings,
    })
}

/// A resolved health-check answer.
#[derive(Debug, Clone, Serialize, ToSchema, PartialEq)]
pub struct ExtractedHealth {
    pub ok: bool,
    pub detail: Option<String>,
}

/// Reads the health answer: a 2xx response is healthy unless `ok_pointer`
/// names a boolean/truthy field that says otherwise.
pub fn extract_health(document: Option<&Value>, config: &HealthConfig) -> ExtractedHealth {
    let Some(source) = config.ok_pointer.as_deref() else {
        return ExtractedHealth {
            ok: true,
            detail: None,
        };
    };
    let expression = match FieldExpr::path(source, "health.ok_pointer") {
        Ok(expression) => expression,
        Err(error) => {
            return ExtractedHealth {
                ok: false,
                detail: Some(error.to_string()),
            };
        }
    };
    let Some(document) = document else {
        return ExtractedHealth {
            ok: false,
            detail: Some(format!("health.ok_pointer {source:?} needs a JSON body")),
        };
    };
    match expression.value(document).and_then(boolean) {
        Some(true) => ExtractedHealth {
            ok: true,
            detail: None,
        },
        Some(false) => ExtractedHealth {
            ok: false,
            detail: Some(format!("health.ok_pointer {source:?} is false")),
        },
        None => ExtractedHealth {
            ok: false,
            detail: Some(format!(
                "health.ok_pointer {source:?} is missing or not a boolean"
            )),
        },
    }
}

// ---------------------------------------------------------------------------
// URL resolution and SSRF guards
// ---------------------------------------------------------------------------

/// Resolves a connector URL: absolute `http(s)` stays as written, a path
/// starting with `/` is joined to the provider base URL's origin.
pub fn resolve_url(base_url: &str, configured: &str) -> Result<String, FetchError> {
    let raw = configured.trim();
    if raw.is_empty() {
        return Err(FetchError::InvalidUrl("url must not be empty".to_string()));
    }
    if raw.starts_with("http://") || raw.starts_with("https://") {
        reqwest::Url::parse(raw)
            .map_err(|_| FetchError::InvalidUrl("url is not a valid URL".to_string()))?;
        return Ok(raw.to_string());
    }
    if !raw.starts_with('/') {
        return Err(FetchError::InvalidUrl(
            "url must be an http(s) URL or a path starting with /".to_string(),
        ));
    }
    let base = reqwest::Url::parse(base_url).map_err(|_| {
        FetchError::InvalidUrl("the provider base_url is not a valid URL".to_string())
    })?;
    let host = base
        .host_str()
        .ok_or_else(|| FetchError::InvalidUrl("the provider base_url has no host".to_string()))?;
    let origin = match base.port() {
        Some(port) => format!("{}://{}:{}", base.scheme(), host, port),
        None => format!("{}://{}", base.scheme(), host),
    };
    Ok(format!("{origin}{raw}"))
}

/// An address class the SSRF guard refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockReason {
    Metadata,
    LinkLocal,
    Unspecified,
    Broadcast,
    Multicast,
    Loopback,
    Private,
}

impl BlockReason {
    pub fn message(self) -> &'static str {
        match self {
            Self::Metadata => "the address is a cloud metadata endpoint",
            Self::LinkLocal => "link-local addresses are not allowed",
            Self::Unspecified => "the unspecified address is not allowed",
            Self::Broadcast => "broadcast addresses are not allowed",
            Self::Multicast => "multicast addresses are not allowed",
            Self::Loopback => "loopback addresses need allow_private: true",
            Self::Private => "private addresses need allow_private: true",
        }
    }
}

/// Unwraps an IPv4-mapped IPv6 address (`::ffff:127.0.0.1`) to its IPv4 form.
///
/// The gateway's `ip` module owns trusted-proxy parsing and keeps its own
/// copy; the engine needs only this normalization before classifying a probe
/// target.
fn unmap_ipv4(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    }
}

/// Classifies one address. Loopback and private ranges pass only when
/// `allow_private` is set; metadata, link-local, unspecified, broadcast, and
/// multicast never pass.
pub fn classify_ip(ip: IpAddr, allow_private: bool) -> Result<(), BlockReason> {
    let ip = unmap_ipv4(ip);
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            if v4 == std::net::Ipv4Addr::new(169, 254, 169, 254) {
                return Err(BlockReason::Metadata);
            }
            if v4.is_link_local() {
                return Err(BlockReason::LinkLocal);
            }
            if v4.is_unspecified() {
                return Err(BlockReason::Unspecified);
            }
            if v4.is_broadcast() {
                return Err(BlockReason::Broadcast);
            }
            if v4.is_multicast() {
                return Err(BlockReason::Multicast);
            }
            if v4.is_loopback() {
                return match allow_private {
                    true => Ok(()),
                    false => Err(BlockReason::Loopback),
                };
            }
            // Private, CGNAT (100.64/10), and 192.0.0.0/24.
            let private = v4.is_private()
                || (octets[0] == 100 && (64..=127).contains(&octets[1]))
                || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0);
            if private {
                return match allow_private {
                    true => Ok(()),
                    false => Err(BlockReason::Private),
                };
            }
            Ok(())
        }
        IpAddr::V6(v6) => {
            if v6
                == "fd00:ec2::254"
                    .parse::<std::net::Ipv6Addr>()
                    .expect("static IPv6")
            {
                return Err(BlockReason::Metadata);
            }
            if v6.is_unicast_link_local() {
                return Err(BlockReason::LinkLocal);
            }
            if v6.is_unspecified() {
                return Err(BlockReason::Unspecified);
            }
            if v6.is_multicast() {
                return Err(BlockReason::Multicast);
            }
            if v6.is_loopback() {
                return match allow_private {
                    true => Ok(()),
                    false => Err(BlockReason::Loopback),
                };
            }
            if v6.is_unique_local() {
                return match allow_private {
                    true => Ok(()),
                    false => Err(BlockReason::Private),
                };
            }
            Ok(())
        }
    }
}

/// Validates a URL's scheme and destination, returning an address to pin the
/// request to when the host is a domain. Failure mode: [`FetchError`].
async fn guard_url(url: &str, allow_private: bool) -> Result<Option<SocketAddr>, FetchError> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|_| FetchError::InvalidUrl("url is not a valid URL".to_string()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(FetchError::InvalidUrl(
            "only http and https URLs are allowed".to_string(),
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| FetchError::InvalidUrl("url has no host".to_string()))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    if let Ok(ip) = host.parse::<IpAddr>() {
        classify_ip(ip, allow_private)
            .map_err(|reason| FetchError::Blocked(reason.message().to_string()))?;
        return Ok(None);
    }
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| FetchError::InvalidUrl("url has no port".to_string()))?;
    let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|_| FetchError::Resolve)?
        .collect();
    if addresses.is_empty() {
        return Err(FetchError::Resolve);
    }
    for address in &addresses {
        classify_ip(address.ip(), allow_private)
            .map_err(|reason| FetchError::Blocked(reason.message().to_string()))?;
    }
    Ok(addresses.first().copied())
}

// ---------------------------------------------------------------------------
// HTTP fetch
// ---------------------------------------------------------------------------

/// One successfully fetched document.
#[derive(Debug, Clone)]
pub struct FetchedDocument {
    pub url: String,
    pub status: u16,
    pub body: String,
}

/// Hard cap on the redirect hops one opted-in fetch may take (D42). Not a
/// connector field: five covers the WAF-style "same URL, once" gate this
/// exists for, and a bigger chain is almost certainly a loop.
const MAX_REDIRECT_HOPS: usize = 5;

/// Cookie jars kept per connector fetch key, so a provider gate that sets a
/// short-lived cookie is not re-handshaked on every refresh (D42).
static REDIRECT_JARS: OnceLock<Mutex<HashMap<String, Arc<reqwest::cookie::Jar>>>> = OnceLock::new();

/// Fetches a connector URL with the merged credential headers, the configured
/// header templates, and the credential secret.
///
/// `jar_key` names the cached cookie jar when the connector opts in to
/// redirects; `None` keeps no cookies. With `follow_redirects` off the first
/// redirect is a `status` error, exactly as before. The upstream body is
/// capped at [`FetchLimits::max_bytes`] and the whole fetch is bounded by
/// [`FetchLimits::timeout`]; the body is returned to the caller but never
/// logged. Failure mode: [`FetchError`] naming the failing layer.
pub async fn fetch_document(
    base_url: &str,
    config: &ConnectorConfig,
    credential_headers: &BTreeMap<String, String>,
    secret: Option<&str>,
    limits: FetchLimits,
    jar_key: Option<&str>,
) -> Result<FetchedDocument, FetchError> {
    let url = reqwest::Url::parse(&resolve_url(base_url, &config.url)?)
        .map_err(|_| FetchError::InvalidUrl("url is not a valid URL".to_string()))?;
    let headers = merged_headers(config, credential_headers, secret)?;
    if config.follow_redirects {
        return fetch_following(&url, config, &headers, limits, jar_key).await;
    }

    let pinned = guard_url(url.as_str(), config.allow_private).await?;
    let client = build_client(limits.timeout, &url, pinned, None)?;
    let response = send(
        &client,
        &reqwest::Method::GET,
        &url,
        &headers,
        limits.timeout,
    )
    .await?;
    let status = response.status();
    read_document(response, status, &url, limits).await
}

/// Collects the request headers once: credential headers, the connector's
/// header templates with `{{secret}}` substituted, and the implicit bearer
/// token. Every value here is sensitive and must not cross to another host.
fn merged_headers(
    config: &ConnectorConfig,
    credential_headers: &BTreeMap<String, String>,
    secret: Option<&str>,
) -> Result<Vec<(reqwest::header::HeaderName, reqwest::header::HeaderValue)>, FetchError> {
    let mut merged = credential_headers.clone();
    for (name, value) in &config.headers {
        merged.insert(name.clone(), substitute_secret(value, secret)?);
    }
    if !merged
        .keys()
        .any(|name| name.eq_ignore_ascii_case("authorization"))
        && let Some(secret) = secret
    {
        merged.insert("authorization".to_string(), format!("Bearer {secret}"));
    }
    let mut headers = Vec::with_capacity(merged.len());
    for (name, value) in &merged {
        let header_name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| FetchError::Header(format!("header {name} is not a valid name")))?;
        let header_value = reqwest::header::HeaderValue::from_str(value)
            .map_err(|_| FetchError::Header(format!("header {name} has an invalid value")))?;
        headers.push((header_name, header_value));
    }
    Ok(headers)
}

/// Builds one client for one hop, pinned to that hop's resolved address.
fn build_client(
    timeout: Duration,
    url: &reqwest::Url,
    pinned: Option<SocketAddr>,
    jar: Option<&Arc<reqwest::cookie::Jar>>,
) -> Result<reqwest::Client, FetchError> {
    let mut builder = reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(CONNECT_TIMEOUT.min(timeout))
        .user_agent(format!("pareto-ai/{}", env!("CARGO_PKG_VERSION")))
        // Redirects are followed by hand (when opted in), so each target runs
        // through `guard_url` before a request is built for it.
        .redirect(reqwest::redirect::Policy::none());
    if let Some(jar) = jar {
        builder = builder.cookie_provider(Arc::clone(jar));
    }
    if let Some(address) = pinned {
        let host = url
            .host_str()
            .ok_or_else(|| FetchError::InvalidUrl("url has no host".to_string()))?;
        builder = builder.resolve(host, address);
    }
    builder.build().map_err(|_| FetchError::Connect)
}

async fn send(
    client: &reqwest::Client,
    method: &reqwest::Method,
    url: &reqwest::Url,
    headers: &[(reqwest::header::HeaderName, reqwest::header::HeaderValue)],
    timeout: Duration,
) -> Result<reqwest::Response, FetchError> {
    let mut request = client
        .request(method.clone(), url.as_str())
        .header(reqwest::header::ACCEPT_ENCODING, "identity");
    for (name, value) in headers {
        request = request.header(name.clone(), value.clone());
    }
    request.send().await.map_err(|error| {
        if error.is_timeout() {
            FetchError::Timeout(timeout)
        } else if error.is_connect() {
            FetchError::Connect
        } else {
            FetchError::Body
        }
    })
}

async fn read_document(
    mut response: reqwest::Response,
    status: reqwest::StatusCode,
    url: &reqwest::Url,
    limits: FetchLimits,
) -> Result<FetchedDocument, FetchError> {
    if status.is_success() {
        let body = read_capped(&mut response, limits.max_bytes).await?;
        return Ok(FetchedDocument {
            url: url.to_string(),
            status: status.as_u16(),
            body: String::from_utf8_lossy(&body).into_owned(),
        });
    }
    // A browser check is its own failure, named by the page it served. Reading
    // the body is best-effort: a challenge still has to be reported when the
    // body is unreadable or oversized.
    if is_browser_challenge(status) {
        let title = match read_capped(&mut response, limits.max_bytes).await {
            Ok(body) => html_title(&String::from_utf8_lossy(&body)),
            Err(_) => None,
        };
        return Err(FetchError::Challenge {
            status: status.as_u16(),
            title,
        });
    }
    Err(FetchError::Status(status.as_u16()))
}

/// True for the two WAF statuses that ask for a JavaScript browser check.
fn is_browser_challenge(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 513 | 517)
}

async fn read_capped(
    response: &mut reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, FetchError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| FetchError::Body)? {
        if body.len() + chunk.len() > max_bytes {
            return Err(FetchError::TooLarge(max_bytes));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The first HTML `<title>` text, whitespace-collapsed and capped at 120
/// characters. Purely diagnostic: the page is never executed or persisted.
fn html_title(body: &str) -> Option<String> {
    let lower = body.to_ascii_lowercase();
    let open = lower.find("<title")?;
    let text_start = open + lower[open..].find('>')? + 1;
    let text_end = text_start + lower[text_start..].find("</title>")?;
    let title = body[text_start..text_end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if title.is_empty() {
        return None;
    }
    let mut end = title.len().min(120);
    while end > 0 && !title.is_char_boundary(end) {
        end -= 1;
    }
    Some(title[..end].to_string())
}

/// Follows a redirect chain by hand, one guarded hop at a time (D42).
///
/// Credential headers are re-sent only while the hop stays on the original
/// URL's host and does not downgrade HTTPS to HTTP. A same-host redirect is
/// what WAF gates use, and the operator's own headers are what those gates
/// check; sending the bearer token to a host an open redirect points at would
/// hand the provider secret to whoever controls that redirect. Cookies are
/// scoped by the jar itself, so they follow the domain rules of `Set-Cookie`.
async fn fetch_following(
    start: &reqwest::Url,
    config: &ConnectorConfig,
    headers: &[(reqwest::header::HeaderName, reqwest::header::HeaderValue)],
    limits: FetchLimits,
    jar_key: Option<&str>,
) -> Result<FetchedDocument, FetchError> {
    let mut retried = false;
    loop {
        let (jar, cached) = match jar_key {
            Some(key) => cached_jar(key),
            None => (Arc::new(reqwest::cookie::Jar::default()), false),
        };
        match follow_chain(start, config, headers, limits, &jar).await {
            // A cached jar can hold a cookie the provider has already retired,
            // which shows up as a chain that never terminates. Dropping it and
            // retrying once means a stale jar costs a handshake, never a
            // wedged refresh.
            Err(FetchError::RedirectLimit(_)) if cached && !retried => {
                retried = true;
                if let Some(key) = jar_key {
                    forget_jar(key);
                }
            }
            result => return result,
        }
    }
}

async fn follow_chain(
    start: &reqwest::Url,
    config: &ConnectorConfig,
    headers: &[(reqwest::header::HeaderName, reqwest::header::HeaderValue)],
    limits: FetchLimits,
    jar: &Arc<reqwest::cookie::Jar>,
) -> Result<FetchedDocument, FetchError> {
    let mut url = start.clone();
    let mut method = reqwest::Method::GET;
    let mut hops = 0usize;
    loop {
        // Every hop is guarded: the pinned address belongs to this hop's host,
        // so the request cannot land on a blocked address after a redirect.
        let pinned = guard_url(url.as_str(), config.allow_private).await?;
        let client = build_client(limits.timeout, &url, pinned, Some(jar))?;
        let kept = if may_carry_credentials(start, &url) {
            headers
        } else {
            &[]
        };
        let response = send(&client, &method, &url, kept, limits.timeout).await?;
        let status = response.status();
        if !status.is_redirection() {
            return read_document(response, status, &url, limits).await;
        }
        if hops >= MAX_REDIRECT_HOPS {
            return Err(FetchError::RedirectLimit(MAX_REDIRECT_HOPS));
        }
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .ok_or(FetchError::Status(status.as_u16()))?;
        let location = location.to_str().map_err(|_| {
            FetchError::InvalidUrl("redirect target is not valid ASCII".to_string())
        })?;
        let target = url.join(location).map_err(|_| {
            FetchError::InvalidUrl("redirect target is not a valid URL".to_string())
        })?;
        hops += 1;
        // 303 means "see other" and turns the follow-up into a GET; 307/308
        // preserve the method (and body). This fetch only ever issues GET, so
        // the 307/308 branch replays it unchanged.
        if status == reqwest::StatusCode::SEE_OTHER
            || (matches!(status.as_u16(), 301 | 302)
                && method != reqwest::Method::GET
                && method != reqwest::Method::HEAD)
        {
            method = reqwest::Method::GET;
        }
        url = target;
    }
}

/// True when a hop may receive the connector's credential headers: same host,
/// and either the same scheme or a plain-HTTP-to-HTTPS upgrade.
fn may_carry_credentials(start: &reqwest::Url, hop: &reqwest::Url) -> bool {
    let same_host = match (start.host_str(), hop.host_str()) {
        (Some(start), Some(hop)) => start.eq_ignore_ascii_case(hop),
        _ => false,
    };
    let safe_scheme =
        start.scheme() == hop.scheme() || (start.scheme() == "http" && hop.scheme() == "https");
    same_host && safe_scheme
}

fn redirect_jars() -> &'static Mutex<HashMap<String, Arc<reqwest::cookie::Jar>>> {
    REDIRECT_JARS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Returns the jar cached for one connector fetch key and whether it already
/// existed.
fn cached_jar(key: &str) -> (Arc<reqwest::cookie::Jar>, bool) {
    let mut jars = redirect_jars()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(jar) = jars.get(key) {
        return (Arc::clone(jar), true);
    }
    let jar = Arc::new(reqwest::cookie::Jar::default());
    jars.insert(key.to_string(), Arc::clone(&jar));
    (jar, false)
}

fn forget_jar(key: &str) {
    redirect_jars()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(key);
}

/// The cookie-jar cache key for one connector fetch: provider, kind, and
/// credential. Cookies can be account-scoped, so two credentials on the same
/// provider must not share a jar. Entries are bounded by the number of
/// connector/credential pairs and only live for the process lifetime.
pub fn jar_key(provider_id: &str, kind: ConnectorKind, credential_id: Option<&str>) -> String {
    format!(
        "{provider_id}:{}:{}",
        kind.as_str(),
        credential_id.unwrap_or("-")
    )
}

fn substitute_secret(value: &str, secret: Option<&str>) -> Result<String, FetchError> {
    const PLACEHOLDER: &str = "{{secret}}";
    if !value.contains(PLACEHOLDER) {
        return Ok(value.to_string());
    }
    let secret = secret.ok_or_else(|| {
        FetchError::Header(
            "a header references {{secret}} but the credential has no secret".to_string(),
        )
    })?;
    Ok(value.replace(PLACEHOLDER, secret))
}

// ---------------------------------------------------------------------------
// Persistence
// ---------------------------------------------------------------------------

/// `db_meta` key recording that stored connector documents were rewritten from
/// JSON Pointers to expressions (D70).
const EXPRESSION_REPAIR_META_KEY: &str = "connector_expression_fields_v1";

/// Rewrites every stored connector document from the retired `/a/b` pointer
/// form to `$.a.b`, once.
///
/// Data repair that pure SQL cannot express, so it runs at the migration
/// boundary next to `catalog::repair_duplicate_models`.
///
/// A document is rewritten only when every value the rewrite touches compiles:
/// the numeric fields are re-parsed with [`expression::parse`] and the
/// lone-path fields with [`FieldExpr::path`]. A document with any value that
/// still fails to compile is left byte-for-byte alone and counted as skipped
/// (it will fail validation with a clear message and the operator re-picks the
/// fields), so a single bad row cannot abort startup.
///
/// Returns the number of documents rewritten. Failure mode: [`sqlx::Error`]
/// from the read or the single transaction that stores the result and the
/// `db_meta` marker.
pub async fn migrate_pointer_fields(pool: &SqlitePool) -> Result<usize, sqlx::Error> {
    let done: Option<String> = sqlx::query_scalar("SELECT value FROM db_meta WHERE key = ?")
        .bind(EXPRESSION_REPAIR_META_KEY)
        .fetch_optional(pool)
        .await?;
    if done.is_some() {
        return Ok(0);
    }
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT provider_id, kind, config_json FROM provider_connectors ORDER BY provider_id, kind",
    )
    .fetch_all(pool)
    .await?;

    let mut tx = pool.begin().await?;
    let mut rewritten = 0usize;
    let mut skipped = 0usize;
    for (provider_id, kind_column, config_json) in rows {
        let Some(kind) = ConnectorKind::parse(&kind_column) else {
            continue;
        };
        let Ok(mut document) = serde_json::from_str::<Value>(&config_json) else {
            continue;
        };
        if !rewrite_document_paths(&mut document) {
            continue;
        }
        if let Err(error) = document_compiles(&document, kind) {
            skipped += 1;
            tracing::warn!(
                provider_id,
                kind = kind.as_str(),
                %error,
                "left a connector document unchanged: it does not validate after the rewrite"
            );
            continue;
        }
        let updated = serde_json::to_string(&document).unwrap_or(config_json);
        sqlx::query(
            "UPDATE provider_connectors SET config_json = ? WHERE provider_id = ? AND kind = ?",
        )
        .bind(updated)
        .bind(&provider_id)
        .bind(&kind_column)
        .execute(&mut *tx)
        .await?;
        rewritten += 1;
    }
    // A skipped document is retried on the next start: without the marker the
    // repair runs again, and the operator may have fixed the row by then.
    if skipped == 0 {
        sqlx::query("INSERT INTO db_meta (key, value) VALUES (?, ?) ON CONFLICT (key) DO NOTHING")
            .bind(EXPRESSION_REPAIR_META_KEY)
            .bind(crate::catalog::now_ts())
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    if rewritten > 0 || skipped > 0 {
        tracing::info!(
            rewritten,
            skipped,
            "rewrote connector fields to expression syntax"
        );
    }
    Ok(rewritten)
}

/// Checks a rewritten document the same way `PUT` does: it must deserialize
/// into a [`ConnectorConfig`] and pass [`ConnectorConfig::validate`] for its
/// kind. That covers the rewritten expressions and the required fields a
/// rewrite can leave behind (for example `balance` with no `balance`
/// expression once `subtract` is removed).
///
/// Failure mode: the first field that does not hold, as `field: message`.
fn document_compiles(document: &Value, kind: ConnectorKind) -> Result<(), String> {
    let parsed: ConnectorConfig = serde_json::from_value(document.clone())
        .map_err(|error| format!("the document does not deserialize: {error}"))?;
    parsed.validate(kind).map_err(|error| error.to_string())
}

/// Fields the rewrite touches, given as `(section, member, numeric)`. `numeric`
/// is true for the price and money fields, false for the lone-path ones.
const REWRITTEN_FIELDS: [(&str, &str, bool); 16] = [
    ("catalog", "entries", false),
    ("catalog", "model_id", false),
    ("catalog", "input", true),
    ("catalog", "output", true),
    ("catalog", "cache_read", true),
    ("catalog", "cache_write", true),
    ("catalog", "reasoning", true),
    ("catalog", "modalities_input", false),
    ("catalog", "modalities_output", false),
    ("catalog", "context_length", false),
    ("catalog", "max_output", false),
    ("balance", "balance", true),
    ("balance", "available", false),
    ("balance", "period_spend", true),
    ("balance", "burn_rate", true),
    ("balance", "days_remaining", true),
];

/// Rewrites one stored document in place. Returns false when nothing changed.
///
/// `balance.subtract` is folded into `balance` first (`total - usage`), because
/// the field no longer exists; when `balance` itself is absent the removal is
/// still persisted on its own. `balance.currency` is converted only when it is
/// a path; a literal code stays literal. `health.ok_pointer` is a path too.
///
/// The caller checks the result with [`document_compiles`] before storing it.
fn rewrite_document_paths(document: &mut Value) -> bool {
    let mut changed = false;
    if let Some(balance) = document.get_mut("balance").and_then(Value::as_object_mut) {
        if let Some(subtract) = balance.remove("subtract") {
            // Removing the field is itself a change, even when `balance` is
            // absent and there is nothing to fold it into.
            changed = true;
            if let (Some(balance_expression), Some(subtract)) = (
                balance.get("balance").and_then(Value::as_str),
                subtract.as_str().map(rewrite_pointer),
            ) {
                let combined = format!("{} - {}", rewrite_pointer(balance_expression), subtract);
                balance.insert("balance".to_string(), Value::String(combined));
            }
        }
        if let Some(currency) = balance.get("currency").and_then(Value::as_str)
            && currency.trim_start().starts_with('/')
        {
            let rewritten = rewrite_pointer(currency);
            balance.insert("currency".to_string(), Value::String(rewritten));
            changed = true;
        }
    }
    for (section, member, _numeric) in REWRITTEN_FIELDS {
        let Some(object) = document.get_mut(section).and_then(Value::as_object_mut) else {
            continue;
        };
        let Some(current) = object.get(member).and_then(Value::as_str) else {
            continue;
        };
        let rewritten = rewrite_pointer(current);
        if rewritten != current {
            object.insert(member.to_string(), Value::String(rewritten));
            changed = true;
        }
    }
    if let Some(health) = document.get_mut("health").and_then(Value::as_object_mut)
        && let Some(current) = health.get("ok_pointer").and_then(Value::as_str)
    {
        let rewritten = rewrite_pointer(current);
        if rewritten != current {
            health.insert("ok_pointer".to_string(), Value::String(rewritten));
            changed = true;
        }
    }
    changed
}

/// `"/pricing/prompt"` → `"$.pricing.prompt"`, `"/data/0/id"` →
/// `"$.data[0].id"`. Anything that does not start with `/` is returned as
/// written. A `~0`/`~1` escape has no dot path, so the segment is copied
/// verbatim and the result fails [`document_compiles`]; the caller then leaves
/// that whole document untouched instead of storing a value that cannot
/// validate.
fn rewrite_pointer(source: &str) -> String {
    if !source.starts_with('/') {
        return source.to_string();
    }
    let segments: Vec<&str> = source
        .split('/')
        .skip(1)
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.is_empty() {
        return "$".to_string();
    }
    let mut out = String::from("$");
    for segment in segments {
        if !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit()) {
            out.push('[');
            out.push_str(segment);
            out.push(']');
        } else {
            out.push('.');
            out.push_str(segment);
        }
    }
    out
}

/// Fetches one stored connector, when configured.
pub async fn get_connector(
    pool: &SqlitePool,
    provider_id: &str,
    kind: ConnectorKind,
) -> Result<Option<ConnectorRow>, ConnectorError> {
    let row = sqlx::query_as::<_, ConnectorRow>(
        "SELECT provider_id, kind, config_json, enabled, updated_by, updated_at \
         FROM provider_connectors WHERE provider_id = ? AND kind = ?",
    )
    .bind(provider_id)
    .bind(kind.as_str())
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

/// Fetches an enabled connector's parsed configuration.
pub async fn enabled_config(
    pool: &SqlitePool,
    provider_id: &str,
    kind: ConnectorKind,
) -> Result<Option<ConnectorConfig>, ConnectorError> {
    let Some(row) = get_connector(pool, provider_id, kind).await? else {
        return Ok(None);
    };
    if row.enabled == 0 {
        return Ok(None);
    }
    Ok(Some(row.config()?))
}

/// The connector view returned by `GET`.
pub async fn connector_view(
    pool: &SqlitePool,
    provider_id: &str,
    kind: ConnectorKind,
) -> Result<ConnectorView, ConnectorError> {
    let row = get_connector(pool, provider_id, kind).await?;
    Ok(match row {
        Some(row) => ConnectorView {
            provider_id: provider_id.to_string(),
            kind: kind.as_str().to_string(),
            configured: true,
            enabled: row.enabled != 0,
            config: Some(row.config()?),
            updated_at: Some(row.updated_at),
            updated_by: row.updated_by,
        },
        None => ConnectorView {
            provider_id: provider_id.to_string(),
            kind: kind.as_str().to_string(),
            configured: false,
            enabled: false,
            config: None,
            updated_at: None,
            updated_by: None,
        },
    })
}

/// Upserts a connector, audited as `connector.update`. Failure mode:
/// [`ConnectorError::Invalid`] for an unknown provider or invalid config.
pub async fn put_connector(
    pool: &SqlitePool,
    actor: &Actor<'_>,
    provider_id: &str,
    kind: ConnectorKind,
    put: &ConnectorPut,
) -> Result<ConnectorView, ConnectorError> {
    put.config.validate(kind)?;
    if catalog::get_provider(pool, provider_id).await?.is_none() {
        return Err(ConnectorError::NotFound("provider"));
    }
    let enabled = put.enabled.unwrap_or(true);
    let config_json = serde_json::to_string(&put.config)
        .map_err(|_| ConnectorError::Invalid("config could not be serialized".to_string()))?;
    let now = catalog::now_ts();
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO provider_connectors \
           (provider_id, kind, config_json, enabled, updated_by, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?) \
         ON CONFLICT (provider_id, kind) DO UPDATE SET \
           config_json = excluded.config_json, \
           enabled = excluded.enabled, \
           updated_by = excluded.updated_by, \
           updated_at = excluded.updated_at",
    )
    .bind(provider_id)
    .bind(kind.as_str())
    .bind(&config_json)
    .bind(i64::from(enabled))
    .bind(actor.user_id)
    .bind(&now)
    .execute(&mut *tx)
    .await?;
    catalog::audit(
        &mut tx,
        actor,
        "connector.update",
        "provider",
        provider_id,
        &serde_json::json!({
            "kind": kind.as_str(),
            "enabled": enabled,
            "url": put.config.url,
            "header_names": put.config.headers.keys().collect::<Vec<_>>(),
        }),
    )
    .await?;
    tx.commit().await?;
    connector_view(pool, provider_id, kind).await
}

/// Connector summaries for every provider, grouped by provider id.
pub async fn summaries_by_provider(
    pool: &SqlitePool,
) -> Result<std::collections::HashMap<String, Vec<ConnectorSummary>>, ConnectorError> {
    let rows = sqlx::query_as::<_, (String, String, i64, String)>(
        "SELECT provider_id, kind, enabled, updated_at FROM provider_connectors \
         ORDER BY provider_id, kind",
    )
    .fetch_all(pool)
    .await?;
    let mut grouped: std::collections::HashMap<String, Vec<ConnectorSummary>> =
        std::collections::HashMap::new();
    for (provider_id, kind, enabled, updated_at) in rows {
        grouped
            .entry(provider_id)
            .or_default()
            .push(ConnectorSummary {
                kind,
                enabled: enabled != 0,
                updated_at,
            });
    }
    Ok(grouped)
}

struct RunRecord<'a> {
    provider_id: &'a str,
    credential_id: Option<&'a str>,
    kind: ConnectorKind,
    started_at: &'a str,
    finished_at: &'a str,
    status: &'a str,
    detail: Option<&'a Value>,
    error: Option<&'a str>,
}

/// Inserts one run row and prunes the kind's history to [`MAX_RUNS`]. Runs
/// inside the caller's transaction so a price write and its run commit
/// together.
async fn record_run(
    conn: &mut SqliteConnection,
    run: RunRecord<'_>,
) -> Result<String, sqlx::Error> {
    let id = crate::ulid::new_id();
    let detail = run.detail.map(Value::to_string);
    sqlx::query(
        "INSERT INTO connector_runs \
           (id, provider_id, credential_id, kind, status, started_at, finished_at, \
            detail_json, error) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(run.provider_id)
    .bind(run.credential_id)
    .bind(run.kind.as_str())
    .bind(run.status)
    .bind(run.started_at)
    .bind(run.finished_at)
    .bind(detail)
    .bind(run.error)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "DELETE FROM connector_runs WHERE provider_id = ? AND kind = ? AND id NOT IN (\
           SELECT id FROM connector_runs WHERE provider_id = ? AND kind = ? \
           ORDER BY finished_at DESC, rowid DESC LIMIT ?)",
    )
    .bind(run.provider_id)
    .bind(run.kind.as_str())
    .bind(run.provider_id)
    .bind(run.kind.as_str())
    .bind(MAX_RUNS)
    .execute(&mut *conn)
    .await?;
    Ok(id)
}

// ---------------------------------------------------------------------------
// Credential material
// ---------------------------------------------------------------------------

/// A credential's merged headers and decrypted secret for one fetch.
struct Material {
    credential: catalog::CredentialRow,
    headers: BTreeMap<String, String>,
    secret: zeroize::Zeroizing<String>,
}

/// Loads a credential and its decrypted material. Without `requested` the
/// provider's oldest credential wins; without any credential the caller gets
/// `None` (the connector still fetches, unauthenticated).
async fn credential_material(
    pool: &SqlitePool,
    secrets: &SecretBox,
    provider_id: &str,
    requested: Option<&str>,
) -> Result<Option<Material>, ConnectorError> {
    let credential = match requested {
        Some(id) => catalog::get_credential(pool, id)
            .await?
            .filter(|row| row.provider_id == provider_id),
        None => {
            // "First active": skip credentials in an unexpired cooldown, then
            // oldest first. When every credential is cooling the oldest is
            // still used, because a connector run is an operator/upkeep action
            // rather than request traffic (the same rule as discovery).
            let now = catalog::now_ts();
            let rows = catalog::list_credentials(pool, provider_id).await?;
            let active = rows
                .iter()
                .position(|row| {
                    row.cooldown_until
                        .as_deref()
                        .is_none_or(|until| until <= now.as_str())
                })
                .unwrap_or(0);
            rows.into_iter().nth(active)
        }
    };
    let Some(credential) = credential else {
        if requested.is_some() {
            return Err(ConnectorError::NotFound("credential"));
        }
        return Ok(None);
    };
    let headers = headers::merge_headers(
        secrets,
        credential
            .headers_json
            .as_deref()
            .map(|raw| (raw, credential.id.as_str())),
        None,
    )?;
    let secret = zeroize::Zeroizing::new(
        secrets
            .decrypt(&credential.secret_cipher, &credential.id)
            .map_err(CatalogError::from)?,
    );
    Ok(Some(Material {
        credential,
        headers,
        secret,
    }))
}

async fn provider_base_url(pool: &SqlitePool, provider_id: &str) -> Result<String, ConnectorError> {
    catalog::get_provider(pool, provider_id)
        .await?
        .map(|provider| provider.base_url)
        .ok_or(ConnectorError::NotFound("provider"))
}

// ---------------------------------------------------------------------------
// Sample and test
// ---------------------------------------------------------------------------

/// Fetches a connector document and returns its raw body. A draft config may
/// be tested before it is saved.
pub async fn sample(
    pool: &SqlitePool,
    secrets: &SecretBox,
    provider_id: &str,
    kind: ConnectorKind,
    draft: Option<&ConnectorConfig>,
    credential_id: Option<&str>,
) -> Result<SampleView, ConnectorError> {
    let config = match draft {
        Some(config) => config.clone(),
        None => enabled_config(pool, provider_id, kind)
            .await?
            .ok_or_else(|| {
                ConnectorError::Invalid(format!("no {} connector is configured", kind.as_str()))
            })?,
    };
    // A sample is just the raw document: the mapping may still be empty.
    config.validate_for_sample()?;
    let base_url = provider_base_url(pool, provider_id).await?;
    let material = credential_material(pool, secrets, provider_id, credential_id).await?;
    let empty = BTreeMap::new();
    let (headers, secret) = match material.as_ref() {
        Some(material) => (&material.headers, Some(material.secret.as_str())),
        None => (&empty, None),
    };
    let jar = config.follow_redirects.then(|| {
        jar_key(
            provider_id,
            kind,
            material.as_ref().map(|m| m.credential.id.as_str()),
        )
    });
    let fetched = fetch_document(
        &base_url,
        &config,
        headers,
        secret,
        FetchLimits::for_kind(kind),
        jar.as_deref(),
    )
    .await
    .map_err(|error| ConnectorError::Upstream(error.to_string()))?;
    Ok(SampleView {
        kind: kind.as_str().to_string(),
        url: fetched.url,
        status: fetched.status,
        bytes: fetched.body.len(),
        body: fetched.body,
        fetched_at: catalog::now_ts(),
    })
}

/// Applies a draft or stored connector to a fresh fetch and returns what it
/// extracted. Writes nothing — no run row, no price, no balance.
pub async fn test_connector(
    pool: &SqlitePool,
    secrets: &SecretBox,
    provider_id: &str,
    kind: ConnectorKind,
    draft: Option<&ConnectorConfig>,
    credential_id: Option<&str>,
) -> Result<ConnectorTestView, ConnectorError> {
    let config = match draft {
        Some(config) => config.clone(),
        None => enabled_config(pool, provider_id, kind)
            .await?
            .ok_or_else(|| {
                ConnectorError::Invalid(format!("no {} connector is configured", kind.as_str()))
            })?,
    };
    // Preview validates the fields that are present and reports the missing
    // ones as warnings, so an unfinished mapping still answers with what it
    // can extract instead of a single global error.
    let field_warnings = config.validate_present(kind)?;
    let base_url = provider_base_url(pool, provider_id).await?;
    let material = credential_material(pool, secrets, provider_id, credential_id).await?;
    let empty = BTreeMap::new();
    let (headers, secret) = match material.as_ref() {
        Some(material) => (&material.headers, Some(material.secret.as_str())),
        None => (&empty, None),
    };
    let jar = config.follow_redirects.then(|| {
        jar_key(
            provider_id,
            kind,
            material.as_ref().map(|m| m.credential.id.as_str()),
        )
    });
    let fetched = fetch_document(
        &base_url,
        &config,
        headers,
        secret,
        FetchLimits::for_kind(kind),
        jar.as_deref(),
    )
    .await
    .map_err(|error| ConnectorError::Upstream(error.to_string()))?;
    let document: Value = serde_json::from_str(&fetched.body)
        .map_err(|_| ConnectorError::Invalid("the response is not valid JSON".to_string()))?;

    let mut view = ConnectorTestView {
        kind: kind.as_str().to_string(),
        ok: true,
        url: fetched.url,
        entries_seen: None,
        matched: None,
        skipped: None,
        samples: Vec::new(),
        errors: Vec::new(),
        warnings: Vec::new(),
        currency: None,
        balance: None,
        health: None,
    };
    view.warnings = field_warnings;
    match kind {
        ConnectorKind::Catalog => {
            let catalog = config.catalog.as_ref().expect("validated");
            let incomplete = catalog.entries.trim().is_empty()
                || catalog.model_id.trim().is_empty()
                || (catalog.input.is_none() && catalog.output.is_none());
            if incomplete {
                view.ok = false;
            } else {
                match extract_catalog(&document, catalog) {
                    Ok(extraction) => {
                        view.entries_seen = Some(extraction.entries_seen);
                        view.matched = Some(extraction.matched);
                        view.skipped = Some(extraction.skipped);
                        view.samples = extraction.samples;
                        view.errors = extraction.errors;
                        view.warnings.extend(extraction.warnings);
                        view.currency = Some(catalog.unit.currency.to_ascii_uppercase());
                        view.ok = extraction.matched > 0;
                    }
                    Err(error) => {
                        view.ok = false;
                        view.errors.push(error.to_string());
                    }
                }
            }
        }
        ConnectorKind::Balance => {
            let balance = config.balance.as_ref().expect("validated");
            if balance.balance.trim().is_empty() {
                view.ok = false;
            } else {
                match extract_balance(&document, balance) {
                    Ok(balance) => {
                        view.currency = Some(balance.currency.clone());
                        view.warnings.extend(balance.warnings.clone());
                        view.balance = Some(balance);
                    }
                    Err(error) => {
                        view.ok = false;
                        view.errors.push(error.to_string());
                    }
                }
            }
        }
        ConnectorKind::Health => {
            let health = config.health.clone().unwrap_or_default();
            let extracted = extract_health(Some(&document), &health);
            view.ok = extracted.ok;
            if let Some(detail) = extracted.detail.clone() {
                view.errors.push(detail);
            }
            view.health = Some(extracted);
        }
    }
    Ok(view)
}

// ---------------------------------------------------------------------------
// Price refresh
// ---------------------------------------------------------------------------

/// Applies the provider's catalog connector to the catalog: upserts
/// `source = 'provider_api'` prices and records one run row.
///
/// Manual prices are never overwritten (D10). Offerings are never created
/// here — an entry with no matching offering is counted `skipped_unresolved`
/// (discovery owns the catalog). Failure mode: [`ConnectorError`]; a fetch
/// failure writes an error run and returns an error view only through
/// [`refresh_prices_for_discovery`].
pub async fn refresh_prices(
    pool: &SqlitePool,
    secrets: &SecretBox,
    actor: Option<&Actor<'_>>,
    provider_id: &str,
    credential_id: Option<&str>,
) -> Result<PriceRefreshView, ConnectorError> {
    let config = enabled_config(pool, provider_id, ConnectorKind::Catalog)
        .await?
        .ok_or_else(|| ConnectorError::Invalid("no catalog connector is configured".to_string()))?;
    config.validate(ConnectorKind::Catalog)?;
    let catalog_config = config.catalog.clone().expect("validated");
    let base_url = provider_base_url(pool, provider_id).await?;
    let material = credential_material(pool, secrets, provider_id, credential_id).await?;
    let (headers, secret) = match material.as_ref() {
        Some(material) => (&material.headers, Some(material.secret.as_str())),
        None => (&BTreeMap::new(), None),
    };

    let started_at = catalog::now_ts();
    let jar = config.follow_redirects.then(|| {
        jar_key(
            provider_id,
            ConnectorKind::Catalog,
            material.as_ref().map(|m| m.credential.id.as_str()),
        )
    });
    let fetched = match fetch_document(
        &base_url,
        &config,
        headers,
        secret,
        FetchLimits::for_kind(ConnectorKind::Catalog),
        jar.as_deref(),
    )
    .await
    {
        Ok(fetched) => fetched,
        Err(error) => {
            let finished_at = catalog::now_ts();
            let mut tx = pool.begin().await?;
            record_run(
                &mut tx,
                RunRecord {
                    provider_id,
                    credential_id: material.as_ref().map(|m| m.credential.id.as_str()),
                    kind: ConnectorKind::Catalog,
                    started_at: &started_at,
                    finished_at: &finished_at,
                    status: "error",
                    detail: None,
                    error: Some(&error.to_string()),
                },
            )
            .await?;
            tx.commit().await?;
            return Err(ConnectorError::Upstream(error.to_string()));
        }
    };
    let document: Value = serde_json::from_str(&fetched.body)
        .map_err(|_| ConnectorError::Invalid("the response is not valid JSON".to_string()))?;
    let extraction = extract_catalog(&document, &catalog_config)?;

    let finished_at = catalog::now_ts();
    let mut tx = pool.begin().await?;
    let mut created = 0usize;
    let mut updated = 0usize;
    let mut unchanged = 0usize;
    let mut skipped_manual = 0usize;
    // Entries the mapping itself could not resolve count as unresolved; the
    // loop below adds entries with no matching offering.
    let mut skipped_unresolved = extraction.skipped;
    for entry in &extraction.entries {
        let offering_id: Option<String> = sqlx::query_scalar(
            "SELECT o.id FROM offerings o JOIN models m ON m.id = o.model_id \
             WHERE o.provider_id = ? AND o.upstream_model_id = ? COLLATE NOCASE",
        )
        .bind(provider_id)
        .bind(&entry.model_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(offering_id) = offering_id else {
            skipped_unresolved += 1;
            continue;
        };
        let existing: Option<String> =
            sqlx::query_scalar("SELECT source FROM prices WHERE offering_id = ?")
                .bind(&offering_id)
                .fetch_optional(&mut *tx)
                .await?;
        let previous_price = events::current_price(&mut tx, &offering_id).await?;
        let sync_price = SyncPrice {
            input_per_m: entry.input_per_m,
            output_per_m: entry.output_per_m,
            cache_read_per_m: entry.cache_read_per_m,
            cache_write_per_m: entry.cache_write_per_m,
            reasoning_per_m: entry.reasoning_per_m,
            request_fee: None,
            currency: entry.currency.clone(),
            variable_price: entry.variable_price,
        };
        let outcome = catalog::apply_sync_price(
            &mut tx,
            &offering_id,
            &sync_price,
            "provider_api",
            &fetched.url,
            &finished_at,
        )
        .await?;
        if outcome == SyncPriceOutcome::Changed {
            events::record_price_changed(
                &mut tx,
                &events::PriceChange {
                    provider_id,
                    credential_id: material.as_ref().map(|m| m.credential.id.as_str()),
                    offering_id: &offering_id,
                    old: previous_price.as_ref(),
                    new: &sync_price,
                    source: "provider_api",
                    effective_at: &finished_at,
                },
            )
            .await?;
        }
        match outcome {
            SyncPriceOutcome::Changed if existing.is_some() => updated += 1,
            SyncPriceOutcome::Changed => created += 1,
            SyncPriceOutcome::Unchanged => unchanged += 1,
            SyncPriceOutcome::SkippedManual => skipped_manual += 1,
        }
    }

    let detail = serde_json::json!({
        "entries_seen": extraction.entries_seen,
        "matched": extraction.matched,
        "skipped": extraction.skipped,
        "created": created,
        "updated": updated,
        "unchanged": unchanged,
        "skipped_manual": skipped_manual,
        "skipped_unresolved": skipped_unresolved,
        "source_url": fetched.url,
    });
    let run_id = record_run(
        &mut tx,
        RunRecord {
            provider_id,
            credential_id: material.as_ref().map(|m| m.credential.id.as_str()),
            kind: ConnectorKind::Catalog,
            started_at: &started_at,
            finished_at: &finished_at,
            status: "success",
            detail: Some(&detail),
            error: None,
        },
    )
    .await?;
    if let Some(actor) = actor {
        catalog::audit(
            &mut tx,
            actor,
            "provider.prices_refresh",
            "provider",
            provider_id,
            &detail,
        )
        .await?;
    }
    tx.commit().await?;

    Ok(PriceRefreshView {
        ok: true,
        provider_id: provider_id.to_string(),
        run_id: Some(run_id),
        entries_seen: extraction.entries_seen,
        created,
        updated,
        unchanged,
        skipped_manual,
        skipped_unresolved,
        source_url: fetched.url,
        fetched_at: finished_at,
        error: None,
    })
}

/// The discovery integration hook: refresh after an apply when the catalog
/// connector asked for it. Never fails discovery — a connector problem is
/// reported inside the merged `prices` object.
pub async fn refresh_prices_for_discovery(
    pool: &SqlitePool,
    secrets: &SecretBox,
    actor: &Actor<'_>,
    provider_id: &str,
    credential_id: &str,
) -> Option<PriceRefreshView> {
    let config = match enabled_config(pool, provider_id, ConnectorKind::Catalog).await {
        Ok(Some(config)) => config,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(provider_id, error = %error, "catalog connector could not be read");
            return None;
        }
    };
    if !config
        .catalog
        .as_ref()
        .is_some_and(|c| c.apply_on_discovery)
    {
        return None;
    }
    match refresh_prices(pool, secrets, Some(actor), provider_id, Some(credential_id)).await {
        Ok(view) => Some(view),
        Err(error) => Some(PriceRefreshView {
            ok: false,
            provider_id: provider_id.to_string(),
            run_id: None,
            entries_seen: 0,
            created: 0,
            updated: 0,
            unchanged: 0,
            skipped_manual: 0,
            skipped_unresolved: 0,
            source_url: String::new(),
            fetched_at: catalog::now_ts(),
            error: Some(error.to_string()),
        }),
    }
}

// ---------------------------------------------------------------------------
// Balance refresh
// ---------------------------------------------------------------------------

/// Fetches and stores one credential's balance. A provider report of
/// `available: false` stores `balance_available = 0` and a NULL value — never
/// zero. A fetch failure records `balance_error` and leaves the last value.
pub async fn refresh_balance(
    pool: &SqlitePool,
    secrets: &SecretBox,
    provider_id: &str,
    credential_id: &str,
) -> Result<BalanceRefreshView, ConnectorError> {
    let config = enabled_config(pool, provider_id, ConnectorKind::Balance)
        .await?
        .ok_or_else(|| ConnectorError::Invalid("no balance connector is configured".to_string()))?;
    config.validate(ConnectorKind::Balance)?;
    let balance_config = config.balance.clone().expect("validated");
    let base_url = provider_base_url(pool, provider_id).await?;
    let material = credential_material(pool, secrets, provider_id, Some(credential_id))
        .await?
        .ok_or(ConnectorError::NotFound("credential"))?;

    let started_at = catalog::now_ts();
    let jar = config.follow_redirects.then(|| {
        jar_key(
            provider_id,
            ConnectorKind::Balance,
            Some(material.credential.id.as_str()),
        )
    });
    let fetched = fetch_document(
        &base_url,
        &config,
        &material.headers,
        Some(material.secret.as_str()),
        FetchLimits::for_kind(ConnectorKind::Balance),
        jar.as_deref(),
    )
    .await;
    let outcome = match fetched {
        Ok(fetched) => match serde_json::from_str::<Value>(&fetched.body) {
            Ok(document) => extract_balance(&document, &balance_config),
            Err(_) => Err(ConnectorError::Invalid(
                "the response is not valid JSON".to_string(),
            )),
        },
        Err(error) => Err(ConnectorError::Upstream(error.to_string())),
    };
    let finished_at = catalog::now_ts();
    let mut tx = pool.begin().await?;
    // The crossing state and the previous amount must be read in the same
    // transaction that writes the new one, so a concurrent sweep cannot emit
    // the same crossing twice.
    let (previous_balance, previous_available, previous_currency, threshold): (
        Option<f64>,
        Option<i64>,
        Option<String>,
        Option<f64>,
    ) = sqlx::query_as(
        "SELECT balance_usd, balance_available, balance_currency, balance_low_threshold \
         FROM provider_credentials WHERE id = ?",
    )
    .bind(credential_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(ConnectorError::NotFound("credential"))?;
    let previous_values = events::EventValues::stored_balance(
        previous_balance,
        previous_available.map(|value| value != 0),
        previous_currency.as_deref(),
    );
    match outcome {
        Ok(balance) => {
            // An unusable unit (non-positive multiplier) leaves no amount even
            // when the provider said the balance is usable: mark it
            // unavailable instead of showing "available · —".
            let available = balance.available && balance.balance_usd.is_some();
            sqlx::query(
                "UPDATE provider_credentials SET \
                   balance_usd = ?, \
                   balance_source = 'provider_api', \
                   balance_updated_at = ?, \
                   balance_updated_by = NULL, \
                   balance_available = ?, \
                   balance_currency = ?, \
                   balance_error = NULL, \
                   balance_fetched_at = ?, \
                   updated_at = ? \
                 WHERE id = ?",
            )
            .bind(balance.balance_usd)
            .bind(&finished_at)
            .bind(i64::from(available))
            .bind(&balance.currency)
            .bind(&finished_at)
            .bind(&finished_at)
            .bind(credential_id)
            .execute(&mut *tx)
            .await?;
            // A crossing is one usable USD balance strictly below a configured
            // threshold. The conditional update makes it exactly once per
            // stretch: the first sweep flips 0 -> 1, later sweeps affect no
            // row. Recovery (usable and not below) resets the state, so the
            // next crossing alerts again. An unavailable balance is unknown,
            // not a recovery.
            let below = available
                && balance.currency.eq_ignore_ascii_case("USD")
                && threshold.is_some_and(|threshold| {
                    balance.balance_usd.is_some_and(|value| value < threshold)
                });
            let crossed = if below {
                sqlx::query(
                    "UPDATE provider_credentials SET balance_low_alerted = 1 \
                     WHERE id = ? AND balance_low_alerted = 0",
                )
                .bind(credential_id)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                    == 1
            } else if available {
                sqlx::query("UPDATE provider_credentials SET balance_low_alerted = 0 WHERE id = ?")
                    .bind(credential_id)
                    .execute(&mut *tx)
                    .await?;
                false
            } else {
                false
            };
            if crossed && let Some(threshold) = threshold {
                let current =
                    events::EventValues::balance(balance.balance_usd, available, &balance.currency);
                events::record_balance_low(
                    &mut tx,
                    &events::BalanceLow {
                        provider_id,
                        credential_id,
                        old: previous_values.as_ref(),
                        new: &current,
                        threshold_usd: threshold,
                        effective_at: &finished_at,
                    },
                )
                .await?;
            }
            let detail = serde_json::json!({
                "available": available,
                "balance_usd": balance.balance_usd,
                "currency": balance.currency,
                "raw": balance.raw,
                "converted": balance.converted,
                "routable": balance.routable,
                "period_spend": balance.period_spend,
                "burn_rate": balance.burn_rate,
                "days_remaining": balance.days_remaining,
                "warnings": balance.warnings,
            });
            record_run(
                &mut tx,
                RunRecord {
                    provider_id,
                    credential_id: Some(credential_id),
                    kind: ConnectorKind::Balance,
                    started_at: &started_at,
                    finished_at: &finished_at,
                    status: "success",
                    detail: Some(&detail),
                    error: None,
                },
            )
            .await?;
            tx.commit().await?;
            Ok(BalanceRefreshView {
                ok: true,
                credential_id: credential_id.to_string(),
                available,
                balance_usd: balance.balance_usd,
                currency: balance.currency,
                raw: balance.raw,
                converted: balance.converted,
                routable: balance.routable,
                period_spend: balance.period_spend,
                burn_rate: balance.burn_rate,
                days_remaining: balance.days_remaining,
                warnings: balance.warnings,
                error: None,
                fetched_at: finished_at,
            })
        }
        Err(error) => {
            // Keep the last known value; mark it unavailable because this
            // fetch could not confirm it. Routing with the default warn gate
            // is unaffected either way.
            let message = error.to_string();
            sqlx::query(
                "UPDATE provider_credentials SET \
                   balance_available = 0, \
                   balance_error = ?, \
                   balance_fetched_at = ?, \
                   updated_at = ? \
                 WHERE id = ?",
            )
            .bind(&message)
            .bind(&finished_at)
            .bind(&finished_at)
            .bind(credential_id)
            .execute(&mut *tx)
            .await?;
            // The failed fetch is itself a durable event. The last known
            // balance stays in `old`; `new` is absent because nothing was
            // fetched. The crossing state is untouched: an unknown balance is
            // not a recovery.
            events::record_balance_fetch_failed(
                &mut tx,
                &events::BalanceFetchFailed {
                    provider_id,
                    credential_id,
                    old: previous_values.as_ref(),
                    error: &message,
                    effective_at: &finished_at,
                },
            )
            .await?;
            record_run(
                &mut tx,
                RunRecord {
                    provider_id,
                    credential_id: Some(credential_id),
                    kind: ConnectorKind::Balance,
                    started_at: &started_at,
                    finished_at: &finished_at,
                    status: "error",
                    detail: None,
                    error: Some(&message),
                },
            )
            .await?;
            tx.commit().await?;
            Ok(BalanceRefreshView {
                ok: false,
                credential_id: credential_id.to_string(),
                available: false,
                balance_usd: None,
                currency: "USD".to_string(),
                raw: None,
                converted: None,
                routable: false,
                period_spend: None,
                burn_rate: None,
                days_remaining: None,
                warnings: Vec::new(),
                error: Some(message),
                fetched_at: finished_at,
            })
        }
    }
}

/// Refreshes every credential of a provider, isolating failures per
/// credential.
pub async fn refresh_provider_balances(
    pool: &SqlitePool,
    secrets: &SecretBox,
    provider_id: &str,
) -> Result<ProviderBalancesView, ConnectorError> {
    if catalog::get_provider(pool, provider_id).await?.is_none() {
        return Err(ConnectorError::NotFound("provider"));
    }
    let credentials = catalog::list_credentials(pool, provider_id).await?;
    let mut results = Vec::with_capacity(credentials.len());
    let mut failed = 0usize;
    for credential in credentials {
        match refresh_balance(pool, secrets, provider_id, &credential.id).await {
            Ok(view) => {
                if !view.ok {
                    failed += 1;
                }
                results.push(view);
            }
            Err(error) => {
                failed += 1;
                results.push(BalanceRefreshView {
                    ok: false,
                    credential_id: credential.id,
                    available: false,
                    balance_usd: None,
                    currency: "USD".to_string(),
                    raw: None,
                    converted: None,
                    routable: false,
                    period_spend: None,
                    burn_rate: None,
                    days_remaining: None,
                    warnings: Vec::new(),
                    error: Some(error.to_string()),
                    fetched_at: catalog::now_ts(),
                });
            }
        }
    }
    Ok(ProviderBalancesView {
        provider_id: provider_id.to_string(),
        refreshed: results.len().saturating_sub(failed),
        failed,
        results,
    })
}

// ---------------------------------------------------------------------------
// Health
// ---------------------------------------------------------------------------

/// Probes the provider's health connector, or `None` when none is configured.
/// Returns a [`crate::probe::ProbeResult`]-shaped answer so the credential
/// Test action records it exactly like the `/models` probe.
pub async fn health_probe(
    pool: &SqlitePool,
    secrets: &SecretBox,
    provider_id: &str,
    credential_id: &str,
) -> Result<Option<crate::probe::ProbeResult>, ConnectorError> {
    let Some(config) = enabled_config(pool, provider_id, ConnectorKind::Health).await? else {
        return Ok(None);
    };
    let health = config.health.clone().unwrap_or_default();
    let base_url = provider_base_url(pool, provider_id).await?;
    let material = credential_material(pool, secrets, provider_id, Some(credential_id))
        .await?
        .ok_or(ConnectorError::NotFound("credential"))?;
    let started = std::time::Instant::now();
    let jar = config.follow_redirects.then(|| {
        jar_key(
            provider_id,
            ConnectorKind::Health,
            Some(material.credential.id.as_str()),
        )
    });
    let fetched = fetch_document(
        &base_url,
        &config,
        &material.headers,
        Some(material.secret.as_str()),
        FetchLimits::for_kind(ConnectorKind::Health),
        jar.as_deref(),
    )
    .await;
    let latency_ms = started.elapsed().as_millis() as u64;
    let (ok, http_status, error) = match fetched {
        Ok(fetched) => {
            let document: Option<Value> = serde_json::from_str(&fetched.body).ok();
            let extracted = extract_health(document.as_ref(), &health);
            (
                extracted.ok,
                Some(i64::from(fetched.status)),
                extracted.detail,
            )
        }
        Err(FetchError::Status(status)) => (false, Some(i64::from(status)), None),
        // A browser check keeps its HTTP status in the probe result, and the
        // detail names the page the provider served.
        Err(error @ FetchError::Challenge { status, .. }) => {
            (false, Some(i64::from(status)), Some(error.to_string()))
        }
        Err(error) => (false, None, Some(error.to_string())),
    };
    Ok(Some(crate::probe::ProbeResult {
        ok,
        http_status,
        latency_ms,
        error,
    }))
}

// ---------------------------------------------------------------------------
// Scheduling
// ---------------------------------------------------------------------------

/// Consecutive error runs raise the retry delay from 1 minute to the 1-hour
/// cap: 1, 2, 4, … 60 minutes.
pub fn retry_delay(consecutive_errors: u32) -> Duration {
    let exponent = consecutive_errors.saturating_sub(1).min(6);
    Duration::from_secs(60 * 2u64.pow(exponent)).min(Duration::from_secs(3600))
}

/// True when a credential's balance is due for a refresh. `last_finished_at`
/// is the newest balance run (any status); `consecutive_errors` counts the
/// newest runs with status `error`. Backoff and jitter are applied on top of
/// the connector cadence.
pub fn refresh_due(
    last_finished_at: Option<&str>,
    consecutive_errors: u32,
    interval_seconds: u64,
    jitter_seconds: u64,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let Some(last) = last_finished_at else {
        return true;
    };
    let Ok(last) = chrono::DateTime::parse_from_rfc3339(last) else {
        return true;
    };
    let base = if consecutive_errors == 0 {
        Duration::from_secs(interval_seconds)
    } else {
        // Errors only ever slow the schedule down; the normal cadence is the
        // floor and the 1-hour cap is the ceiling.
        retry_delay(consecutive_errors).max(Duration::from_secs(interval_seconds))
    };
    let wait = base + Duration::from_secs(jitter_seconds);
    now.signed_duration_since(last.with_timezone(&chrono::Utc))
        .to_std()
        .map(|elapsed| elapsed >= wait)
        .unwrap_or(true)
}

/// The background balance job: every [`BALANCE_TICK`] refreshes the
/// credentials whose connector cadence (with backoff and jitter) says they are
/// due. Failures are logged and retried; the job never exits.
pub fn spawn_balance_job(
    pool: SqlitePool,
    secrets: std::sync::Arc<SecretBox>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if let Err(error) = run_balance_sweep(&pool, &secrets).await {
                tracing::warn!(error = %error, "balance sweep failed");
            }
            tokio::time::sleep(BALANCE_TICK).await;
        }
    })
}

/// The background catalog job: opt-in only. Every [`BALANCE_TICK`] it runs
/// [`run_catalog_sweep`], which touches nothing unless a connector sets
/// `catalog.refresh_seconds` (absent by default), so a provider is never
/// polled for prices without the operator asking.
pub fn spawn_catalog_job(
    pool: SqlitePool,
    secrets: std::sync::Arc<SecretBox>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if let Err(error) = run_catalog_sweep(&pool, &secrets).await {
                tracing::warn!(error = %error, "catalog sweep failed");
            }
            tokio::time::sleep(BALANCE_TICK).await;
        }
    })
}

/// One sweep over enabled catalog connectors that opted into a cadence.
///
/// `catalog.refresh_seconds` is the opt-in: without it the connector is
/// on-demand only (`POST /api/providers/{id}/prices/refresh`, discovery) and
/// this sweep skips it. Due-ness uses the newest catalog run for the provider
/// (any credential) with the same backoff/jitter rules as balances.
pub async fn run_catalog_sweep(
    pool: &SqlitePool,
    secrets: &SecretBox,
) -> Result<usize, ConnectorError> {
    use rand::Rng;
    let connectors = sqlx::query_as::<_, (String, String)>(
        "SELECT provider_id, config_json FROM provider_connectors \
         WHERE kind = 'catalog' AND enabled = 1",
    )
    .fetch_all(pool)
    .await?;
    let mut refreshed = 0usize;
    for (provider_id, config_json) in connectors {
        let Ok(config) = serde_json::from_str::<ConnectorConfig>(&config_json) else {
            tracing::warn!(provider_id, "catalog connector config is corrupt");
            continue;
        };
        let Some(interval) = config.refresh_seconds(ConnectorKind::Catalog) else {
            continue;
        };
        let runs: Vec<(String, String)> = sqlx::query_as(
            "SELECT status, finished_at FROM connector_runs \
             WHERE provider_id = ? AND kind = 'catalog' \
             ORDER BY finished_at DESC, rowid DESC LIMIT 20",
        )
        .bind(&provider_id)
        .fetch_all(pool)
        .await?;
        let last = runs.first().map(|(_, finished)| finished.as_str());
        let errors = runs
            .iter()
            .take_while(|(status, _)| status == "error")
            .count() as u32;
        let jitter = rand::rng().random_range(0..=60);
        if !refresh_due(last, errors, interval, jitter, chrono::Utc::now()) {
            continue;
        }
        match refresh_prices(pool, secrets, None, &provider_id, None).await {
            Ok(view) if view.ok => refreshed += 1,
            Ok(view) => tracing::warn!(
                provider_id,
                error = view.error.as_deref().unwrap_or("catalog refresh failed"),
                "catalog refresh failed"
            ),
            Err(error) => tracing::warn!(
                provider_id,
                error = %error,
                "catalog refresh failed"
            ),
        }
    }
    Ok(refreshed)
}

/// One sweep over every enabled balance connector. Exposed for tests.
pub async fn run_balance_sweep(
    pool: &SqlitePool,
    secrets: &SecretBox,
) -> Result<usize, ConnectorError> {
    use rand::Rng;
    let connectors = sqlx::query_as::<_, (String, String)>(
        "SELECT provider_id, config_json FROM provider_connectors \
         WHERE kind = 'balance' AND enabled = 1",
    )
    .fetch_all(pool)
    .await?;
    let mut refreshed = 0usize;
    for (provider_id, config_json) in connectors {
        let Ok(config) = serde_json::from_str::<ConnectorConfig>(&config_json) else {
            tracing::warn!(provider_id, "balance connector config is corrupt");
            continue;
        };
        let interval = config
            .refresh_seconds(ConnectorKind::Balance)
            .unwrap_or(DEFAULT_REFRESH_SECONDS);
        let credentials = catalog::list_credentials(pool, &provider_id).await?;
        for credential in credentials {
            let runs: Vec<(String, String)> = sqlx::query_as(
                "SELECT status, finished_at FROM connector_runs \
                 WHERE provider_id = ? AND kind = 'balance' AND credential_id = ? \
                 ORDER BY finished_at DESC, rowid DESC LIMIT 20",
            )
            .bind(&provider_id)
            .bind(&credential.id)
            .fetch_all(pool)
            .await?;
            let last = runs.first().map(|(_, finished)| finished.as_str());
            let errors = runs
                .iter()
                .take_while(|(status, _)| status == "error")
                .count() as u32;
            let jitter = rand::rng().random_range(0..=60);
            if !refresh_due(last, errors, interval, jitter, chrono::Utc::now()) {
                continue;
            }
            match refresh_balance(pool, secrets, &provider_id, &credential.id).await {
                Ok(view) if view.ok => refreshed += 1,
                Ok(view) => tracing::warn!(
                    provider_id,
                    credential_id = %credential.id,
                    error = view.error.as_deref().unwrap_or("balance unavailable"),
                    "balance refresh failed"
                ),
                Err(error) => tracing::warn!(
                    provider_id,
                    credential_id = %credential.id,
                    error = %error,
                    "balance refresh failed"
                ),
            }
        }
    }
    Ok(refreshed)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// The authorization header a bearer upstream needs. The value is a
    /// template, never a secret: `{{secret}}` is substituted at fetch time.
    fn bearer_headers() -> BTreeMap<String, String> {
        BTreeMap::from([("authorization".to_string(), "Bearer {{secret}}".to_string())])
    }

    const CENTS_MODELS: &str = include_str!("../tests/fixtures/cents_models.json");
    const CENTS_USAGE: &str = include_str!("../tests/fixtures/cents_usage.json");
    const OPENROUTER_MODELS: &str = include_str!("../tests/fixtures/openrouter_models.json");

    /// A cents-quoted catalog mapping: nested tier pointers, a `custom` unit
    /// with `multiplier: 0.01`, and discovery metadata. It is an operator
    /// configuration now, not a shipped template, but the extraction rules it
    /// exercises (D44) are the same.
    fn cents_catalog_config() -> ConnectorConfig {
        ConnectorConfig {
            url: "/models".to_string(),
            headers: bearer_headers(),
            allow_private: false,
            follow_redirects: false,
            catalog: Some(CatalogConfig {
                entries: "$.data".to_string(),
                model_id: "$.id".to_string(),
                input: Some("$.pricing_usd_per_million_tokens.balanced.input".to_string()),
                output: Some("$.pricing_usd_per_million_tokens.balanced.output".to_string()),
                cache_read: Some(
                    "$.pricing_usd_per_million_tokens.balanced.cached_input".to_string(),
                ),
                cache_write: None,
                reasoning: None,
                unit: PriceUnit {
                    source: UnitSource::Custom,
                    multiplier: 0.01,
                    currency: "USD".to_string(),
                    fx_to_usd: None,
                    display: PriceDisplay {
                        symbol: "$".to_string(),
                        decimals: 4,
                    },
                    note: Some("quoted in cents — verify against an invoice".to_string()),
                },
                modalities_input: Some("$.input_modalities".to_string()),
                modalities_output: Some("$.output_modalities".to_string()),
                context_length: Some("$.context_length".to_string()),
                max_output: Some("$.max_output_tokens".to_string()),
                supported_parameters: None,
                apply_on_discovery: true,
                refresh_seconds: None,
            }),
            balance: None,
            health: None,
        }
    }

    /// The balance half of the same convention: one 0.01 multiplier turns
    /// every money field in the usage payload into USD (D52).
    fn cents_balance_config() -> ConnectorConfig {
        ConnectorConfig {
            url: "/v2/usage/summary?range=30d".to_string(),
            headers: bearer_headers(),
            allow_private: false,
            follow_redirects: false,
            catalog: None,
            balance: Some(BalanceConfig {
                balance: "$.balance".to_string(),
                available: Some("$.available".to_string()),
                currency: Some("$.currency".to_string()),
                period_spend: Some("$.period_spend".to_string()),
                burn_rate: Some("$.burn_rate".to_string()),
                days_remaining: Some("$.days_remaining".to_string()),
                unit: BalanceUnit {
                    multiplier: 0.01,
                    currency: "USD".to_string(),
                    fx_to_usd: None,
                    display: PriceDisplay {
                        symbol: "$".to_string(),
                        decimals: 2,
                    },
                    note: Some("quoted in cents — verify against an invoice".to_string()),
                },
                refresh_seconds: Some(DEFAULT_REFRESH_SECONDS),
            }),
            health: None,
        }
    }

    #[test]
    fn a_lone_path_resolves_objects_and_array_indexes() {
        let document = serde_json::json!({
            "data": [
                {"id": "a", "price": {"in": 1.5, "out": "2.5"}},
                {"id": "b", "price": {"in": -1, "out": 4}}
            ]
        });
        let read = |source: &str| {
            FieldExpr::path(source, "test")
                .expect("valid path")
                .value(&document)
        };
        assert_eq!(read("$.data[1].id").and_then(Value::as_str), Some("b"));
        assert_eq!(
            read("$.data[0].price.out").and_then(Value::as_str),
            Some("2.5")
        );
        assert!(read("$.data[2]").is_none(), "index past the end");
        assert!(read("$.missing").is_none());
        assert!(
            FieldExpr::path("/data/1/id", "test").is_err(),
            "a path must start with $"
        );
        assert!(
            FieldExpr::path("$.data[1", "test").is_err(),
            "an unclosed array index is a syntax error"
        );
        assert!(
            FieldExpr::path("data", "test").is_err(),
            "a path must start with $"
        );
        assert!(
            FieldExpr::path("$.id + 1", "test").is_err(),
            "a lone-path field rejects arithmetic"
        );
    }

    #[test]
    fn numeric_strings_are_accepted_and_text_is_not() {
        let document = serde_json::json!({ "price": "2$", "text": "call us", "nothing": null });
        assert_eq!(run_expression("$.price", &document), Ok(2.0));
        assert!(run_expression("$.text", &document).is_err());
        assert!(run_expression("$.nothing", &document).is_err());
    }

    fn run_expression(source: &str, document: &Value) -> Result<f64, ExpressionError> {
        FieldExpr::numeric(source, "test")
            .expect("valid expression")
            .evaluate(document)
    }

    #[test]
    fn the_cents_mapping_resolves_every_fixture_model_at_the_balanced_tier() {
        let document: Value = serde_json::from_str(CENTS_MODELS).expect("fixture parses");
        let config = cents_catalog_config();
        let catalog = config.catalog.expect("catalog section");
        let extraction = extract_catalog(&document, &catalog).expect("mapping applies");

        assert_eq!(extraction.entries_seen, 10);
        assert_eq!(extraction.matched, 10);
        assert_eq!(extraction.skipped, 0);
        assert!(extraction.errors.is_empty(), "{:?}", extraction.errors);

        let deepseek = extraction
            .entries
            .iter()
            .find(|entry| entry.model_id == "deepseek-ai/DeepSeek-V4.1-Flash-1017")
            .expect("deepseek entry");
        // The mapping declares `multiplier: 0.01` (prices quoted in cents,
        // D44): each raw number is scaled once, with no provider branch.
        assert!(close(deepseek.input_per_m, 0.0035));
        assert!(close(deepseek.cache_read_per_m, 0.0007));
        assert!(close(deepseek.output_per_m, 0.0105));
        assert!(!deepseek.variable_price);
        assert_eq!(deepseek.currency, "USD");

        // Discovery reads the same document's metadata without prices.
        let discovered = extract_discovery_entries(&document, &catalog).expect("entries");
        let deepseek = discovered
            .iter()
            .find(|entry| entry.model_id == "deepseek-ai/DeepSeek-V4.1-Flash-1017")
            .expect("deepseek discovery entry");
        assert_eq!(deepseek.modalities_input, Some(vec!["text".to_string()]));
        assert_eq!(deepseek.context_length, Some(163_840));
        assert_eq!(deepseek.max_output_tokens, Some(65_536));
    }

    #[test]
    fn openrouter_template_scales_per_token_strings_to_per_million() {
        let document: Value = serde_json::from_str(OPENROUTER_MODELS).expect("fixture parses");
        let template = templates()
            .into_iter()
            .find(|template| template.id == "openrouter_per_token")
            .expect("template");
        let extraction = extract_catalog(
            &document,
            template
                .configs
                .catalog
                .as_ref()
                .expect("catalog config")
                .catalog
                .as_ref()
                .expect("catalog section"),
        )
        .expect("mapping applies");
        assert!(extraction.matched > 0);
        let entry = extraction
            .entries
            .iter()
            .find(|entry| entry.input_per_m.is_some_and(|value| value > 1.0))
            .expect("a per-token string scaled above 1 USD/M");
        assert!(entry.input_per_m.expect("input") > 0.0);
    }

    #[test]
    fn missing_and_non_numeric_prices_skip_that_entry_only() {
        let document = serde_json::json!({
            "data": [
                {"id": "missing", "price": {"input": 1}},
                {"id": "text", "price": {"input": "n/a", "output": 2}},
                {"id": "ok", "price": {"input": "0.5", "output": "2"}}
            ]
        });
        let config = CatalogConfig {
            entries: "$.data".to_string(),
            model_id: "$.id".to_string(),
            input: Some("$.price.input".to_string()),
            output: Some("$.price.output".to_string()),
            cache_read: None,
            cache_write: None,
            reasoning: None,
            unit: PriceUnit::default(),
            modalities_input: None,
            modalities_output: None,
            context_length: None,
            max_output: None,
            supported_parameters: None,
            apply_on_discovery: false,
            refresh_seconds: None,
        };
        let extraction = extract_catalog(&document, &config).expect("mapping");
        assert_eq!(extraction.entries_seen, 3);
        assert_eq!(extraction.matched, 1, "only the complete entry survives");
        assert_eq!(extraction.skipped, 2);
        assert_eq!(extraction.entries[0].model_id, "ok");
        assert_eq!(extraction.entries[0].input_per_m, Some(0.5));
        assert!(
            extraction
                .errors
                .iter()
                .any(|error| error.contains("missing"))
        );
        assert!(
            extraction
                .errors
                .iter()
                .any(|error| error.contains("is not a number")),
            "{:?}",
            extraction.errors
        );
    }

    #[test]
    fn negative_components_follow_the_variable_rule() {
        let document = serde_json::json!({
            "data": [{"id": "auto", "price": {"input": -1, "output": "-1"}}]
        });
        let config = CatalogConfig {
            entries: "$.data".to_string(),
            model_id: "$.id".to_string(),
            input: Some("$.price.input".to_string()),
            output: Some("$.price.output".to_string()),
            cache_read: None,
            cache_write: None,
            reasoning: None,
            unit: PriceUnit {
                source: UnitSource::PerToken,
                ..PriceUnit::default()
            },
            modalities_input: None,
            modalities_output: None,
            context_length: None,
            max_output: None,
            supported_parameters: None,
            apply_on_discovery: false,
            refresh_seconds: None,
        };
        let extraction = extract_catalog(&document, &config).expect("mapping");
        assert_eq!(extraction.matched, 1, "a variable entry is still mapped");
        let entry = &extraction.entries[0];
        assert!(entry.variable_price);
        assert_eq!(entry.input_per_m, None, "never a fake number");
        assert_eq!(entry.output_per_m, None);
    }

    #[test]
    fn unit_sources_parse_and_validate() {
        assert_eq!(
            serde_json::from_str::<UnitSource>("\"per_token\"").unwrap(),
            UnitSource::PerToken
        );
        assert_eq!(
            serde_json::from_str::<UnitSource>("\"per_million_tokens\"").unwrap(),
            UnitSource::PerMillionTokens
        );
        assert_eq!(
            serde_json::from_str::<UnitSource>("\"custom\"").unwrap(),
            UnitSource::Custom
        );
        assert!(serde_json::from_str::<UnitSource>("\"per_request\"").is_err());
        assert!(validate_refresh_seconds(60, "x").is_ok());
        assert!(validate_refresh_seconds(900, "x").is_ok());
        assert!(validate_refresh_seconds(86_400, "x").is_ok());
        assert!(validate_refresh_seconds(59, "x").is_err());
        assert!(validate_refresh_seconds(86_401, "x").is_err());
    }

    fn close(actual: Option<f64>, expected: f64) -> bool {
        actual.is_some_and(|value| (value - expected).abs() < 1e-12)
    }

    fn price_config(unit: PriceUnit) -> CatalogConfig {
        CatalogConfig {
            entries: "$.data".to_string(),
            model_id: "$.id".to_string(),
            input: Some("$.price.input".to_string()),
            output: Some("$.price.output".to_string()),
            cache_read: Some("$.price.cache".to_string()),
            cache_write: None,
            reasoning: None,
            unit,
            modalities_input: None,
            modalities_output: None,
            context_length: None,
            max_output: None,
            supported_parameters: None,
            apply_on_discovery: false,
            refresh_seconds: None,
        }
    }

    fn three_prices() -> Value {
        serde_json::json!({
            "data": [{"id": "m", "price": {"input": 1, "output": 2, "cache": 0.07}}]
        })
    }

    #[test]
    fn unit_conversion_table_covers_every_source_and_fx() {
        let cases: [(UnitSource, f64, &str, Option<f64>, f64); 4] = [
            (UnitSource::PerToken, 1.0, "USD", None, 1_000_000.0),
            (UnitSource::PerMillionTokens, 1.0, "USD", None, 1.0),
            (UnitSource::Custom, 0.01, "USD", None, 0.01),
            (UnitSource::Custom, 1.0, "EUR", Some(1.1), 1.1),
        ];
        for (source, multiplier, currency, fx, expected) in cases {
            let unit = PriceUnit {
                source,
                multiplier,
                currency: currency.to_string(),
                fx_to_usd: fx,
                ..PriceUnit::default()
            };
            let extraction =
                extract_catalog(&three_prices(), &price_config(unit)).expect("mapping");
            let entry = &extraction.entries[0];
            assert_eq!(
                entry.input_per_m.map(|v| (v * 1e6).round() / 1e6),
                Some((expected * 1e6).round() / 1e6),
                "{source:?} {multiplier} {currency} {fx:?}"
            );
            assert_eq!(entry.currency, "USD", "fx or USD makes it routable");
            assert!(!entry.variable_price);
        }
    }

    #[test]
    fn custom_multiplier_scales_without_a_provider_branch() {
        let extraction = extract_catalog(
            &three_prices(),
            &price_config(PriceUnit {
                source: UnitSource::Custom,
                multiplier: 0.01,
                ..PriceUnit::default()
            }),
        )
        .expect("mapping");
        assert!(close(extraction.entries[0].input_per_m, 0.01));
        assert!(close(extraction.entries[0].cache_read_per_m, 0.0007));
    }

    #[test]
    fn non_usd_without_fx_is_stored_unpriced_and_warned() {
        let extraction = extract_catalog(
            &three_prices(),
            &price_config(PriceUnit {
                source: UnitSource::PerMillionTokens,
                currency: "EUR".to_string(),
                ..PriceUnit::default()
            }),
        )
        .expect("mapping");
        let entry = &extraction.entries[0];
        assert_eq!(entry.currency, "EUR");
        assert!(entry.variable_price, "non-USD without FX is unpriced");
        assert_eq!(entry.input_per_m, None);
        assert_eq!(entry.output_per_m, None);
        let sample = &extraction.samples[0];
        assert_eq!(sample.raw.input, Some(1.0), "the raw number is still shown");
        assert_eq!(sample.converted_per_m.input, Some(1.0));
        assert!(
            sample
                .warnings
                .iter()
                .any(|warning| warning.contains("no fx_to_usd")),
            "{:?}",
            sample.warnings
        );
    }

    #[test]
    fn implausible_input_prices_warn_but_still_extract() {
        let low = extract_catalog(
            &three_prices(),
            &price_config(PriceUnit {
                source: UnitSource::Custom,
                multiplier: 0.001,
                ..PriceUnit::default()
            }),
        )
        .expect("mapping");
        assert_eq!(low.entries[0].input_per_m, Some(0.001));
        assert_eq!(low.samples[0].raw.input, Some(1.0));
        assert_eq!(low.samples[0].converted_per_m.input, Some(0.001));
        assert!(
            low.samples[0].warnings.is_empty(),
            "0.001 is inside the accepted band"
        );

        let too_low = extract_catalog(
            &three_prices(),
            &price_config(PriceUnit {
                source: UnitSource::Custom,
                multiplier: 0.0001,
                ..PriceUnit::default()
            }),
        )
        .expect("mapping");
        assert!(
            too_low.samples[0]
                .warnings
                .iter()
                .any(|warning| warning.contains("check the unit")),
            "{:?}",
            too_low.samples[0].warnings
        );

        let too_high = extract_catalog(
            &serde_json::json!({"data": [{"id": "m", "price": {"input": 1001, "output": 2}}]}),
            &price_config(PriceUnit::default()),
        )
        .expect("mapping");
        assert!(
            too_high.samples[0]
                .warnings
                .iter()
                .any(|warning| warning.contains("check the unit"))
        );
    }

    #[test]
    fn a_zero_custom_multiplier_is_unpriced_and_warned() {
        let extraction = extract_catalog(
            &three_prices(),
            &price_config(PriceUnit {
                source: UnitSource::Custom,
                multiplier: 0.0,
                ..PriceUnit::default()
            }),
        )
        .expect("mapping");
        assert!(extraction.entries[0].variable_price);
        assert_eq!(extraction.entries[0].input_per_m, None);
        assert!(
            extraction
                .warnings
                .iter()
                .any(|warning| warning.contains("not a positive number"))
        );
    }

    #[test]
    fn cents_fixture_raw_seven_hundredths_becomes_00007_with_the_warning() {
        let document: Value = serde_json::from_str(CENTS_MODELS).expect("fixture parses");
        let extraction = extract_catalog(
            &document,
            cents_catalog_config().catalog.as_ref().expect("catalog"),
        )
        .expect("mapping");
        let mistral = extraction
            .entries
            .iter()
            .find(|entry| entry.model_id == "mistralai/Mistral-Large-3")
            .expect("mistral");
        assert!(close(mistral.input_per_m, 0.0007));
        let mistral = extraction
            .samples
            .iter()
            .find(|sample| sample.model_id.as_deref() == Some("mistralai/Mistral-Large-3"))
            .expect("mistral sample");
        assert!(close(mistral.raw.input, 0.07));
        assert!(close(mistral.converted_per_m.input, 0.0007));
        assert!(
            mistral
                .warnings
                .iter()
                .any(|warning| warning.contains("check the unit")),
            "{:?}",
            mistral.warnings
        );
    }

    #[test]
    fn config_validation_names_the_failing_field() {
        let mut config = cents_catalog_config();
        config.url.clear();
        assert!(config.validate(ConnectorKind::Catalog).is_err());

        let mut config = cents_catalog_config();
        config.catalog.as_mut().unwrap().entries = "data".to_string();
        let error = config
            .validate(ConnectorKind::Catalog)
            .expect_err("bad pointer");
        assert!(error.to_string().contains("catalog.entries"), "{error}");

        let mut config = cents_catalog_config();
        config.catalog.as_mut().unwrap().input = None;
        config.catalog.as_mut().unwrap().output = None;
        assert!(config.validate(ConnectorKind::Catalog).is_err());

        let mut config = cents_balance_config();
        config.balance.as_mut().unwrap().refresh_seconds = Some(5);
        assert!(config.validate(ConnectorKind::Balance).is_err());

        let mut config = cents_catalog_config();
        config
            .headers
            .insert("host".to_string(), "evil".to_string());
        assert!(config.validate(ConnectorKind::Catalog).is_err());
    }

    /// A price pointer that repeats the entries path is surfaced as a preview
    /// warning with the entry-relative form, instead of failing every entry.
    #[test]
    fn a_pointer_that_repeats_the_entries_path_is_flagged_for_preview() {
        let mut config = cents_catalog_config();
        let catalog = config.catalog.as_mut().expect("catalog");
        catalog.entries = "$.models".to_string();
        catalog.model_id = "$.modelId".to_string();
        catalog.input = Some("$.models[1].input".to_string());
        catalog.output = Some("$.output".to_string());

        let warnings = config
            .validate_present(ConnectorKind::Catalog)
            .expect("well-formed");
        assert!(
            warnings.iter().any(|warning| warning
                .contains("catalog.input repeats the entries path")
                && warning.contains("use $.input")),
            "{warnings:?}"
        );
        assert!(
            !warnings
                .iter()
                .any(|warning| warning.contains("catalog.output repeats")),
            "a relative pointer is left alone: {warnings:?}"
        );
    }

    #[test]
    fn cents_balance_fixture_resolves_with_the_multiplier() {
        let document: Value = serde_json::from_str(CENTS_USAGE).expect("fixture parses");
        let config = cents_balance_config().balance.expect("balance section");
        let balance = extract_balance(&document, &config).expect("balance resolves");
        // D52: the usage payload is quoted in cents like the prices, so the
        // same 0.01 multiplier turns every money field into USD.
        assert_eq!(balance.raw, Some(12.34));
        assert_eq!(balance.converted, Some(0.1234));
        assert_eq!(balance.balance_usd, Some(0.1234));
        assert!(balance.routable);
        assert!(balance.available);
        assert_eq!(balance.currency, "USD");
        assert!((balance.period_spend.expect("spend") - 0.0514).abs() < 1e-12);
        assert!((balance.burn_rate.expect("burn") - 0.0042).abs() < 1e-12);
        // Days are a count, never scaled.
        assert_eq!(balance.days_remaining, Some(29.4));
        assert!(balance.warnings.is_empty(), "{:?}", balance.warnings);
    }

    #[test]
    fn balance_subtract_applies_before_the_multiplier() {
        // A remaining balance written as total minus usage, in USD.
        let document = serde_json::json!({
            "data": { "total_credits": 100.0, "total_usage": 42.5 }
        });
        let config = BalanceConfig {
            balance: "$.data.total_credits - $.data.total_usage".to_string(),
            available: None,
            currency: Some("USD".to_string()),
            period_spend: Some("$.data.total_usage".to_string()),
            burn_rate: None,
            days_remaining: None,
            unit: BalanceUnit::default(),
            refresh_seconds: None,
        };
        let balance = extract_balance(&document, &config).expect("extract");
        assert_eq!(balance.raw, Some(57.5), "subtracted before any scaling");
        assert_eq!(balance.converted, Some(57.5));
        assert_eq!(balance.balance_usd, Some(57.5));
        assert_eq!(balance.period_spend, Some(42.5));
        assert!(balance.routable);
        assert!(balance.warnings.is_empty());

        // The same difference with a cents multiplier: the subtraction happens
        // on the raw numbers, then ×0.01.
        let mut cents = config.clone();
        cents.unit.multiplier = 0.01;
        let balance = extract_balance(&document, &cents).expect("extract");
        assert_eq!(balance.raw, Some(57.5));
        assert!((balance.converted.expect("converted") - 0.575).abs() < 1e-12);

        // An operand that does not resolve is an error, not a silent zero.
        let broken = BalanceConfig {
            balance: "$.data.total_credits - $.data.missing".to_string(),
            ..config
        };
        assert!(extract_balance(&document, &broken).is_err());
    }

    #[test]
    fn balance_multiplier_warns_and_never_stores_a_non_positive_scale() {
        let document = serde_json::json!({ "balance": 1_234_500, "currency": "USD" });
        for multiplier in [0.0, -1.0] {
            let config = BalanceConfig {
                balance: "$.balance".to_string(),
                available: None,
                currency: None,
                period_spend: None,
                burn_rate: None,
                days_remaining: None,
                unit: BalanceUnit {
                    multiplier,
                    ..BalanceUnit::default()
                },
                refresh_seconds: None,
            };
            let balance = extract_balance(&document, &config).expect("extract");
            assert_eq!(balance.raw, Some(1_234_500.0));
            assert_eq!(balance.converted, None);
            assert_eq!(balance.balance_usd, None, "no amount without a unit");
            assert!(
                balance
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("not a positive number")),
                "{:?}",
                balance.warnings
            );
        }

        // 1,234,500 cents is a balance quoted in cents.
        let config = BalanceConfig {
            balance: "$.balance".to_string(),
            available: None,
            currency: None,
            period_spend: None,
            burn_rate: None,
            days_remaining: None,
            unit: BalanceUnit {
                multiplier: 0.01,
                ..BalanceUnit::default()
            },
            refresh_seconds: None,
        };
        let balance = extract_balance(&document, &config).expect("extract");
        assert!((balance.balance_usd.expect("usd") - 12_345.0).abs() < 1e-9);
    }

    #[test]
    fn balance_outside_the_plausible_band_warns_but_is_stored() {
        let config = BalanceConfig {
            balance: "$.balance".to_string(),
            available: None,
            currency: None,
            period_spend: None,
            burn_rate: None,
            days_remaining: None,
            unit: BalanceUnit::default(),
            refresh_seconds: None,
        };
        let huge = extract_balance(
            &serde_json::json!({ "balance": 999_999_999_999.0 }),
            &config,
        )
        .expect("extract");
        assert!(
            huge.warnings
                .iter()
                .any(|warning| warning.contains("check the unit multiplier")),
            "{:?}",
            huge.warnings
        );

        // A missing operand is an error, never a silent zero.
        let broken = extract_balance(
            &serde_json::json!({ "balance": 10.0 }),
            &BalanceConfig {
                balance: "$.balance - $.unused".to_string(),
                ..config.clone()
            },
        );
        assert!(broken.is_err());

        // Spending more than the balance is refused: a remaining balance
        // cannot be negative, so it is never stored as one.
        let over = extract_balance(
            &serde_json::json!({ "balance": 10.0, "spent": 42.0 }),
            &BalanceConfig {
                balance: "$.balance - $.spent".to_string(),
                ..config
            },
        );
        let error = over.expect_err("a negative remaining balance is refused");
        assert!(error.to_string().contains("cannot be negative"), "{error}");
    }

    #[test]
    fn non_usd_balance_without_fx_is_stored_but_not_routable() {
        let config = BalanceConfig {
            balance: "$.balance".to_string(),
            available: None,
            currency: None,
            period_spend: None,
            burn_rate: None,
            days_remaining: None,
            unit: BalanceUnit {
                currency: "EUR".to_string(),
                ..BalanceUnit::default()
            },
            refresh_seconds: None,
        };
        let balance =
            extract_balance(&serde_json::json!({ "balance": 10.0 }), &config).expect("extract");
        assert!(!balance.routable);
        assert_eq!(balance.currency, "EUR", "the source currency is kept");
        assert_eq!(balance.balance_usd, Some(10.0), "the value is stored");
        assert!(
            balance
                .warnings
                .iter()
                .any(|warning| warning.contains("excluded from routing")),
            "{:?}",
            balance.warnings
        );

        // With a static rate the stored amount becomes USD.
        let config = BalanceConfig {
            unit: BalanceUnit {
                currency: "EUR".to_string(),
                fx_to_usd: Some(1.1),
                ..BalanceUnit::default()
            },
            ..config
        };
        let balance =
            extract_balance(&serde_json::json!({ "balance": 10.0 }), &config).expect("extract");
        assert!(balance.routable);
        assert_eq!(balance.currency, "USD");
        assert!((balance.balance_usd.expect("usd") - 11.0).abs() < 1e-12);
    }

    #[test]
    fn available_false_is_null_and_never_zero() {
        let document = serde_json::json!({
            "balance": 0,
            "available": false,
            "currency": "USD"
        });
        let config = BalanceConfig {
            balance: "$.balance".to_string(),
            available: Some("$.available".to_string()),
            currency: Some("$.currency".to_string()),
            period_spend: None,
            burn_rate: None,
            days_remaining: None,
            unit: BalanceUnit::default(),
            refresh_seconds: None,
        };
        let balance = extract_balance(&document, &config).expect("extract");
        assert!(!balance.available);
        assert_eq!(balance.balance_usd, None, "unavailable is never 0");
    }

    #[test]
    fn balance_requires_a_non_negative_number() {
        let config = BalanceConfig {
            balance: "$.balance".to_string(),
            available: None,
            currency: None,
            period_spend: None,
            burn_rate: None,
            days_remaining: None,
            unit: BalanceUnit::default(),
            refresh_seconds: None,
        };
        for document in [
            serde_json::json!({}),
            serde_json::json!({"balance": "n/a"}),
            serde_json::json!({"balance": -3}),
        ] {
            assert!(extract_balance(&document, &config).is_err(), "{document}");
        }
        let balance = extract_balance(&serde_json::json!({"balance": "3.5"}), &config)
            .expect("numeric string");
        assert_eq!(balance.balance_usd, Some(3.5));
    }

    #[test]
    fn health_pointer_decides_the_answer() {
        let config = HealthConfig {
            ok_pointer: Some("$.status.ok".to_string()),
        };
        assert!(extract_health(Some(&serde_json::json!({"status": {"ok": true}})), &config).ok);
        assert!(!extract_health(Some(&serde_json::json!({"status": {"ok": false}})), &config).ok);
        assert!(!extract_health(Some(&serde_json::json!({})), &config).ok);
        assert!(!extract_health(None, &config).ok);
        assert!(
            extract_health(None, &HealthConfig::default()).ok,
            "2xx is enough"
        );
    }

    #[test]
    fn ssrf_guards_block_metadata_link_local_and_special_ranges() {
        for ip in [
            "169.254.169.254",
            "169.254.0.1",
            "fd00:ec2::254",
            "fe80::1",
            "0.0.0.0",
            "::",
            "224.0.0.1",
            "ff02::1",
            "255.255.255.255",
        ] {
            let ip: IpAddr = ip.parse().expect("ip");
            assert_eq!(
                classify_ip(ip, true).expect_err("must be blocked even with allow_private"),
                match ip {
                    IpAddr::V4(v4) if v4 == std::net::Ipv4Addr::new(169, 254, 169, 254) => {
                        BlockReason::Metadata
                    }
                    IpAddr::V4(v4) if v4.is_link_local() => BlockReason::LinkLocal,
                    IpAddr::V4(v4) if v4.is_broadcast() => BlockReason::Broadcast,
                    IpAddr::V4(v4) if v4.is_multicast() => BlockReason::Multicast,
                    IpAddr::V6(v6)
                        if v6 == "fd00:ec2::254".parse::<std::net::Ipv6Addr>().unwrap() =>
                    {
                        BlockReason::Metadata
                    }
                    IpAddr::V6(v6) if v6.is_unicast_link_local() => BlockReason::LinkLocal,
                    IpAddr::V6(v6) if v6.is_multicast() => BlockReason::Multicast,
                    _ => BlockReason::Unspecified,
                }
            );
        }
    }

    #[test]
    fn ssrf_guards_gate_loopback_and_private_on_allow_private() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "100.64.0.1",
            "::1",
            "fd12::1",
        ] {
            let ip: IpAddr = ip.parse().expect("ip");
            assert!(
                classify_ip(ip, true).is_ok(),
                "{ip} allowed for local testing"
            );
            assert!(classify_ip(ip, false).is_err(), "{ip} blocked by default");
        }
        for ip in ["8.8.8.8", "2001:4860:4860::8888"] {
            let ip: IpAddr = ip.parse().expect("ip");
            assert!(classify_ip(ip, false).is_ok(), "public {ip} is allowed");
        }
        // An IPv4-mapped private address is judged as its IPv4 address.
        let mapped: IpAddr = "::ffff:10.0.0.1".parse().expect("ip");
        assert_eq!(classify_ip(mapped, false), Err(BlockReason::Private));
    }

    /// A catalog document that used to fail the 1 MiB cap now arrives whole:
    /// the cap counts upstream bytes, and a catalog grows with the provider's
    /// model list (OpenRouter measured 984 KB on 2026-12-24, models.dev 7.4 MB).
    #[tokio::test]
    async fn a_catalog_larger_than_one_mib_is_fetched_whole() {
        use crate::test_support::spawn_static_server;

        let body = "x".repeat(SMALL_RESPONSE_BYTES + 4096);
        let (addr, _) = spawn_static_server("200 OK", &body).await;
        let config = redirect_config(format!("http://{addr}/models"), false);
        let fetched = fetch_document(
            &format!("http://{addr}"),
            &config,
            &BTreeMap::new(),
            None,
            FetchLimits::for_kind(ConnectorKind::Catalog),
            None,
        )
        .await
        .expect("a catalog over the small-document cap is accepted");
        assert_eq!(fetched.body.len(), body.len());
        assert!(
            fetched.body.len() > SMALL_RESPONSE_BYTES,
            "the document is larger than the balance and health cap"
        );
    }

    /// The sample endpoint returns whatever `fetch_document` hands back, so
    /// the fetch cap is the only bound on a large document. Exactly at the cap
    /// is accepted; one byte over is refused instead of being cut, and the
    /// error names the cap that applied (D87).
    #[tokio::test]
    async fn a_response_at_the_cap_is_accepted_and_one_byte_over_is_refused() {
        use crate::test_support::spawn_static_server;

        let limits = test_limits(Duration::from_secs(10));
        let at_cap = "x".repeat(limits.max_bytes);
        let (addr, _) = spawn_static_server("200 OK", &at_cap).await;
        let config = redirect_config(format!("http://{addr}/models"), false);
        let fetched = fetch_document(
            &format!("http://{addr}"),
            &config,
            &BTreeMap::new(),
            None,
            limits,
            None,
        )
        .await
        .expect("a body of exactly the cap is accepted");
        assert_eq!(fetched.body.len(), limits.max_bytes);

        let over_cap = "x".repeat(limits.max_bytes + 1);
        let (addr, _) = spawn_static_server("200 OK", &over_cap).await;
        let config = redirect_config(format!("http://{addr}/models"), false);
        let error = fetch_document(
            &format!("http://{addr}"),
            &config,
            &BTreeMap::new(),
            None,
            limits,
            None,
        )
        .await
        .expect_err("a body over the cap is refused");
        assert_eq!(error, FetchError::TooLarge(limits.max_bytes));
        assert!(
            error.to_string().contains("1 MiB cap"),
            "the message names the cap that applied: {error}"
        );
    }

    /// The budget is per kind: a catalog gets room for a whole model list, the
    /// two small-document kinds keep the tight cap (D87).
    #[test]
    fn fetch_limits_differ_by_connector_kind() {
        let catalog = FetchLimits::for_kind(ConnectorKind::Catalog);
        assert_eq!(catalog.max_bytes, 64 * 1024 * 1024);
        assert_eq!(catalog.timeout, Duration::from_secs(120));
        for kind in [ConnectorKind::Balance, ConnectorKind::Health] {
            let limits = FetchLimits::for_kind(kind);
            assert_eq!(limits.max_bytes, SMALL_RESPONSE_BYTES);
            assert_eq!(limits.timeout, FETCH_TIMEOUT);
        }
        assert!(
            FetchLimits::for_kind(ConnectorKind::Catalog).max_bytes
                > FetchLimits::for_kind(ConnectorKind::Balance).max_bytes
        );
    }

    #[test]
    fn urls_resolve_relative_paths_against_the_provider_origin() {
        assert_eq!(
            resolve_url("https://api.example.com/v1", "/v2/usage/summary?range=30d").unwrap(),
            "https://api.example.com/v2/usage/summary?range=30d"
        );
        assert_eq!(
            resolve_url("http://127.0.0.1:9000/v1", "/models").unwrap(),
            "http://127.0.0.1:9000/models"
        );
        assert_eq!(
            resolve_url("https://api.example.com/v1", "https://other.example/models").unwrap(),
            "https://other.example/models"
        );
        assert!(resolve_url("https://api.example.com/v1", "models").is_err());
        assert!(resolve_url("https://api.example.com/v1", "").is_err());
    }

    #[test]
    fn retry_backoff_doubles_to_one_hour_and_refresh_due_applies_it() {
        assert_eq!(retry_delay(1), Duration::from_secs(60));
        assert_eq!(retry_delay(2), Duration::from_secs(120));
        assert_eq!(retry_delay(6), Duration::from_secs(1920));
        assert_eq!(retry_delay(7), Duration::from_secs(3600));
        assert_eq!(retry_delay(50), Duration::from_secs(3600));

        let now = chrono::DateTime::parse_from_rfc3339("2026-01-01T01:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert!(refresh_due(None, 0, 900, 0, now));
        assert!(refresh_due(Some("2026-01-01T00:00:00Z"), 0, 900, 0, now));
        assert!(!refresh_due(Some("2026-01-01T00:50:00Z"), 0, 900, 0, now));
        // Two consecutive errors wait 2 minutes on a 60 s cadence.
        assert_eq!(retry_delay(2), Duration::from_secs(120));
        assert!(!refresh_due(Some("2026-01-01T00:59:30Z"), 2, 60, 0, now));
        assert!(refresh_due(Some("2026-01-01T00:57:00Z"), 2, 60, 0, now));
        // Backoff never shortens a slower cadence.
        assert!(!refresh_due(Some("2026-01-01T00:59:00Z"), 2, 900, 0, now));
        // Many errors cap at one hour.
        assert!(!refresh_due(Some("2026-01-01T00:00:30Z"), 50, 60, 0, now));
        assert!(refresh_due(Some("2026-01-01T00:00:00Z"), 50, 60, 0, now));
        // Clock skew and corrupt timestamps do not wedge the schedule.
        assert!(refresh_due(Some("not-a-date"), 0, 900, 0, now));
        assert!(refresh_due(Some("2026-01-02T00:00:00Z"), 0, 900, 0, now));
    }

    #[test]
    fn templates_are_valid_json_documents() {
        let shipped = templates();
        assert_eq!(shipped.len(), 2);
        for template in shipped {
            for (kind, config) in [
                (ConnectorKind::Catalog, template.configs.catalog.as_ref()),
                (ConnectorKind::Balance, template.configs.balance.as_ref()),
                (ConnectorKind::Health, template.configs.health.as_ref()),
            ] {
                let Some(config) = config else {
                    continue;
                };
                let json = serde_json::to_value(config).expect("serializes");
                let parsed: ConnectorConfig = serde_json::from_value(json).expect("round trips");
                assert_eq!(&parsed, config);
                config.validate(kind).expect("template validates");
                // The document is plain JSON, not code.
                assert!(!serde_json::to_string(config).unwrap().contains("=>"));
            }
        }
    }

    #[test]
    fn secret_placeholder_is_substituted_only_at_fetch_time() {
        assert_eq!(
            substitute_secret("Bearer {{secret}}", Some("sk-1")).unwrap(),
            "Bearer sk-1"
        );
        assert_eq!(substitute_secret("plain", None).unwrap(), "plain");
        assert!(substitute_secret("Bearer {{secret}}", None).is_err());
    }

    #[test]
    fn pointer_fields_rewrite_to_the_expression_syntax() {
        assert_eq!(rewrite_pointer("/pricing/prompt"), "$.pricing.prompt");
        assert_eq!(rewrite_pointer("/data"), "$.data");
        assert_eq!(rewrite_pointer("/data/0/id"), "$.data[0].id");
        assert_eq!(rewrite_pointer("/a/b/2/c"), "$.a.b[2].c");
        assert_eq!(rewrite_pointer("/"), "$");
        assert_eq!(
            rewrite_pointer("$.already.an.expression"),
            "$.already.an.expression",
            "a document written with the new syntax is left alone"
        );
    }

    #[test]
    fn a_stored_document_has_its_paths_and_subtract_migrated() {
        let mut document = serde_json::json!({
            "url": "/models",
            "catalog": {
                "entries": "/data",
                "model_id": "/id",
                "input": "/pricing_usd_per_million_tokens/balanced/input",
                "output": "/pricing_usd_per_million_tokens/balanced/output",
                "cache_read": null,
                "context_length": "/context_length"
            },
            "balance": {
                "balance": "/data/total_credits",
                "subtract": "/data/total_usage",
                "currency": "/currency"
            }
        });
        assert!(rewrite_document_paths(&mut document));
        assert_eq!(document["catalog"]["entries"], "$.data");
        assert_eq!(document["catalog"]["model_id"], "$.id");
        assert_eq!(
            document["catalog"]["input"],
            "$.pricing_usd_per_million_tokens.balanced.input"
        );
        assert_eq!(document["catalog"]["context_length"], "$.context_length");
        assert_eq!(document["catalog"]["cache_read"], Value::Null);
        assert_eq!(
            document["balance"]["balance"], "$.data.total_credits - $.data.total_usage",
            "subtract folded into the balance expression"
        );
        assert_eq!(document["balance"]["subtract"], Value::Null);
        assert_eq!(document["balance"]["currency"], "$.currency");
        assert_eq!(
            document["url"], "/models",
            "the fetch URL is not a field expression"
        );
        // A literal currency code never becomes a path.
        let mut literal = serde_json::json!({ "balance": { "currency": "USD" } });
        assert!(!rewrite_document_paths(&mut literal));
        assert_eq!(literal["balance"]["currency"], "USD");
    }

    #[test]
    fn a_document_that_cannot_compile_is_left_alone() {
        // A `~1` escape has no dot-path spelling, so the rewrite produces a key
        // the parser refuses. The document must not be written.
        let mut escaped = serde_json::json!({
            "url": "/models",
            "catalog": { "entries": "/data", "model_id": "/a~1b", "input": "/p/input" }
        });
        assert!(rewrite_document_paths(&mut escaped));
        assert_eq!(escaped["catalog"]["model_id"], "$.a~1b");
        assert!(document_compiles(&escaped, ConnectorKind::Catalog).is_err());

        let mut fine = serde_json::json!({
            "url": "/models",
            "catalog": { "entries": "/data", "model_id": "/id", "input": "/p/input" }
        });
        assert!(rewrite_document_paths(&mut fine));
        assert!(document_compiles(&fine, ConnectorKind::Catalog).is_ok());

        // A currency path must be a lone path too.
        let mut currency = serde_json::json!({
            "url": "/usage",
            "balance": { "balance": "/b", "currency": "/c" }
        });
        assert!(rewrite_document_paths(&mut currency));
        assert_eq!(currency["balance"]["currency"], "$.c");
        // A calculation is refused by validation even though it parses.
        currency["balance"]["currency"] = serde_json::json!("$.a - 1");
        assert!(document_compiles(&currency, ConnectorKind::Balance).is_err());
    }

    #[test]
    fn removing_subtract_alone_cannot_produce_a_valid_document() {
        // `subtract` is gone, but there is no `balance` to fold it into, so the
        // document no longer deserializes. The repair must detect that and skip
        // the row instead of storing it.
        let mut document = serde_json::json!({
            "url": "/usage",
            "balance": { "subtract": "/usage" }
        });
        assert!(rewrite_document_paths(&mut document));
        assert_eq!(document["balance"]["subtract"], Value::Null);
        assert!(
            document_compiles(&document, ConnectorKind::Balance).is_err(),
            "a balance section without a balance expression must not be stored"
        );
    }

    #[test]
    fn a_text_period_spend_leaves_the_field_empty() {
        let document = serde_json::json!({
            "balance": 10.0,
            "period_spend": "N/A",
            "burn_rate": null,
            "days_remaining": "unknown"
        });
        let config = BalanceConfig {
            balance: "$.balance".to_string(),
            available: None,
            currency: Some("USD".to_string()),
            period_spend: Some("$.period_spend".to_string()),
            burn_rate: Some("$.burn_rate".to_string()),
            days_remaining: Some("$.days_remaining".to_string()),
            unit: BalanceUnit::default(),
            refresh_seconds: None,
        };
        let balance = extract_balance(&document, &config).expect("extract");
        assert_eq!(balance.period_spend, None);
        assert_eq!(balance.burn_rate, None);
        assert_eq!(balance.days_remaining, None);
        assert_eq!(balance.raw, Some(10.0));

        // A real evaluation failure still names the field.
        let mut broken = config.clone();
        broken.burn_rate = Some("$.balance / 0".to_string());
        let error = extract_balance(&document, &broken).expect_err("division by zero");
        assert!(error.to_string().contains("balance.burn_rate"), "{error}");
    }

    #[test]
    fn a_context_length_at_the_i64_edge_is_refused() {
        // 2^63 is outside i64 even though `i64::MAX as f64` rounds to it.
        assert_eq!(
            integer(&serde_json::json!(9_223_372_036_854_775_808.0f64)),
            None
        );
        assert_eq!(
            integer(&serde_json::json!(9_007_199_254_740_992.0f64)),
            Some(9_007_199_254_740_992)
        );
        assert_eq!(integer(&serde_json::json!("128000")), Some(128_000));
    }

    #[test]
    fn connector_config_round_trips_through_storage_shape() {
        let config = cents_catalog_config();
        let raw = serde_json::to_string(&config).expect("serialize");
        let parsed: ConnectorConfig = serde_json::from_str(&raw).expect("parse");
        assert_eq!(parsed, config);
        assert!(raw.contains("$.pricing_usd_per_million_tokens.balanced.input"));
    }

    #[tokio::test]
    async fn the_one_time_repair_rewrites_stored_documents_once() {
        use crate::test_support::TestApp;

        let app = TestApp::new().await;
        let pool = &app.state.pool;
        insert_provider(pool, "legacy", "https://api.example.com/v1").await;
        let legacy = serde_json::json!({
            "url": "/models",
            "allow_private": false,
            "catalog": {
                "entries": "/data",
                "model_id": "/id",
                "input": "/pricing/prompt",
                "context_length": "/context_length"
            },
            "balance": {
                "balance": "/data/total_credits",
                "subtract": "/data/total_usage"
            }
        });
        sqlx::query(
            "INSERT INTO provider_connectors (provider_id, kind, config_json, enabled) \
             VALUES (?, 'catalog', ?, 1)",
        )
        .bind("legacy")
        .bind(legacy.to_string())
        .execute(pool)
        .await
        .expect("legacy connector");
        // A document that is not JSON must not abort the repair.
        sqlx::query(
            "INSERT INTO provider_connectors (provider_id, kind, config_json, enabled) \
             VALUES (?, 'balance', ?, 1)",
        )
        .bind("legacy")
        .bind("{not json")
        .execute(pool)
        .await
        .expect("broken connector");

        // The repair already ran when the test app opened the database; clear
        // its marker to model an upgrade that still holds legacy documents.
        sqlx::query("DELETE FROM db_meta WHERE key = ?")
            .bind(EXPRESSION_REPAIR_META_KEY)
            .execute(pool)
            .await
            .expect("clear marker");

        let rewritten = migrate_pointer_fields(pool).await.expect("repair");
        assert_eq!(rewritten, 1, "one readable document is rewritten");

        let stored: String = sqlx::query_scalar(
            "SELECT config_json FROM provider_connectors WHERE provider_id = ? AND kind = 'catalog'",
        )
        .bind("legacy")
        .fetch_one(pool)
        .await
        .expect("stored catalogue");
        let document: Value = serde_json::from_str(&stored).expect("json");
        assert_eq!(document["catalog"]["entries"], "$.data");
        assert_eq!(document["catalog"]["input"], "$.pricing.prompt");
        assert_eq!(document["catalog"]["context_length"], "$.context_length");
        assert_eq!(
            document["balance"]["balance"],
            "$.data.total_credits - $.data.total_usage"
        );
        assert_eq!(document["balance"]["subtract"], Value::Null);

        // A rewritten document now validates as the new syntax.
        let config: ConnectorConfig = serde_json::from_value(serde_json::json!({
            "url": "/models",
            "allow_private": false,
            "catalog": document["catalog"].clone()
        }))
        .expect("parse");
        config.validate(ConnectorKind::Catalog).expect("valid");

        // The broken row is untouched, and a second run is a no-op.
        let broken: String = sqlx::query_scalar(
            "SELECT config_json FROM provider_connectors WHERE provider_id = ? AND kind = 'balance'",
        )
        .bind("legacy")
        .fetch_one(pool)
        .await
        .expect("stored balance");
        assert_eq!(broken, "{not json");
        assert_eq!(migrate_pointer_fields(pool).await.expect("second run"), 0);
    }

    /// Inserts a provider directly: the sweep and run-pruning tests do not need
    /// an admin session, and a connector can fetch without a credential.
    async fn insert_provider(pool: &SqlitePool, id: &str, base_url: &str) {
        sqlx::query("INSERT INTO providers (id, name, base_url) VALUES (?, ?, ?)")
            .bind(id)
            .bind(id)
            .bind(base_url)
            .execute(pool)
            .await
            .expect("provider");
    }

    async fn insert_catalog_connector(
        pool: &SqlitePool,
        provider_id: &str,
        refresh_seconds: Option<u64>,
    ) {
        let config = serde_json::json!({
            "url": "/models",
            "allow_private": true,
            "catalog": {
                "entries": "$.data",
                "model_id": "$.id",
                "input": "$.pricing.input",
                "output": "$.pricing.output",
                "refresh_seconds": refresh_seconds,
            }
        });
        sqlx::query(
            "INSERT INTO provider_connectors (provider_id, kind, config_json, enabled) \
             VALUES (?, 'catalog', ?, 1)",
        )
        .bind(provider_id)
        .bind(config.to_string())
        .execute(pool)
        .await
        .expect("connector");
    }

    async fn insert_balance_connector(pool: &SqlitePool, provider_id: &str) {
        let config = serde_json::json!({
            "url": "/usage",
            "allow_private": true,
            "balance": {
                "balance": "$.balance",
                "available": "$.available",
                "currency": "$.currency",
            }
        });
        sqlx::query(
            "INSERT INTO provider_connectors (provider_id, kind, config_json, enabled) \
             VALUES (?, 'balance', ?, 1)",
        )
        .bind(provider_id)
        .bind(config.to_string())
        .execute(pool)
        .await
        .expect("balance connector");
    }

    /// Inserts a model and one offering for the catalog-refresh tests, which
    /// apply prices to rows that already exist (discovery owns creation).
    async fn insert_model_and_offering(
        pool: &SqlitePool,
        provider_id: &str,
        model_id: &str,
        upstream_model_id: &str,
    ) -> String {
        sqlx::query("INSERT INTO models (id, canonical_name) VALUES (?, ?)")
            .bind(model_id)
            .bind(model_id)
            .execute(pool)
            .await
            .expect("model");
        let offering_id = format!("{model_id}-offering");
        sqlx::query(
            "INSERT INTO offerings (id, provider_id, model_id, upstream_model_id) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(&offering_id)
        .bind(provider_id)
        .bind(model_id)
        .bind(upstream_model_id)
        .execute(pool)
        .await
        .expect("offering");
        offering_id
    }

    /// Serves one body per connection, in order, so a test can change what a
    /// provider publishes without changing its URL (which is part of the
    /// stored price provenance and would itself count as a change).
    async fn spawn_sequence_server(bodies: Vec<&'static str>) -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind sequence listener");
        let addr = listener.local_addr().expect("sequence listener address");
        tokio::spawn(async move {
            for body in bodies {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        addr
    }

    /// One canned HTTP response for [`spawn_scripted_server`].
    struct ScriptedResponse {
        status: &'static str,
        headers: Vec<(&'static str, String)>,
        body: &'static str,
    }

    impl ScriptedResponse {
        fn new(status: &'static str, body: &'static str) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body,
            }
        }

        fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
            self.headers.push((name, value.into()));
            self
        }
    }

    /// Serves one canned status/headers/body per connection, in order, and
    /// records every raw request so a test can assert what each redirect hop
    /// sent and that a refused hop was never requested.
    async fn spawn_scripted_server(
        responses: Vec<ScriptedResponse>,
    ) -> (std::net::SocketAddr, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind scripted listener");
        let addr = listener.local_addr().expect("scripted listener address");
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        tokio::spawn(async move {
            for response in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                captured
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(String::from_utf8_lossy(&buf).to_string());
                let mut head = format!(
                    "HTTP/1.1 {}\r\ncontent-length: {}\r\nconnection: close\r\n",
                    response.status,
                    response.body.len()
                );
                for (name, value) in &response.headers {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                head.push_str("\r\n");
                head.push_str(response.body);
                let _ = stream.write_all(head.as_bytes()).await;
            }
        });
        (addr, seen)
    }

    fn redirect_config(url: String, follow_redirects: bool) -> ConnectorConfig {
        ConnectorConfig {
            url,
            headers: BTreeMap::new(),
            allow_private: true,
            follow_redirects,
            ..ConnectorConfig::default()
        }
    }

    /// The small-document budget with a shorter deadline, so a test that
    /// exercises a timeout does not wait the real 15 seconds.
    fn test_limits(timeout: Duration) -> FetchLimits {
        FetchLimits {
            timeout,
            ..FetchLimits::for_kind(ConnectorKind::Balance)
        }
    }

    fn redirect_to(location: &str) -> ScriptedResponse {
        ScriptedResponse::new("307 Temporary Redirect", "").header("location", location.to_string())
    }

    /// (a) With the flag off the first 3xx stays the same `status` error as
    /// before and the target is never requested.
    #[tokio::test]
    async fn a_redirect_is_refused_when_follow_redirects_is_off() {
        let (addr, seen) = spawn_scripted_server(vec![
            redirect_to("/models"),
            ScriptedResponse::new("200 OK", r#"{"data":[]}"#),
        ])
        .await;
        let config = redirect_config(format!("http://{addr}/models"), false);
        let error = fetch_document(
            &format!("http://{addr}"),
            &config,
            &BTreeMap::new(),
            None,
            test_limits(Duration::from_secs(5)),
            None,
        )
        .await
        .expect_err("a redirect is refused");
        assert_eq!(error, FetchError::Status(307));
        assert_eq!(
            seen.lock().unwrap_or_else(|p| p.into_inner()).len(),
            1,
            "the redirect target is never requested"
        );
    }

    /// (b) A 307 that sets the gate cookie is followed to the 200, and the
    /// second hop sends the cookie back.
    #[tokio::test]
    async fn a_followed_redirect_sends_the_cookie_back_on_the_next_hop() {
        let (addr, seen) = spawn_scripted_server(vec![
            redirect_to("/models").header("set-cookie", "__diamwall=abc123; Path=/"),
            ScriptedResponse::new("200 OK", r#"{"data":[{"id":"m1"}]}"#),
        ])
        .await;
        let config = redirect_config(format!("http://{addr}/models"), true);
        let fetched = fetch_document(
            &format!("http://{addr}/v1"),
            &config,
            &BTreeMap::new(),
            None,
            test_limits(Duration::from_secs(5)),
            None,
        )
        .await
        .expect("the redirect chain completes");
        assert_eq!(fetched.status, 200);
        assert_eq!(fetched.url, format!("http://{addr}/models"));
        assert_eq!(fetched.body, r#"{"data":[{"id":"m1"}]}"#);

        let requests = seen.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(requests.len(), 2);
        assert!(
            !requests[0].to_ascii_lowercase().contains("cookie:"),
            "the first hop has no cookie yet"
        );
        assert!(
            requests[1]
                .to_ascii_lowercase()
                .contains("cookie: __diamwall=abc123"),
            "the second hop echoes the cookie"
        );
    }

    /// (c) A chain that never ends stops at the hop cap instead of hanging.
    #[tokio::test]
    async fn a_redirect_loop_stops_at_the_hop_cap() {
        let responses = (0..=MAX_REDIRECT_HOPS)
            .map(|_| redirect_to("/loop"))
            .collect();
        let (addr, seen) = spawn_scripted_server(responses).await;
        let config = redirect_config(format!("http://{addr}/loop"), true);
        let error = fetch_document(
            &format!("http://{addr}"),
            &config,
            &BTreeMap::new(),
            None,
            test_limits(Duration::from_secs(5)),
            None,
        )
        .await
        .expect_err("the chain is capped");
        assert_eq!(error, FetchError::RedirectLimit(MAX_REDIRECT_HOPS));
        assert_eq!(
            seen.lock().unwrap_or_else(|p| p.into_inner()).len(),
            MAX_REDIRECT_HOPS + 1
        );
    }

    /// (d) Every hop is guarded, so a redirect aimed at a blocked address is
    /// refused even though the origin is a permitted loopback provider, and
    /// the blocked hop is never requested.
    #[tokio::test]
    async fn a_redirect_to_a_blocked_address_is_refused() {
        let (addr, seen) = spawn_scripted_server(vec![redirect_to(
            "http://169.254.169.254/latest/meta-data/",
        )])
        .await;
        let config = redirect_config(format!("http://{addr}/models"), true);
        let error = fetch_document(
            &format!("http://{addr}"),
            &config,
            &BTreeMap::new(),
            None,
            test_limits(Duration::from_secs(5)),
            None,
        )
        .await
        .expect_err("the target is blocked");
        assert!(matches!(error, FetchError::Blocked(_)), "{error}");
        assert_eq!(
            seen.lock().unwrap_or_else(|p| p.into_inner()).len(),
            1,
            "the blocked hop is never requested"
        );
    }

    /// A JavaScript browser check is reported with the page title, ends the
    /// chain on the spot, and does not trigger the cached-jar retry.
    #[tokio::test]
    async fn a_browser_challenge_ends_the_chain_without_a_retry() {
        let key = "test:challenge:c1".to_string();
        let _ = cached_jar(&key);
        let (addr, seen) = spawn_scripted_server(vec![
            ScriptedResponse::new(
                "513 (Request Header Fields Too Large)",
                "<html><head><title>Verifying your browser</title></head><body>…</body></html>",
            ),
            ScriptedResponse::new("200 OK", r#"{"ok":true}"#),
        ])
        .await;
        let config = redirect_config(format!("http://{addr}/models"), true);
        let error = fetch_document(
            &format!("http://{addr}"),
            &config,
            &BTreeMap::new(),
            None,
            test_limits(Duration::from_secs(5)),
            Some(&key),
        )
        .await
        .expect_err("a browser check cannot be passed");
        assert_eq!(
            error,
            FetchError::Challenge {
                status: 513,
                title: Some("Verifying your browser".to_string()),
            }
        );
        let message = error.to_string();
        assert!(message.contains("HTTP 513"), "{message}");
        assert!(
            message.contains("page title: Verifying your browser"),
            "{message}"
        );
        assert_eq!(
            seen.lock().unwrap_or_else(|p| p.into_inner()).len(),
            1,
            "the challenge ends the chain and is never retried"
        );
        assert!(
            cached_jar(&key).1,
            "the challenge keeps the cached jar instead of resetting it"
        );
    }

    /// 517 is the same browser check, and a page without a title still reports
    /// the status instead of falling back to a bare `status` error.
    #[tokio::test]
    async fn a_browser_challenge_without_a_title_is_still_a_challenge() {
        let (addr, seen) = spawn_scripted_server(vec![ScriptedResponse::new(
            "517 (Challenge)",
            "Access Denied",
        )])
        .await;
        let config = redirect_config(format!("http://{addr}/models"), false);
        let error = fetch_document(
            &format!("http://{addr}"),
            &config,
            &BTreeMap::new(),
            None,
            test_limits(Duration::from_secs(5)),
            None,
        )
        .await
        .expect_err("517 is a challenge");
        assert_eq!(
            error,
            FetchError::Challenge {
                status: 517,
                title: None,
            }
        );
        assert!(error.to_string().contains("517"), "{error}");
        assert_eq!(
            seen.lock().unwrap_or_else(|p| p.into_inner()).len(),
            1,
            "a challenge is requested once"
        );
    }

    /// A cached jar that produces a chain at the cap is dropped and the fetch
    /// retried once, so a stale cookie costs a handshake, not a refresh.
    #[tokio::test]
    async fn a_stale_cached_jar_is_dropped_and_the_fetch_retried_once() {
        let key = "test:stale-jar:c1".to_string();
        let _ = cached_jar(&key);
        let mut responses: Vec<ScriptedResponse> = (0..=MAX_REDIRECT_HOPS)
            .map(|_| redirect_to("/loop"))
            .collect();
        responses.push(ScriptedResponse::new("200 OK", r#"{"ok":true}"#));
        let (addr, seen) = spawn_scripted_server(responses).await;
        let config = redirect_config(format!("http://{addr}/loop"), true);
        let fetched = fetch_document(
            &format!("http://{addr}"),
            &config,
            &BTreeMap::new(),
            None,
            test_limits(Duration::from_secs(5)),
            Some(&key),
        )
        .await
        .expect("the retry succeeds");
        assert_eq!(fetched.body, r#"{"ok":true}"#);
        assert_eq!(
            seen.lock().unwrap_or_else(|p| p.into_inner()).len(),
            MAX_REDIRECT_HOPS + 2,
            "one capped chain plus one request on the fresh jar"
        );
    }

    /// The bearer token and the operator's headers stay on the original host;
    /// only an HTTPS upgrade of that same host keeps them.
    #[test]
    fn credential_headers_stay_on_the_original_host() {
        let url = |raw: &str| reqwest::Url::parse(raw).expect("url");
        let https = url("https://api.provider.test/v1/models");
        assert!(may_carry_credentials(
            &https,
            &url("https://api.provider.test/v1/other")
        ));
        assert!(may_carry_credentials(
            &https,
            &url("https://API.PROVIDER.TEST/v1/other")
        ));
        assert!(!may_carry_credentials(
            &https,
            &url("https://cdn.other.test/models")
        ));
        assert!(
            !may_carry_credentials(&https, &url("http://api.provider.test/v1")),
            "no HTTPS-to-HTTP downgrade"
        );
        assert!(may_carry_credentials(
            &url("http://api.provider.test/v1"),
            &url("https://api.provider.test/v1")
        ));
    }

    /// The two operator actions after a sample — "Preview prices" and the price
    /// refresh — take the same redirect-and-cookie gate the sample does.
    #[tokio::test]
    async fn a_price_preview_and_refresh_follow_the_redirect_gate() {
        use crate::test_support::TestApp;

        let (addr, seen) = spawn_scripted_server(vec![
            redirect_to("/api/pricing").header("set-cookie", "__diamwall=abc123; Path=/"),
            ScriptedResponse::new(
                "200 OK",
                r#"{"data":[{"id":"alpha","pricing":{"input":1.5,"output":2.5}}]}"#,
            ),
            ScriptedResponse::new(
                "200 OK",
                r#"{"data":[{"id":"alpha","pricing":{"input":2.0,"output":2.5}}]}"#,
            ),
        ])
        .await;
        let app = TestApp::new().await;
        let pool = &app.state.pool;
        insert_provider(pool, "gated", &format!("http://{addr}")).await;
        let catalog = serde_json::json!({
            "url": "/api/pricing",
            "allow_private": true,
            "follow_redirects": true,
            "catalog": {
                "entries": "$.data",
                "model_id": "$.id",
                "input": "$.pricing.input",
                "output": "$.pricing.output",
            }
        });
        sqlx::query(
            "INSERT INTO provider_connectors (provider_id, kind, config_json, enabled) \
             VALUES (?, 'catalog', ?, 1)",
        )
        .bind("gated")
        .bind(catalog.to_string())
        .execute(pool)
        .await
        .expect("connector");

        let preview = test_connector(
            pool,
            &app.state.secrets,
            "gated",
            ConnectorKind::Catalog,
            None,
            None,
        )
        .await
        .expect("preview");
        assert!(preview.ok, "{:?}", preview.errors);
        assert_eq!(preview.matched, Some(1));

        insert_model_and_offering(pool, "gated", "alpha-model", "alpha").await;
        let refresh = refresh_prices(pool, &app.state.secrets, None, "gated", None)
            .await
            .expect("refresh");
        assert!(refresh.ok);
        assert_eq!((refresh.created, refresh.updated), (1, 0));

        let requests = seen.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(
            requests.len(),
            3,
            "two hops for the preview, then the refresh reuses the cached jar"
        );
        for request in &requests[1..] {
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("cookie: __diamwall=abc123"),
                "the gate cookie is sent on every later request"
            );
        }
    }

    /// Acceptance: one event per changed offering, with old and new components;
    /// a repeated sync emits nothing.
    #[tokio::test]
    async fn a_catalog_refresh_emits_one_event_per_changed_offering() {
        use crate::test_support::TestApp;

        let origin = spawn_sequence_server(vec![
            r#"{"data":[
                {"id":"alpha","pricing":{"input":1.5,"output":2.5}},
                {"id":"beta","pricing":{"input":3.0,"output":5.0}}
            ]}"#,
            r#"{"data":[
                {"id":"alpha","pricing":{"input":1.5,"output":2.5}},
                {"id":"beta","pricing":{"input":3.0,"output":5.0}}
            ]}"#,
            r#"{"data":[
                {"id":"alpha","pricing":{"input":2.0,"output":2.5}},
                {"id":"beta","pricing":{"input":3.0,"output":5.0}}
            ]}"#,
        ])
        .await;
        let app = TestApp::new().await;
        let pool = &app.state.pool;
        insert_provider(pool, "priced", &format!("http://{origin}/v1")).await;
        insert_catalog_connector(pool, "priced", None).await;
        let alpha = insert_model_and_offering(pool, "priced", "alpha-model", "alpha").await;
        insert_model_and_offering(pool, "priced", "beta-model", "beta").await;

        let view = refresh_prices(pool, &app.state.secrets, None, "priced", None)
            .await
            .expect("first refresh");
        assert!(view.ok);
        assert_eq!((view.created, view.updated), (2, 0));

        let count = |kind: &'static str| {
            let pool = SqlitePool::clone(pool);
            async move {
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM provider_events WHERE kind = ?")
                    .bind(kind)
                    .fetch_one(&pool)
                    .await
                    .expect("event count")
            }
        };
        assert_eq!(
            count("provider.price_changed").await,
            2,
            "one per new price"
        );

        // A repeat that changes nothing is silent.
        refresh_prices(pool, &app.state.secrets, None, "priced", None)
            .await
            .expect("repeat refresh");
        assert_eq!(count("provider.price_changed").await, 2);

        // One component moves: exactly one event, carrying both states. The
        // URL is unchanged, so provenance is not the reason.
        let view = refresh_prices(pool, &app.state.secrets, None, "priced", None)
            .await
            .expect("changed refresh");
        assert_eq!((view.created, view.updated), (0, 1));
        assert_eq!(count("provider.price_changed").await, 3);

        let payload: String = sqlx::query_scalar(
            "SELECT payload_json FROM provider_events \
             WHERE kind = 'provider.price_changed' ORDER BY rowid DESC LIMIT 1",
        )
        .fetch_one(pool)
        .await
        .expect("last event");
        let event: events::ProviderEvent = serde_json::from_str(&payload).expect("event json");
        assert_eq!(event.schema_version, events::SCHEMA_VERSION);
        assert_eq!(event.kind, events::ProviderEventKind::PriceChanged);
        assert_eq!(event.source, "provider_api");
        assert_eq!(event.provider.id, "priced");
        assert_eq!(
            event.offering.as_ref().map(|offering| offering.id.as_str()),
            Some(alpha.as_str())
        );
        assert_eq!(
            event
                .offering
                .as_ref()
                .map(|offering| offering.model_name.as_str()),
            Some("alpha-model")
        );
        let old = event.old.expect("old components");
        let new = event.new.expect("new components");
        assert_eq!((old.input_per_m, old.output_per_m), (Some(1.5), Some(2.5)));
        assert_eq!((new.input_per_m, new.output_per_m), (Some(2.0), Some(2.5)));
        assert_eq!(old.currency, "USD");
    }

    /// Acceptance: one alert per threshold crossing, durable across restarts;
    /// recovery re-arms the next crossing, and a failed fetch is its own event.
    #[tokio::test]
    async fn a_balance_below_threshold_emits_one_event_per_crossing() {
        use crate::test_support::{TestApp, spawn_static_server};

        let (high, _) = spawn_static_server(
            "200 OK",
            r#"{"balance":20.0,"available":true,"currency":"USD"}"#,
        )
        .await;
        let (low, _) = spawn_static_server(
            "200 OK",
            r#"{"balance":5.0,"available":true,"currency":"USD"}"#,
        )
        .await;
        let app = TestApp::new().await;
        let pool = &app.state.pool;
        insert_provider(pool, "balanced", &format!("http://{high}/v1")).await;
        insert_balance_connector(pool, "balanced").await;
        let credential_id = "bal-credential";
        let sealed = app
            .state
            .secrets
            .encrypt("provider-token", credential_id)
            .expect("seal credential");
        sqlx::query(
            "INSERT INTO provider_credentials \
               (id, provider_id, label, secret_cipher, balance_low_threshold) \
             VALUES (?, 'balanced', 'primary', ?, 10.0)",
        )
        .bind(credential_id)
        .bind(sealed)
        .execute(pool)
        .await
        .expect("credential");

        let balance_events = |kind: &'static str| {
            let pool = SqlitePool::clone(pool);
            async move {
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM provider_events WHERE kind = ?")
                    .bind(kind)
                    .fetch_one(&pool)
                    .await
                    .expect("event count")
            }
        };
        let switch = |origin: String| {
            let pool = SqlitePool::clone(pool);
            async move {
                sqlx::query("UPDATE providers SET base_url = ? WHERE id = 'balanced'")
                    .bind(origin)
                    .execute(&pool)
                    .await
                    .expect("switch provider origin");
            }
        };

        // Above the threshold: no event.
        refresh_balance(pool, &app.state.secrets, "balanced", credential_id)
            .await
            .expect("high balance");
        assert_eq!(balance_events("provider.balance_low").await, 0);

        // First crossing: one event.
        switch(format!("http://{low}/v1")).await;
        let view = refresh_balance(pool, &app.state.secrets, "balanced", credential_id)
            .await
            .expect("low balance");
        assert_eq!(view.balance_usd, Some(5.0));
        assert_eq!(balance_events("provider.balance_low").await, 1);

        // Still below: no repeat.
        refresh_balance(pool, &app.state.secrets, "balanced", credential_id)
            .await
            .expect("still low");
        assert_eq!(balance_events("provider.balance_low").await, 1);

        // Recovery clears the crossing state without an event...
        switch(format!("http://{high}/v1")).await;
        refresh_balance(pool, &app.state.secrets, "balanced", credential_id)
            .await
            .expect("recovered");
        assert_eq!(balance_events("provider.balance_low").await, 1);

        // ...so the next crossing alerts again.
        switch(format!("http://{low}/v1")).await;
        refresh_balance(pool, &app.state.secrets, "balanced", credential_id)
            .await
            .expect("second crossing");
        assert_eq!(balance_events("provider.balance_low").await, 2);

        let payload: String = sqlx::query_scalar(
            "SELECT payload_json FROM provider_events \
             WHERE kind = 'provider.balance_low' ORDER BY rowid DESC LIMIT 1",
        )
        .fetch_one(pool)
        .await
        .expect("crossing payload");
        let event: events::ProviderEvent = serde_json::from_str(&payload).expect("event json");
        assert_eq!(event.kind, events::ProviderEventKind::BalanceLow);
        assert_eq!(event.threshold_usd, Some(10.0));
        assert_eq!(
            event
                .credential
                .as_ref()
                .map(|credential| credential.id.as_str()),
            Some(credential_id)
        );
        assert_eq!(
            event.old.as_ref().and_then(|old| old.balance_usd),
            Some(20.0)
        );
        assert_eq!(
            event.new.as_ref().and_then(|new| new.balance_usd),
            Some(5.0)
        );

        // A failed fetch is its own durable event; the last balance stays in
        // `old` and the crossing state is untouched.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("reserve port");
        let refused = listener.local_addr().expect("refused address");
        drop(listener);
        switch(format!("http://{refused}/v1")).await;
        let view = refresh_balance(pool, &app.state.secrets, "balanced", credential_id)
            .await
            .expect("failed fetch is recorded");
        assert!(!view.ok);
        assert_eq!(balance_events("provider.balance_fetch_failed").await, 1);
        assert_eq!(balance_events("provider.balance_low").await, 2);

        let payload: String = sqlx::query_scalar(
            "SELECT payload_json FROM provider_events \
             WHERE kind = 'provider.balance_fetch_failed' ORDER BY rowid DESC LIMIT 1",
        )
        .fetch_one(pool)
        .await
        .expect("failure payload");
        let event: events::ProviderEvent = serde_json::from_str(&payload).expect("event json");
        assert_eq!(event.kind, events::ProviderEventKind::BalanceFetchFailed);
        assert!(event.error.is_some(), "the fetch error is explained");
        assert_eq!(event.new, None);
        assert_eq!(
            event.old.as_ref().and_then(|old| old.balance_usd),
            Some(5.0),
            "the last usable balance is kept"
        );

        // Restart: the events are read back from the same database file.
        let all = balance_events("provider.balance_low").await
            + balance_events("provider.balance_fetch_failed").await;
        let path = app.data_dir().join("gateway.db");
        pool.close().await;
        let reopened = crate::test_support::open_gateway_db(&path, &crate::test_support::TestAudit)
            .await
            .expect("reopen database");
        let pending = events::pending(&reopened, 10)
            .await
            .expect("pending events");
        assert_eq!(pending.len() as i64, all, "events survive a restart");
        let first = pending.first().expect("a pending event").id.clone();
        assert!(
            events::mark_delivered(&reopened, &first, "2026-12-06T12:00:00.000Z")
                .await
                .expect("mark delivered")
        );
        assert_eq!(
            events::pending(&reopened, 10)
                .await
                .expect("pending after delivery")
                .len() as i64,
            all - 1
        );
        reopened.close().await;
    }

    /// Requirement 4: catalog refresh is on demand by default. Only a connector
    /// that sets `catalog.refresh_seconds` is polled, and then only when the
    /// cadence (plus jitter) says it is due.
    #[tokio::test]
    async fn catalog_sweep_only_polls_connectors_that_opt_into_a_cadence() {
        use crate::test_support::{TestApp, spawn_static_server};

        let (addr, seen) = spawn_static_server(
            "200 OK",
            r#"{"data":[{"id":"alpha","pricing":{"input":1.5,"output":2.5}}]}"#,
        )
        .await;
        let app = TestApp::new().await;
        let base = format!("http://{addr}/v1");
        insert_provider(&app.state.pool, "polled", &base).await;
        insert_provider(&app.state.pool, "on-demand", &base).await;
        insert_catalog_connector(&app.state.pool, "polled", Some(60)).await;
        insert_catalog_connector(&app.state.pool, "on-demand", None).await;

        let refreshed = run_catalog_sweep(&app.state.pool, &app.state.secrets)
            .await
            .expect("sweep");
        assert_eq!(refreshed, 1, "only the opted-in connector is polled");

        let runs: Vec<(String, String)> =
            sqlx::query_as("SELECT provider_id, status FROM connector_runs ORDER BY finished_at")
                .fetch_all(&app.state.pool)
                .await
                .expect("runs");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].0, "polled");
        assert_eq!(runs[0].1, "success");

        // The no-cadence connector was never fetched: exactly one request.
        assert_eq!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).len(),
            1,
            "an on-demand connector is never polled"
        );

        // The opted-in connector's next run is not due yet (60 s cadence).
        let refreshed = run_catalog_sweep(&app.state.pool, &app.state.secrets)
            .await
            .expect("second sweep");
        assert_eq!(refreshed, 0, "a fresh run is not immediately due");
        assert_eq!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).len(),
            1,
            "no extra fetch before the cadence elapses"
        );
    }

    /// Observability stays bounded: the newest [`MAX_RUNS`] rows per
    /// (provider, kind) survive and older ones are pruned by the writer.
    #[tokio::test]
    async fn connector_runs_are_pruned_to_thirty_per_kind() {
        use crate::test_support::TestApp;

        let app = TestApp::new().await;
        insert_provider(&app.state.pool, "pruned", "https://api.example.com/v1").await;

        for index in 0..35u32 {
            let finished = format!("2026-01-01T00:{:02}:{:02}.000Z", index / 60, index % 60);
            let mut tx = app.state.pool.begin().await.expect("transaction");
            record_run(
                &mut tx,
                RunRecord {
                    provider_id: "pruned",
                    credential_id: None,
                    kind: ConnectorKind::Balance,
                    started_at: &finished,
                    finished_at: &finished,
                    status: "success",
                    detail: None,
                    error: None,
                },
            )
            .await
            .expect("run row");
            tx.commit().await.expect("commit");
        }

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM connector_runs")
            .fetch_one(&app.state.pool)
            .await
            .expect("count");
        assert_eq!(count, MAX_RUNS, "the history is capped per kind");
        let oldest: String = sqlx::query_scalar("SELECT MIN(finished_at) FROM connector_runs")
            .fetch_one(&app.state.pool)
            .await
            .expect("oldest");
        assert_eq!(
            oldest, "2026-01-01T00:00:05.000Z",
            "the five oldest are gone"
        );

        // A different kind has its own budget.
        let mut tx = app.state.pool.begin().await.expect("transaction");
        record_run(
            &mut tx,
            RunRecord {
                provider_id: "pruned",
                credential_id: None,
                kind: ConnectorKind::Catalog,
                started_at: "2026-01-02T00:00:00.000Z",
                finished_at: "2026-01-02T00:00:00.000Z",
                status: "success",
                detail: None,
                error: None,
            },
        )
        .await
        .expect("catalog run");
        tx.commit().await.expect("commit");
        let balance: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM connector_runs WHERE kind = 'balance'")
                .fetch_one(&app.state.pool)
                .await
                .expect("balance count");
        assert_eq!(balance, MAX_RUNS, "pruning is scoped to (provider, kind)");
    }
}
