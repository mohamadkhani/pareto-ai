//! Thin provider-cost implementations of the core `RateCard` and `Quota`
//! seams (issue #2).
//!
//! Both adapters wrap existing core behavior instead of replacing it:
//!
//! - [`OfferingRateCard`] exposes one resolved catalog [`PriceRow`] through the
//!   [`RateCard`] trait.
//! - [`ProviderCostQuota`] delegates reservations to
//!   [`crate::money::open_reservation`] and settlements to
//!   [`crate::money::settle_reservation`], so dollar budgets, token
//!   caps, the reservation ledger, and exactly-once booking are unchanged.
//!
//! The existing chat pipeline still calls the `money` functions directly; this
//! adapter is the seam a future split can route through without changing the
//! provider-cost behavior.

use crate::money::{self, ReservationDenied};
use async_trait::async_trait;
use chrono_tz::Tz;
use pareto_core::quota::{
    Quota, QuotaDenial, QuotaError, QuotaSettlement, ReservationHandle, ReservationRequest,
};
use pareto_core::rate_card::{self, RateCard};
use pareto_core::upstream::sse::Usage;
use sqlx::SqlitePool;

/// The provider-cost card for one resolved offering.
///
/// This is [`pareto_core::rate_card::PriceRowCard`], moved to the engine so the
/// chat pipeline can hand the same card to `Quota::settle`; the alias keeps the
/// gateway's existing name.
pub use pareto_core::rate_card::PriceRowCard as OfferingRateCard;

/// Provider-cost [`Quota`] backed by the existing reservation ledger.
///
/// The gateway's dollar budgets and token caps are checked before forwarding;
/// settlement books the actual raw usage exactly once by request id.
#[derive(Debug, Clone)]
pub struct ProviderCostQuota {
    pool: SqlitePool,
    tz: Tz,
}

impl ProviderCostQuota {
    /// Wraps the gateway database pool and the configured budget timezone.
    pub fn new(pool: SqlitePool, tz: Tz) -> Self {
        Self { pool, tz }
    }
}

#[async_trait]
impl Quota for ProviderCostQuota {
    async fn reserve(
        &self,
        request: &ReservationRequest<'_>,
    ) -> Result<ReservationHandle, QuotaDenial> {
        let input = money::ReservationInput {
            request_id: request.request_id.to_string(),
            user_id: request.budget_owner.to_string(),
            api_key_id: request.api_key.map(str::to_string),
            offering_id: request.offering.to_string(),
            model_id: request.model.to_string(),
            estimated_tokens: request.estimated_tokens,
            estimated_usd: request.estimated_usd,
        };
        match money::open_reservation(&self.pool, self.tz, &input).await {
            Ok(()) => Ok(ReservationHandle::new(
                request.request_id,
                request.budget_owner,
                request.model,
                request.started_at,
            )),
            Err(denied) => Err(map_denial(denied)),
        }
    }

    async fn settle(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        handle: &ReservationHandle,
        usage: Option<&Usage>,
        rates: &dyn RateCard,
    ) -> Result<QuotaSettlement, QuotaError> {
        let cost = rate_card::compute_provider_cost(rates, handle.model(), usage);
        let tokens = usage.map(money::total_tokens).unwrap_or(0);
        let outcome = money::settle_reservation(
            tx,
            self.tz,
            &money::SettleInput {
                request_id: handle.request_id().to_string(),
                user_id: handle.budget_owner().to_string(),
                model_id: Some(handle.model().to_string()),
                started_at: handle.started_at(),
                billable: usage.is_some(),
                cost_usd: cost.cost_usd,
                tokens,
            },
        )
        .await
        .map_err(storage)?;
        Ok(match outcome {
            money::SettleOutcome::Settled => QuotaSettlement::Settled,
            money::SettleOutcome::Released => QuotaSettlement::Released,
            money::SettleOutcome::NoReservation => QuotaSettlement::NoReservation,
        })
    }
}

fn map_denial(denied: ReservationDenied) -> QuotaDenial {
    match denied {
        ReservationDenied::Budget { period } => QuotaDenial::BudgetExhausted { period },
        ReservationDenied::TokenCap { period, model_id } => QuotaDenial::TokenCapExhausted {
            period,
            model: model_id,
        },
        ReservationDenied::Db(error) => {
            tracing::error!(error = %error, "provider-cost quota reservation failed");
            QuotaDenial::Unavailable
        }
    }
}

