//! Combo models (M5): operator-defined routing policies, addressable as the
//! model id `combo:<name>` in `POST /v1/chat/completions` (spec M5 acceptance
//! 5 — the model-id namespace was chosen over a separate `/v1/chat/combos`
//! endpoint so an OpenAI SDK addresses a combo exactly like a model).
//!
//! A combo expands to its member **offerings** (the routable unit: provider +
//! model + credential), then the router applies the combo's strategy
//! (decision D6):
//!
//! * `ordered` — members in their stored order, a fixed fallback list;
//! * `weighted` — [`crate::routing::weighted_order`] with the combo's weights
//!   (defaults or a preset) and per-member weight multipliers;
//! * `round_robin` — a stable rotation over the members, persisted in
//!   `combo_models.rr_cursor` and advanced once per request that actually
//!   dispatches upstream (a request refused before dispatch does not consume
//!   the rotation — review nit).
//!
//! An unknown or disabled combo answers `404 model_not_found`, exactly like an
//! unknown model. Enabled combos are advertised by `GET /v1/models` as
//! `combo:<name>` entries ([`list_v1_entries_with`]) so clients can discover them.

use std::collections::HashMap;

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::catalog::{self, Actor};
use crate::routing::{self, RoutingError, Strategy, Weights};

/// The model-id namespace: `combo:<name>`.
pub const NAMESPACE: &str = "combo:";

/// Minimum accepted stickiness TTL (60 seconds).
pub const MIN_STICKY_TTL_SECONDS: i64 = 60;
/// Maximum accepted stickiness TTL (24 hours).
pub const MAX_STICKY_TTL_SECONDS: i64 = 86_400;
/// Upper bound on sticky pins kept per combo (D35): bounds memory even when a
/// caller sends an endless stream of session ids.
pub const MAX_STICKY_PER_COMBO: i64 = 10_000;
/// Default stickiness price tolerance (D71): a pin is kept while it is at most
/// this much pricier than the current best candidate.
pub const DEFAULT_STICKY_TOLERANCE_PCT: f64 = 5.0;

/// Where a combo's candidates come from (D35).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pool {
    /// The explicit `members` list.
    Members,
    /// Every eligible offering in the catalog that satisfies the constraints.
    All,
}

impl Pool {
    /// Parses the stored pool name. Failure mode: [`ComboError::Invalid`].
    pub fn parse(value: &str) -> Result<Self, ComboError> {
        match value {
            "members" => Ok(Self::Members),
            "all" => Ok(Self::All),
            other => Err(ComboError::Invalid(format!(
                "unknown pool {other:?}; expected members or all"
            ))),
        }
    }

    /// The stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Members => "members",
            Self::All => "all",
        }
    }
}

/// The price class a catalog pool keeps (D69).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PriceClass {
    /// Every known price, free or paid.
    #[default]
    Any,
    /// Only offerings with a known zero price.
    Free,
    /// Only offerings with a known non-zero price.
    Paid,
}

impl PriceClass {
    /// Parses the stored class. Failure mode: [`ComboError::Invalid`].
    fn parse(value: &str) -> Result<Self, ComboError> {
        match value {
            "any" => Ok(Self::Any),
            "free" => Ok(Self::Free),
            "paid" => Ok(Self::Paid),
            other => Err(ComboError::Invalid(format!(
                "unknown price_class {other:?}; expected any, free, or paid"
            ))),
        }
    }

    /// The stored name.
    fn as_str(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::Free => "free",
            Self::Paid => "paid",
        }
    }
}

/// Which key a sticky combo pins on (D35).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    /// `X-Session-Id` when present, otherwise the stable conversation hash.
    Auto,
    /// `X-Session-Id` only; requests without the header are not pinned.
    Header,
}

impl KeySource {
    /// Parses the stored key-source name. Failure mode: [`ComboError::Invalid`].
    pub fn parse(value: &str) -> Result<Self, ComboError> {
        match value {
            "auto" => Ok(Self::Auto),
            "header" => Ok(Self::Header),
            other => Err(ComboError::Invalid(format!(
                "unknown stickiness key_source {other:?}; expected auto or header"
            ))),
        }
    }

    /// The stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Header => "header",
        }
    }
}

/// The `pool = all` ordering axis (D71): how the models of a catalog pool are
/// ordered. The primary `sort` plus the tie-break `sort_2`/`sort_3` form a
/// priority chain; lower is better on every axis, so "quality" and "speed"
/// sort best-first and "price" sorts cheapest-first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolSort {
    /// Ascending blended mix price; the cheapest model first.
    Price,
    /// Descending resolved quality; the best model first.
    Quality,
    /// Descending measured speed component.
    Speed,
    /// Descending measured reliability component.
    Reliability,
}

impl PoolSort {
    /// Parses the stored sort name. Failure mode: [`ComboError::Invalid`].
    pub fn parse(value: &str) -> Result<Self, ComboError> {
        match value {
            "price" => Ok(Self::Price),
            "quality" => Ok(Self::Quality),
            "speed" => Ok(Self::Speed),
            "reliability" => Ok(Self::Reliability),
            other => Err(ComboError::Invalid(format!(
                "unknown sort {other:?}; expected price, quality, speed, or reliability"
            ))),
        }
    }

    /// The stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Price => "price",
            Self::Quality => "quality",
            Self::Speed => "speed",
            Self::Reliability => "reliability",
        }
    }

    /// The per-offering key for this axis, on which lower sorts first.
    /// Quality, speed, and reliability are negated because their scores are
    /// higher-is-better while the chain orders ascending.
    fn key(self, item: &PoolItem, score: &routing::Score) -> f64 {
        match self {
            Self::Price => ordering_price(item),
            Self::Quality => -item.quality.score,
            Self::Speed => -score.speed,
            Self::Reliability => -score.reliability,
        }
    }
}

/// How a catalog pool picks among the providers (offerings) of one model, once
/// the model order is fixed (D71).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderSelection {
    /// Cheapest blended mix price at the combo's own profile (the default).
    MixPrice,
    /// Highest measured throughput (`speed` component).
    Speed,
    /// Highest measured reliability (`reliability` component).
    Reliability,
}

impl ProviderSelection {
    /// Parses the stored provider-selection name. Failure mode:
    /// [`ComboError::Invalid`].
    pub fn parse(value: &str) -> Result<Self, ComboError> {
        match value {
            "mix_price" => Ok(Self::MixPrice),
            "speed" => Ok(Self::Speed),
            "reliability" => Ok(Self::Reliability),
            other => Err(ComboError::Invalid(format!(
                "unknown provider_selection {other:?}; expected mix_price, speed, or reliability"
            ))),
        }
    }

    /// The stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MixPrice => "mix_price",
            Self::Speed => "speed",
            Self::Reliability => "reliability",
        }
    }
}

/// Combo storage/validation failures. Failure mode: `400`-worthy
/// [`ComboError::Invalid`] on bad input, `500`-worthy storage errors.
#[derive(Debug, thiserror::Error)]
pub enum ComboError {
    #[error("combo configuration is invalid: {0}")]
    Invalid(String),
    #[error(transparent)]
    Routing(#[from] RoutingError),
    #[error("combo storage failed: {0}")]
    Db(#[from] sqlx::Error),
    #[error("combo audit failed: {0}")]
    Audit(#[from] catalog::CatalogError),
}

impl ComboError {
    /// The uniform API error for this failure.
    pub fn into_api_error(self, rid: Option<String>) -> crate::error::ApiError {
        match self {
            Self::Invalid(message) => {
                crate::error::ApiError::bad_request(message).with_request_id(rid)
            }
            Self::Routing(e) => {
                crate::error::ApiError::bad_request(e.to_string()).with_request_id(rid)
            }
            Self::Db(e) => {
                crate::error::ApiError::internal("combo storage", e).with_request_id(rid)
            }
            Self::Audit(e) => e.into_api_error(rid),
        }
    }
}

/// One member of a combo: an offering with an optional per-member weight
/// (the `weighted` strategy multiplies its score with it).
#[derive(Debug, Clone, PartialEq)]
pub struct ComboMember {
    pub offering_id: String,
    pub weight: f64,
}

/// A loaded combo row.
#[derive(Debug, Clone, PartialEq)]
pub struct Combo {
    pub id: String,
    pub name: String,
    pub strategy: Strategy,
    pub weights: Weights,
    /// The named preset behind `weights`, when `weights_json` named one.
    pub preset: Option<&'static str>,
    /// The canonical id of the combo's token-mix profile, when set (D34). It
    /// overrides the global default.
    pub mix_profile: Option<String>,
    /// Explicit members or the whole-catalog pool (D35).
    pub pool: Pool,
    /// The minimum resolved quality for a `pool = all` combo (inclusive).
    pub min_quality: Option<f64>,
    /// The maximum mix price per million tokens for a `pool = all` combo
    /// (inclusive).
    pub max_mix_price_per_m: Option<f64>,
    /// Only models that can produce reasoning (D66). `None` is off.
    pub require_reasoning: Option<bool>,
    /// Effort labels a member must all accept (D66), lowercased. A member that
    /// does not state its labels does not qualify. `None` is off.
    pub required_efforts: Option<Vec<String>>,
    /// The smallest effective context window a member must have (D66). `None`
    /// is off.
    pub min_context_length: Option<i64>,
    /// The `reasoning_effort` sent upstream when the request names none (D66).
    /// `None` leaves the request untouched.
    pub default_effort: Option<String>,
    /// The price class a `pool = all` combo keeps (D69).
    pub price_class: PriceClass,
    pub members: Vec<ComboMember>,
    pub enabled: bool,
    /// The persisted round-robin rotation counter.
    pub rr_cursor: i64,
    /// Whether the chosen offering is pinned per session (D35).
    pub stickiness_enabled: bool,
    pub stickiness_ttl_seconds: i64,
    pub stickiness_key_source: KeySource,
    /// How much pricier a pinned offering may be before the pin is dropped
    /// (D35/D71); 0.0 keeps the pin only when it is not more expensive.
    pub sticky_price_tolerance_pct: f64,
    /// The `pool = all` ordering axis (D71).
    pub pool_sort: PoolSort,
    /// The second tie-break of the `pool = all` ordering (D71).
    pub sort_2: PoolSort,
    /// The third tie-break of the `pool = all` ordering (D71).
    pub sort_3: PoolSort,
    /// How the pool picks among the providers of one model (D71).
    pub provider_selection: ProviderSelection,
}

/// One member as created.
#[derive(Debug, Clone, serde::Deserialize, utoipa::ToSchema)]
pub struct MemberInput {
    pub offering_id: String,
    /// Score multiplier (`weighted` strategy); defaults to 1.0.
    pub weight: Option<f64>,
}

/// Per-session stickiness configuration (D35).
#[derive(Debug, Clone, Default, serde::Deserialize, utoipa::ToSchema)]
pub struct StickinessInput {
    pub enabled: Option<bool>,
    /// Pin lifetime in seconds (60 s – 24 h; default 1800).
    pub ttl_seconds: Option<i64>,
    /// `auto` (default) or `header`.
    pub key_source: Option<String>,
    /// How much pricier the pin may be than the current best before it is
    /// dropped (percent, 0–100; default 5). See D71.
    pub price_tolerance_pct: Option<f64>,
}

/// A combo as created (or replaced, on update).
#[derive(Debug, Clone, serde::Deserialize, utoipa::ToSchema)]
pub struct ComboInput {
    /// The name behind the `combo:<name>` namespace (immutable after create).
    pub name: String,
    /// `ordered`, `weighted`, or `round_robin`.
    pub strategy: String,
    /// Raw `weights_json`: null, `{"preset": "..."}`, or a partial object.
    /// An optional `mix_profile` inside the object names the combo's token-mix
    /// profile (id or name, canonicalised to the id on save; D34). The
    /// top-level `mix_profile` wins when both are present.
    pub weights: Option<serde_json::Value>,
    #[serde(default)]
    pub members: Vec<MemberInput>,
    pub enabled: Option<bool>,
    /// `members` (default) or `all` (D35).
    pub pool: Option<String>,
    /// Minimum resolved quality for `pool = all` (inclusive).
    pub min_quality: Option<f64>,
    /// Maximum mix price per million tokens for `pool = all` (inclusive).
    pub max_mix_price_per_m: Option<f64>,
    /// Only members that can produce reasoning (D66). `null` leaves the filter
    /// off, which is what every existing combo does.
    pub require_reasoning: Option<bool>,
    /// Effort labels every member must accept, e.g. `["high"]` (D66). A member
    /// whose capabilities do not state its labels does not qualify. `null`
    /// leaves the filter off.
    pub required_efforts: Option<Vec<String>>,
    /// The smallest effective context window a member must have (D66). `null`
    /// leaves the filter off.
    pub min_context_length: Option<i64>,
    /// The `reasoning_effort` added to a request that names none (D66). Must
    /// be one of [`EFFORT_LABELS`]; `null` leaves the request untouched.
    pub default_effort: Option<String>,
    /// `any` (default), `free`, or `paid`; `pool = all` only (D69).
    pub price_class: Option<String>,
    /// The token-mix profile id or name (D34).
    pub mix_profile: Option<String>,
    /// Session stickiness (D35).
    pub stickiness: Option<StickinessInput>,
    /// The `pool = all` ordering axis: `price`, `quality`, `speed`, or
    /// `reliability` (D71).
    pub sort: Option<String>,
    /// Second tie-break of the `pool = all` ordering (D71).
    pub sort_2: Option<String>,
    /// Third tie-break of the `pool = all` ordering (D71).
    pub sort_3: Option<String>,
    /// How the pool picks among the providers of one model: `mix_price`
    /// (default), `speed`, or `reliability` (D71).
    pub provider_selection: Option<String>,
}

/// One combo member as returned by the admin API.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct MemberView {
    pub offering_id: String,
    pub weight: f64,
}

/// Session stickiness as returned by the admin API.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct StickinessView {
    pub enabled: bool,
    pub ttl_seconds: i64,
    pub key_source: String,
    /// How much pricier the pin may be than the current best before it is
    /// dropped (percent).
    pub price_tolerance_pct: f64,
}

/// A combo as returned by the admin API.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct ComboView {
    pub id: String,
    /// The `combo:<name>` name.
    pub name: String,
    pub strategy: String,
    /// The effective scoring weights.
    pub weights: serde_json::Value,
    /// The named preset behind `weights`, when one.
    pub preset: Option<String>,
    /// The combo's token-mix profile id, when set (overrides the global
    /// default for this combo's requests).
    pub mix_profile: Option<String>,
    /// `members` or `all`.
    pub pool: String,
    /// The inclusive minimum quality for a catalog pool.
    pub min_quality: Option<f64>,
    /// The inclusive maximum mix price for a catalog pool.
    pub max_mix_price_per_m: Option<f64>,
    /// Only members that can produce reasoning (D66); `null` is off.
    pub require_reasoning: Option<bool>,
    /// Effort labels every member must accept (D66); `null` is off.
    pub required_efforts: Option<Vec<String>>,
    /// The smallest effective context window a member must have (D66);
    /// `null` is off.
    pub min_context_length: Option<i64>,
    /// The `reasoning_effort` sent upstream when the request names none (D66);
    /// `null` leaves the request untouched.
    pub default_effort: Option<String>,
    /// `any`, `free`, or `paid` for a catalog pool (D69).
    pub price_class: String,
    /// The `pool = all` ordering axis: `price`, `quality`, `speed`, or
    /// `reliability` (D71).
    pub sort: String,
    /// Second tie-break of the `pool = all` ordering (D71).
    pub sort_2: String,
    /// Third tie-break of the `pool = all` ordering (D71).
    pub sort_3: String,
    /// How the pool picks among the providers of one model (D71).
    pub provider_selection: String,
    pub members: Vec<MemberView>,
    pub enabled: bool,
    /// The persisted round-robin rotation counter.
    pub rr_cursor: i64,
    pub stickiness: StickinessView,
}

