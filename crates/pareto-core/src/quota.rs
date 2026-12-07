//! Quota seam (issue #2).
//!
//! [`Quota`] reserves an estimated amount before a request is forwarded and
//! settles the actual raw usage afterwards. The reservation is identified by
//! the request id, so settlement is idempotent: a second settle for the same
//! request returns [`QuotaSettlement::NoReservation`] and books nothing.
//!
//! The trait is budget-shaped, not commercial: the gateway implements it with
//! the existing provider-cost reservation ledger (dollar budgets and token
//! caps), and another control plane can implement it with its own accounting.
//! Only provider-cost accounting appears here.

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::money::Period;
use crate::rate_card::RateCard;
use crate::upstream::sse::Usage;

/// What a reservation is for. `budget_owner` is opaque to core: the gateway
/// passes its user id, and another control plane passes its own account key.
#[derive(Debug, Clone)]
pub struct ReservationRequest<'a> {
    /// The idempotency key shared by the reservation and its settlement.
    pub request_id: &'a str,
    /// The budget owner whose limits are checked.
    pub budget_owner: &'a str,
    /// The model whose token cap is checked.
    pub model: &'a str,
    /// The provider offering, or the control plane's sellable unit.
    pub offering: &'a str,
    /// The API key that made the request, when the plane has one.
    pub api_key: Option<&'a str>,
    /// Estimated tokens for the token-cap check.
    pub estimated_tokens: i64,
    /// Estimated provider cost in USD for the dollar-budget check.
    pub estimated_usd: f64,
    /// The wall-clock start of the request; settlement books into this bucket.
    pub started_at: DateTime<Utc>,
}

/// The handle returned by a successful reservation. Keep it until settlement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservationHandle {
    request_id: String,
    budget_owner: String,
    model: String,
    started_at: DateTime<Utc>,
}

impl ReservationHandle {
    /// Builds a handle from the values the reservation was opened with.
    pub fn new(
        request_id: impl Into<String>,
        budget_owner: impl Into<String>,
        model: impl Into<String>,
        started_at: DateTime<Utc>,
    ) -> Self {
        Self {
            request_id: request_id.into(),
            budget_owner: budget_owner.into(),
            model: model.into(),
            started_at,
        }
    }

    /// The idempotency key shared by the reservation and its settlement.
    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    /// The budget owner the reservation was opened for.
    pub fn budget_owner(&self) -> &str {
        &self.budget_owner
    }

    /// The model whose token cap the reservation will charge.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// The request start whose period bucket settlement books into.
    pub fn started_at(&self) -> DateTime<Utc> {
        self.started_at
    }
}

/// Why a reservation was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QuotaDenial {
    #[error("the {period} spend limit is exhausted")]
    BudgetExhausted { period: Period },
    #[error("the {period} token limit for model {model} is exhausted")]
    TokenCapExhausted { period: Period, model: String },
    /// A host-specific refusal, mapped straight onto its HTTP edge. The
    /// gateway does not emit this variant; a commercial host uses it for
    /// codes such as `credit_exhausted` or `model_not_in_plan`. `code` is
    /// `&'static str` because [`ChatFailure`](crate::chat::ChatFailure) keeps
    /// a static code string.
    #[error("{message}")]
    Refused {
        code: &'static str,
        message: String,
        status: u16,
        retry_after: Option<u64>,
    },
    #[error("quota storage is unavailable")]
    Unavailable,
}

/// What settlement did with the request's reservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaSettlement {
    /// The request consumed usage; the actuals were booked exactly once.
    Settled,
    /// The request consumed nothing; its estimate was released.
    Released,
    /// Nothing to book: there was no reservation, or it was already settled.
    NoReservation,
}

/// A settlement storage failure. The reservation remains open and the
/// reconciler can release it; the caller must not treat it as a booking.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QuotaError {
    #[error("quota storage is unavailable: {0}")]
    Storage(String),
}

/// Reserves and settles usage against a budget.
///
/// `reserve` atomically checks the estimate and returns a handle or a
/// structured denial. `settle` prices the actual raw usage through `rates`,
/// books it exactly once, and is idempotent by [`ReservationHandle::request_id`].
#[async_trait]
pub trait Quota: Send + Sync {
    /// Checks the estimate against the budget and returns a handle, or refuses
    /// with a structured denial. Must not leave a reservation behind on denial.
    async fn reserve(
        &self,
        request: &ReservationRequest<'_>,
    ) -> Result<ReservationHandle, QuotaDenial>;