fn storage(error: sqlx::Error) -> QuotaError {
    tracing::error!(error = %error, "provider-cost quota settlement failed");
    QuotaError::Storage(error.to_string())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::money::{
        self, Period, ReservationDenied, ReservationInput, SettleInput, SettleOutcome,
    };
    use chrono::Utc;
    use pareto_core::catalog::{Actor, PriceRow};
    use pareto_core::rate_card::{ProviderRate, RateComponent};

    use super::*;

    async fn pool() -> (PathBuf, SqlitePool) {
        let dir = std::env::temp_dir().join(format!(
            "gateway-provider-cost-{}",
            pareto_core::ulid::new_id()
        ));
        let pool = crate::db::open(&dir.join("gateway.db"), &pareto_core::audit::NullAudit)
            .await
            .expect("open database");
        (dir, pool)
    }

    async fn seed_user(pool: &SqlitePool) -> String {
        let id = pareto_core::ulid::new_id();
        sqlx::query(
            "INSERT INTO users (id, email, display_name, password_hash, role, is_active) \
             VALUES (?, ?, ?, 'x', 'user', 1)",
        )
        .bind(&id)
        .bind(format!("{id}@example.com"))
        .bind("Test User")
        .execute(pool)
        .await
        .expect("insert user");
        id
    }

    async fn seed_model(pool: &SqlitePool) -> String {
        let id = pareto_core::ulid::new_id();
        sqlx::query("INSERT INTO models (id, canonical_name) VALUES (?, ?)")
            .bind(&id)
            .bind(format!("model-{id}"))
            .execute(pool)
            .await
            .expect("insert model");
        id
    }

    async fn seed_offering(pool: &SqlitePool, model_id: &str) -> String {
        let provider_id = pareto_core::ulid::new_id();
        sqlx::query(
            "INSERT INTO providers (id, name, base_url) VALUES (?, ?, 'https://x.example/v1')",
        )
        .bind(&provider_id)
        .bind(format!("provider-{provider_id}"))
        .execute(pool)
        .await
        .expect("insert provider");
        let offering_id = pareto_core::ulid::new_id();
        sqlx::query(
            "INSERT INTO offerings (id, provider_id, model_id, upstream_model_id) \
             VALUES (?, ?, ?, 'up-1')",
        )
        .bind(&offering_id)
        .bind(&provider_id)
        .bind(model_id)
        .execute(pool)
        .await
        .expect("insert offering");
        offering_id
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

    fn usage() -> Usage {
        Usage {
            input_tokens: Some(1_000_000),
            output_tokens: Some(2_000_000),
            cache_read_tokens: Some(100_000),
            cache_write_tokens: Some(50_000),
            reasoning_tokens: Some(200_000),
            reported_cost_usd: None,
        }
    }

    #[test]
    fn rate_card_matches_the_existing_provider_cost_path() {
        let price = price_row();
        let usage = usage();
        let expected = money::compute_cost(Some(&price), Some(&usage));

        let card = OfferingRateCard::new("model-1", Some(&price));
        let actual = rate_card::compute_provider_cost(&card, "model-1", Some(&usage));
        assert_eq!(actual, expected);

        assert_eq!(
            card.rate("model-1", RateComponent::RequestFee),
            Some(ProviderRate::PerRequest(0.01))
        );
        assert_eq!(
            card.rate("model-1", RateComponent::Input),
            Some(ProviderRate::PerMillionTokens(2.0))
        );

        let missing = OfferingRateCard::new("model-1", None);
        assert_eq!(
            rate_card::compute_provider_cost(&missing, "model-1", Some(&usage)).cost_usd,
            None
        );

        let other_model = OfferingRateCard::new("other-model", Some(&price));
        assert_eq!(
            rate_card::compute_provider_cost(&other_model, "model-1", Some(&usage)).cost_usd,
            None
        );
    }

    #[tokio::test]
    async fn quota_matches_the_direct_money_path() {
        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let model = seed_model(&pool).await;
        let offering = seed_offering(&pool, &model).await;
        let actor = Actor {
            user_id: &user,
            ip: "127.0.0.1",
            audit: &pareto_core::audit::NullAudit,
        };
        money::set_budget(&pool, &actor, Tz::UTC, &user, Period::Total, 100.0)
            .await
            .expect("budget");
        money::set_token_cap(
            &pool,
            &actor,
            Tz::UTC,
            &user,
            &model,
            Period::Total,
            100_000_000,
        )
        .await
        .expect("cap");

        let price = price_row();
        let usage = usage();
        let direct_cost = money::compute_cost(Some(&price), Some(&usage));
        let tokens = money::total_tokens(&usage);
        let started_at = Utc::now();

        // The existing path: the same calls chat's settlement makes.
        money::open_reservation(
            &pool,
            Tz::UTC,
            &ReservationInput {
                request_id: "direct-1".to_string(),
                user_id: user.clone(),
                api_key_id: None,
                offering_id: offering.clone(),
                model_id: model.clone(),
                estimated_tokens: 1_000,
                estimated_usd: 0.5,
            },
        )
        .await
        .expect("direct reserve");
        let mut tx = pool.begin().await.expect("tx");
        let direct_outcome = money::settle_reservation(
            &mut tx,
            Tz::UTC,
            &SettleInput {
                request_id: "direct-1".to_string(),
                user_id: user.clone(),
                model_id: Some(model.clone()),
                started_at,
                billable: true,
                cost_usd: direct_cost.cost_usd,
                tokens,
            },
        )
        .await
        .expect("direct settle");
        tx.commit().await.expect("commit");
        assert_eq!(direct_outcome, SettleOutcome::Settled);

        // The seam path.
        let quota = ProviderCostQuota::new(pool.clone(), Tz::UTC);
        let handle = quota
            .reserve(&ReservationRequest {
                request_id: "seam-1",
                budget_owner: &user,
                model: &model,
                offering: &offering,
                api_key: None,
                estimated_tokens: 1_000,
                estimated_usd: 0.5,
                started_at,
            })
            .await
            .expect("seam reserve");
        let card = OfferingRateCard::new(&model, Some(&price));
        let mut tx = pool.begin().await.expect("seam tx");
        let seam_outcome = quota
            .settle(&mut tx, &handle, Some(&usage), &card)
            .await
            .expect("seam settle");
        tx.commit().await.expect("seam commit");
        assert_eq!(seam_outcome, QuotaSettlement::Settled);

        let expected_usd = direct_cost.cost_usd.expect("priced") * 2.0;
        let used: f64 = sqlx::query_scalar("SELECT used_usd FROM budgets WHERE user_id = ?")
            .bind(&user)
            .fetch_one(&pool)
            .await
            .expect("budget row");
        assert!(
            (used - expected_usd).abs() < 1e-9,
            "expected {expected_usd}, got {used}"
        );

        let used_tokens: i64 =
            sqlx::query_scalar("SELECT used_tokens FROM token_caps WHERE user_id = ?")
                .bind(&user)
                .fetch_one(&pool)
                .await
                .expect("cap row");
        assert_eq!(used_tokens, tokens * 2);

        let mut tx = pool.begin().await.expect("retry tx");
        let again = quota
            .settle(&mut tx, &handle, Some(&usage), &card)
            .await
            .expect("retry");
        tx.commit().await.expect("retry commit");
        assert_eq!(again, QuotaSettlement::NoReservation);
        let used_again: f64 = sqlx::query_scalar("SELECT used_usd FROM budgets WHERE user_id = ?")
            .bind(&user)
            .fetch_one(&pool)
            .await
            .expect("budget row after retry");
        assert_eq!(used_again, used, "a retry never double-books");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn quota_maps_the_existing_budget_and_token_denials() {
        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let model = seed_model(&pool).await;
        let offering = seed_offering(&pool, &model).await;
        let actor = Actor {
            user_id: &user,
            ip: "127.0.0.1",
            audit: &pareto_core::audit::NullAudit,
        };
        money::set_budget(&pool, &actor, Tz::UTC, &user, Period::Total, 1.0)
            .await
            .expect("budget");
        money::set_token_cap(&pool, &actor, Tz::UTC, &user, &model, Period::Total, 50)
            .await
            .expect("cap");

        let quota = ProviderCostQuota::new(pool.clone(), Tz::UTC);
        let started_at = Utc::now();
        let denied = quota
            .reserve(&ReservationRequest {
                request_id: "budget-1",
                budget_owner: &user,
                model: &model,
                offering: &offering,
                api_key: None,
                estimated_tokens: 10,
                estimated_usd: 2.0,
                started_at,
            })
            .await
            .expect_err("the budget is exhausted");
        assert_eq!(
            denied,
            QuotaDenial::BudgetExhausted {
                period: Period::Total
            }
        );

        let direct = money::open_reservation(
            &pool,
            Tz::UTC,
            &ReservationInput {
                request_id: "budget-direct".to_string(),
                user_id: user.clone(),
                api_key_id: None,
                offering_id: offering.clone(),
                model_id: model.clone(),
                estimated_tokens: 10,
                estimated_usd: 2.0,
            },
        )
        .await
        .expect_err("the direct path also refuses");
        assert!(matches!(
            direct,
            ReservationDenied::Budget {
                period: Period::Total
            }
        ));

        let denied = quota
            .reserve(&ReservationRequest {
                request_id: "cap-1",
                budget_owner: &user,
                model: &model,
                offering: &offering,
                api_key: None,
                estimated_tokens: 100,
                estimated_usd: 0.0,
                started_at,
            })
            .await
            .expect_err("the token cap is exhausted");
        assert_eq!(
            denied,
            QuotaDenial::TokenCapExhausted {
                period: Period::Total,
                model: model.clone()
            }
        );

        std::fs::remove_dir_all(&dir).ok();
    }
}
