//! Provider-cost rate seam (issue #2).
//!
//! [`RateCard`] exposes the six price components the gateway already models
//! (`input`, `output`, `cache_read`, `cache_write`, `reasoning`, and the
//! per-request fee) one at a time, in USD. It is the provider-cost view only:
//! the unit is always provider cost in USD, never a customer price or a
//! ledger balance. The gateway implements it from a catalog [`PriceRow`];
//! another control plane can implement it from its own rate source.
//!
//! [`compute_provider_cost`] is the bridge back to the existing cost math. It
//! reconstructs the price components from a card and calls
//! [`crate::money::compute_cost`], so the subset rules stay in exactly one
//! place: `cache_read` falls back to `input`, `reasoning` to `output`, a
//! used component with no rate flags the cost incomplete, and an absent
//! request fee means no fee.

use crate::catalog::PriceRow;
use crate::money::{self, Cost};
use crate::upstream::sse::Usage;

/// One billable component of provider pricing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RateComponent {
    Input,
    Output,
    CacheRead,
    CacheWrite,
    Reasoning,
    RequestFee,
}

impl RateComponent {
    /// Every component the existing provider pricing models.
    pub const ALL: [Self; 6] = [
        Self::Input,
        Self::Output,
        Self::CacheRead,
        Self::CacheWrite,
        Self::Reasoning,
        Self::RequestFee,
    ];

    /// The unit this component is quoted in.
    pub const fn unit(self) -> RateUnit {
        match self {
            Self::Input | Self::Output | Self::CacheRead | Self::CacheWrite | Self::Reasoning => {
                RateUnit::UsdPerMillionTokens
            }
            Self::RequestFee => RateUnit::UsdPerRequest,
        }
    }
}

/// The explicit unit of a provider rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateUnit {
    /// Provider cost in USD per one million tokens.
    UsdPerMillionTokens,
    /// Provider cost in USD per request.
    UsdPerRequest,
}

/// A provider rate in USD with its unit. Token components use
/// [`ProviderRate::PerMillionTokens`]; [`RateComponent::RequestFee`] uses
/// [`ProviderRate::PerRequest`]. A card that returns the wrong unit for a
/// component is treated as having no rate for it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ProviderRate {
    PerMillionTokens(f64),
    PerRequest(f64),
}

impl ProviderRate {
    /// The numeric amount in USD.
    pub const fn amount_usd(self) -> f64 {
        match self {
            Self::PerMillionTokens(amount) | Self::PerRequest(amount) => amount,
        }
    }

    /// The unit the amount is quoted in.
    pub const fn unit(self) -> RateUnit {
        match self {
            Self::PerMillionTokens(_) => RateUnit::UsdPerMillionTokens,
            Self::PerRequest(_) => RateUnit::UsdPerRequest,
        }
    }
}

/// Returns the provider rate for `model` and `component`, or `None` when the
/// provider publishes no rate for that component.
///
/// Rates are provider cost in USD. Implementations must not return customer
/// prices, ledger balances, or any other unit.
pub trait RateCard: Send + Sync {
    /// The provider rate for one component, or `None` when it is not published.
    fn rate(&self, model: &str, component: RateComponent) -> Option<ProviderRate>;
}

/// A [`RateCard`] built from one resolved catalog [`PriceRow`].
///
/// The card is keyed by the model the offering serves; asking for another
/// model returns no rates. A missing price row is an absent card, so every
/// component is absent and the cost stays unpriced, matching the existing
/// `compute_cost` path. This is the provider-cost card the engine hands to
/// [`Quota::settle`](crate::quota::Quota::settle); it never carries a sale
/// price.
#[derive(Debug, Clone, Copy)]
pub struct PriceRowCard<'a> {
    model: &'a str,
    price: Option<&'a PriceRow>,
}

impl<'a> PriceRowCard<'a> {
    /// Builds a card from the model id and the offering's catalog price row.
    pub fn new(model: &'a str, price: Option<&'a PriceRow>) -> Self {
        Self { model, price }
    }
}