impl From<&Combo> for ComboView {
    fn from(combo: &Combo) -> Self {
        Self {
            id: combo.id.clone(),
            name: combo.name.clone(),
            strategy: combo.strategy.as_str().to_string(),
            weights: combo.weights.to_json(),
            preset: combo.preset.map(str::to_owned),
            mix_profile: combo.mix_profile.clone(),
            pool: combo.pool.as_str().to_string(),
            min_quality: combo.min_quality,
            max_mix_price_per_m: combo.max_mix_price_per_m,
            require_reasoning: combo.require_reasoning,
            required_efforts: combo.required_efforts.clone(),
            min_context_length: combo.min_context_length,
            default_effort: combo.default_effort.clone(),
            price_class: combo.price_class.as_str().to_string(),
            sort: combo.pool_sort.as_str().to_string(),
            sort_2: combo.sort_2.as_str().to_string(),
            sort_3: combo.sort_3.as_str().to_string(),
            provider_selection: combo.provider_selection.as_str().to_string(),
            members: combo
                .members
                .iter()
                .map(|member| MemberView {
                    offering_id: member.offering_id.clone(),
                    weight: member.weight,
                })
                .collect(),
            enabled: combo.enabled,
            rr_cursor: combo.rr_cursor,
            stickiness: StickinessView {
                enabled: combo.stickiness_enabled,
                ttl_seconds: combo.stickiness_ttl_seconds,
                key_source: combo.stickiness_key_source.as_str().to_string(),
                price_tolerance_pct: combo.sticky_price_tolerance_pct,
            },
        }
    }
}

/// The effort labels a combo may require and a model may advertise (D66).
pub const EFFORT_LABELS: [&str; 6] = ["off", "minimal", "low", "medium", "high", "xhigh"];

/// Canonicalises one effort label, or rejects it.
fn validate_effort(value: Option<&str>) -> Result<Option<String>, ComboError> {
    let Some(label) = value.map(str::trim).filter(|label| !label.is_empty()) else {
        return Ok(None);
    };
    let label = label.to_ascii_lowercase();
    if !EFFORT_LABELS.contains(&label.as_str()) {
        return Err(ComboError::Invalid(format!(
            "default_effort {:?} is not one of {}",
            label,
            EFFORT_LABELS.join(", ")
        )));
    }
    Ok(Some(label))
}

/// Canonicalises a required-effort list: trimmed, lowercased, de-duplicated,
/// and rejected when empty or when a label is unknown. `None` when not given.
fn validate_required_efforts(values: Option<&[String]>) -> Result<Option<Vec<String>>, ComboError> {
    let Some(values) = values.filter(|values| !values.is_empty()) else {
        return Ok(None);
    };
    let mut labels = Vec::with_capacity(values.len());
    for value in values {
        let label = value.trim().to_ascii_lowercase();
        if !EFFORT_LABELS.contains(&label.as_str()) {
            return Err(ComboError::Invalid(format!(
                "required_efforts entry {:?} is not one of {}",
                value,
                EFFORT_LABELS.join(", ")
            )));
        }
        if !labels.contains(&label) {
            labels.push(label);
        }
    }
    Ok(Some(labels))
}

/// `required_efforts_json` for storage: a JSON array or NULL.
pub(crate) fn efforts_json(labels: Option<&[String]>) -> Option<String> {
    let labels = labels?;
    serde_json::to_string(labels).ok()
}

/// Parses `required_efforts_json`; malformed storage degrades to "filter off"
/// rather than failing every listing.
pub(crate) fn parse_efforts(raw: Option<&str>) -> Option<Vec<String>> {
    let labels: Vec<String> = serde_json::from_str(raw?).ok()?;
    (!labels.is_empty()).then_some(labels)
}

/// Parses `members_json`: `[{"offering_id": "...", "weight": 1.0}, ...]`.
/// Failure mode: [`ComboError::Invalid`].
fn parse_members(raw: &str) -> Result<Vec<ComboMember>, ComboError> {
    let values: Vec<serde_json::Value> = serde_json::from_str(raw)
        .map_err(|e| ComboError::Invalid(format!("members_json is not a list: {e}")))?;
    let mut members = Vec::with_capacity(values.len());
    for value in &values {
        let offering_id = value
            .get("offering_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| {
                ComboError::Invalid("member offering_id must be a string".to_string())
            })?;
        let weight = match value.get("weight") {
            None | Some(serde_json::Value::Null) => 1.0,
            Some(weight) => weight.as_f64().ok_or_else(|| {
                ComboError::Invalid(format!("member {offering_id} weight must be a number"))
            })?,
        };
        members.push(ComboMember {
            offering_id,
            weight,
        });
    }
    // Stored members may be empty for a catalog pool; shape checks still run.
    validate_member_entries(&members)?;
    Ok(members)
}

/// Members must be a non-empty list of unique offerings with positive finite
/// weights. Failure mode: [`ComboError::Invalid`].
fn validate_members(members: &[ComboMember]) -> Result<(), ComboError> {
    if members.is_empty() {
        return Err(ComboError::Invalid("members must not be empty".to_string()));
    }
    validate_member_entries(members)
}

/// Shape checks shared by input validation and stored-row parsing (empty is
/// allowed here because a catalog pool has no explicit members).
fn validate_member_entries(members: &[ComboMember]) -> Result<(), ComboError> {
    for member in members {
        if member.offering_id.trim().is_empty() {
            return Err(ComboError::Invalid(
                "member offering_id must not be empty".to_string(),
            ));
        }
        if !member.weight.is_finite() || member.weight <= 0.0 {
            return Err(ComboError::Invalid(format!(
                "member {} weight must be a positive number",
                member.offering_id
            )));
        }
    }
    for (index, member) in members.iter().enumerate() {
        if members[..index]
            .iter()
            .any(|earlier| earlier.offering_id == member.offering_id)
        {
            return Err(ComboError::Invalid(format!(
                "member {} is listed twice",
                member.offering_id
            )));
        }
    }
    Ok(())
}

/// Serializes members back to the stored `members_json` shape.
fn members_json(members: &[ComboMember]) -> String {
    serde_json::Value::Array(
        members
            .iter()
            .map(|member| {
                serde_json::json!({
                    "offering_id": member.offering_id,
                    "weight": member.weight,
                })
            })
            .collect(),
    )
    .to_string()
}

/// The validated shape of a combo input, ready to persist.
struct Validated {
    name: String,
    strategy: Strategy,
    weights: Weights,
    preset: Option<&'static str>,
    /// The canonical profile id stored in `combo_models.mix_profile`.
    mix_profile: Option<String>,
    weights_raw: Option<String>,
    pool: Pool,
    min_quality: Option<f64>,
    max_mix_price_per_m: Option<f64>,
    require_reasoning: Option<bool>,
    required_efforts: Option<Vec<String>>,
    min_context_length: Option<i64>,
    default_effort: Option<String>,
    price_class: PriceClass,
    members: Vec<ComboMember>,
    enabled: bool,
    stickiness_enabled: bool,
    stickiness_ttl_seconds: i64,
    stickiness_key_source: KeySource,
    sticky_price_tolerance_pct: f64,
    pool_sort: PoolSort,
    sort_2: PoolSort,
    sort_3: PoolSort,
    provider_selection: ProviderSelection,
}

/// Reads the top-level `mix_profile`, falling back to
/// `weights_json.mix_profile` (null/absent or a non-empty string), and
/// resolves it to a profile id. Failure mode: [`ComboError::Invalid`] for a
/// non-string value or an unknown profile.
async fn validate_mix_profile(
    pool: &sqlx::SqlitePool,
    explicit: Option<&str>,
    weights: Option<&serde_json::Value>,
) -> Result<Option<String>, ComboError> {
    let value = match explicit {
        Some(value) => Some(serde_json::Value::String(value.to_string())),
        None => weights
            .and_then(|weights| weights.get("mix_profile"))
            .cloned(),
    };
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let selector = value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ComboError::Invalid("mix_profile must be a non-empty string".to_string()))?;
    let profile = crate::mix::MixProfiles::resolve_selector(pool, selector)
        .await
        .map_err(combo_mix_error)?
        .ok_or_else(|| ComboError::Invalid(format!("mix profile {selector:?} does not exist")))?;
    Ok(Some(profile.id))
}

/// Maps a mix-domain failure onto the combo error vocabulary: storage and
/// audit failures stay internal, invalid or missing selectors are `400`.
fn combo_mix_error(error: crate::mix::MixError) -> ComboError {
    match error {
        crate::mix::MixError::Db(error) => ComboError::Db(error),
        crate::mix::MixError::Audit(error) => ComboError::Audit(error),
        crate::mix::MixError::Invalid(message) => ComboError::Invalid(message),
        crate::mix::MixError::NotFound(what) => ComboError::Invalid(format!("{what} not found")),
    }
}

/// Validates that the three `pool = all` ordering axes are distinct, so a
/// tie-break can always decide. Failure mode: [`ComboError::Invalid`].
fn validate_sort_chain(a: PoolSort, b: PoolSort, c: PoolSort) -> Result<(), ComboError> {
    if a == b || a == c || b == c {
        return Err(ComboError::Invalid(
            "sort, sort_2, and sort_3 must name three distinct axes".to_string(),
        ));
    }
    Ok(())
}

/// Validates a combo input (name, strategy, weights, members, and that every
/// member offering exists). Failure mode: [`ComboError::Invalid`] naming the
/// offending field.
async fn validate(pool: &SqlitePool, input: &ComboInput) -> Result<Validated, ComboError> {
    let name = input.name.trim();
    if name.is_empty() {
        return Err(ComboError::Invalid("name must not be empty".to_string()));
    }
    if name.contains(':') {
        return Err(ComboError::Invalid(
            "name must not contain ':' (the combo: namespace separator)".to_string(),
        ));
    }
    let strategy = Strategy::parse(&input.strategy)?;
    let pool_kind = match input.pool.as_deref() {
        None => Pool::Members,
        Some(value) => Pool::parse(value.trim())?,
    };
    let price_class = match input.price_class.as_deref() {
        None => PriceClass::Any,
        Some(value) => PriceClass::parse(value.trim())?,
    };
    validate_constraints(
        pool_kind,
        strategy,
        input.min_quality,
        input.max_mix_price_per_m,
        price_class,
    )?;
    let (stickiness_enabled, stickiness_ttl_seconds, stickiness_key_source) =
        validate_stickiness(input.stickiness.as_ref())?;
    let required_efforts = validate_required_efforts(input.required_efforts.as_deref())?;
    if let Some(length) = input.min_context_length
        && length <= 0
    {
        return Err(ComboError::Invalid(
            "min_context_length must be a positive token count".to_string(),
        ));
    }
    let default_effort = validate_effort(input.default_effort.as_deref())?;
    let sticky_price_tolerance_pct = validate_sticky_tolerance(
        input
            .stickiness
            .as_ref()
            .and_then(|sticky| sticky.price_tolerance_pct),
    )?;
    let pool_sort = match input.sort.as_deref().map(str::trim) {
        None | Some("") => PoolSort::Price,
        Some(value) => PoolSort::parse(value)?,
    };
    let sort_2 = match input.sort_2.as_deref().map(str::trim) {
        None | Some("") => PoolSort::Quality,
        Some(value) => PoolSort::parse(value)?,
    };
    let sort_3 = match input.sort_3.as_deref().map(str::trim) {
        None | Some("") => PoolSort::Reliability,
        Some(value) => PoolSort::parse(value)?,
    };
    // The three axes of the `pool = all` priority chain must be distinct, or a
    // "tie-break" could never decide anything.
    validate_sort_chain(pool_sort, sort_2, sort_3)?;
    let provider_selection = match input.provider_selection.as_deref().map(str::trim) {
        None | Some("") => ProviderSelection::MixPrice,
        Some(value) => ProviderSelection::parse(value)?,
    };
    let mix_profile =
        validate_mix_profile(pool, input.mix_profile.as_deref(), input.weights.as_ref()).await?;
    // Canonicalise the stored selector to the profile id so a profile rename
    // cannot silently detach a combo, and keep the column authoritative by
    // dropping the legacy key from `weights_json`.
    let mut weights_value = input.weights.clone();
    if let Some(object) = weights_value
        .as_mut()
        .and_then(|value| value.as_object_mut())
    {
        object.remove("mix_profile");
    }
    let weights_raw = weights_value.as_ref().map(|value| value.to_string());
    let (weights, preset) = Weights::from_json(weights_raw.as_deref())?;
    let members: Vec<ComboMember> = input
        .members
        .iter()
        .map(|member| ComboMember {
            offering_id: member.offering_id.clone(),
            weight: member.weight.unwrap_or(1.0),
        })
        .collect();
    // A catalog pool needs no explicit list; an explicit-list combo does.
    if pool_kind == Pool::Members || !members.is_empty() {
        validate_members(&members)?;
    }
    for member in &members {
        let exists: Option<String> = sqlx::query_scalar("SELECT id FROM offerings WHERE id = ?")
            .bind(&member.offering_id)
            .fetch_optional(pool)
            .await?;
        if exists.is_none() {
            return Err(ComboError::Invalid(format!(
                "member offering {} does not exist",
                member.offering_id
            )));
        }
    }
    Ok(Validated {
        name: name.to_string(),
        strategy,
        weights,
        preset,
        mix_profile,
        weights_raw,
        pool: pool_kind,
        min_quality: input.min_quality,
        max_mix_price_per_m: input.max_mix_price_per_m,
        require_reasoning: input.require_reasoning,
        required_efforts,
        min_context_length: input.min_context_length,
        default_effort,
        price_class,
        members,
        enabled: input.enabled.unwrap_or(true),
        stickiness_enabled,
        stickiness_ttl_seconds,
        stickiness_key_source,
        sticky_price_tolerance_pct,
        pool_sort,
        sort_2,
        sort_3,
        provider_selection,
    })
}

/// A catalog pool (`pool = all`) needs at least one constraint and the
/// `weighted` strategy; constraint values must be usable numbers and the
/// stickiness TTL must be between 60 seconds and 24 hours. A price class is a
/// catalog-pool constraint only. Failure mode: [`ComboError::Invalid`] naming
/// the offending field.
fn validate_constraints(
    pool: Pool,
    strategy: Strategy,
    min_quality: Option<f64>,
    max_mix_price_per_m: Option<f64>,
    price_class: PriceClass,
) -> Result<(), ComboError> {
    if let Some(value) = min_quality
        && (!value.is_finite() || value < 0.0)
    {
        return Err(ComboError::Invalid(
            "min_quality must be a finite, non-negative number".to_string(),
        ));
    }
    if let Some(value) = max_mix_price_per_m
        && (!value.is_finite() || value <= 0.0)
    {
        return Err(ComboError::Invalid(
            "max_mix_price_per_m must be a finite number greater than zero".to_string(),
        ));
    }
    if pool == Pool::Members && price_class != PriceClass::Any {
        return Err(ComboError::Invalid(
            "price_class is only supported for pool = all: a member list chooses offerings \
             explicitly"
                .to_string(),
        ));
    }
    if pool == Pool::All {
        if min_quality.is_none() && max_mix_price_per_m.is_none() && price_class == PriceClass::Any
        {
            return Err(ComboError::Invalid(
                "pool = all requires at least one constraint (min_quality, \
                 max_mix_price_per_m, or price_class); an unconstrained catalog pool is almost \
                 always a mistake"
                    .to_string(),
            ));
        }
        if strategy != Strategy::Weighted {
            return Err(ComboError::Invalid(
                "pool = all only supports the weighted strategy: ordered and round_robin need an \
                 explicit member list"
                    .to_string(),
            ));
        }
    }
    Ok(())
}

/// Validates the stickiness block; absent means disabled with the defaults.
/// Failure mode: [`ComboError::Invalid`] for a bad TTL or key source.
fn validate_stickiness(
    input: Option<&StickinessInput>,
) -> Result<(bool, i64, KeySource), ComboError> {
    let enabled = input.and_then(|value| value.enabled).unwrap_or(false);
    let ttl = input.and_then(|value| value.ttl_seconds).unwrap_or(1800);
    if !(MIN_STICKY_TTL_SECONDS..=MAX_STICKY_TTL_SECONDS).contains(&ttl) {
        return Err(ComboError::Invalid(format!(
            "stickiness.ttl_seconds must be between {MIN_STICKY_TTL_SECONDS} and \
             {MAX_STICKY_TTL_SECONDS} seconds"
        )));
    }
    let key_source = match input.and_then(|value| value.key_source.as_deref()) {
        None => KeySource::Auto,
        Some(value) => KeySource::parse(value.trim())?,
    };
    Ok((enabled, ttl, key_source))
}