    /// Books the actual raw usage exactly once for the handle's request id;
    /// `None` usage releases the estimate without booking.
    ///
    /// Settlement runs inside the engine's own transaction: the engine writes
    /// `usage_events`, `request_logs`, `usage_daily`, and `telemetry_attempts`
    /// into `tx`, then calls this, so a failure rolls back the ledger and the
    /// accounting rows together. Implementations must not begin or commit
    /// their own transaction.
    async fn settle(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        handle: &ReservationHandle,
        usage: Option<&Usage>,
        rates: &dyn RateCard,
    ) -> Result<QuotaSettlement, QuotaError>;
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;
    use crate::rate_card::{ProviderRate, RateComponent, compute_provider_cost};
    use crate::upstream::sse::Usage;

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

    #[derive(Default)]
    struct FakeQuotaState {
        held: HashMap<String, f64>,
        settled: HashMap<String, f64>,
        spent_usd: f64,
        spent_tokens: i64,
    }

    struct FakeQuota {
        limit_usd: f64,
        state: Mutex<FakeQuotaState>,
    }

    impl FakeQuota {
        fn new(limit_usd: f64) -> Self {
            Self {
                limit_usd,
                state: Mutex::new(FakeQuotaState::default()),
            }
        }

        fn spent_usd(&self) -> f64 {
            self.state.lock().expect("fake quota lock").spent_usd
        }

        fn spent_tokens(&self) -> i64 {
            self.state.lock().expect("fake quota lock").spent_tokens
        }
    }

    fn handle(request: &ReservationRequest<'_>) -> ReservationHandle {
        ReservationHandle::new(
            request.request_id,
            request.budget_owner,
            request.model,
            request.started_at,
        )
    }

    #[async_trait]
    impl Quota for FakeQuota {
        async fn reserve(
            &self,
            request: &ReservationRequest<'_>,
        ) -> Result<ReservationHandle, QuotaDenial> {
            let mut state = self.state.lock().expect("fake quota lock");
            let held: f64 = state.held.values().sum();
            if held + request.estimated_usd > self.limit_usd {
                return Err(QuotaDenial::BudgetExhausted {
                    period: Period::Total,
                });
            }
            state
                .held
                .insert(request.request_id.to_string(), request.estimated_usd);
            Ok(handle(request))
        }

        async fn settle(
            &self,
            _tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
            handle: &ReservationHandle,
            usage: Option<&Usage>,
            rates: &dyn RateCard,
        ) -> Result<QuotaSettlement, QuotaError> {
            let mut state = self.state.lock().expect("fake quota lock");
            if state.settled.contains_key(handle.request_id()) {
                return Ok(QuotaSettlement::NoReservation);
            }
            if state.held.remove(handle.request_id()).is_none() {
                return Ok(QuotaSettlement::NoReservation);
            }
            let Some(usage) = usage else {
                return Ok(QuotaSettlement::Released);
            };
            let cost = compute_provider_cost(rates, handle.model(), Some(usage));
            let usd = cost.cost_usd.unwrap_or(0.0);
            state.spent_usd += usd;
            state.spent_tokens += crate::money::total_tokens(usage);
            state.settled.insert(handle.request_id().to_string(), usd);
            Ok(QuotaSettlement::Settled)
        }
    }

    fn card() -> FakeRateCard {
        FakeRateCard::new("model-1")
            .with(RateComponent::Input, ProviderRate::PerMillionTokens(1.0))
            .with(RateComponent::Output, ProviderRate::PerMillionTokens(2.0))
            .with(RateComponent::RequestFee, ProviderRate::PerRequest(0.1))
    }

    fn usage() -> Usage {
        Usage {
            input_tokens: Some(1_000_000),
            output_tokens: Some(1_000_000),
            ..Usage::default()
        }
    }