impl RateCard for PriceRowCard<'_> {
    fn rate(&self, model: &str, component: RateComponent) -> Option<ProviderRate> {
        if model != self.model {
            return None;
        }
        let price = self.price?;
        match component {
            RateComponent::Input => price.input_per_m.map(ProviderRate::PerMillionTokens),
            RateComponent::Output => price.output_per_m.map(ProviderRate::PerMillionTokens),
            RateComponent::CacheRead => price.cache_read_per_m.map(ProviderRate::PerMillionTokens),
            RateComponent::CacheWrite => {
                price.cache_write_per_m.map(ProviderRate::PerMillionTokens)
            }
            RateComponent::Reasoning => price.reasoning_per_m.map(ProviderRate::PerMillionTokens),
            RateComponent::RequestFee => price.request_fee.map(ProviderRate::PerRequest),
        }
    }
}

/// Prices settled raw usage through a [`RateCard`].
///
/// The result is identical to calling [`crate::money::compute_cost`] with a
/// [`PriceRow`] holding the same components: the helper rebuilds that row and
/// delegates to the existing function, so the subset fallbacks, the
/// `priced` flag, clamping, and the missing-request-fee rule cannot drift.
///
/// A rate with the wrong unit for its component is ignored, exactly as if the
/// provider had published no rate. A non-finite or negative amount is also
/// ignored so a hostile card cannot inflate a budget.
pub fn compute_provider_cost(card: &dyn RateCard, model: &str, usage: Option<&Usage>) -> Cost {
    let token_rate = |component: RateComponent| match card.rate(model, component) {
        Some(ProviderRate::PerMillionTokens(amount)) => clean(amount),
        _ => None,
    };
    let request_fee = match card.rate(model, RateComponent::RequestFee) {
        Some(ProviderRate::PerRequest(amount)) => clean(amount),
        _ => None,
    };
    let price = PriceRow {
        offering_id: String::new(),
        input_per_m: token_rate(RateComponent::Input),
        output_per_m: token_rate(RateComponent::Output),
        cache_read_per_m: token_rate(RateComponent::CacheRead),
        cache_write_per_m: token_rate(RateComponent::CacheWrite),
        reasoning_per_m: token_rate(RateComponent::Reasoning),
        request_fee,
        variable_price: 0,
        currency: "USD".to_string(),
        source: "rate_card".to_string(),
        source_url: None,
        fetched_at: None,
        updated_by: None,
        created_at: String::new(),
        updated_at: String::new(),
    };
    money::compute_cost(Some(&price), usage)
}