/// Validates the stickiness price tolerance (D71): a percentage in 0–100.
/// `None` means the default 5%. Failure mode: [`ComboError::Invalid`].
fn validate_sticky_tolerance(input: Option<f64>) -> Result<f64, ComboError> {
    let value = input.unwrap_or(DEFAULT_STICKY_TOLERANCE_PCT);
    if !value.is_finite() || !(0.0..=100.0).contains(&value) {
        return Err(ComboError::Invalid(
            "stickiness.price_tolerance_pct must be a number between 0 and 100".to_string(),
        ));
    }
    Ok(value)
}

/// Validates a draft combo without writing it, for the preview endpoints.
/// Returns a transient [`Combo`] whose `id` is `preview`. Failure mode:
/// [`ComboError::Invalid`] for bad input, [`ComboError::Db`] on storage
/// errors while resolving members or the mix profile.
pub async fn validate_config(pool: &SqlitePool, input: &ComboInput) -> Result<Combo, ComboError> {
    let validated = validate(pool, input).await?;
    Ok(Combo {
        id: "preview".to_string(),
        name: validated.name,
        strategy: validated.strategy,
        weights: validated.weights,
        preset: validated.preset,
        mix_profile: validated.mix_profile,
        pool: validated.pool,
        min_quality: validated.min_quality,
        max_mix_price_per_m: validated.max_mix_price_per_m,
        require_reasoning: validated.require_reasoning,
        required_efforts: validated.required_efforts,
        min_context_length: validated.min_context_length,
        default_effort: validated.default_effort,
        price_class: validated.price_class,
        members: validated.members,
        enabled: validated.enabled,
        rr_cursor: 0,
        stickiness_enabled: validated.stickiness_enabled,
        stickiness_ttl_seconds: validated.stickiness_ttl_seconds,
        stickiness_key_source: validated.stickiness_key_source,
        sticky_price_tolerance_pct: validated.sticky_price_tolerance_pct,
        pool_sort: validated.pool_sort,
        sort_2: validated.sort_2,
        sort_3: validated.sort_3,
        provider_selection: validated.provider_selection,
    })
}

// ---------------------------------------------------------------------------
// Catalog-pool resolution (D35)
// ---------------------------------------------------------------------------

/// The constraints that turn the catalog into a `pool = all` candidate set.
/// The numeric bounds are inclusive; `None` means "not constrained", and
/// `price_class = Any` means "any known price".
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PoolConstraints {
    pub min_quality: Option<f64>,
    pub max_mix_price_per_m: Option<f64>,
    pub price_class: PriceClass,
    /// Only members that can produce reasoning (D66). `None` is off.
    pub require_reasoning: Option<bool>,
    /// Effort labels every member must accept (D66). `None` is off.
    pub required_efforts: Option<Vec<String>>,
    /// The smallest effective context window a member must have (D66). `None`
    /// is off.
    pub min_context_length: Option<i64>,
}

impl PoolConstraints {
    /// The constraints of a stored combo.
    pub fn of(combo: &Combo) -> Self {
        Self {
            min_quality: combo.min_quality,
            max_mix_price_per_m: combo.max_mix_price_per_m,
            require_reasoning: combo.require_reasoning,
            required_efforts: combo.required_efforts.clone(),
            min_context_length: combo.min_context_length,
            price_class: combo.price_class,
        }
    }
}

/// How a catalog pool is ordered (D71): the model axis chain, then the provider
/// axis within one model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolOrdering {
    pub sort: PoolSort,
    pub sort_2: PoolSort,
    pub sort_3: PoolSort,
    pub provider_selection: ProviderSelection,
}

impl PoolOrdering {
    /// The ordering of a stored combo.
    pub fn of(combo: &Combo) -> Self {
        Self {
            sort: combo.pool_sort,
            sort_2: combo.sort_2,
            sort_3: combo.sort_3,
            provider_selection: combo.provider_selection,
        }
    }
}

/// One offering ready for pool resolution: the routing signal plus the
/// resolved quality, mix price, and free/paid class the constraints check.
#[derive(Debug, Clone)]
pub struct PoolItem {
    pub offering_id: String,
    /// The model's canonical name (the display `model` field).
    pub model: String,
    pub provider: String,
    pub quality: routing::QualityScore,
    pub mix_price: Option<crate::mix::MixPrice>,
    /// `Some(true)` for a known zero price, `Some(false)` for a known non-zero
    /// price, `None` when the price is unknown or variable.
    pub is_free: Option<bool>,
    pub signal: routing::CandidateSignal,
    /// What the model declares about reasoning (D66), from its
    /// `capabilities_json`. `None` when it states nothing.
    pub reasoning: Option<catalog::V1Reasoning>,
    /// The effective context window (the offering override wins), when known.
    pub context_length: Option<i64>,
    /// The sync marked this route removed (`route_removed_at`, D71). Reported
    /// with its own reason so it is not mistaken for an operator disable.
    pub route_removed: bool,
}

/// Why a catalog pool excluded an offering (D35's one-line vocabulary).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolReason {
    /// The sync marked the route removed: OpenRouter no longer lists the
    /// provider (D71).
    Removed,
    Disabled,
    NoAccess,
    Cooldown,
    BreakerOpen,
    NoCredential,
    CapabilityMismatch,
    ContextExceeded,
    BudgetExhausted,
    Unpriced,
    BelowMinQuality,
    AboveMaxPrice,
    /// The combo requires reasoning and this model does not report it (D66).
    NoReasoning,
    /// The model does not accept every effort the combo requires (D66).
    EffortUnsupported,
    /// The model's context window is smaller than the combo requires (D66).
    ContextTooSmall,
    NotFree,
    NotPaid,
}

impl PoolReason {
    /// The stable string the preview and `decision_json` report.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Removed => "removed",
            Self::Disabled => "disabled",
            Self::NoAccess => "no_access",
            Self::Cooldown => "cooldown",
            Self::BreakerOpen => "breaker_open",
            Self::NoCredential => "no_credential",
            Self::CapabilityMismatch => "capability",
            Self::ContextExceeded => "context",
            Self::BudgetExhausted => "budget",
            Self::Unpriced => "unpriced",
            Self::BelowMinQuality => "below_min_quality",
            Self::AboveMaxPrice => "above_max_price",
            Self::NoReasoning => "no_reasoning",
            Self::EffortUnsupported => "effort_unsupported",
            Self::ContextTooSmall => "context_too_small",
            Self::NotFree => "not_free",
            Self::NotPaid => "not_paid",
        }
    }
}

impl From<routing::Exclusion> for PoolReason {
    fn from(reason: routing::Exclusion) -> Self {
        match reason {
            routing::Exclusion::Disabled => Self::Disabled,
            routing::Exclusion::NoCredential => Self::NoCredential,
            routing::Exclusion::AccessDenied => Self::NoAccess,
            routing::Exclusion::CapabilityMismatch => Self::CapabilityMismatch,
            routing::Exclusion::ContextExceeded => Self::ContextExceeded,
            routing::Exclusion::BudgetExhausted => Self::BudgetExhausted,
            routing::Exclusion::BreakerOpen => Self::BreakerOpen,
        }
    }
}

/// One excluded offering with a one-line reason and detail.
#[derive(Debug, Clone)]
pub struct PoolExclusion {
    pub offering_id: String,
    pub model: String,
    pub provider: String,
    pub reason: PoolReason,
    pub detail: String,
}

/// One ordered, scored catalog-pool candidate.
#[derive(Debug, Clone)]
pub struct PoolScored {
    pub item: PoolItem,
    pub score: routing::Score,
    pub explanation: String,
}

/// The full catalog-pool outcome: ordered candidates best-first and the
/// exclusions with one-line reasons.
#[derive(Debug, Clone)]
pub struct PoolOutcome {
    pub ordered: Vec<PoolScored>,
    pub excluded: Vec<PoolExclusion>,
}

/// The shared resolution engine behind the runtime `weighted` path and the
/// preview endpoints (D35): applies access/enabled/cooldown/breaker filters,
/// then the price class and the inclusive quality and mix-price constraints,
/// then [`routing::weighted_order`] with the combo's weights, and finally the
/// D71 pool ordering (model axis, then provider axis within one model).
/// Deterministic — the same items, constraints, weights, and ordering always
/// produce the same order.
pub fn resolve_pool(
    items: Vec<PoolItem>,
    constraints: &PoolConstraints,
    weights: &Weights,
    ordering: Option<PoolOrdering>,
) -> PoolOutcome {
    let mut kept: Vec<PoolItem> = Vec::with_capacity(items.len());
    let mut excluded: Vec<PoolExclusion> = Vec::new();
    for item in items {
        if let Some((reason, detail)) = pool_exclusion(&item, constraints) {
            excluded.push(PoolExclusion {
                offering_id: item.offering_id,
                model: item.model,
                provider: item.provider,
                reason,
                detail,
            });
        } else {
            kept.push(item);
        }
    }

    let signals: Vec<routing::CandidateSignal> =
        kept.iter().map(|item| item.signal.clone()).collect();
    let outcome = routing::weighted_order(signals, weights);
    let mut by_id: HashMap<String, PoolItem> = kept
        .into_iter()
        .map(|item| (item.offering_id.clone(), item))
        .collect();
    let mut ordered = Vec::with_capacity(outcome.ordered.len());
    for scored in outcome.ordered {
        if let Some(item) = by_id.remove(&scored.id) {
            ordered.push(PoolScored {
                item,
                score: scored.score,
                explanation: scored.explanation,
            });
        }
    }
    for (id, reason) in outcome.excluded {
        if let Some(item) = by_id.remove(&id) {
            excluded.push(PoolExclusion {
                offering_id: item.offering_id,
                model: item.model,
                provider: item.provider,
                reason: reason.into(),
                detail: reason.explain(),
            });
        }
    }
    let ordered = match ordering {
        Some(ordering) => apply_pool_ordering(ordered, &ordering),
        None => ordered,
    };
    PoolOutcome { ordered, excluded }
}

/// The price key the pool orders by: the combo's blended mix price when it has
/// one, else the raw price, else `+inf` (unknown sorts last).
fn ordering_price(item: &PoolItem) -> f64 {
    item.mix_price
        .as_ref()
        .map(|mix| mix.per_m)
        .or(item.signal.price_per_m_usd)
        .filter(|value| value.is_finite())
        .unwrap_or(f64::INFINITY)
}

