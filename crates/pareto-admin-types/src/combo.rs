//! Combo responses.

use pareto_core::combos::Combo;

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