/// A usable provider amount: finite and non-negative.
fn clean(amount: f64) -> Option<f64> {
    (amount.is_finite() && amount >= 0.0).then_some(amount)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    struct FakeRateCard {
        model: &'static str,
        rates: HashMap<RateComponent, ProviderRate>,
    }

    impl FakeRateCard {
        fn new(model: &'static str) -> Self {
            Self {
                model,
                rates: HashMap::new(),
            }
        }

        fn with(mut self, component: RateComponent, rate: ProviderRate) -> Self {
            self.rates.insert(component, rate);
            self
        }
    }

    impl RateCard for FakeRateCard {
        fn rate(&self, model: &str, component: RateComponent) -> Option<ProviderRate> {
            if model != self.model {
                return None;
            }
            self.rates.get(&component).copied()
        }
    }

    fn price_row() -> PriceRow {
        PriceRow {
            offering_id: "offering-1".to_string(),
            input_per_m: Some(2.0),
            output_per_m: Some(4.0),
            cache_read_per_m: Some(0.5),
            cache_write_per_m: Some(1.0),
            reasoning_per_m: Some(3.0),
            request_fee: Some(0.01),
            variable_price: 0,
            currency: "USD".to_string(),
            source: "test".to_string(),
            source_url: None,
            fetched_at: None,
            updated_by: None,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    fn full_usage() -> Usage {
        Usage {
            input_tokens: Some(1_000_000),
            output_tokens: Some(2_000_000),
            cache_read_tokens: Some(100_000),
            cache_write_tokens: Some(50_000),
            reasoning_tokens: Some(200_000),
            reported_cost_usd: None,
        }
    }

    fn card_from_price(price: &PriceRow) -> FakeRateCard {
        let mut card = FakeRateCard::new("model-1");
        for (component, amount) in [
            (RateComponent::Input, price.input_per_m),
            (RateComponent::Output, price.output_per_m),
            (RateComponent::CacheRead, price.cache_read_per_m),
            (RateComponent::CacheWrite, price.cache_write_per_m),
            (RateComponent::Reasoning, price.reasoning_per_m),
        ] {
            if let Some(amount) = amount {
                card = card.with(component, ProviderRate::PerMillionTokens(amount));
            }
        }
        if let Some(fee) = price.request_fee {
            card = card.with(RateComponent::RequestFee, ProviderRate::PerRequest(fee));
        }
        card
    }

    #[test]
    fn every_component_reports_its_unit() {
        assert_eq!(
            RateComponent::Input.unit(),
            RateUnit::UsdPerMillionTokens,
            "token components are per million tokens"
        );
        assert_eq!(
            RateComponent::RequestFee.unit(),
            RateUnit::UsdPerRequest,
            "the request fee is per request"
        );
        assert_eq!(RateComponent::ALL.len(), 6);
    }

    #[test]
    fn fake_rate_card_matches_the_existing_cost_path() {
        let price = price_row();
        let usage = full_usage();
        let expected = money::compute_cost(Some(&price), Some(&usage));
        let card = card_from_price(&price);
        let actual = compute_provider_cost(&card, "model-1", Some(&usage));
        assert_eq!(actual, expected);
    }

    #[test]
    fn subset_prices_fall_back_exactly_like_a_price_row() {
        let mut price = price_row();
        price.cache_read_per_m = None;
        price.reasoning_per_m = None;
        price.request_fee = None;
        let usage = full_usage();
        let expected = money::compute_cost(Some(&price), Some(&usage));
        let card = card_from_price(&price);
        let actual = compute_provider_cost(&card, "model-1", Some(&usage));
        assert_eq!(actual, expected);
        assert!(
            actual.priced,
            "cache_read and reasoning inherit their supersets"
        );
    }

    #[test]
    fn a_used_component_without_a_rate_flags_the_cost_incomplete() {
        let mut price = price_row();
        price.cache_write_per_m = None;
        let usage = full_usage();
        let expected = money::compute_cost(Some(&price), Some(&usage));
        let card = card_from_price(&price);
        let actual = compute_provider_cost(&card, "model-1", Some(&usage));
        assert_eq!(actual, expected);
        assert!(!actual.priced, "cache write had no applicable rate");
    }

    #[test]
    fn no_rates_leave_the_cost_unpriced() {
        let card = FakeRateCard::new("model-1");
        let cost = compute_provider_cost(&card, "model-1", Some(&full_usage()));
        assert_eq!(cost.cost_usd, None);
        assert!(!cost.priced);
    }

    #[test]
    fn the_unknown_model_has_no_rates() {
        let price = price_row();
        let card = card_from_price(&price);
        let cost = compute_provider_cost(&card, "other-model", Some(&full_usage()));
        assert_eq!(cost.cost_usd, None);
        assert!(!cost.priced);
    }

    #[test]
    fn a_request_fee_only_card_still_prices_the_request() {
        let card = FakeRateCard::new("model-1")
            .with(RateComponent::RequestFee, ProviderRate::PerRequest(0.02));
        let usage = Usage {
            output_tokens: Some(0),
            ..Usage::default()
        };
        let cost = compute_provider_cost(&card, "model-1", Some(&usage));
        assert_eq!(cost.cost_usd, Some(0.02));
        assert!(cost.priced);
    }

    #[test]
    fn wrong_units_are_ignored_like_absent_rates() {
        let card =
            FakeRateCard::new("model-1").with(RateComponent::Input, ProviderRate::PerRequest(9.0));
        let usage = Usage {
            input_tokens: Some(1_000_000),
            ..Usage::default()
        };
        let cost = compute_provider_cost(&card, "model-1", Some(&usage));
        assert_eq!(
            cost.cost_usd, None,
            "the input rate was per request, not per million"
        );
        assert!(!cost.priced);
    }

    #[test]
    fn negative_and_non_finite_amounts_cannot_inflate_a_budget() {
        let card = FakeRateCard::new("model-1")
            .with(RateComponent::Input, ProviderRate::PerMillionTokens(-5.0))
            .with(
                RateComponent::Output,
                ProviderRate::PerMillionTokens(f64::NAN),
            );
        let usage = full_usage();
        let cost = compute_provider_cost(&card, "model-1", Some(&usage));
        assert_eq!(cost.cost_usd, None);
        assert!(!cost.priced);
    }
}