/// Re-orders a weighted pool by the D71 axes: models first (by the `sort`
/// priority chain `sort` → `sort_2` → `sort_3`), then the providers of one
/// model (by `provider_selection`). Stable: a full tie keeps the weighted
/// order, so the result is deterministic. Every axis sorts ascending on a
/// [`PoolSort::key`] (quality/speed/reliability are negated because their
/// scores are higher-is-better; price is the blended mix price; `+inf` sorts
/// last).
fn apply_pool_ordering(mut ordered: Vec<PoolScored>, ordering: &PoolOrdering) -> Vec<PoolScored> {
    let chain = [ordering.sort, ordering.sort_2, ordering.sort_3];
    let keys = |entry: &PoolScored| -> [f64; 3] {
        [chain[0], chain[1], chain[2]].map(|axis| axis.key(&entry.item, &entry.score))
    };
    // Each model's group key is its best offering on every axis (the minimum
    // per axis). Every offering of one model shares it, so a model's offerings
    // stay adjacent and order among themselves by the provider axis.
    let mut group: HashMap<String, [f64; 3]> = HashMap::new();
    for entry in &ordered {
        let entry_keys = keys(entry);
        group
            .entry(entry.item.model.clone())
            .and_modify(|current| {
                for (k, value) in entry_keys.iter().copied().enumerate() {
                    if value < current[k] {
                        current[k] = value;
                    }
                }
            })
            .or_insert(entry_keys);
    }
    // The within-model key, from the provider axis.
    let within = |entry: &PoolScored| match ordering.provider_selection {
        ProviderSelection::MixPrice => ordering_price(&entry.item),
        ProviderSelection::Speed => -entry.score.speed,
        ProviderSelection::Reliability => -entry.score.reliability,
    };
    ordered.sort_by(|a, b| {
        let ga = group
            .get(&a.item.model)
            .copied()
            .unwrap_or([f64::INFINITY; 3]);
        let gb = group
            .get(&b.item.model)
            .copied()
            .unwrap_or([f64::INFINITY; 3]);
        ga[0]
            .total_cmp(&gb[0])
            .then_with(|| ga[1].total_cmp(&gb[1]))
            .then_with(|| ga[2].total_cmp(&gb[2]))
            .then_with(|| {
                within(a)
                    .partial_cmp(&within(b))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    // The weighted order that built each explanation ran before this D71
    // re-ordering, so its embedded `#<rank> of <count>` would otherwise
    // disagree with the shown position. Rewrite it to the new position.
    for (index, entry) in ordered.iter_mut().enumerate() {
        entry.explanation = rewrite_explanation_rank(&entry.explanation, index + 1);
    }
    ordered
}

/// Rewrites the first `#<rank> of <count>` token in a pool explanation to
/// `position`, keeping the original `count`. The explanation is built by
/// [`routing::weighted_order`] before the D71 re-ordering, so the embedded
/// rank can name a different position than the one shown. A string without
/// that token is returned unchanged.
fn rewrite_explanation_rank(explanation: &str, position: usize) -> String {
    let Some(hash) = explanation.find('#') else {
        return explanation.to_string();
    };
    let Some((rank, rest)) = explanation[hash + 1..].split_once(" of ") else {
        return explanation.to_string();
    };
    if rank.is_empty() || !rank.bytes().all(|byte| byte.is_ascii_digit()) {
        return explanation.to_string();
    }
    let count_len = rest
        .bytes()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if count_len == 0 {
        return explanation.to_string();
    }
    let count = &rest[..count_len];
    format!(
        "{}#{position} of {count}{}",
        &explanation[..hash],
        &rest[count_len..]
    )
}

/// The first constraint/filter failure of a pool item, in pipeline order.
fn pool_exclusion(item: &PoolItem, constraints: &PoolConstraints) -> Option<(PoolReason, String)> {
    let signal = &item.signal;
    if item.route_removed {
        return Some((
            PoolReason::Removed,
            "the sync marked this route removed: OpenRouter no longer lists the provider"
                .to_string(),
        ));
    }
    if !signal.enabled {
        return Some((
            PoolReason::Disabled,
            "the offering or its provider is disabled".to_string(),
        ));
    }
    // An offering with no credential can never serve a call, so describing it
    // would advertise a member that always fails.
    if !signal.has_credential {
        return Some((
            PoolReason::NoCredential,
            "no usable credential for the provider".to_string(),
        ));
    }
    if !signal.granted {
        return Some((
            PoolReason::NoAccess,
            "access denied by grants for this caller".to_string(),
        ));
    }
    if signal.credential_cooled {
        return Some((
            PoolReason::Cooldown,
            "the credential is in cooldown after an upstream auth/quota/rate-limit failure"
                .to_string(),
        ));
    }
    if signal.breaker_open {
        return Some((
            PoolReason::BreakerOpen,
            "the circuit breaker is open for this credential on this offering".to_string(),
        ));
    }
    match constraints.price_class {
        PriceClass::Any => {}
        PriceClass::Free => match item.is_free {
            Some(true) => {}
            Some(false) => {
                return Some((
                    PoolReason::NotFree,
                    "the offering has a known non-zero price and the combo is free-only"
                        .to_string(),
                ));
            }
            None => {
                return Some((
                    PoolReason::Unpriced,
                    "no known price, so the free-only class cannot be checked".to_string(),
                ));
            }
        },
        PriceClass::Paid => match item.is_free {
            Some(false) => {}
            Some(true) => {
                return Some((
                    PoolReason::NotPaid,
                    "the offering is free and the combo is paid-only".to_string(),
                ));
            }
            None => {
                return Some((
                    PoolReason::Unpriced,
                    "no known price, so the paid-only class cannot be checked".to_string(),
                ));
            }
        },
    }
    if let Some(max) = constraints.max_mix_price_per_m
        && item.mix_price.is_none()
    {
        return Some((
            PoolReason::Unpriced,
            format!("no mix price is computable and the combo caps it at ${max:.4}/M"),
        ));
    }
    if let Some(min) = constraints.min_quality
        && item.quality.score < min
    {
        return Some((
            PoolReason::BelowMinQuality,
            format!(
                "quality {:.4} is below the minimum {min:.4}",
                item.quality.score
            ),
        ));
    }
    if let (Some(max), Some(mix)) = (constraints.max_mix_price_per_m, &item.mix_price)
        && mix.per_m > max
    {
        return Some((
            PoolReason::AboveMaxPrice,
            format!(
                "mix price ${:.4}/M is above the maximum ${max:.4}/M",
                mix.per_m
            ),
        ));
    }
    if let Some(smallest) = constraints.min_context_length {
        match item.context_length {
            Some(context) if context >= smallest => {}
            Some(context) => {
                return Some((
                    PoolReason::ContextTooSmall,
                    format!("context window {context} is below the required {smallest}"),
                ));
            }
            None => {
                return Some((
                    PoolReason::ContextTooSmall,
                    format!("context window is unknown; the combo requires at least {smallest}"),
                ));
            }
        }
    }
    if constraints.require_reasoning == Some(true) {
        let supported = item
            .reasoning
            .as_ref()
            .is_some_and(|reasoning| reasoning.supported);
        if !supported {
            return Some((
                PoolReason::NoReasoning,
                "the model does not report reasoning support".to_string(),
            ));
        }
    }
    if let Some(required) = &constraints.required_efforts {
        // A model that states no labels does not qualify: unknown is never
        // taken for yes.
        let stated = item
            .reasoning
            .as_ref()
            .map(|reasoning| reasoning.efforts.as_slice())
            .unwrap_or_default();
        if let Some(missing) = required
            .iter()
            .find(|label| !stated.iter().any(|stated| stated == *label))
        {
            return Some((
                PoolReason::EffortUnsupported,
                format!(
                    "the model does not accept reasoning_effort {missing:?} (accepts: {})",
                    if stated.is_empty() {
                        "none stated".to_string()
                    } else {
                        stated.join(", ")
                    }
                ),
            ));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Preview views (D35)
// ---------------------------------------------------------------------------

/// The score breakdown the preview returns (a serialisable mirror of
/// [`routing::Score`]).
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct PreviewScore {
    pub price: f64,
    pub speed: f64,
    pub quality: f64,
    pub reliability: f64,
    pub penalties: f64,
    pub total: f64,
    pub imputed: Vec<String>,
    pub shrunk: Vec<String>,
}

impl From<&routing::Score> for PreviewScore {
    fn from(score: &routing::Score) -> Self {
        Self {
            price: score.price,
            speed: score.speed,
            quality: score.quality,
            reliability: score.reliability,
            penalties: score.penalties,
            total: score.total,
            imputed: score.imputed.iter().map(|s| (*s).to_string()).collect(),
            shrunk: score.shrunk.iter().map(|s| (*s).to_string()).collect(),
        }
    }
}

/// One ranked preview candidate.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct PreviewCandidate {
    pub offering_id: String,
    pub model: String,
    pub provider: String,
    pub quality: f64,
    pub quality_source: String,
    pub mix_price: Option<f64>,
    pub score: PreviewScore,
    pub explanation: String,
}

/// One preview exclusion with its reason.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct PreviewExcluded {
    pub offering_id: String,
    pub model: String,
    pub provider: String,
    pub reason: String,
    pub detail: String,
}

/// The current pin for a supplied/example session key.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct PreviewSticky {
    pub enabled: bool,
    pub key_source: String,
    pub session_key: Option<String>,
    pub pinned: Option<String>,
    pub age_s: Option<i64>,
}

/// The preview response: the profile used, ranked candidates, exclusions,
/// and (for sticky combos) the current pin for the supplied session key.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct PreviewResult {
    pub profile: crate::mix::MixProfileRef,
    /// How many offerings passed every filter and were scored. `candidates`
    /// may hold fewer than this (`limit` truncates the list, the score count
    /// does not); the UI prints both so "#1 of 90" and "showing 50" agree.
    pub scored: usize,
    pub candidates: Vec<PreviewCandidate>,
    pub excluded: Vec<PreviewExcluded>,
    pub sticky: Option<PreviewSticky>,
}

// ---------------------------------------------------------------------------
// Session stickiness (D35)
// ---------------------------------------------------------------------------

/// A stored sticky pin.
#[derive(Debug, Clone, PartialEq)]
pub struct StickyChoice {
    pub offering_id: String,
    pub chosen_at: String,
    pub expires_at: String,
}

/// The stable session key recipe (D35):
///
/// * `X-Session-Id` when present and non-empty (both key sources);
/// * with `key_source = auto` and no header, `sha256("combo-session-v1\0" +
///   subject + "\0" + system_prompt + "\0" + first_user_message)`, hex
///   encoded. `subject` is the API-key id when the request carries one, else
///   the user id. The NUL separators keep concatenations unambiguous.
/// * with `key_source = header` and no header, `None` (the request is not
///   pinned).
///
/// Returns `None` when no key can be derived.
pub fn session_key(
    key_source: KeySource,
    header: Option<&str>,
    subject: &str,
    system_prompt: Option<&str>,
    first_user_message: Option<&str>,
) -> Option<String> {
    const MAX_KEY_CHARS: usize = 512;
    if let Some(header) = header.map(str::trim).filter(|value| !value.is_empty()) {
        let key: String = header.chars().take(MAX_KEY_CHARS).collect();
        return Some(key);
    }
    if key_source == KeySource::Header {
        return None;
    }
    let mut hasher = Sha256::new();
    hasher.update(b"combo-session-v1\0");
    hasher.update(subject.as_bytes());
    hasher.update(b"\0");
    hasher.update(system_prompt.unwrap_or("").as_bytes());
    hasher.update(b"\0");
    hasher.update(first_user_message.unwrap_or("").as_bytes());
    Some(format!("{:x}", hasher.finalize()))
}

/// The age of a pin in whole seconds, clamped at zero. `None` for an
/// unparseable timestamp.
pub fn age_seconds(chosen_at: &str, now: &str) -> Option<i64> {
    let chosen = chrono::DateTime::parse_from_rfc3339(chosen_at).ok()?;
    let now = chrono::DateTime::parse_from_rfc3339(now).ok()?;
    Some((now - chosen).num_seconds().max(0))
}

/// Loads a non-expired pin for `(combo, session)` at `now`. Expired rows are
/// ignored (and removed opportunistically by the prune job). Failure mode:
/// [`ComboError::Db`].
pub async fn load_pin(
    pool: &SqlitePool,
    combo_id: &str,
    session_key: &str,
    now: &str,
) -> Result<Option<StickyChoice>, ComboError> {
    let row = sqlx::query_as::<_, (String, String, String)>(
        "SELECT offering_id, chosen_at, expires_at FROM combo_sticky_choices \
         WHERE combo_id = ? AND session_key = ? AND expires_at > ?",
    )
    .bind(combo_id)
    .bind(session_key)
    .bind(now)
    .fetch_optional(pool)
    .await?;
    Ok(
        row.map(|(offering_id, chosen_at, expires_at)| StickyChoice {
            offering_id,
            chosen_at,
            expires_at,
        }),
    )
}

/// Loads a pin including an expired one, so the caller can distinguish
/// "expired" from "never pinned" in `decision_json`. Failure mode:
/// [`ComboError::Db`].
pub async fn load_pin_any(
    pool: &SqlitePool,
    combo_id: &str,
    session_key: &str,
) -> Result<Option<StickyChoice>, ComboError> {
    let row = sqlx::query_as::<_, (String, String, String)>(
        "SELECT offering_id, chosen_at, expires_at FROM combo_sticky_choices \
         WHERE combo_id = ? AND session_key = ?",
    )
    .bind(combo_id)
    .bind(session_key)
    .fetch_optional(pool)
    .await?;
    Ok(
        row.map(|(offering_id, chosen_at, expires_at)| StickyChoice {
            offering_id,
            chosen_at,
            expires_at,
        }),
    )
}

/// Writes or replaces the pin for `(combo, session)` with `ttl_seconds` of
/// life, then prunes this combo's expired rows and caps it at
/// [`MAX_STICKY_PER_COMBO`]. Failure mode: [`ComboError::Db`].
pub async fn upsert_pin(
    pool: &SqlitePool,
    combo_id: &str,
    session_key: &str,
    offering_id: &str,
    ttl_seconds: i64,
    now: &str,
) -> Result<StickyChoice, ComboError> {
    let ttl = ttl_seconds.clamp(MIN_STICKY_TTL_SECONDS, MAX_STICKY_TTL_SECONDS);
    let chosen = chrono::DateTime::parse_from_rfc3339(now)
        .map_err(|e| ComboError::Invalid(format!("invalid timestamp {now:?}: {e}")))?;
    let expires_at = (chosen + chrono::Duration::seconds(ttl))
        .format(crate::time::TS_FMT)
        .to_string();
    sqlx::query(
        "INSERT INTO combo_sticky_choices \
           (combo_id, session_key, offering_id, chosen_at, expires_at) \
         VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT (combo_id, session_key) DO UPDATE SET \
           offering_id = excluded.offering_id, chosen_at = excluded.chosen_at, \
           expires_at = excluded.expires_at",
    )
    .bind(combo_id)
    .bind(session_key)
    .bind(offering_id)
    .bind(now)
    .bind(&expires_at)
    .execute(pool)
    .await?;
    // Opportunistic upkeep: one combo's rows are bounded and expired pins are
    // useless to the next request.
    sqlx::query("DELETE FROM combo_sticky_choices WHERE combo_id = ? AND expires_at <= ?")
        .bind(combo_id)
        .bind(now)
        .execute(pool)
        .await?;
    cap_combo_pins(pool, combo_id).await?;
    Ok(StickyChoice {
        offering_id: offering_id.to_string(),
        chosen_at: now.to_string(),
        expires_at,
    })
}

/// Deletes expired pins (all combos). Returns the number removed. Failure
/// mode: [`ComboError::Db`].
pub async fn prune_expired_pins(pool: &SqlitePool, now: &str) -> Result<u64, ComboError> {
    let result = sqlx::query("DELETE FROM combo_sticky_choices WHERE expires_at <= ?")
        .bind(now)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

/// Caps one combo's pins at [`MAX_STICKY_PER_COMBO`], keeping the newest.
/// Returns the number removed. Failure mode: [`ComboError::Db`].
pub async fn cap_combo_pins(pool: &SqlitePool, combo_id: &str) -> Result<u64, ComboError> {
    let result = sqlx::query(
        "DELETE FROM combo_sticky_choices WHERE combo_id = ? AND rowid NOT IN ( \
           SELECT rowid FROM combo_sticky_choices WHERE combo_id = ? \
           ORDER BY chosen_at DESC, rowid DESC LIMIT ?)",
    )
    .bind(combo_id)
    .bind(combo_id)
    .bind(MAX_STICKY_PER_COMBO)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// The background prune job: expired pins are removed every `interval`.
/// Failures are logged and retried on the next tick.
pub fn spawn_prune_job(
    pool: SqlitePool,
    interval: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let now = catalog::now_ts();
            match prune_expired_pins(&pool, &now).await {
                Ok(removed) => {
                    tracing::debug!(removed, "combo sticky pins pruned");
                }
                Err(e) => tracing::error!(error = %e, "combo sticky prune failed"),
            }
        }
    })
}

/// Validates and creates a combo (audited as `combo.create`). Failure mode:
/// [`ComboError::Invalid`] for bad input (unknown strategy, bad weights,
/// duplicate/unknown offerings, taken name), [`ComboError::Db`] on storage
/// errors.
pub async fn create(
    pool: &SqlitePool,
    actor: &Actor<'_>,
    input: &ComboInput,
) -> Result<Combo, ComboError> {
    let validated = validate(pool, input).await?;
    let mut tx = pool.begin().await?;
    let taken: Option<String> = sqlx::query_scalar("SELECT id FROM combo_models WHERE name = ?")
        .bind(&validated.name)
        .fetch_optional(&mut *tx)
        .await?;
    if taken.is_some() {
        return Err(ComboError::Invalid(format!(
            "combo name {:?} is already in use",
            validated.name
        )));
    }

    let id = crate::ulid::new_id();
    let now = catalog::now_ts();
    sqlx::query(
        "INSERT INTO combo_models \
           (id, name, strategy, weights_json, members_json, enabled, rr_cursor, \
            pool, min_quality, max_mix_price_per_m, price_class, mix_profile, \
            stickiness_enabled, stickiness_ttl_seconds, stickiness_key_source, \
            require_reasoning, required_efforts_json, min_context_length, default_effort, \
            sticky_price_tolerance_pct, pool_sort, sort_2, sort_3, provider_selection, \
            created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&validated.name)
    .bind(validated.strategy.as_str())
    .bind(&validated.weights_raw)
    .bind(members_json(&validated.members))
    .bind(i64::from(validated.enabled))
    .bind(validated.pool.as_str())
    .bind(validated.min_quality)
    .bind(validated.max_mix_price_per_m)
    .bind(validated.price_class.as_str())
    .bind(&validated.mix_profile)
    .bind(i64::from(validated.stickiness_enabled))
    .bind(validated.stickiness_ttl_seconds)
    .bind(validated.stickiness_key_source.as_str())
    .bind(validated.require_reasoning.map(i64::from))
    .bind(efforts_json(validated.required_efforts.as_deref()))
    .bind(validated.min_context_length)
    .bind(&validated.default_effort)
    .bind(validated.sticky_price_tolerance_pct)
    .bind(validated.pool_sort.as_str())
    .bind(validated.sort_2.as_str())
    .bind(validated.sort_3.as_str())
    .bind(validated.provider_selection.as_str())
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await?;
    catalog::audit(
        &mut tx,
        actor,
        "combo.create",
        "combo",
        &id,
        &serde_json::json!({
            "name": validated.name,
            "strategy": validated.strategy.as_str(),
            "members": validated.members.len(),
        }),
    )
    .await?;
    tx.commit().await?;

    Ok(Combo {
        id,
        name: validated.name,
        strategy: validated.strategy,
        weights: validated.weights,
        preset: validated.preset,
        mix_profile: validated.mix_profile,
        pool: validated.pool,
        min_quality: validated.min_quality,
        max_mix_price_per_m: validated.max_mix_price_per_m,
        require_reasoning: validated.require_reasoning,
        required_efforts: validated.required_efforts,
        min_context_length: validated.min_context_length,
        default_effort: validated.default_effort,
        price_class: validated.price_class,
        members: validated.members,
        enabled: validated.enabled,
        rr_cursor: 0,
        stickiness_enabled: validated.stickiness_enabled,
        stickiness_ttl_seconds: validated.stickiness_ttl_seconds,
        stickiness_key_source: validated.stickiness_key_source,
        sticky_price_tolerance_pct: validated.sticky_price_tolerance_pct,
        pool_sort: validated.pool_sort,
        sort_2: validated.sort_2,
        sort_3: validated.sort_3,
        provider_selection: validated.provider_selection,
    })
}

#[derive(Debug, sqlx::FromRow)]
struct ComboRow {
    id: String,
    name: String,
    strategy: String,
    weights_json: Option<String>,
    members_json: String,
    enabled: i64,
    rr_cursor: i64,
    pool: String,
    min_quality: Option<f64>,
    max_mix_price_per_m: Option<f64>,
    price_class: String,
    mix_profile: Option<String>,
    stickiness_enabled: i64,
    stickiness_ttl_seconds: i64,
    stickiness_key_source: String,
    sticky_price_tolerance_pct: f64,
    pool_sort: String,
    sort_2: String,
    sort_3: String,
    provider_selection: String,
    require_reasoning: Option<i64>,
    required_efforts_json: Option<String>,
    min_context_length: Option<i64>,
    default_effort: Option<String>,
}

const SELECT_COMBO_COLUMNS: &str = "id, name, strategy, weights_json, members_json, enabled, \
     rr_cursor, pool, min_quality, max_mix_price_per_m, price_class, mix_profile, \
     stickiness_enabled, stickiness_ttl_seconds, stickiness_key_source, \
     sticky_price_tolerance_pct, pool_sort, sort_2, sort_3, provider_selection, \
     require_reasoning, required_efforts_json, min_context_length, default_effort";

/// Parses one combo row (storage shape -> [`Combo`]).
fn parse_row(row: ComboRow) -> Result<Combo, ComboError> {
    let strategy = Strategy::parse(&row.strategy)?;
    let pool = Pool::parse(&row.pool)?;
    let price_class = PriceClass::parse(&row.price_class)?;
    let (weights, preset) = Weights::from_json(row.weights_json.as_deref())?;
    let members = parse_members(&row.members_json)?;
    Ok(Combo {
        id: row.id,
        name: row.name,
        strategy,
        weights,
        preset,
        mix_profile: row.mix_profile,
        pool,
        min_quality: row.min_quality,
        max_mix_price_per_m: row.max_mix_price_per_m,
        price_class,
        require_reasoning: row.require_reasoning.map(|value| value == 1),
        required_efforts: parse_efforts(row.required_efforts_json.as_deref()),
        min_context_length: row.min_context_length,
        default_effort: row.default_effort,
        members,
        enabled: row.enabled == 1,
        rr_cursor: row.rr_cursor,
        stickiness_enabled: row.stickiness_enabled == 1,
        stickiness_ttl_seconds: row.stickiness_ttl_seconds,
        stickiness_key_source: KeySource::parse(&row.stickiness_key_source)?,
        sticky_price_tolerance_pct: row.sticky_price_tolerance_pct,
        pool_sort: PoolSort::parse(&row.pool_sort)?,
        sort_2: PoolSort::parse(&row.sort_2)?,
        sort_3: PoolSort::parse(&row.sort_3)?,
        provider_selection: ProviderSelection::parse(&row.provider_selection)?,
    })
}

/// Loads one combo by id. Failure mode: [`ComboError`].
pub async fn get(pool: &SqlitePool, id: &str) -> Result<Option<Combo>, ComboError> {
    let row = sqlx::query_as::<_, ComboRow>(&format!(
        "SELECT {SELECT_COMBO_COLUMNS} FROM combo_models WHERE id = ?"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?;
    row.map(parse_row).transpose()
}

/// Lists every combo, by name. Failure mode: [`ComboError`].
pub async fn list(pool: &SqlitePool) -> Result<Vec<Combo>, ComboError> {
    let rows = sqlx::query_as::<_, ComboRow>(&format!(
        "SELECT {SELECT_COMBO_COLUMNS} FROM combo_models ORDER BY name"
    ))
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(parse_row).collect()
}

/// Replaces a combo's strategy, weights, members, and enabled flag (its name
/// and rotation cursor are immutable). Audited as `combo.update`. `None` when
/// the id is unknown. Failure mode: [`ComboError`].
pub async fn update(
    pool: &SqlitePool,
    actor: &Actor<'_>,
    id: &str,
    input: &ComboInput,
) -> Result<Option<Combo>, ComboError> {
    let Some(current) = get(pool, id).await? else {
        return Ok(None);
    };
    // The name is immutable: validate under the stored name.
    let merged = ComboInput {
        name: current.name.clone(),
        ..input.clone()
    };
    let validated = validate(pool, &merged).await?;

    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE combo_models SET strategy = ?, weights_json = ?, members_json = ?, \
         enabled = ?, pool = ?, min_quality = ?, max_mix_price_per_m = ?, price_class = ?, \
         mix_profile = ?, stickiness_enabled = ?, stickiness_ttl_seconds = ?, \
         stickiness_key_source = ?, require_reasoning = ?, required_efforts_json = ?, \
         min_context_length = ?, default_effort = ?, sticky_price_tolerance_pct = ?, \
         pool_sort = ?, sort_2 = ?, sort_3 = ?, provider_selection = ?, \
         updated_at = ? WHERE id = ?",
    )
    .bind(validated.strategy.as_str())
    .bind(&validated.weights_raw)
    .bind(members_json(&validated.members))
    .bind(i64::from(validated.enabled))
    .bind(validated.pool.as_str())
    .bind(validated.min_quality)
    .bind(validated.max_mix_price_per_m)
    .bind(validated.price_class.as_str())
    .bind(&validated.mix_profile)
    .bind(i64::from(validated.stickiness_enabled))
    .bind(validated.stickiness_ttl_seconds)
    .bind(validated.stickiness_key_source.as_str())
    .bind(validated.require_reasoning.map(i64::from))
    .bind(efforts_json(validated.required_efforts.as_deref()))
    .bind(validated.min_context_length)
    .bind(&validated.default_effort)
    .bind(validated.sticky_price_tolerance_pct)
    .bind(validated.pool_sort.as_str())
    .bind(validated.sort_2.as_str())
    .bind(validated.sort_3.as_str())
    .bind(validated.provider_selection.as_str())
    .bind(catalog::now_ts())
    .bind(id)
    .execute(&mut *tx)
    .await?;
    catalog::audit(
        &mut tx,
        actor,
        "combo.update",
        "combo",
        id,
        &serde_json::json!({
            "strategy": validated.strategy.as_str(),
            "members": validated.members.len(),
            "enabled": validated.enabled,
        }),
    )
    .await?;
    tx.commit().await?;

    Ok(Some(Combo {
        id: current.id,
        name: current.name,
        strategy: validated.strategy,
        weights: validated.weights,
        preset: validated.preset,
        mix_profile: validated.mix_profile,
        pool: validated.pool,
        min_quality: validated.min_quality,
        max_mix_price_per_m: validated.max_mix_price_per_m,
        require_reasoning: validated.require_reasoning,
        required_efforts: validated.required_efforts,
        min_context_length: validated.min_context_length,
        default_effort: validated.default_effort,
        price_class: validated.price_class,
        members: validated.members,
        enabled: validated.enabled,
        rr_cursor: current.rr_cursor,
        stickiness_enabled: validated.stickiness_enabled,
        stickiness_ttl_seconds: validated.stickiness_ttl_seconds,
        stickiness_key_source: validated.stickiness_key_source,
        sticky_price_tolerance_pct: validated.sticky_price_tolerance_pct,
        pool_sort: validated.pool_sort,
        sort_2: validated.sort_2,
        sort_3: validated.sort_3,
        provider_selection: validated.provider_selection,
    }))
}

/// Deletes a combo (audited as `combo.delete`). Returns whether it existed.
/// Failure mode: [`ComboError`].
pub async fn delete(pool: &SqlitePool, actor: &Actor<'_>, id: &str) -> Result<bool, ComboError> {
    let mut tx = pool.begin().await?;
    let result = sqlx::query("DELETE FROM combo_models WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    if result.rows_affected() > 0 {
        catalog::audit(
            &mut tx,
            actor,
            "combo.delete",
            "combo",
            id,
            &serde_json::json!({}),
        )
        .await?;
    }
    tx.commit().await?;
    Ok(result.rows_affected() > 0)
}

/// Loads a combo by its `combo:<name>` name (without the prefix), whether
/// enabled or not (the caller turns a disabled combo into `404
/// model_not_found`). Failure mode: [`ComboError`] on storage errors or a
/// corrupt row.
pub async fn load_by_name(pool: &SqlitePool, name: &str) -> Result<Option<Combo>, ComboError> {
    let row = sqlx::query_as::<_, ComboRow>(&format!(
        "SELECT {SELECT_COMBO_COLUMNS} FROM combo_models WHERE name = ?"
    ))
    .bind(name)
    .fetch_optional(pool)
    .await?;
    row.map(parse_row).transpose()
}

/// Advances a combo's round-robin cursor and returns its **new** value (the
/// first call returns 1). Called once per request that actually dispatches
/// upstream: refusals before dispatch (budget, context, breaker) do not
/// consume the rotation. Failure mode: [`ComboError::Db`].
pub async fn advance_cursor(pool: &SqlitePool, combo_id: &str) -> Result<i64, ComboError> {
    let cursor: i64 = sqlx::query_scalar(
        "UPDATE combo_models SET rr_cursor = rr_cursor + 1, updated_at = ? \
         WHERE id = ? RETURNING rr_cursor",
    )
    .bind(catalog::now_ts())
    .bind(combo_id)
    .fetch_one(pool)
    .await?;
    Ok(cursor)
}

/// One member of an advertised combo, carrying the row ids access control
/// evaluates plus the credentials the routing candidate would use.
///
/// The credential list matters because a grant may allow a credential rather
/// than a model or offering (D9): the combo is visible when **any** member's
/// model/offering **and one of its credentials** pass, exactly as the request
/// path decides. An empty list means the offering had no credential; the pair
/// is then judged without one.
#[derive(Debug, Clone)]
pub struct ComboMemberRef {
    pub model_id: String,
    pub offering_id: String,
    pub credential_ids: Vec<String>,
}

/// One advertised combo for `GET /v1/models` (review m4 — combos must be
/// discoverable, not a hidden namespace): the `combo:<name>` entry, its pool
/// kind, and its members for access filtering.
#[derive(Debug)]
pub struct ComboV1Entry {
    pub model: catalog::V1Model,
    /// The members the combo would really choose from: the stored members for
    /// a [`Pool::Members`] combo (every one that still exists), the effective
    /// catalog candidates for a [`Pool::All`] one. The route filters these
    /// against the caller's grants.
    pub members: Vec<ComboMemberRef>,
}

/// One member offering as joined for the `GET /v1/models` combo entry: the
/// row ids access control needs plus the effective context, modalities, and
/// reasoning metadata that decide what the combo advertises.
#[derive(Debug, sqlx::FromRow)]
struct ComboMemberRow {
    offering_id: String,
    model_id: String,
    context_override: Option<i64>,
    context_length: Option<i64>,
    modalities_input: Option<String>,
    modalities_output: Option<String>,
    offering_enabled: i64,
    provider_enabled: i64,
    model_enabled: i64,
}

/// One `combo:<name>` entry per enabled combo: the `combo:<name>` id, the
/// name, and the traits of the members listed in [`ComboV1Entry::members`].
///
/// A combo's member list comes from `effective`: the `(model_id,
/// offering_id)` pairs it would really choose from right now, resolved by the
/// caller through the same engine the router and the preview use. `None` falls
/// back to the raw stored members (or the whole routable catalog), which is
/// what a caller without the routing inputs gets.
///
/// A described combo reports the traits every one of *those* members shares,
/// so a constraint such as `min_quality` cannot hide a capability of the one
/// member the combo would actually route to. Failure mode: [`ComboError`].
pub async fn list_v1_entries_with<F>(
    pool: &SqlitePool,
    effective: F,
) -> Result<Vec<ComboV1Entry>, ComboError>
where
    F: for<'a> Fn(
        &'a Combo,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Option<Vec<ComboMemberRef>>> + Send + 'a>,
    >,
{
    let mut entries = Vec::new();
    for combo in list(pool).await? {
        if !combo.enabled {
            continue;
        }
        let resolved = effective(&combo).await;
        // The credential lists belong to the resolved routing candidates; the
        // fallback paths have no routing inputs and judge the pair alone.
        let effective_credentials: HashMap<&str, &[String]> = resolved
            .as_ref()
            .map(|members| {
                members
                    .iter()
                    .map(|member| {
                        (
                            member.offering_id.as_str(),
                            member.credential_ids.as_slice(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let described: Vec<(String, String)> = match &resolved {
            Some(members) => members
                .iter()
                .map(|member| (member.model_id.clone(), member.offering_id.clone()))
                .collect(),
            None if combo.pool == Pool::All => every_routable_offering(pool).await?,
            None => combo
                .members
                .iter()
                .map(|member| (String::new(), member.offering_id.clone()))
                .collect(),
        };
        let mut described_members = Vec::with_capacity(described.len());
        let mut min_context: Option<i64> = None;
        let mut per_member: Vec<(Vec<String>, Vec<String>, Option<catalog::V1Reasoning>)> =
            Vec::new();
        let offering_ids: Vec<String> = described
            .iter()
            .map(|(_, offering_id)| offering_id.clone())
            .collect();
        // D67: the reasoning facts come from each offering's own claims.
        let mut reasoning_by_offering =
            catalog::capabilities::reasoning_for_offerings(pool, &offering_ids).await?;
        for (_, offering_id) in &described {
            let Some(row) = member_row(pool, offering_id).await? else {
                continue;
            };
            described_members.push(ComboMemberRef {
                model_id: row.model_id.clone(),
                offering_id: row.offering_id.clone(),
                credential_ids: effective_credentials
                    .get(row.offering_id.as_str())
                    .map(|ids| ids.to_vec())
                    .unwrap_or_default(),
            });
            let eligible =
                row.offering_enabled == 1 && row.provider_enabled == 1 && row.model_enabled == 1;
            if !eligible {
                continue;
            }
            if let Some(context) = row.context_override.or(row.context_length)
                && combo.pool != Pool::All
            {
                min_context = Some(min_context.map_or(context, |current| current.min(context)));
            }
            per_member.push((
                catalog::types::parse_modalities(row.modalities_input.as_deref())
                    .unwrap_or_default(),
                catalog::types::parse_modalities(row.modalities_output.as_deref())
                    .unwrap_or_default(),
                // The offering's own claim, or none at all. The model row is
                // the OpenRouter sync's view and does not describe this
                // provider (D67).
                reasoning_by_offering.remove(&row.offering_id),
            ));
        }
        let (modalities, reasoning) = common_member_traits(&per_member);
        let model = catalog::V1Model {
            id: format!("{NAMESPACE}{}", combo.name),
            name: combo.name.clone(),
            context_length: min_context,
            max_output_tokens: None,
            modalities,
            price: None,
            reasoning,
            alias_of: None,
        };
        entries.push(ComboV1Entry {
            model,
            members: described_members,
        });
    }
    Ok(entries)
}

/// `(model_id, offering_id)` of every offering that is routable right now —
/// its offering, provider, and model are all enabled and the sync has not
/// marked its route removed — sorted by offering id. A [`Pool::All`] combo
/// draws its candidates from this set, and the route filters it against the
/// caller's grants.
pub async fn every_routable_offering(
    pool: &SqlitePool,
) -> Result<Vec<(String, String)>, ComboError> {
    let rows: Vec<ComboMemberRow> = sqlx::query_as(
        "SELECT o.id AS offering_id, o.model_id, o.context_override, m.context_length, \
                m.modalities_input, m.modalities_output, \
                o.enabled AS offering_enabled, pr.enabled AS provider_enabled, \
                m.enabled AS model_enabled \
         FROM offerings o \
         JOIN models m ON m.id = o.model_id \
         JOIN providers pr ON pr.id = o.provider_id \
         WHERE o.enabled = 1 AND pr.enabled = 1 AND m.enabled = 1 \
           AND o.route_removed_at IS NULL \
         ORDER BY o.id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.model_id, row.offering_id))
        .collect())
}

async fn member_row(
    pool: &SqlitePool,
    offering_id: &str,
) -> Result<Option<ComboMemberRow>, ComboError> {
    Ok(sqlx::query_as(
        "SELECT o.id AS offering_id, o.model_id, o.context_override, m.context_length, \
                m.modalities_input, m.modalities_output, \
                o.enabled AS offering_enabled, pr.enabled AS provider_enabled, \
                m.enabled AS model_enabled \
         FROM offerings o \
         JOIN models m ON m.id = o.model_id \
         JOIN providers pr ON pr.id = o.provider_id \
         WHERE o.id = ?",
    )
    .bind(offering_id)
    .fetch_optional(pool)
    .await?)
}

/// What a combo may advertise about its members: a modality is kept only
/// when every eligible member declares it, and reasoning only when every
/// member reports reasoning support (with the labels all of them accept and
/// the default they share). Empty member lists advertise nothing.
fn common_member_traits(
    per_member: &[(Vec<String>, Vec<String>, Option<catalog::V1Reasoning>)],
) -> (catalog::V1Modalities, Option<catalog::V1Reasoning>) {
    let Some((first_input, first_output, _)) = per_member.first() else {
        return (
            catalog::V1Modalities {
                input: Vec::new(),
                output: Vec::new(),
            },
            None,
        );
    };
    let input: Vec<String> = first_input
        .iter()
        .filter(|modality| {
            per_member
                .iter()
                .all(|(modalities, _, _)| modalities.contains(modality))
        })
        .cloned()
        .collect();
    let output: Vec<String> = first_output
        .iter()
        .filter(|modality| {
            per_member
                .iter()
                .all(|(_, modalities, _)| modalities.contains(modality))
        })
        .cloned()
        .collect();

    let reasoning: Vec<&catalog::V1Reasoning> = per_member
        .iter()
        .filter_map(|(_, _, reasoning)| reasoning.as_ref())
        .collect();
    let reasoning = if reasoning.len() != per_member.len() || reasoning.iter().any(|r| !r.supported)
    {
        None
    } else {
        let Some(first) = reasoning.first().copied() else {
            return (catalog::V1Modalities { input, output }, None);
        };
        let efforts: Vec<String> = first
            .efforts
            .iter()
            .filter(|effort| reasoning.iter().all(|r| r.efforts.contains(effort)))
            .cloned()
            .collect();
        let default_effort = first.default_effort.clone().filter(|effort| {
            reasoning
                .iter()
                .all(|r| r.default_effort.as_ref() == Some(effort))
        });
        Some(catalog::V1Reasoning {
            supported: true,
            efforts,
            default_effort,
        })
    };
    (catalog::V1Modalities { input, output }, reasoning)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{CredentialInput, ModelInput, OfferingInput, ProviderInput};
    use crate::test_support::Role;
    use crate::test_support::TestApp;

    struct Seeded {
        app: TestApp,
        uid: String,
        offering_ids: Vec<String>,
    }

    async fn seeded() -> Seeded {
        let app = TestApp::new().await;
        let uid = app
            .create_user("admin@example.test", Role::Admin, true)
            .await;
        let actor = Actor {
            user_id: &uid,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };
        let provider = catalog::create_provider(
            &app.state.pool,
            &actor,
            &ProviderInput {
                name: "p1".to_string(),
                base_url: "http://127.0.0.1:1".to_string(),
                kind: None,
                enabled: None,
                preset: None,
                connectors: None,
            },
        )
        .await
        .expect("provider");
        catalog::create_credential(
            &app.state.pool,
            &app.state.secrets,
            &actor,
            &provider.id,
            &CredentialInput {
                label: "k".to_string(),
                secret: "sk-test".to_string(),
                headers: None,
                max_concurrency: None,
                balance_usd: None,
                balance_source: None,
                balance_low_threshold: None,
                balance_gate: None,
            },
        )
        .await
        .expect("credential");
        let model = catalog::create_model(
            &app.state.pool,
            &actor,
            &ModelInput {
                canonical_name: "m".to_string(),
                family: None,
                modalities_input: None,
                modalities_output: None,
                context_length: None,
                max_output_tokens: None,
                capabilities: None,
            },
        )
        .await
        .expect("model");
        let mut offering_ids = Vec::new();
        for i in 0..2 {
            let offering = catalog::create_offering(
                &app.state.pool,
                &app.state.secrets,
                &actor,
                &OfferingInput {
                    provider_id: provider.id.clone(),
                    model_id: model.id.clone(),
                    upstream_model_id: format!("up-{i}"),
                    context_override: None,
                    max_output_override: None,
                    enabled: None,
                    headers: None,
                },
            )
            .await
            .expect("offering");
            offering_ids.push(offering.id);
        }
        Seeded {
            app,
            uid,
            offering_ids,
        }
    }

    #[tokio::test]
    async fn every_routable_offering_skips_a_removed_route() {
        let seeded = seeded().await;
        sqlx::query("UPDATE offerings SET route_removed_at = ? WHERE id = ?")
            .bind("2026-12-04T00:00:00.000Z")
            .bind(&seeded.offering_ids[0])
            .execute(&seeded.app.state.pool)
            .await
            .expect("mark the route removed");

        let routable = every_routable_offering(&seeded.app.state.pool)
            .await
            .expect("routable offerings");
        let ids: Vec<&str> = routable
            .iter()
            .map(|(_, offering_id)| offering_id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![seeded.offering_ids[1].as_str()],
            "a route the sync marked removed is not routable"
        );
    }

    fn input<S: AsRef<str>>(name: &str, strategy: &str, members: &[S]) -> ComboInput {
        ComboInput {
            name: name.to_string(),
            strategy: strategy.to_string(),
            weights: None,
            members: members
                .iter()
                .map(|offering_id| MemberInput {
                    offering_id: offering_id.as_ref().to_string(),
                    weight: None,
                })
                .collect(),
            enabled: None,
            pool: None,
            min_quality: None,
            max_mix_price_per_m: None,
            require_reasoning: None,
            required_efforts: None,
            min_context_length: None,
            default_effort: None,
            price_class: None,
            mix_profile: None,
            stickiness: None,
            sort: None,
            sort_2: None,
            sort_3: None,
            provider_selection: None,
        }
    }

    #[tokio::test]
    async fn a_combo_round_trips_with_default_weights_and_members() {
        let s = seeded().await;
        let actor = Actor {
            user_id: &s.uid,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };
        let created = create(
            &s.app.state.pool,
            &actor,
            &input("test", "ordered", &s.offering_ids),
        )
        .await
        .expect("create");
        assert_eq!(created.strategy, Strategy::Ordered);
        assert_eq!(created.preset, Some("balanced"));
        assert_eq!(created.weights, Weights::default());

        let loaded = load_by_name(&s.app.state.pool, "test")
            .await
            .expect("load")
            .expect("combo exists");
        assert_eq!(loaded, created);
        assert_eq!(
            loaded.members,
            s.offering_ids
                .iter()
                .map(|id| ComboMember {
                    offering_id: id.clone(),
                    weight: 1.0,
                })
                .collect::<Vec<_>>()
        );
    }

    /// D69: the price class is the only constraint of a free-only pool, so a
    /// value lost between the request and the row would silently turn the
    /// combo into an unconstrained "everything" pool. Read it back from the
    /// database after both the insert and the update.
    #[tokio::test]
    async fn the_price_class_is_stored_and_kept_on_update() {
        let s = seeded().await;
        let actor = Actor {
            user_id: &s.uid,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };
        let pool = &s.app.state.pool;

        let mut draft = input("free-pool", "weighted", &[] as &[&str]);
        draft.pool = Some("all".to_string());
        draft.price_class = Some("free".to_string());
        let created = create(pool, &actor, &draft).await.expect("create");
        assert_eq!(created.price_class, PriceClass::Free);

        let loaded = load_by_name(pool, "free-pool")
            .await
            .expect("load")
            .expect("combo exists");
        assert_eq!(loaded, created);
        assert_eq!(
            loaded.price_class,
            PriceClass::Free,
            "inserted, not default"
        );

        let mut paid = draft;
        paid.price_class = Some("paid".to_string());
        let updated = update(pool, &actor, &loaded.id, &paid)
            .await
            .expect("update")
            .expect("combo exists");
        assert_eq!(updated.price_class, PriceClass::Paid);

        let reloaded = load_by_name(pool, "free-pool")
            .await
            .expect("load")
            .expect("combo exists");
        assert_eq!(reloaded.price_class, PriceClass::Paid, "updated in the row");
    }

    #[tokio::test]
    async fn weights_accept_presets_and_partial_overrides() {
        let s = seeded().await;
        let actor = Actor {
            user_id: &s.uid,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };
        let mut preset_input = input("cheap", "weighted", &s.offering_ids[..1]);
        preset_input.weights = Some(serde_json::json!({"preset": "cheapest"}));
        let cheap = create(&s.app.state.pool, &actor, &preset_input)
            .await
            .expect("create");
        assert_eq!(cheap.preset, Some("cheapest"));
        assert_eq!(cheap.weights.price, 1.0);

        let mut partial_input = input("custom", "weighted", &s.offering_ids[..1]);
        partial_input.weights = Some(serde_json::json!({"price": 0.9}));
        partial_input.members[0].weight = Some(2.5);
        let custom = create(&s.app.state.pool, &actor, &partial_input)
            .await
            .expect("create");
        assert_eq!(custom.preset, None);
        assert_eq!(custom.weights.price, 0.9);
        assert_eq!(custom.weights.speed, 0.30, "missing keys keep defaults");
        assert_eq!(custom.members[0].weight, 2.5);
    }

    #[tokio::test]
    async fn mix_profile_is_validated_and_canonicalised_in_weights_json() {
        let s = seeded().await;
        let actor = Actor {
            user_id: &s.uid,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };
        let pool = &s.app.state.pool;

        // A name resolves and is stored as the canonical profile id.
        let mut by_name = input("mix-by-name", "weighted", &s.offering_ids[..1]);
        by_name.weights = Some(serde_json::json!({"preset": "cheapest", "mix_profile": "chat"}));
        let created = create(pool, &actor, &by_name).await.expect("create");
        assert_eq!(created.mix_profile.as_deref(), Some("mix-chat"));
        assert_eq!(created.preset, Some("cheapest"));
        let loaded = load_by_name(pool, "mix-by-name")
            .await
            .expect("load")
            .expect("exists");
        assert_eq!(loaded.mix_profile.as_deref(), Some("mix-chat"));

        // An id resolves too.
        let mut by_id = input("mix-by-id", "ordered", &s.offering_ids[..1]);
        by_id.weights = Some(serde_json::json!({"mix_profile": "mix-long-context"}));
        let created = create(pool, &actor, &by_id).await.expect("create");
        assert_eq!(created.mix_profile.as_deref(), Some("mix-long-context"));
        assert_eq!(created.preset, None, "an explicit object names no preset");

        // A null/absent selector means "use the global default".
        let plain = create(
            pool,
            &actor,
            &input("mix-none", "ordered", &s.offering_ids[..1]),
        )
        .await
        .expect("create");
        assert!(plain.mix_profile.is_none());

        // Unknown and non-string selectors are 400-worthy.
        let mut unknown = input("mix-unknown", "ordered", &s.offering_ids[..1]);
        unknown.weights = Some(serde_json::json!({"mix_profile": "nope"}));
        let err = create(pool, &actor, &unknown)
            .await
            .expect_err("unknown profile");
        assert!(err.to_string().contains("does not exist"), "{err}");

        let mut bad_type = input("mix-type", "ordered", &s.offering_ids[..1]);
        bad_type.weights = Some(serde_json::json!({"mix_profile": 7}));
        let err = create(pool, &actor, &bad_type)
            .await
            .expect_err("non-string selector");
        assert!(
            err.to_string().contains("must be a non-empty string"),
            "{err}"
        );

        // Update validates it too.
        let mut update_input = input("mix-by-name", "ordered", &s.offering_ids[..1]);
        update_input.weights = Some(serde_json::json!({"mix_profile": "nope"}));
        let err = update(pool, &actor, &loaded.id, &update_input)
            .await
            .expect_err("unknown on update");
        assert!(err.to_string().contains("does not exist"), "{err}");
    }

    #[tokio::test]
    async fn invalid_combos_are_rejected_by_reason() {
        let s = seeded().await;
        let actor = Actor {
            user_id: &s.uid,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };
        let pool = &s.app.state.pool;

        let err = create(pool, &actor, &input("x", "zoo", &s.offering_ids[..1]))
            .await
            .expect_err("strategy");
        assert!(err.to_string().contains("round_robin"), "{err}");

        let err = create(pool, &actor, &input("x", "ordered", &[] as &[&str]))
            .await
            .expect_err("members");
        assert!(err.to_string().contains("members"), "{err}");

        let err = create(
            pool,
            &actor,
            &input("x", "ordered", &[&s.offering_ids[0], &s.offering_ids[0]]),
        )
        .await
        .expect_err("duplicates");
        assert!(err.to_string().contains("twice"), "{err}");

        let err = create(pool, &actor, &input("x", "ordered", &["missing-offering"]))
            .await
            .expect_err("offering");
        assert!(err.to_string().contains("does not exist"), "{err}");

        let mut bad_weight = input("x", "weighted", &s.offering_ids[..1]);
        bad_weight.members[0].weight = Some(-1.0);
        let err = create(pool, &actor, &bad_weight).await.expect_err("weight");
        assert!(err.to_string().contains("weight"), "{err}");

        let mut bad_name = input("bad:name", "ordered", &s.offering_ids[..1]);
        bad_name.name = "bad:name".to_string();
        let err = create(pool, &actor, &bad_name).await.expect_err("name");
        assert!(err.to_string().contains("namespace separator"), "{err}");

        create(
            pool,
            &actor,
            &input("taken", "ordered", &s.offering_ids[..1]),
        )
        .await
        .expect("first");
        let err = create(
            pool,
            &actor,
            &input("taken", "ordered", &s.offering_ids[..1]),
        )
        .await
        .expect_err("name taken");
        assert!(err.to_string().contains("already in use"), "{err}");
    }

    #[tokio::test]
    async fn the_round_robin_cursor_persists_across_requests() {
        let s = seeded().await;
        let actor = Actor {
            user_id: &s.uid,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };
        let combo = create(
            &s.app.state.pool,
            &actor,
            &input("rr", "round_robin", &s.offering_ids),
        )
        .await
        .expect("create");
        assert_eq!(combo.rr_cursor, 0);

        assert_eq!(
            advance_cursor(&s.app.state.pool, &combo.id)
                .await
                .expect("1"),
            1
        );
        assert_eq!(
            advance_cursor(&s.app.state.pool, &combo.id)
                .await
                .expect("2"),
            2
        );
        let reloaded = load_by_name(&s.app.state.pool, "rr")
            .await
            .expect("load")
            .expect("combo");
        assert_eq!(reloaded.rr_cursor, 2, "persisted in the row");
    }

    #[tokio::test]
    async fn unknown_names_load_none() {
        let s = seeded().await;
        assert!(
            load_by_name(&s.app.state.pool, "nope")
                .await
                .expect("load")
                .is_none(),
            "unknown combos are not found"
        );
    }

    // -----------------------------------------------------------------------
    // D35: catalog-pool constraints, preview engine, stickiness
    // -----------------------------------------------------------------------

    fn mix_at(per_m: f64) -> crate::mix::MixPrice {
        let profile = crate::mix::builtin_profile(crate::mix::CHAT).expect("built-in chat profile");
        crate::mix::mix_price_from(
            crate::mix::ComponentPrices {
                input_per_m: Some(per_m),
                output_per_m: Some(per_m),
                ..crate::mix::ComponentPrices::default()
            },
            &profile,
        )
        .expect("computable mix")
    }

    fn pool_item(id: &str, quality: f64, per_m: Option<f64>) -> PoolItem {
        let mut signal = routing::CandidateSignal::neutral(id);
        signal.quality = Some(quality);
        signal.price_per_m_usd = per_m;
        PoolItem {
            offering_id: id.to_string(),
            model: id.to_string(),
            provider: "p".to_string(),
            quality: routing::QualityScore {
                score: quality,
                source: routing::QualitySource::Override,
                imputed: false,
            },
            mix_price: per_m.map(mix_at),
            is_free: per_m.map(|value| value == 0.0),
            signal,
            reasoning: None,
            context_length: None,
            route_removed: false,
        }
    }

    fn pool_ids(outcome: &PoolOutcome) -> Vec<&str> {
        outcome
            .ordered
            .iter()
            .map(|scored| scored.item.offering_id.as_str())
            .collect()
    }

    #[test]
    fn pool_constraints_are_inclusive_at_both_boundaries() {
        let items = vec![
            pool_item("at", 0.5, Some(1.0)),
            pool_item("below", 0.499, Some(1.0001)),
        ];
        let outcome = resolve_pool(
            items,
            &PoolConstraints {
                min_quality: Some(0.5),
                max_mix_price_per_m: Some(1.0),
                require_reasoning: None,
                required_efforts: None,
                min_context_length: None,
                price_class: PriceClass::Any,
            },
            &Weights::default(),
            None,
        );
        assert_eq!(pool_ids(&outcome), ["at"], ">= quality and <= price");
        assert_eq!(outcome.excluded.len(), 1);
        assert_eq!(outcome.excluded[0].reason, PoolReason::BelowMinQuality);
    }

    /// A pool item that states reasoning support and a context window (D66).
    fn capable_item(
        id: &str,
        reasoning: Option<catalog::V1Reasoning>,
        context_length: Option<i64>,
    ) -> PoolItem {
        let mut item = pool_item(id, 0.6, Some(1.0));
        item.reasoning = reasoning;
        item.context_length = context_length;
        item
    }

    fn reasoning_with(efforts: &[&str]) -> Option<catalog::V1Reasoning> {
        Some(catalog::V1Reasoning {
            supported: true,
            efforts: efforts.iter().map(|label| (*label).to_string()).collect(),
            default_effort: None,
        })
    }

    #[test]
    fn require_reasoning_keeps_only_models_that_report_it() {
        let items = || {
            vec![
                capable_item("reasons", reasoning_with(&["off", "high"]), Some(128_000)),
                capable_item("silent", None, Some(128_000)),
                capable_item(
                    "opts_out",
                    Some(catalog::V1Reasoning {
                        supported: false,
                        efforts: Vec::new(),
                        default_effort: None,
                    }),
                    Some(128_000),
                ),
            ]
        };
        // NULL means the filter is off: nobody is excluded.
        let off = resolve_pool(
            items(),
            &PoolConstraints::default(),
            &Weights::default(),
            None,
        );
        assert_eq!(off.ordered.len(), 3);
        assert!(off.excluded.is_empty());

        let on = resolve_pool(
            items(),
            &PoolConstraints {
                require_reasoning: Some(true),
                ..PoolConstraints::default()
            },
            &Weights::default(),
            None,
        );
        assert_eq!(pool_ids(&on), ["reasons"]);
        assert!(
            on.excluded
                .iter()
                .all(|excluded| excluded.reason == PoolReason::NoReasoning)
        );

        // Explicitly false is the same as off.
        let explicitly_off = resolve_pool(
            items(),
            &PoolConstraints {
                require_reasoning: Some(false),
                ..PoolConstraints::default()
            },
            &Weights::default(),
            None,
        );
        assert_eq!(explicitly_off.ordered.len(), 3);
    }

    #[test]
    fn required_efforts_needs_every_label_and_never_guesses() {
        let items = || {
            vec![
                capable_item("ladder", reasoning_with(&["low", "medium", "high"]), None),
                capable_item("minimal_only", reasoning_with(&["minimal"]), None),
                capable_item("unstated", None, None),
            ]
        };
        let wants_high = resolve_pool(
            items(),
            &PoolConstraints {
                required_efforts: Some(vec!["high".to_string()]),
                ..PoolConstraints::default()
            },
            &Weights::default(),
            None,
        );
        assert_eq!(pool_ids(&wants_high), ["ladder"]);
        assert_eq!(
            wants_high.excluded.len(),
            2,
            "a model that states no labels does not qualify"
        );
        assert!(
            wants_high
                .excluded
                .iter()
                .all(|excluded| excluded.reason == PoolReason::EffortUnsupported)
        );

        // Every requested label must be accepted.
        let wants_two = resolve_pool(
            items(),
            &PoolConstraints {
                required_efforts: Some(vec!["low".to_string(), "high".to_string()]),
                ..PoolConstraints::default()
            },
            &Weights::default(),
            None,
        );
        assert_eq!(pool_ids(&wants_two), ["ladder"]);
    }

    #[test]
    fn min_context_length_drops_small_and_unknown_windows() {
        let items = || {
            vec![
                capable_item("large", None, Some(200_000)),
                capable_item("small", None, Some(8_000)),
                capable_item("unknown", None, None),
            ]
        };
        let off = resolve_pool(
            items(),
            &PoolConstraints::default(),
            &Weights::default(),
            None,
        );
        assert_eq!(off.ordered.len(), 3, "NULL means the filter is off");

        let on = resolve_pool(
            items(),
            &PoolConstraints {
                min_context_length: Some(128_000),
                ..PoolConstraints::default()
            },
            &Weights::default(),
            None,
        );
        assert_eq!(pool_ids(&on), ["large"]);
        assert!(
            on.excluded
                .iter()
                .all(|excluded| excluded.reason == PoolReason::ContextTooSmall)
        );
    }

    #[test]
    fn the_filters_compose_and_each_has_its_own_reason() {
        let outcome = resolve_pool(
            vec![
                capable_item("passes", reasoning_with(&["high"]), Some(200_000)),
                capable_item("too_small", reasoning_with(&["high"]), Some(4_000)),
                capable_item("no_reasoning", None, Some(200_000)),
            ],
            &PoolConstraints {
                require_reasoning: Some(true),
                required_efforts: Some(vec!["high".to_string()]),
                min_context_length: Some(128_000),
                ..PoolConstraints::default()
            },
            &Weights::default(),
            None,
        );
        assert_eq!(pool_ids(&outcome), ["passes"]);
        let reasons: Vec<PoolReason> = outcome
            .excluded
            .iter()
            .map(|excluded| excluded.reason)
            .collect();
        assert_eq!(
            reasons,
            [PoolReason::ContextTooSmall, PoolReason::NoReasoning]
        );
    }

    #[test]
    fn an_unknown_mix_price_is_excluded_only_when_a_price_cap_is_set() {
        let capped = resolve_pool(
            vec![
                pool_item("priced", 0.6, Some(1.0)),
                pool_item("unpriced", 0.6, None),
            ],
            &PoolConstraints {
                min_quality: None,
                max_mix_price_per_m: Some(2.0),
                require_reasoning: None,
                required_efforts: None,
                min_context_length: None,
                price_class: PriceClass::Any,
            },
            &Weights::default(),
            None,
        );
        assert_eq!(pool_ids(&capped), ["priced"]);
        assert_eq!(capped.excluded[0].reason, PoolReason::Unpriced);

        let uncapped = resolve_pool(
            vec![
                pool_item("priced", 0.6, Some(1.0)),
                pool_item("unpriced", 0.6, None),
            ],
            &PoolConstraints {
                min_quality: Some(0.5),
                max_mix_price_per_m: None,
                require_reasoning: None,
                required_efforts: None,
                min_context_length: None,
                price_class: PriceClass::Any,
            },
            &Weights::default(),
            None,
        );
        assert_eq!(uncapped.ordered.len(), 2, "no cap, unpriced is allowed");
    }

    #[test]
    fn a_free_pool_keeps_known_zero_prices_and_drops_paid_and_unpriced() {
        let outcome = resolve_pool(
            vec![
                pool_item("free", 0.6, Some(0.0)),
                pool_item("paid", 0.6, Some(1.0)),
                pool_item("unpriced", 0.6, None),
            ],
            &PoolConstraints {
                price_class: PriceClass::Free,
                ..PoolConstraints::default()
            },
            &Weights::default(),
            None,
        );
        assert_eq!(pool_ids(&outcome), ["free"]);
        let reasons: Vec<PoolReason> = outcome.excluded.iter().map(|item| item.reason).collect();
        assert_eq!(reasons, [PoolReason::NotFree, PoolReason::Unpriced]);
        assert_eq!(outcome.excluded[0].reason.as_str(), "not_free");
        assert!(!outcome.excluded[0].detail.is_empty());
    }

    #[test]
    fn a_paid_pool_keeps_known_non_zero_prices_and_drops_free_and_unpriced() {
        let outcome = resolve_pool(
            vec![
                pool_item("free", 0.6, Some(0.0)),
                pool_item("paid", 0.6, Some(1.0)),
                pool_item("unpriced", 0.6, None),
            ],
            &PoolConstraints {
                price_class: PriceClass::Paid,
                ..PoolConstraints::default()
            },
            &Weights::default(),
            None,
        );
        assert_eq!(pool_ids(&outcome), ["paid"]);
        let reasons: Vec<PoolReason> = outcome.excluded.iter().map(|item| item.reason).collect();
        assert_eq!(reasons, [PoolReason::NotPaid, PoolReason::Unpriced]);
        assert_eq!(outcome.excluded[0].reason.as_str(), "not_paid");
    }

    #[test]
    fn a_price_class_and_a_price_cap_apply_together() {
        let outcome = resolve_pool(
            vec![
                pool_item("free", 0.6, Some(0.0)),
                pool_item("cheap", 0.6, Some(1.0)),
                pool_item("dear", 0.6, Some(9.0)),
            ],
            &PoolConstraints {
                max_mix_price_per_m: Some(2.0),
                price_class: PriceClass::Paid,
                ..PoolConstraints::default()
            },
            &Weights::default(),
            None,
        );
        assert_eq!(pool_ids(&outcome), ["cheap"]);
        let reasons: Vec<PoolReason> = outcome.excluded.iter().map(|item| item.reason).collect();
        assert_eq!(reasons, [PoolReason::NotPaid, PoolReason::AboveMaxPrice]);
    }

    #[test]
    fn the_default_quality_of_half_passes_a_half_minimum() {
        let mut item = pool_item("default", 0.5, Some(1.0));
        item.quality = routing::QualityScore {
            score: 0.5,
            source: routing::QualitySource::ModelDefault,
            imputed: true,
        };
        item.signal.quality = None;
        let outcome = resolve_pool(
            vec![item],
            &PoolConstraints {
                min_quality: Some(0.5),
                max_mix_price_per_m: None,
                require_reasoning: None,
                required_efforts: None,
                min_context_length: None,
                price_class: PriceClass::Any,
            },
            &Weights::default(),
            None,
        );
        assert_eq!(pool_ids(&outcome), ["default"]);
        assert_eq!(outcome.ordered[0].score.quality, 0.5);
        assert!(outcome.ordered[0].score.imputed.contains(&"quality"));
    }

    #[test]
    fn a_weight_change_reorders_the_catalog_pool() {
        let items = || {
            vec![
                pool_item("cheap", 0.4, Some(1.0)),
                pool_item("great", 0.9, Some(4.0)),
            ]
        };
        let (_, cheapest) = Weights::preset("cheapest").expect("preset");
        let (_, best) = Weights::preset("best").expect("preset");
        let constraints = PoolConstraints::default();
        assert_eq!(
            pool_ids(&resolve_pool(items(), &constraints, &cheapest, None)),
            ["cheap", "great"]
        );
        assert_eq!(
            pool_ids(&resolve_pool(items(), &constraints, &best, None)),
            ["great", "cheap"]
        );
    }

    #[test]
    fn pool_resolution_is_deterministic_across_input_permutations() {
        let constraints = PoolConstraints {
            min_quality: Some(0.3),
            max_mix_price_per_m: Some(5.0),
            require_reasoning: None,
            required_efforts: None,
            min_context_length: None,
            price_class: PriceClass::Any,
        };
        let build = |reverse: bool| {
            let mut items = vec![
                pool_item("a", 0.5, Some(1.0)),
                pool_item("b", 0.9, Some(4.0)),
                pool_item("c", 0.7, Some(2.0)),
            ];
            if reverse {
                items.reverse();
            }
            items
        };
        let first = resolve_pool(build(false), &constraints, &Weights::default(), None);
        let second = resolve_pool(build(true), &constraints, &Weights::default(), None);
        assert_eq!(pool_ids(&first), pool_ids(&second));
    }

    #[test]
    fn pool_exclusions_carry_their_one_line_reason() {
        let mut disabled = pool_item("disabled", 0.9, Some(1.0));
        disabled.signal.enabled = false;
        let mut denied = pool_item("denied", 0.9, Some(1.0));
        denied.signal.granted = false;
        let mut cooled = pool_item("cooled", 0.9, Some(1.0));
        cooled.signal.credential_cooled = true;
        let mut breaker = pool_item("breaker", 0.9, Some(1.0));
        breaker.signal.breaker_open = true;
        let outcome = resolve_pool(
            vec![disabled, denied, cooled, breaker],
            &PoolConstraints::default(),
            &Weights::default(),
            None,
        );
        let reasons: Vec<&str> = outcome
            .excluded
            .iter()
            .map(|excluded| excluded.reason.as_str())
            .collect();
        assert_eq!(
            reasons,
            ["disabled", "no_access", "cooldown", "breaker_open"]
        );
        for excluded in &outcome.excluded {
            assert!(!excluded.detail.is_empty());
        }
    }

    #[tokio::test]
    async fn catalog_pool_validation_names_the_offending_rule() {
        let s = seeded().await;
        let actor = Actor {
            user_id: &s.uid,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };
        let pool = &s.app.state.pool;

        let mut unconstrained = input("all-empty", "weighted", &[] as &[&str]);
        unconstrained.pool = Some("all".to_string());
        let err = create(pool, &actor, &unconstrained)
            .await
            .expect_err("no constraint");
        assert!(err.to_string().contains("at least one constraint"), "{err}");

        // The price class is a constraint in its own right: a free-only pool
        // needs no quality floor or price cap.
        let mut free_only = input("all-free", "weighted", &[] as &[&str]);
        free_only.pool = Some("all".to_string());
        free_only.price_class = Some("free".to_string());
        let created = create(pool, &actor, &free_only)
            .await
            .expect("price class alone is a constraint");
        assert_eq!(created.price_class, PriceClass::Free);
        assert_eq!(ComboView::from(&created).price_class, "free");

        // An explicit member list chooses offerings by id, so a class there is
        // a contradiction rather than a filter.
        let mut members_class = input("members-free", "weighted", &s.offering_ids[..1]);
        members_class.price_class = Some("free".to_string());
        let err = create(pool, &actor, &members_class)
            .await
            .expect_err("class on a member list");
        assert!(
            err.to_string().contains("only supported for pool = all"),
            "{err}"
        );

        let mut unknown_class = input("bad-class", "weighted", &[] as &[&str]);
        unknown_class.pool = Some("all".to_string());
        unknown_class.price_class = Some("cheap".to_string());
        let err = create(pool, &actor, &unknown_class)
            .await
            .expect_err("unknown class");
        assert!(err.to_string().contains("unknown price_class"), "{err}");

        let mut ordered = input("all-ordered", "ordered", &[] as &[&str]);
        ordered.pool = Some("all".to_string());
        ordered.min_quality = Some(0.5);
        let err = create(pool, &actor, &ordered)
            .await
            .expect_err("ordered pool");
        assert!(err.to_string().contains("weighted strategy"), "{err}");

        let mut bad_ttl = input("bad-ttl", "weighted", &s.offering_ids[..1]);
        bad_ttl.stickiness = Some(StickinessInput {
            enabled: Some(true),
            ttl_seconds: Some(30),
            key_source: None,
            price_tolerance_pct: None,
        });
        let err = create(pool, &actor, &bad_ttl).await.expect_err("bad ttl");
        assert!(err.to_string().contains("ttl_seconds"), "{err}");

        let mut bad_profile = input("bad-profile", "weighted", &s.offering_ids[..1]);
        bad_profile.mix_profile = Some("nope".to_string());
        let err = create(pool, &actor, &bad_profile)
            .await
            .expect_err("bad profile");
        assert!(err.to_string().contains("does not exist"), "{err}");

        let mut good = input("all-good", "weighted", &[] as &[&str]);
        good.pool = Some("all".to_string());
        good.max_mix_price_per_m = Some(2.5);
        good.stickiness = Some(StickinessInput {
            enabled: Some(true),
            ttl_seconds: Some(600),
            key_source: Some("header".to_string()),
            price_tolerance_pct: None,
        });
        let created = create(pool, &actor, &good).await.expect("valid pool");
        assert_eq!(created.pool, Pool::All);
        assert_eq!(created.max_mix_price_per_m, Some(2.5));
        assert!(created.stickiness_enabled);
        assert_eq!(created.stickiness_ttl_seconds, 600);
        assert_eq!(created.stickiness_key_source, KeySource::Header);
    }

    #[test]
    fn session_keys_use_the_header_then_the_documented_hash() {
        let header = session_key(
            KeySource::Auto,
            Some(" sess-1 "),
            "u1",
            Some("s"),
            Some("hi"),
        );
        assert_eq!(header.as_deref(), Some("sess-1"));

        let hashed = session_key(KeySource::Auto, None, "u1", Some("system"), Some("hello"))
            .expect("auto key");
        assert_eq!(hashed.len(), 64);
        assert_eq!(
            session_key(
                KeySource::Auto,
                Some("   "),
                "u1",
                Some("system"),
                Some("hello")
            ),
            Some(hashed.clone()),
            "an empty header falls back to the hash"
        );
        assert_ne!(
            session_key(KeySource::Auto, None, "u1", Some("system"), Some("bye")),
            Some(hashed.clone()),
            "a different opening is a different session"
        );
        assert_ne!(
            session_key(KeySource::Auto, None, "u2", Some("system"), Some("hello")),
            Some(hashed),
            "a different caller is a different session"
        );
        assert_eq!(
            session_key(KeySource::Header, None, "u1", Some("s"), Some("h")),
            None,
            "header mode requires X-Session-Id"
        );
    }

    #[tokio::test]
    async fn pins_round_trip_expire_prune_and_cap() {
        let s = seeded().await;
        let actor = Actor {
            user_id: &s.uid,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };
        let pool = &s.app.state.pool;
        let combo = create(
            pool,
            &actor,
            &input("sticky", "ordered", &s.offering_ids[..1]),
        )
        .await
        .expect("combo");
        let now = "2026-11-16T12:00:00.000Z";

        let pin = upsert_pin(pool, &combo.id, "sess", &s.offering_ids[0], 1800, now)
            .await
            .expect("pin");
        assert_eq!(pin.offering_id, s.offering_ids[0]);
        assert_eq!(
            load_pin(pool, &combo.id, "sess", now)
                .await
                .expect("load")
                .expect("pin")
                .offering_id,
            s.offering_ids[0]
        );
        assert!(
            load_pin(pool, &combo.id, "other", now)
                .await
                .expect("load")
                .is_none(),
            "different sessions do not share a pin"
        );
        assert!(
            load_pin(pool, &combo.id, "sess", "2026-11-16T12:31:00.000Z")
                .await
                .expect("expired")
                .is_none(),
            "an expired pin is not used"
        );

        // Pruning removes expired rows across combos.
        sqlx::query(
            "INSERT INTO combo_sticky_choices \
               (combo_id, session_key, offering_id, chosen_at, expires_at) \
             VALUES (?, 'old', ?, '2020-01-01T00:00:00.000Z', '2020-01-01T00:01:00.000Z')",
        )
        .bind(&combo.id)
        .bind(&s.offering_ids[0])
        .execute(pool)
        .await
        .expect("old pin");
        let pruned = prune_expired_pins(pool, now).await.expect("prune");
        assert!(pruned >= 1);

        // The cap keeps the newest MAX_STICKY_PER_COMBO rows.
        sqlx::query(
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < ?) \
             INSERT INTO combo_sticky_choices \
               (combo_id, session_key, offering_id, chosen_at, expires_at) \
             SELECT ?, 'bulk-' || n, ?, ?, '2099-01-01T00:00:00.000Z' FROM seq",
        )
        .bind(MAX_STICKY_PER_COMBO + 5)
        .bind(&combo.id)
        .bind(&s.offering_ids[0])
        .bind(now)
        .execute(pool)
        .await
        .expect("bulk pins");
        let removed = cap_combo_pins(pool, &combo.id).await.expect("cap");
        assert_eq!(removed, 6, "the pre-existing pin plus the bulk rows");
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM combo_sticky_choices WHERE combo_id = ?")
                .bind(&combo.id)
                .fetch_one(pool)
                .await
                .expect("count");
        assert_eq!(count, MAX_STICKY_PER_COMBO);
    }

    // -----------------------------------------------------------------------
    // D71: pool sort axis and provider selection
    // -----------------------------------------------------------------------

    fn routed_item(model: &str, id: &str, per_m: f64, tps: f64) -> PoolItem {
        let mut item = pool_item(id, 0.5, Some(per_m));
        item.model = model.to_string();
        item.provider = format!("p-{id}");
        item.signal.tokens_per_sec = Some(tps);
        item
    }

    /// The default chain used by most tests: price, then quality, then
    /// reliability (the same shape a combo without explicit axes gets).
    fn ordering(sort: PoolSort, provider_selection: ProviderSelection) -> Option<PoolOrdering> {
        Some(PoolOrdering {
            sort,
            sort_2: PoolSort::Quality,
            sort_3: PoolSort::Reliability,
            provider_selection,
        })
    }

    #[test]
    fn the_pool_sort_axis_orders_models_by_price_or_quality() {
        let items = || {
            vec![
                pool_item("cheap-low-quality", 0.2, Some(1.0)),
                pool_item("pricey-high-quality", 0.9, Some(4.0)),
            ]
        };
        let constraints = PoolConstraints::default();
        let by_price = resolve_pool(
            items(),
            &constraints,
            &Weights::default(),
            ordering(PoolSort::Price, ProviderSelection::MixPrice),
        );
        assert_eq!(
            pool_ids(&by_price),
            ["cheap-low-quality", "pricey-high-quality"]
        );
        let by_quality = resolve_pool(
            items(),
            &constraints,
            &Weights::default(),
            ordering(PoolSort::Quality, ProviderSelection::MixPrice),
        );
        assert_eq!(
            pool_ids(&by_quality),
            ["pricey-high-quality", "cheap-low-quality"]
        );
    }

    #[test]
    fn a_tied_price_breaks_on_quality_then_reliability() {
        // Three models at the same blended price: quality decides first, then
        // reliability.
        let items = || {
            let mut low = pool_item("low-quality", 0.3, Some(2.0));
            low.signal.failure_rate = Some(0.02);
            let mut better = pool_item("better-quality", 0.8, Some(2.0));
            better.signal.failure_rate = Some(0.40);
            let mut equal_quality_steadier = pool_item("same-quality-steadier", 0.8, Some(2.0));
            equal_quality_steadier.signal.failure_rate = Some(0.01);
            vec![low, better, equal_quality_steadier]
        };
        let outcome = resolve_pool(
            items(),
            &PoolConstraints::default(),
            &Weights::default(),
            ordering(PoolSort::Price, ProviderSelection::MixPrice),
        );
        assert_eq!(
            pool_ids(&outcome),
            ["same-quality-steadier", "better-quality", "low-quality"],
            "price ties fall back to quality, then to reliability"
        );
    }

    #[test]
    fn the_sort_chain_is_configurable_in_order() {
        let items = || {
            let mut fast = pool_item("fast", 0.5, Some(3.0));
            fast.signal.tokens_per_sec = Some(200.0);
            let mut slow_steady = pool_item("slow-steady", 0.5, Some(3.0));
            slow_steady.signal.tokens_per_sec = Some(10.0);
            vec![fast, slow_steady]
        };
        // Price ties; the second axis decides, and the third only if needed.
        let speed_second = Some(PoolOrdering {
            sort: PoolSort::Price,
            sort_2: PoolSort::Speed,
            sort_3: PoolSort::Quality,
            provider_selection: ProviderSelection::MixPrice,
        });
        let outcome = resolve_pool(
            items(),
            &PoolConstraints::default(),
            &Weights::default(),
            speed_second,
        );
        assert_eq!(pool_ids(&outcome), ["fast", "slow-steady"]);

        let quality_second = Some(PoolOrdering {
            sort: PoolSort::Price,
            sort_2: PoolSort::Quality,
            sort_3: PoolSort::Speed,
            provider_selection: ProviderSelection::MixPrice,
        });
        let outcome = resolve_pool(
            items(),
            &PoolConstraints::default(),
            &Weights::default(),
            quality_second,
        );
        // Quality is equal, so the third axis (speed) breaks the tie.
        assert_eq!(pool_ids(&outcome), ["fast", "slow-steady"]);
    }

    #[test]
    fn reordering_rewrites_the_embedded_explanation_ranks() {
        let items = || {
            vec![
                pool_item("cheap-low-quality", 0.2, Some(1.0)),
                pool_item("pricey-high-quality", 0.9, Some(4.0)),
            ]
        };
        // Quality-only weights rank the high-quality model first, so the
        // cheap model's explanation embeds `#2 of 2`.
        let quality_only = Weights {
            price: 0.0,
            speed: 0.0,
            quality: 1.0,
            reliability: 0.0,
        };
        let weighted = resolve_pool(items(), &PoolConstraints::default(), &quality_only, None);
        assert_eq!(
            pool_ids(&weighted),
            ["pricey-high-quality", "cheap-low-quality"]
        );
        assert!(
            weighted.ordered[1].explanation.contains("#2 of 2"),
            "{}",
            weighted.ordered[1].explanation
        );

        // The D71 price ordering puts the cheap model first; the embedded
        // ranks must follow the shown positions.
        let by_price = resolve_pool(
            items(),
            &PoolConstraints::default(),
            &quality_only,
            ordering(PoolSort::Price, ProviderSelection::MixPrice),
        );
        assert_eq!(
            pool_ids(&by_price),
            ["cheap-low-quality", "pricey-high-quality"]
        );
        assert!(
            by_price.ordered[0].explanation.contains("#1 of 2"),
            "first row must read #1 of 2: {}",
            by_price.ordered[0].explanation
        );
        assert!(
            by_price.ordered[1].explanation.contains("#2 of 2"),
            "second row must read #2 of 2: {}",
            by_price.ordered[1].explanation
        );
    }

    #[test]
    fn rewriting_a_foreign_explanation_leaves_it_unchanged() {
        assert_eq!(rewrite_explanation_rank("no rank here", 1), "no rank here");
        assert_eq!(
            rewrite_explanation_rank("#nope of 2: text", 1),
            "#nope of 2: text"
        );
        assert_eq!(rewrite_explanation_rank("scored #2:", 1), "scored #2:");
    }

    #[test]
    fn provider_selection_orders_the_providers_of_one_model() {
        let items = || {
            vec![
                routed_item("m", "cheap-slow", 1.0, 10.0),
                routed_item("m", "pricey-fast", 2.0, 100.0),
            ]
        };
        let constraints = PoolConstraints::default();
        let by_price = resolve_pool(
            items(),
            &constraints,
            &Weights::default(),
            ordering(PoolSort::Price, ProviderSelection::MixPrice),
        );
        assert_eq!(pool_ids(&by_price), ["cheap-slow", "pricey-fast"]);

        let by_speed = resolve_pool(
            items(),
            &constraints,
            &Weights::default(),
            ordering(PoolSort::Price, ProviderSelection::Speed),
        );
        assert_eq!(pool_ids(&by_speed), ["pricey-fast", "cheap-slow"]);
    }

    #[test]
    fn a_missing_pool_ordering_keeps_the_weighted_order() {
        let items = || {
            vec![
                routed_item("m", "cheap-slow", 1.0, 10.0),
                routed_item("m", "pricey-fast", 2.0, 100.0),
            ]
        };
        let speed_only = Weights {
            price: 0.0,
            speed: 1.0,
            quality: 0.0,
            reliability: 0.0,
        };
        let weighted = resolve_pool(items(), &PoolConstraints::default(), &speed_only, None);
        assert_eq!(
            pool_ids(&weighted),
            ["pricey-fast", "cheap-slow"],
            "no ordering: the weighted (speed) order stands"
        );
        // With an explicit ordering the cheapest provider wins instead.
        let ordered = resolve_pool(
            items(),
            &PoolConstraints::default(),
            &speed_only,
            ordering(PoolSort::Price, ProviderSelection::MixPrice),
        );
        assert_eq!(pool_ids(&ordered), ["cheap-slow", "pricey-fast"]);
    }

    #[tokio::test]
    async fn the_ordering_knobs_round_trip_and_reject_unknown_values() {
        let s = seeded().await;
        let actor = Actor {
            user_id: &s.uid,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };
        let pool = &s.app.state.pool;
        let mut draft = input("ordered-knobs", "weighted", &[] as &[&str]);
        draft.pool = Some("all".to_string());
        draft.max_mix_price_per_m = Some(2.5);
        draft.sort = Some("quality".to_string());
        draft.sort_2 = Some("price".to_string());
        draft.sort_3 = Some("speed".to_string());
        draft.provider_selection = Some("speed".to_string());
        draft.stickiness = Some(StickinessInput {
            enabled: Some(true),
            ttl_seconds: None,
            key_source: None,
            price_tolerance_pct: Some(7.5),
        });
        let created = create(pool, &actor, &draft).await.expect("create");
        assert_eq!(created.pool_sort, PoolSort::Quality);
        assert_eq!(created.sort_2, PoolSort::Price);
        assert_eq!(created.sort_3, PoolSort::Speed);
        assert_eq!(created.provider_selection, ProviderSelection::Speed);
        assert_eq!(created.sticky_price_tolerance_pct, 7.5);
        let loaded = get(pool, &created.id)
            .await
            .expect("get")
            .expect("stored row");
        assert_eq!(loaded.pool_sort, PoolSort::Quality);
        assert_eq!(loaded.sort_2, PoolSort::Price);
        assert_eq!(loaded.sort_3, PoolSort::Speed);
        assert_eq!(loaded.provider_selection, ProviderSelection::Speed);
        assert_eq!(loaded.sticky_price_tolerance_pct, 7.5);

        // A chain repeating an axis is rejected: it could never decide.
        let mut dup_chain = input("dup-chain", "ordered", &s.offering_ids[..1]);
        dup_chain.sort = Some("price".to_string());
        dup_chain.sort_2 = Some("price".to_string());
        dup_chain.sort_3 = Some("quality".to_string());
        let err = create(pool, &actor, &dup_chain)
            .await
            .expect_err("duplicate chain");
        assert!(err.to_string().contains("three distinct axes"), "{err}");

        // Unknown values are rejected by name.
        let mut bad_sort = input("bad-sort", "ordered", &s.offering_ids[..1]);
        bad_sort.sort = Some("cheapest".to_string());
        let err = create(pool, &actor, &bad_sort).await.expect_err("bad sort");
        assert!(err.to_string().contains("unknown sort"), "{err}");

        let mut bad_provider = input("bad-provider", "ordered", &s.offering_ids[..1]);
        bad_provider.provider_selection = Some("nope".to_string());
        let err = create(pool, &actor, &bad_provider)
            .await
            .expect_err("bad provider");
        assert!(
            err.to_string().contains("unknown provider_selection"),
            "{err}"
        );

        let mut bad_tolerance = input("bad-tolerance", "ordered", &s.offering_ids[..1]);
        bad_tolerance.stickiness = Some(StickinessInput {
            enabled: Some(true),
            ttl_seconds: None,
            key_source: None,
            price_tolerance_pct: Some(150.0),
        });
        let err = create(pool, &actor, &bad_tolerance)
            .await
            .expect_err("bad tolerance");
        assert!(err.to_string().contains("price_tolerance_pct"), "{err}");
    }

    #[test]
    fn a_removed_route_is_reported_with_its_own_reason() {
        let mut item = pool_item("gone", 0.9, Some(1.0));
        item.route_removed = true;
        let outcome = resolve_pool(
            vec![item],
            &PoolConstraints::default(),
            &Weights::default(),
            None,
        );
        assert!(outcome.ordered.is_empty());
        assert_eq!(outcome.excluded.len(), 1);
        assert_eq!(outcome.excluded[0].reason, PoolReason::Removed);
        assert_eq!(outcome.excluded[0].reason.as_str(), "removed");
        assert!(
            outcome.excluded[0]
                .detail
                .contains("no longer lists the provider"),
            "{}",
            outcome.excluded[0].detail
        );
    }
}