    fn request<'a>(request_id: &'a str, estimated_usd: f64) -> ReservationRequest<'a> {
        ReservationRequest {
            request_id,
            budget_owner: "budget-owner",
            model: "model-1",
            offering: "offering-1",
            api_key: None,
            estimated_tokens: 100,
            estimated_usd,
            started_at: Utc::now(),
        }
    }

    /// The fake ignores the transaction, but the trait takes one; a private
    /// in-memory pool provides a real handle without touching disk.
    async fn tx() -> sqlx::Transaction<'static, sqlx::Sqlite> {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:")
            .await
            .expect("in-memory pool");
        // Leak the pool so the transaction can own a `'static` borrow; the
        // test process is short-lived and the connection is closed by
        // `Transaction::rollback`/drop.
        Box::leak(Box::new(pool))
            .begin()
            .await
            .expect("transaction")
    }

    #[tokio::test]
    async fn reserve_returns_a_handle_or_a_structured_denial() {
        let quota = FakeQuota::new(1.0);
        let first = quota.reserve(&request("req-1", 0.75)).await;
        let handle = first.expect("the first reservation fits");
        assert_eq!(handle.request_id(), "req-1");
        assert_eq!(handle.budget_owner(), "budget-owner");
        assert_eq!(handle.model(), "model-1");

        let denied = quota
            .reserve(&request("req-2", 0.5))
            .await
            .expect_err("the second does not fit");
        assert_eq!(
            denied,
            QuotaDenial::BudgetExhausted {
                period: Period::Total
            }
        );
    }

    #[tokio::test]
    async fn settle_books_the_actual_usage_once_and_is_idempotent() {
        let mut tx = tx().await;
        let quota = FakeQuota::new(10.0);
        let handle = quota
            .reserve(&request("req-1", 1.0))
            .await
            .expect("reserve");

        let outcome = quota
            .settle(&mut tx, &handle, Some(&usage()), &card())
            .await
            .expect("settle");
        assert_eq!(outcome, QuotaSettlement::Settled);
        assert_eq!(quota.spent_usd(), 3.1);
        assert_eq!(quota.spent_tokens(), 2_000_000);

        let again = quota
            .settle(&mut tx, &handle, Some(&usage()), &card())
            .await
            .expect("second settle");
        assert_eq!(again, QuotaSettlement::NoReservation);
        assert_eq!(quota.spent_usd(), 3.1, "a retry never double-books");
        assert_eq!(quota.spent_tokens(), 2_000_000);
    }

    #[tokio::test]
    async fn a_new_handle_with_the_same_request_id_cannot_book_twice() {
        let mut tx = tx().await;
        let quota = FakeQuota::new(10.0);
        let handle = quota
            .reserve(&request("req-1", 1.0))
            .await
            .expect("reserve");
        quota
            .settle(&mut tx, &handle, Some(&usage()), &card())
            .await
            .expect("settle");

        let retry = ReservationHandle::new("req-1", "budget-owner", "model-1", Utc::now());
        let outcome = quota
            .settle(&mut tx, &retry, Some(&usage()), &card())
            .await
            .expect("retry");
        assert_eq!(outcome, QuotaSettlement::NoReservation);
        assert_eq!(quota.spent_usd(), 3.1);
    }

    #[tokio::test]
    async fn settling_without_usage_releases_the_estimate() {
        let mut tx = tx().await;
        let quota = FakeQuota::new(10.0);
        let handle = quota
            .reserve(&request("req-1", 1.0))
            .await
            .expect("reserve");

        let outcome = quota
            .settle(&mut tx, &handle, None, &card())
            .await
            .expect("release");
        assert_eq!(outcome, QuotaSettlement::Released);
        assert_eq!(quota.spent_usd(), 0.0);
        assert_eq!(quota.spent_tokens(), 0);

        let again = quota
            .settle(&mut tx, &handle, None, &card())
            .await
            .expect("retry");
        assert_eq!(again, QuotaSettlement::NoReservation);
    }

    #[tokio::test]
    async fn settling_a_request_with_no_reservation_books_nothing() {
        let mut tx = tx().await;
        let quota = FakeQuota::new(10.0);
        let handle = ReservationHandle::new("unknown", "budget-owner", "model-1", Utc::now());
        let outcome = quota
            .settle(&mut tx, &handle, Some(&usage()), &card())
            .await
            .expect("settle");
        assert_eq!(outcome, QuotaSettlement::NoReservation);
        assert_eq!(quota.spent_usd(), 0.0);
    }
}
