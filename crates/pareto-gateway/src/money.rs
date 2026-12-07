//! Gateway money: spend caps, token caps, and the reservation ledger (M4).
//!
//! This is the gateway half of the former `money` module (ADR 0008,
//! SPLIT_PLAN.md §1): the `budgets`, `token_caps` and `reservations`
//! accounting, their admin mutations, and the reconciler. The subset-aware
//! provider-cost rule and the `Period` calendar stay in `pareto_core::money`;
//! this module imports them so the buckets and the cost rule keep exactly one
//! implementation.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use sqlx::SqlitePool;
use sqlx::sqlite::SqliteConnection;

use pareto_core::catalog::{self, Actor};
pub use pareto_core::money::{Period, compute_cost, day_key, total_tokens};
use pareto_core::money::{RECONCILE_INTERVAL, bucket_end, bucket_key, reservation_ttl, ts};

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum MoneyError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("audit write failed: {0}")]
    Audit(#[from] catalog::CatalogError),
    #[error("{0}")]
    Invalid(String),
    #[error("{0} not found")]
    NotFound(&'static str),
}

impl MoneyError {
    /// Maps the domain error onto the uniform API error shape.
    pub fn into_api_error(self, rid: Option<String>) -> pareto_core::error::ApiError {
        use pareto_core::error::ApiError;
        match self {
            MoneyError::Invalid(message) => ApiError::bad_request(message).with_request_id(rid),
            MoneyError::NotFound(what) => ApiError::not_found(what).with_request_id(rid),
            other => ApiError::internal("money", other).with_request_id(rid),
        }
    }
}

// ---------------------------------------------------------------------------
// Budgets and token caps (decision D9)
// ---------------------------------------------------------------------------

/// One budget as the API returns it: the **current-period view** of a
/// bucket-scoped row set (see [`list_budgets`]).
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema, sqlx::FromRow)]
pub struct BudgetView {
    pub user_id: String,
    pub period: String,
    pub limit_usd: f64,
    /// Spend booked into the *current* bucket; 0 before it has any.
    pub used_usd: f64,
    /// When the current period resets; `null` for `total`.
    pub reset_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// One token cap as the API returns it (see [`list_token_caps`]).
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema, sqlx::FromRow)]
pub struct TokenCapView {
    pub user_id: String,
    pub model_id: String,
    pub period: String,
    pub limit_tokens: i64,
    /// Tokens booked into the *current* bucket; 0 before it has any.
    pub used_tokens: i64,
    /// When the current period resets; `null` for `total`.
    pub reset_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// One `budgets` bucket row (internal).
struct BudgetRow {
    id: String,
    period: Period,
    /// Bucket key ([`bucket_key`]); rows are bucket-scoped (review M1).
    period_start: String,
    limit_usd: f64,
    used_usd: f64,
    created_at: String,
    updated_at: String,
}

/// One `token_caps` bucket row (internal).
struct CapRow {
    id: String,
    model_id: String,
    period: Period,
    period_start: String,
    limit_tokens: i64,
    used_tokens: i64,
    created_at: String,
    updated_at: String,
}

/// The flat decode shape of a `token_caps` row (see [`load_cap_rows`]).
type CapRowTuple = (String, String, String, String, i64, i64, String, String);

/// Every period in a stable order; the rows a user has configured decide
/// which of them gate spend at all (missing = unlimited).
const PERIODS: [Period; 4] = [Period::Day, Period::Week, Period::Month, Period::Total];

async fn load_budget_rows(
    tx: &mut SqliteConnection,
    user_id: &str,
) -> Result<Vec<BudgetRow>, sqlx::Error> {
    let rows: Vec<(String, String, String, f64, f64, String, String)> = sqlx::query_as(
        "SELECT id, period, period_start, limit_usd, used_usd, created_at, updated_at \
         FROM budgets WHERE user_id = ?",
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(
            |(id, period, period_start, limit_usd, used_usd, created_at, updated_at)| {
                let period = Period::parse(&period)?;
                Some(BudgetRow {
                    id,
                    period,
                    period_start,
                    limit_usd,
                    used_usd,
                    created_at,
                    updated_at,
                })
            },
        )
        .collect())
}

/// Loads the user's `token_caps` bucket rows, optionally narrowed to one
/// model.
async fn load_cap_rows(
    tx: &mut SqliteConnection,
    user_id: &str,
    model_id: Option<&str>,
) -> Result<Vec<CapRow>, sqlx::Error> {
    let rows: Vec<CapRowTuple> = sqlx::query_as(
        "SELECT id, model_id, period, period_start, limit_tokens, used_tokens, created_at, \
                updated_at \
         FROM token_caps WHERE user_id = ? AND (? IS NULL OR model_id = ?)",
    )
    .bind(user_id)
    .bind(model_id)
    .bind(model_id)
    .fetch_all(&mut *tx)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(
            |(
                id,
                model_id,
                period,
                period_start,
                limit_tokens,
                used_tokens,
                created_at,
                updated_at,
            )| {
                let period = Period::parse(&period)?;
                Some(CapRow {
                    id,
                    model_id,
                    period,
                    period_start,
                    limit_tokens,
                    used_tokens,
                    created_at,
                    updated_at,
                })
            },
        )
        .collect())
}

/// The newest bucket row of `period` — the one whose limit is carried into
/// the next bucket (a reset creates a new row, review M1). `None` when the
/// period has no cap rows at all (no cap).
fn newest_budget_row(rows: &[BudgetRow], period: Period) -> Option<&BudgetRow> {
    rows.iter()
        .filter(|row| row.period == period)
        .max_by(|a, b| a.period_start.cmp(&b.period_start))
}

/// Lists a user's budgets as one **current-period view** per configured
/// period (missing = unlimited): `used_usd` is the current bucket's spend (0
/// before the bucket has any), `limit_usd` the limit carried across bucket
/// resets, `reset_at` the end of the current period. Failure mode:
/// [`MoneyError::Db`].
pub async fn list_budgets(
    pool: &SqlitePool,
    tz: Tz,
    user_id: &str,
) -> Result<Vec<BudgetView>, MoneyError> {
    let now = Utc::now();
    let rows = {
        let mut conn = pool.acquire().await?;
        load_budget_rows(&mut conn, user_id).await?
    };
    let mut views = Vec::new();
    for period in PERIODS {
        let Some(newest) = newest_budget_row(&rows, period) else {
            continue;
        };
        let target = bucket_key(tz, period, now);
        let current = rows
            .iter()
            .find(|row| row.period == period && row.period_start == target);
        views.push(BudgetView {
            user_id: user_id.to_string(),
            period: period.as_str().to_string(),
            limit_usd: newest.limit_usd,
            used_usd: current.map(|row| row.used_usd).unwrap_or(0.0),
            reset_at: bucket_end(tz, period, now),
            created_at: newest.created_at.clone(),
            updated_at: newest.updated_at.clone(),
        });
    }
    views.sort_by(|a, b| a.period.cmp(&b.period));
    Ok(views)
}

/// Sets (or replaces) the `limit_usd` of one budget period for the current
/// bucket, audited as `budget.set`. `used_usd` is kept: spend already booked
/// still counts. The transaction is **write-first** (review m3): its first
/// statement takes SQLite's write lock and captures the previous limit in one
/// shot, so concurrent settlements can never fail with spurious
/// `SQLITE_BUSY_SNAPSHOT` upgrades.
///
/// Failure mode: [`MoneyError::Invalid`] for a non-finite/negative limit,
/// [`MoneyError::NotFound`] when the user does not exist.
pub async fn set_budget(
    pool: &SqlitePool,
    actor: &Actor<'_>,
    tz: Tz,
    user_id: &str,
    period: Period,
    limit_usd: f64,
) -> Result<BudgetView, MoneyError> {
    if !limit_usd.is_finite() || limit_usd < 0.0 {
        return Err(MoneyError::Invalid(
            "limit_usd must be a non-negative number".to_string(),
        ));
    }
    let now = Utc::now();
    let target = bucket_key(tz, period, now);
    let mut tx = pool.begin().await?;
    // Write-first anchor: grabs the write lock and returns this bucket's
    // previous limit (the audit detail) in one statement (review m3).
    let previous: Option<f64> = sqlx::query_scalar(
        "UPDATE budgets SET updated_at = updated_at \
         WHERE user_id = ? AND period = ? AND period_start = ? \
         RETURNING limit_usd",
    )
    .bind(user_id)
    .bind(period.as_str())
    .bind(&target)
    .fetch_optional(&mut *tx)
    .await?;
    user_exists(&mut tx, user_id).await?;
    sqlx::query(
        "INSERT INTO budgets \
           (id, user_id, period, period_start, limit_usd, used_usd, reset_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 0, ?, ?, ?) \
         ON CONFLICT (user_id, period, period_start) DO UPDATE SET \
           limit_usd = excluded.limit_usd, updated_at = excluded.updated_at",
    )
    .bind(pareto_core::ulid::new_id())
    .bind(user_id)
    .bind(period.as_str())
    .bind(&target)
    .bind(limit_usd)
    .bind(bucket_end(tz, period, now))
    .bind(ts(now))
    .bind(ts(now))
    .execute(&mut *tx)
    .await?;
    let detail = serde_json::json!({
        "period": period.as_str(),
        "limit_usd": limit_usd,
        "previous_limit_usd": previous,
    });
    catalog::audit(&mut tx, actor, "budget.set", "user", user_id, &detail).await?;
    tx.commit().await?;

    let row = sqlx::query_as::<_, BudgetView>(
        "SELECT user_id, period, limit_usd, used_usd, reset_at, created_at, updated_at \
         FROM budgets WHERE user_id = ? AND period = ? AND period_start = ?",
    )
    .bind(user_id)
    .bind(period.as_str())
    .bind(&target)
    .fetch_one(pool)
    .await?;
    Ok(row)
}

/// Removes one budget period's cap (unlimited again), audited as
/// `budget.clear`. Every bucket row of the period goes, so the limit is not
/// carried into later buckets either. Returns whether a row existed. The
/// `DELETE` is the transaction's first statement (write-first, review m3).
pub async fn clear_budget(
    pool: &SqlitePool,
    actor: &Actor<'_>,
    user_id: &str,
    period: Period,
) -> Result<bool, MoneyError> {
    let mut tx = pool.begin().await?;
    let deleted = sqlx::query("DELETE FROM budgets WHERE user_id = ? AND period = ?")
        .bind(user_id)
        .bind(period.as_str())
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if deleted > 0 {
        let detail = serde_json::json!({ "period": period.as_str() });
        catalog::audit(&mut tx, actor, "budget.clear", "user", user_id, &detail).await?;
    }
    tx.commit().await?;
    Ok(deleted > 0)
}

/// Lists a user's per-model token caps as current-period views (see
/// [`list_budgets`]): one entry per configured (model, period). Failure
/// mode: [`MoneyError::Db`].
pub async fn list_token_caps(
    pool: &SqlitePool,
    tz: Tz,
    user_id: &str,
) -> Result<Vec<TokenCapView>, MoneyError> {
    let now = Utc::now();
    let rows = {
        let mut conn = pool.acquire().await?;
        load_cap_rows(&mut conn, user_id, None).await?
    };
    // Group by (model, period); the map keeps the old `ORDER BY model_id,
    // period` listing order.
    let mut groups: BTreeMap<(&str, &str), Vec<&CapRow>> = BTreeMap::new();
    for row in &rows {
        groups
            .entry((row.model_id.as_str(), row.period.as_str()))
            .or_default()
            .push(row);
    }
    let mut views = Vec::new();
    for ((model_id, _), group) in &groups {
        let Some(newest) = group
            .iter()
            .max_by(|a, b| a.period_start.cmp(&b.period_start))
            .copied()
        else {
            continue;
        };
        let target = bucket_key(tz, newest.period, now);
        let current = group.iter().find(|row| row.period_start == target).copied();
        views.push(TokenCapView {
            user_id: user_id.to_string(),
            model_id: (*model_id).to_string(),
            period: newest.period.as_str().to_string(),
            limit_tokens: newest.limit_tokens,
            used_tokens: current.map(|row| row.used_tokens).unwrap_or(0),
            reset_at: bucket_end(tz, newest.period, now),
            created_at: newest.created_at.clone(),
            updated_at: newest.updated_at.clone(),
        });
    }
    Ok(views)
}

/// Sets (or replaces) one per-model token cap for the current bucket,
/// audited as `token_cap.set`. Write-first like [`set_budget`] (review m3).
///
/// Failure mode: [`MoneyError::Invalid`] for a negative limit,
/// [`MoneyError::NotFound`] when the user or model does not exist.
pub async fn set_token_cap(
    pool: &SqlitePool,
    actor: &Actor<'_>,
    tz: Tz,
    user_id: &str,
    model_id: &str,
    period: Period,
    limit_tokens: i64,
) -> Result<TokenCapView, MoneyError> {
    if limit_tokens < 0 {
        return Err(MoneyError::Invalid(
            "limit_tokens must not be negative".to_string(),
        ));
    }
    let now = Utc::now();
    let target = bucket_key(tz, period, now);
    let mut tx = pool.begin().await?;
    // Write-first anchor: grabs the write lock and returns this bucket's
    // previous limit in one statement (review m3).
    let previous: Option<i64> = sqlx::query_scalar(
        "UPDATE token_caps SET updated_at = updated_at \
         WHERE user_id = ? AND model_id = ? AND period = ? AND period_start = ? \
         RETURNING limit_tokens",
    )
    .bind(user_id)
    .bind(model_id)
    .bind(period.as_str())
    .bind(&target)
    .fetch_optional(&mut *tx)
    .await?;
    user_exists(&mut tx, user_id).await?;
    let model: Option<i64> = sqlx::query_scalar("SELECT 1 FROM models WHERE id = ?")
        .bind(model_id)
        .fetch_optional(&mut *tx)
        .await?;
    if model.is_none() {
        return Err(MoneyError::NotFound("model"));
    }
    sqlx::query(
        "INSERT INTO token_caps \
           (id, user_id, model_id, period, period_start, limit_tokens, used_tokens, reset_at, \
            created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, 0, ?, ?, ?) \
         ON CONFLICT (user_id, model_id, period, period_start) DO UPDATE SET \
           limit_tokens = excluded.limit_tokens, updated_at = excluded.updated_at",
    )
    .bind(pareto_core::ulid::new_id())
    .bind(user_id)
    .bind(model_id)
    .bind(period.as_str())
    .bind(&target)
    .bind(limit_tokens)
    .bind(bucket_end(tz, period, now))
    .bind(ts(now))
    .bind(ts(now))
    .execute(&mut *tx)
    .await?;
    let detail = serde_json::json!({
        "model_id": model_id,
        "period": period.as_str(),
        "limit_tokens": limit_tokens,
        "previous_limit_tokens": previous,
    });
    catalog::audit(&mut tx, actor, "token_cap.set", "user", user_id, &detail).await?;
    tx.commit().await?;

    let row = sqlx::query_as::<_, TokenCapView>(
        "SELECT user_id, model_id, period, limit_tokens, used_tokens, reset_at, created_at, \
                updated_at \
         FROM token_caps WHERE user_id = ? AND model_id = ? AND period = ? AND period_start = ?",
    )
    .bind(user_id)
    .bind(model_id)
    .bind(period.as_str())
    .bind(&target)
    .fetch_one(pool)
    .await?;
    Ok(row)
}

/// Removes one token cap (every bucket of the period), audited as
/// `token_cap.clear`. Returns whether a row existed. Write-first (review m3).
pub async fn clear_token_cap(
    pool: &SqlitePool,
    actor: &Actor<'_>,
    user_id: &str,
    model_id: &str,
    period: Period,
) -> Result<bool, MoneyError> {
    let mut tx = pool.begin().await?;
    let deleted =
        sqlx::query("DELETE FROM token_caps WHERE user_id = ? AND model_id = ? AND period = ?")
            .bind(user_id)
            .bind(model_id)
            .bind(period.as_str())
            .execute(&mut *tx)
            .await?
            .rows_affected();
    if deleted > 0 {
        let detail = serde_json::json!({ "model_id": model_id, "period": period.as_str() });
        catalog::audit(&mut tx, actor, "token_cap.clear", "user", user_id, &detail).await?;
    }
    tx.commit().await?;
    Ok(deleted > 0)
}

async fn user_exists(tx: &mut SqliteConnection, user_id: &str) -> Result<(), MoneyError> {
    let found: Option<i64> = sqlx::query_scalar("SELECT 1 FROM users WHERE id = ?")
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;
    if found.is_none() {
        return Err(MoneyError::NotFound("user"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Reservations (decision D7)
// ---------------------------------------------------------------------------

/// Why a reservation was refused; maps to `402 budget_exceeded` or
/// `429 token_cap_exceeded`.
#[derive(Debug, thiserror::Error)]
pub enum ReservationDenied {
    #[error("the {period} spend limit is exhausted")]
    Budget { period: Period },
    #[error("the {period} token limit for model {model_id} is exhausted")]
    TokenCap { period: Period, model_id: String },
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
}

/// What to reserve for one in-flight request.
#[derive(Debug, Clone)]
pub struct ReservationInput {
    pub request_id: String,
    pub user_id: String,
    pub api_key_id: Option<String>,
    /// First attempt's offering (the reservation's ledger row and the
    /// token-cap join; the USD estimate is priced on the first *priced*
    /// candidate, review m4).
    pub offering_id: String,
    /// First candidate's model (the token cap checked up front).
    pub model_id: String,
    pub estimated_tokens: i64,
    pub estimated_usd: f64,
}

/// Opens the reservation for one request, or refuses it.
///
/// The insert is the transaction's **first statement**, so the transaction
/// holds SQLite's write lock across the cap checks: two concurrent requests
/// can never both pass the same budget (the loser either waits and then sees
/// the winner's row, or gets a busy error). The check is `used + open > limit`
/// where the open sum includes the row just inserted — the spec's `used +
/// open + estimate > limit` without a double count.
///
/// Failure mode: [`ReservationDenied`] (`Budget`/`TokenCap` on refusal,
/// `Db` on storage failure); the transaction is rolled back on refusal so no
/// reservation row survives a denial.
pub async fn open_reservation(
    pool: &SqlitePool,
    tz: Tz,
    input: &ReservationInput,
) -> Result<(), ReservationDenied> {
    let now = Utc::now();
    let mut tx = pool.begin().await?;

    // Write-first: from here on the transaction serializes on the write lock.
    sqlx::query(
        "INSERT INTO reservations \
           (id, request_id, user_id, api_key_id, offering_id, estimated_tokens, estimated_usd, \
            created_at, status) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'open')",
    )
    .bind(pareto_core::ulid::new_id())
    .bind(&input.request_id)
    .bind(&input.user_id)
    .bind(&input.api_key_id)
    .bind(&input.offering_id)
    .bind(input.estimated_tokens)
    .bind(input.estimated_usd)
    .bind(ts(now))
    .execute(&mut *tx)
    .await?;

    let denied = check_caps(&mut tx, tz, input, now).await;
    match denied {
        Some(reason) => {
            tx.rollback().await?;
            Err(reason)
        }
        None => {
            tx.commit().await?;
            Ok(())
        }
    }
}

/// The cap checks run inside the reservation transaction (after the insert,
/// which already holds SQLite's write lock). Each configured period is gated
/// on the row of the *current* bucket: a bucket that does not exist yet is
/// created carrying the newest limit forward (the reset creates a new row —
/// review M1), so a period rollover can never drop a configured cap.
async fn check_caps(
    tx: &mut SqliteConnection,
    tz: Tz,
    input: &ReservationInput,
    now: DateTime<Utc>,
) -> Option<ReservationDenied> {
    // USD budgets: every configured period must have headroom in its current
    // bucket. The open-reservation sum already includes the row just
    // inserted, so the check is the spec's `used + open + estimate > limit`
    // without a double count.
    let budgets = match load_budget_rows(tx, &input.user_id).await {
        Ok(rows) => rows,
        Err(e) => return Some(ReservationDenied::Db(e)),
    };
    let open_usd: f64 = match sqlx::query_scalar(
        "SELECT COALESCE(SUM(estimated_usd), 0.0) FROM reservations \
         WHERE user_id = ? AND status = 'open'",
    )
    .bind(&input.user_id)
    .fetch_one(&mut *tx)
    .await
    {
        Ok(sum) => sum,
        Err(e) => return Some(ReservationDenied::Db(e)),
    };
    for period in PERIODS {
        let Some(newest) = newest_budget_row(&budgets, period) else {
            continue; // no cap configured for this period
        };
        let target = bucket_key(tz, period, now);
        let used = match budgets
            .iter()
            .find(|row| row.period == period && row.period_start == target)
        {
            Some(row) => row.used_usd,
            None => {
                // The reset: a fresh counter row for the new bucket, its
                // limit carried forward from the newest row.
                if let Err(e) = insert_budget_bucket(
                    tx,
                    &input.user_id,
                    period,
                    &target,
                    newest.limit_usd,
                    0.0,
                    bucket_end(tz, period, now),
                    now,
                )
                .await
                {
                    return Some(ReservationDenied::Db(e));
                }
                0.0
            }
        };
        if used + open_usd > newest.limit_usd {
            return Some(ReservationDenied::Budget { period });
        }
    }

    // Per-model token caps: the reservation's own model must have headroom.
    let caps = match load_cap_rows(tx, &input.user_id, Some(&input.model_id)).await {
        Ok(rows) => rows,
        Err(e) => return Some(ReservationDenied::Db(e)),
    };
    if !caps.is_empty() {
        let open_tokens: i64 = match sqlx::query_scalar(
            "SELECT COALESCE(SUM(r.estimated_tokens), 0) FROM reservations r \
             JOIN offerings o ON o.id = r.offering_id \
             WHERE r.user_id = ? AND r.status = 'open' AND o.model_id = ?",
        )
        .bind(&input.user_id)
        .bind(&input.model_id)
        .fetch_one(&mut *tx)
        .await
        {
            Ok(sum) => sum,
            Err(e) => return Some(ReservationDenied::Db(e)),
        };
        for period in PERIODS {
            let Some(newest) = newest_cap_row(&caps, period) else {
                continue;
            };
            let target = bucket_key(tz, period, now);
            let used = match caps
                .iter()
                .find(|row| row.period == period && row.period_start == target)
            {
                Some(row) => row.used_tokens,
                None => {
                    if let Err(e) = insert_cap_bucket(
                        tx,
                        &input.user_id,
                        &input.model_id,
                        period,
                        &target,
                        newest.limit_tokens,
                        0,
                        bucket_end(tz, period, now),
                        now,
                    )
                    .await
                    {
                        return Some(ReservationDenied::Db(e));
                    }
                    0
                }
            };
            if used + open_tokens > newest.limit_tokens {
                return Some(ReservationDenied::TokenCap {
                    period,
                    model_id: input.model_id.clone(),
                });
            }
        }
    }
    None
}

/// Cap twin of [`newest_budget_row`] (the model filter is applied at load).
fn newest_cap_row(rows: &[CapRow], period: Period) -> Option<&CapRow> {
    rows.iter()
        .filter(|row| row.period == period)
        .max_by(|a, b| a.period_start.cmp(&b.period_start))
}

/// Inserts a fresh `budgets` bucket row (the reset or the first row of a
/// straddling request's bucket). Failure mode: [`sqlx::Error`].
#[allow(clippy::too_many_arguments)]
async fn insert_budget_bucket(
    tx: &mut SqliteConnection,
    user_id: &str,
    period: Period,
    period_start: &str,
    limit_usd: f64,
    used_usd: f64,
    reset_at: Option<String>,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO budgets \
           (id, user_id, period, period_start, limit_usd, used_usd, reset_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(pareto_core::ulid::new_id())
    .bind(user_id)
    .bind(period.as_str())
    .bind(period_start)
    .bind(limit_usd)
    .bind(used_usd)
    .bind(reset_at.as_deref())
    .bind(ts(now))
    .bind(ts(now))
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Inserts a fresh `token_caps` bucket row. Failure mode: [`sqlx::Error`].
#[allow(clippy::too_many_arguments)]
async fn insert_cap_bucket(
    tx: &mut SqliteConnection,
    user_id: &str,
    model_id: &str,
    period: Period,
    period_start: &str,
    limit_tokens: i64,
    used_tokens: i64,
    reset_at: Option<String>,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO token_caps \
           (id, user_id, model_id, period, period_start, limit_tokens, used_tokens, reset_at, \
            created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(pareto_core::ulid::new_id())
    .bind(user_id)
    .bind(model_id)
    .bind(period.as_str())
    .bind(period_start)
    .bind(limit_tokens)
    .bind(used_tokens)
    .bind(reset_at.as_deref())
    .bind(ts(now))
    .bind(ts(now))
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// What settlement did with the request's reservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettleOutcome {
    /// Nothing to book: rejected requests never reserve, and a request whose
    /// reservation is already `settled` is never booked twice (the settle
    /// marker — review B1).
    NoReservation,
    /// The request consumed nothing; the estimate was released.
    Released,
    /// The request consumed usage; actuals were booked exactly once and the
    /// row settled.
    Settled,
}

/// What to book at settlement.
#[derive(Debug, Clone)]
pub struct SettleInput {
    pub request_id: String,
    pub user_id: String,
    /// The model actually used (its token caps are charged).
    pub model_id: Option<String>,
    /// The wall-clock start of the request: the bucket every period books
    /// into, even when that bucket already reset (review M1).
    pub started_at: DateTime<Utc>,
    /// The request consumed usage (it was sent upstream).
    pub billable: bool,
    /// Actual cost, `None` when unpriced (books 0 — never a silent 0 on the
    /// ledger itself, which keeps `cost_usd` NULL).
    pub cost_usd: Option<f64>,
    /// Actual total tokens consumed.
    pub tokens: i64,
}

/// Settles the request's reservation inside the caller's transaction: moves
/// it to `settled` (billable) or `released` (nothing consumed) and books the
/// actuals into the bucket derived from `started_at` of every configured
/// period.
///
/// **Exactly-once** (review B1): the `UPDATE ... WHERE status <> 'settled'
/// RETURNING id` is this transaction's first statement when the caller has
/// not written yet, so concurrent settlements serialize on SQLite's write
/// lock and only the first can claim the marker — a second settlement (or a
/// crash-and-retry) matches nothing and books nothing. Booking is keyed on
/// the marker, never on `status = 'open'`: a reservation the reconciler
/// released is still booked.
///
/// Failure mode: [`sqlx::Error`] — the caller rolls the whole settlement back,
/// so the reservation row and the ledger row commit together or not at all.
pub async fn settle_reservation(
    tx: &mut SqliteConnection,
    tz: Tz,
    input: &SettleInput,
) -> Result<SettleOutcome, sqlx::Error> {
    let now = Utc::now();
    let marker: Option<(String,)> = match input.billable {
        true => sqlx::query_as(
            "UPDATE reservations SET status = 'settled', settled_at = ? \
                 WHERE request_id = ? AND status <> 'settled' \
                 RETURNING id",
        ),
        false => sqlx::query_as(
            "UPDATE reservations SET status = 'released', released_at = ? \
                 WHERE request_id = ? AND status <> 'settled' \
                 RETURNING id",
        ),
    }
    .bind(ts(now))
    .bind(&input.request_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(_marker) = marker else {
        return Ok(SettleOutcome::NoReservation);
    };
    if !input.billable {
        return Ok(SettleOutcome::Released);
    }

    // Book the actuals into the bucket derived from `started_at` of every
    // configured period — including a bucket that already reset: its old row
    // still receives the spend (review M1). A non-negative cost and
    // saturating token math keep hostile actuals from crediting the ledger
    // (review M2).
    let cost = input.cost_usd.unwrap_or(0.0).max(0.0);
    let tokens = input.tokens.max(0);
    let budgets = load_budget_rows(&mut *tx, &input.user_id).await?;
    for period in PERIODS {
        let Some(newest) = newest_budget_row(&budgets, period) else {
            continue; // no cap configured for this period
        };
        let target = bucket_key(tz, period, input.started_at);
        match budgets
            .iter()
            .find(|row| row.period == period && row.period_start == target)
        {
            Some(row) => {
                let used_usd = row.used_usd + cost;
                sqlx::query("UPDATE budgets SET used_usd = ?, updated_at = ? WHERE id = ?")
                    .bind(used_usd)
                    .bind(ts(now))
                    .bind(&row.id)
                    .execute(&mut *tx)
                    .await?;
            }
            None => {
                // The request's bucket predates the current row (it started
                // just before a reset) — give it its own row, limit carried
                // forward like at any reset.
                insert_budget_bucket(
                    &mut *tx,
                    &input.user_id,
                    period,
                    &target,
                    newest.limit_usd,
                    cost,
                    bucket_end(tz, period, input.started_at),
                    now,
                )
                .await?;
            }
        }
    }

    if let Some(model_id) = &input.model_id {
        let caps = load_cap_rows(&mut *tx, &input.user_id, Some(model_id)).await?;
        for period in PERIODS {
            let Some(newest) = newest_cap_row(&caps, period) else {
                continue;
            };
            let target = bucket_key(tz, period, input.started_at);
            match caps
                .iter()
                .find(|row| row.period == period && row.period_start == target)
            {
                Some(row) => {
                    let used_tokens = row.used_tokens.saturating_add(tokens);
                    sqlx::query(
                        "UPDATE token_caps SET used_tokens = ?, updated_at = ? WHERE id = ?",
                    )
                    .bind(used_tokens)
                    .bind(ts(now))
                    .bind(&row.id)
                    .execute(&mut *tx)
                    .await?;
                }
                None => {
                    insert_cap_bucket(
                        &mut *tx,
                        &input.user_id,
                        model_id,
                        period,
                        &target,
                        newest.limit_tokens,
                        tokens,
                        bucket_end(tz, period, input.started_at),
                        now,
                    )
                    .await?;
                }
            }
        }
    }

    Ok(SettleOutcome::Settled)
}

/// Releases `open` reservations older than `cutoff`; the reconciler's core.
/// Releases stamp `released_at`, never `settled_at` (review nit) — and
/// because settlement books actuals for any non-`settled` reservation, a
/// release can never hide spend (review B1), it only frees headroom.
/// Returns how many rows were released. Failure mode: [`sqlx::Error`].
pub async fn release_stale(pool: &SqlitePool, cutoff: DateTime<Utc>) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE reservations SET status = 'released', released_at = ? \
         WHERE status = 'open' AND created_at < ?",
    )
    .bind(ts(Utc::now()))
    .bind(ts(cutoff))
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// The background reconciler: every [`RECONCILE_INTERVAL`] it releases
/// reservations that stayed open longer than [`reservation_ttl`] of the
/// configured `timeout_total` (crashed settlements, killed processes) so
/// their headroom cannot lock a budget forever. Errors are logged and
/// retried on the next tick.
pub fn spawn_reconciler(pool: SqlitePool, timeout_total: Duration) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let ttl = reservation_ttl(timeout_total);
        let mut ticker = tokio::time::interval(RECONCILE_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let cutoff = Utc::now() - chrono::Duration::from_std(ttl).unwrap_or_default();
            match release_stale(&pool, cutoff).await {
                Ok(0) => {}
                Ok(released) => {
                    tracing::info!(released, "released stale reservations");
                }
                Err(e) => tracing::error!(error = %e, "reservation reconciler failed"),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    async fn pool() -> (std::path::PathBuf, SqlitePool) {
        let dir =
            std::env::temp_dir().join(format!("gateway-money-{}", pareto_core::ulid::new_id()));
        let pool = crate::db::open(&dir.join("gateway.db"), &crate::test_support::TestAudit)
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

    fn reservation(
        request_id: &str,
        user_id: &str,
        offering_id: &str,
        model_id: &str,
        tokens: i64,
        usd: f64,
    ) -> ReservationInput {
        ReservationInput {
            request_id: request_id.to_string(),
            user_id: user_id.to_string(),
            api_key_id: None,
            offering_id: offering_id.to_string(),
            model_id: model_id.to_string(),
            estimated_tokens: tokens,
            estimated_usd: usd,
        }
    }

    #[tokio::test]
    async fn budget_reservation_rejects_when_exhausted() {
        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let model = seed_model(&pool).await;
        let offering = seed_offering(&pool, &model).await;
        let actor = Actor {
            user_id: &user,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };
        set_budget(&pool, &actor, Tz::UTC, &user, Period::Total, 1.0)
            .await
            .expect("budget");

        open_reservation(
            &pool,
            Tz::UTC,
            &reservation("req-1", &user, &offering, &model, 100, 0.5),
        )
        .await
        .expect("first reservation fits");
        let denied = open_reservation(
            &pool,
            Tz::UTC,
            &reservation("req-2", &user, &offering, &model, 100, 0.6),
        )
        .await
        .expect_err("second must not fit");
        assert!(
            matches!(
                denied,
                ReservationDenied::Budget {
                    period: Period::Total
                }
            ),
            "{denied:?}"
        );

        // The denial rolled back its row: no leaked reservation.
        let open: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM reservations WHERE status = 'open'")
                .fetch_one(&pool)
                .await
                .expect("count");
        assert_eq!(open, 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn two_concurrent_reservations_cannot_exceed_one_budget() {
        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let model = seed_model(&pool).await;
        let offering = seed_offering(&pool, &model).await;
        let actor = Actor {
            user_id: &user,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };
        // The limit admits exactly one of the two estimates.
        set_budget(&pool, &actor, Tz::UTC, &user, Period::Total, 1.0)
            .await
            .expect("budget");

        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for i in 0..2 {
            let pool = pool.clone();
            let barrier = barrier.clone();
            let input = reservation(&format!("race-{i}"), &user, &offering, &model, 100, 0.75);
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                open_reservation(&pool, Tz::UTC, &input).await
            }));
        }
        let mut outcomes = Vec::new();
        for handle in handles {
            outcomes.push(handle.await.expect("join"));
        }
        let ok = outcomes.iter().filter(|result| result.is_ok()).count();
        let denied = outcomes
            .iter()
            .filter(|result| matches!(result, Err(ReservationDenied::Budget { .. })))
            .count();
        assert_eq!(ok, 1, "exactly one request may reserve: {outcomes:?}");
        assert_eq!(denied, 1, "the other is refused: {outcomes:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn token_cap_reservation_rejects_when_exhausted() {
        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let model = seed_model(&pool).await;
        let offering = seed_offering(&pool, &model).await;
        let actor = Actor {
            user_id: &user,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };
        set_token_cap(&pool, &actor, Tz::UTC, &user, &model, Period::Day, 1000)
            .await
            .expect("cap");

        open_reservation(
            &pool,
            Tz::UTC,
            &reservation("cap-1", &user, &offering, &model, 600, 0.0),
        )
        .await
        .expect("first fits");
        let denied = open_reservation(
            &pool,
            Tz::UTC,
            &reservation("cap-2", &user, &offering, &model, 500, 0.0),
        )
        .await
        .expect_err("second must not fit");
        assert!(
            matches!(
                denied,
                ReservationDenied::TokenCap {
                    period: Period::Day,
                    ..
                }
            ),
            "{denied:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn settling_books_actuals_and_frees_the_reservation() {
        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let model = seed_model(&pool).await;
        let offering = seed_offering(&pool, &model).await;
        let actor = Actor {
            user_id: &user,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };
        set_budget(&pool, &actor, Tz::UTC, &user, Period::Total, 10.0)
            .await
            .expect("budget");
        set_token_cap(&pool, &actor, Tz::UTC, &user, &model, Period::Total, 10_000)
            .await
            .expect("cap");

        open_reservation(
            &pool,
            Tz::UTC,
            &reservation("s-1", &user, &offering, &model, 900, 1.0),
        )
        .await
        .expect("reserve");

        let mut tx = pool.begin().await.expect("tx");
        let outcome = settle_reservation(
            &mut tx,
            Tz::UTC,
            &SettleInput {
                request_id: "s-1".to_string(),
                user_id: user.clone(),
                model_id: Some(model.clone()),
                started_at: Utc::now(),
                billable: true,
                cost_usd: Some(2.5),
                tokens: 800,
            },
        )
        .await
        .expect("settle");
        tx.commit().await.expect("commit");
        assert_eq!(outcome, SettleOutcome::Settled);

        let (used, budget_reset): (f64, Option<String>) =
            sqlx::query_as("SELECT used_usd, reset_at FROM budgets WHERE user_id = ?")
                .bind(&user)
                .fetch_one(&pool)
                .await
                .expect("budget row");
        assert_eq!(used, 2.5);
        assert_eq!(budget_reset, None, "total never resets");
        let (tokens_used,): (i64,) =
            sqlx::query_as("SELECT used_tokens FROM token_caps WHERE user_id = ?")
                .bind(&user)
                .fetch_one(&pool)
                .await
                .expect("cap row");
        assert_eq!(tokens_used, 800);

        let (status, settled_at): (String, Option<String>) =
            sqlx::query_as("SELECT status, settled_at FROM reservations WHERE request_id = 's-1'")
                .fetch_one(&pool)
                .await
                .expect("reservation row");
        assert_eq!(status, "settled");
        assert!(settled_at.is_some());

        // Settling again must not double-book anything.
        let mut tx = pool.begin().await.expect("tx");
        let outcome = settle_reservation(
            &mut tx,
            Tz::UTC,
            &SettleInput {
                request_id: "s-1".to_string(),
                user_id: user.clone(),
                model_id: Some(model.clone()),
                started_at: Utc::now(),
                billable: true,
                cost_usd: Some(2.5),
                tokens: 800,
            },
        )
        .await
        .expect("second settle");
        tx.commit().await.expect("commit");
        assert_eq!(outcome, SettleOutcome::NoReservation);
        let used: f64 = sqlx::query_scalar("SELECT used_usd FROM budgets WHERE user_id = ?")
            .bind(&user)
            .fetch_one(&pool)
            .await
            .expect("budget row");
        assert_eq!(used, 2.5, "no double-settle");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn releasing_frees_headroom_without_booking() {
        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let model = seed_model(&pool).await;
        let offering = seed_offering(&pool, &model).await;
        let actor = Actor {
            user_id: &user,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };
        set_budget(&pool, &actor, Tz::UTC, &user, Period::Total, 1.0)
            .await
            .expect("budget");

        open_reservation(
            &pool,
            Tz::UTC,
            &reservation("r-1", &user, &offering, &model, 100, 0.6),
        )
        .await
        .expect("reserve");
        let mut tx = pool.begin().await.expect("tx");
        let outcome = settle_reservation(
            &mut tx,
            Tz::UTC,
            &SettleInput {
                request_id: "r-1".to_string(),
                user_id: user.clone(),
                model_id: Some(model.clone()),
                started_at: Utc::now(),
                billable: false,
                cost_usd: None,
                tokens: 0,
            },
        )
        .await
        .expect("release");
        tx.commit().await.expect("commit");
        assert_eq!(outcome, SettleOutcome::Released);

        // The released estimate frees the headroom and books nothing.
        open_reservation(
            &pool,
            Tz::UTC,
            &reservation("r-2", &user, &offering, &model, 100, 0.9),
        )
        .await
        .expect("headroom is free again");
        let used: f64 = sqlx::query_scalar("SELECT used_usd FROM budgets WHERE user_id = ?")
            .bind(&user)
            .fetch_one(&pool)
            .await
            .expect("budget row");
        assert_eq!(used, 0.0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn reconciler_releases_stale_reservations_and_prevents_lockout() {
        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let model = seed_model(&pool).await;
        let offering = seed_offering(&pool, &model).await;
        let actor = Actor {
            user_id: &user,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };
        set_budget(&pool, &actor, Tz::UTC, &user, Period::Total, 1.0)
            .await
            .expect("budget");

        open_reservation(
            &pool,
            Tz::UTC,
            &reservation("stale", &user, &offering, &model, 100, 0.9),
        )
        .await
        .expect("reserve");
        // The next request is blocked while the stale row is open.
        open_reservation(
            &pool,
            Tz::UTC,
            &reservation("next", &user, &offering, &model, 100, 0.2),
        )
        .await
        .expect_err("locked out by the open reservation");

        // Age the row past the TTL and reconcile.
        sqlx::query("UPDATE reservations SET created_at = '2020-01-01T00:00:00.000Z' WHERE request_id = 'stale'")
            .execute(&pool)
            .await
            .expect("age the row");
        let ttl = reservation_ttl(Duration::from_secs(600));
        let cutoff = Utc::now() - chrono::Duration::from_std(ttl).unwrap_or_default();
        let released = release_stale(&pool, cutoff).await.expect("reconcile");
        assert_eq!(released, 1);

        // No lockout: the headroom is available again and nothing was booked.
        open_reservation(
            &pool,
            Tz::UTC,
            &reservation("next", &user, &offering, &model, 100, 0.9),
        )
        .await
        .expect("reconciler prevents lockout");
        let used: f64 = sqlx::query_scalar("SELECT used_usd FROM budgets WHERE user_id = ?")
            .bind(&user)
            .fetch_one(&pool)
            .await
            .expect("budget row");
        assert_eq!(used, 0.0);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn budget_and_cap_mutations_are_audited_and_validated() {
        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let model = seed_model(&pool).await;
        let actor = Actor {
            user_id: &user,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };

        let budget = set_budget(&pool, &actor, Tz::UTC, &user, Period::Day, 3.5)
            .await
            .expect("set budget");
        assert_eq!(budget.limit_usd, 3.5);
        assert_eq!(budget.used_usd, 0.0);
        assert!(budget.reset_at.is_some(), "day budgets reset");

        let updated = set_budget(&pool, &actor, Tz::UTC, &user, Period::Day, 9.0)
            .await
            .expect("update budget");
        assert_eq!(updated.limit_usd, 9.0);

        assert!(
            set_budget(&pool, &actor, Tz::UTC, &user, Period::Day, -1.0)
                .await
                .is_err(),
            "negative limits are rejected"
        );
        assert!(
            set_budget(&pool, &actor, Tz::UTC, "missing-user", Period::Day, 1.0)
                .await
                .is_err(),
            "unknown users are rejected"
        );

        let cap = set_token_cap(&pool, &actor, Tz::UTC, &user, &model, Period::Total, 500)
            .await
            .expect("set cap");
        assert_eq!(cap.used_tokens, 0);
        assert_eq!(cap.reset_at, None);

        assert!(
            clear_budget(&pool, &actor, &user, Period::Day)
                .await
                .expect("clear")
        );
        assert!(
            !clear_budget(&pool, &actor, &user, Period::Day)
                .await
                .expect("second clear")
        );

        let actions: Vec<String> = sqlx::query_scalar("SELECT action FROM audit_log ORDER BY id")
            .fetch_all(&pool)
            .await
            .expect("audit rows");
        assert_eq!(
            actions,
            ["budget.set", "budget.set", "token_cap.set", "budget.clear"]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn settle_books_actuals_once_even_after_a_reconciler_release() {
        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let model = seed_model(&pool).await;
        let offering = seed_offering(&pool, &model).await;
        let actor = Actor {
            user_id: &user,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };
        set_budget(&pool, &actor, Tz::UTC, &user, Period::Total, 10.0)
            .await
            .expect("budget");
        set_token_cap(&pool, &actor, Tz::UTC, &user, &model, Period::Total, 10_000)
            .await
            .expect("cap");
        open_reservation(
            &pool,
            Tz::UTC,
            &reservation("mid-flight", &user, &offering, &model, 900, 1.0),
        )
        .await
        .expect("reserve");

        // The reconciler releases the row while the request is still running
        // (simulated by aging it past the TTL).
        sqlx::query("UPDATE reservations SET created_at = '2020-01-01T00:00:00.000Z'")
            .execute(&pool)
            .await
            .expect("age the row");
        let ttl = reservation_ttl(Duration::from_secs(600));
        let cutoff = Utc::now() - chrono::Duration::from_std(ttl).unwrap_or_default();
        assert_eq!(release_stale(&pool, cutoff).await.expect("reconcile"), 1);

        // Booking is keyed on the settle marker, not on `status = 'open'`:
        // actuals land exactly once even though the row is `released`
        // (review B1).
        let settle = |cost: f64, tokens: i64| SettleInput {
            request_id: "mid-flight".to_string(),
            user_id: user.clone(),
            model_id: Some(model.clone()),
            started_at: Utc::now(),
            billable: true,
            cost_usd: Some(cost),
            tokens,
        };
        let mut tx = pool.begin().await.expect("tx");
        let outcome = settle_reservation(&mut tx, Tz::UTC, &settle(2.5, 800))
            .await
            .expect("settle");
        tx.commit().await.expect("commit");
        assert_eq!(outcome, SettleOutcome::Settled);

        // A second settle books nothing.
        let mut tx = pool.begin().await.expect("tx");
        let outcome = settle_reservation(&mut tx, Tz::UTC, &settle(2.5, 800))
            .await
            .expect("second settle");
        tx.commit().await.expect("commit");
        assert_eq!(outcome, SettleOutcome::NoReservation);

        let used: f64 = sqlx::query_scalar("SELECT used_usd FROM budgets WHERE user_id = ?")
            .bind(&user)
            .fetch_one(&pool)
            .await
            .expect("budget row");
        assert_eq!(used, 2.5, "booked exactly once");
        let tokens_used: i64 =
            sqlx::query_scalar("SELECT used_tokens FROM token_caps WHERE user_id = ?")
                .bind(&user)
                .fetch_one(&pool)
                .await
                .expect("cap row");
        assert_eq!(tokens_used, 800, "booked exactly once");
        let (status, settled_at): (String, Option<String>) = sqlx::query_as(
            "SELECT status, settled_at FROM reservations WHERE request_id = 'mid-flight'",
        )
        .fetch_one(&pool)
        .await
        .expect("reservation row");
        assert_eq!(status, "settled");
        assert!(settled_at.is_some(), "settled rows stamp settled_at");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn concurrent_settlements_book_the_actuals_exactly_once() {
        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let model = seed_model(&pool).await;
        let offering = seed_offering(&pool, &model).await;
        let actor = Actor {
            user_id: &user,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };
        set_budget(&pool, &actor, Tz::UTC, &user, Period::Total, 10.0)
            .await
            .expect("budget");
        open_reservation(
            &pool,
            Tz::UTC,
            &reservation("race", &user, &offering, &model, 100, 1.0),
        )
        .await
        .expect("reserve");

        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let pool = pool.clone();
            let barrier = barrier.clone();
            let user = user.clone();
            let model = model.clone();
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                let mut tx = pool.begin().await.expect("tx");
                let outcome = settle_reservation(
                    &mut tx,
                    Tz::UTC,
                    &SettleInput {
                        request_id: "race".to_string(),
                        user_id: user,
                        model_id: Some(model),
                        started_at: Utc::now(),
                        billable: true,
                        cost_usd: Some(3.0),
                        tokens: 500,
                    },
                )
                .await
                .expect("settle");
                tx.commit().await.expect("commit");
                outcome
            }));
        }
        let mut outcomes = Vec::new();
        for handle in handles {
            outcomes.push(handle.await.expect("join"));
        }
        let settled = outcomes
            .iter()
            .filter(|outcome| **outcome == SettleOutcome::Settled)
            .count();
        let skipped = outcomes
            .iter()
            .filter(|outcome| **outcome == SettleOutcome::NoReservation)
            .count();
        assert_eq!(settled, 1, "exactly one settlement books: {outcomes:?}");
        assert_eq!(skipped, 1, "the other finds the marker gone: {outcomes:?}");

        let used: f64 = sqlx::query_scalar("SELECT used_usd FROM budgets WHERE user_id = ?")
            .bind(&user)
            .fetch_one(&pool)
            .await
            .expect("budget row");
        assert_eq!(used, 3.0, "no double booking");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn period_straddling_spend_books_into_its_start_bucket() {
        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let model = seed_model(&pool).await;
        let offering = seed_offering(&pool, &model).await;
        let actor = Actor {
            user_id: &user,
            ip: "127.0.0.1",
            audit: &crate::test_support::TestAudit,
        };
        set_budget(&pool, &actor, Tz::UTC, &user, Period::Day, 5.0)
            .await
            .expect("budget");

        // A slow request starting at 23:59 and a tiny one one second after
        // midnight, both reserved while their buckets were current.
        open_reservation(
            &pool,
            Tz::UTC,
            &reservation("slow", &user, &offering, &model, 900, 1.0),
        )
        .await
        .expect("reserve slow");
        open_reservation(
            &pool,
            Tz::UTC,
            &reservation("tiny", &user, &offering, &model, 10, 0.1),
        )
        .await
        .expect("reserve tiny");

        let started = |day: u32, hour: u32, minute: u32, second: u32| {
            Utc.with_ymd_and_hms(2020, 1, day, hour, minute, second)
                .unwrap()
        };
        let settle =
            |request_id: &str, started_at: DateTime<Utc>, cost: f64, tokens: i64| SettleInput {
                request_id: request_id.to_string(),
                user_id: user.clone(),
                model_id: Some(model.clone()),
                started_at,
                billable: true,
                cost_usd: Some(cost),
                tokens,
            };

        // The tiny request settles first (at 00:00:02): its bucket opens.
        let mut tx = pool.begin().await.expect("tx");
        settle_reservation(
            &mut tx,
            Tz::UTC,
            &settle("tiny", started(6, 0, 0, 1), 0.1, 5),
        )
        .await
        .expect("settle tiny");
        tx.commit().await.expect("commit");

        // The slow request settles after midnight: its big cost is charged
        // to the day bucket of 23:59 and today's bucket is unaffected by it
        // (review M1 — the old code skipped it entirely).
        let mut tx = pool.begin().await.expect("tx");
        settle_reservation(
            &mut tx,
            Tz::UTC,
            &settle("slow", started(5, 23, 59, 0), 4.0, 800),
        )
        .await
        .expect("settle slow");
        tx.commit().await.expect("commit");

        let buckets: Vec<(String, f64, f64)> = sqlx::query_as(
            "SELECT period_start, limit_usd, used_usd FROM budgets \
             WHERE user_id = ? AND period = 'day' ORDER BY period_start",
        )
        .bind(&user)
        .fetch_all(&pool)
        .await
        .expect("bucket rows");
        let find = |bucket: &str| {
            buckets
                .iter()
                .find(|(start, _, _)| start == bucket)
                .map(|(_, limit, used)| (*limit, *used))
        };
        assert_eq!(
            find("2020-01-05T00:00:00.000Z"),
            Some((5.0, 4.0)),
            "the big cost lands in the 23:59 bucket"
        );
        assert_eq!(
            find("2020-01-06T00:00:00.000Z"),
            Some((5.0, 0.1)),
            "the 00:00 bucket keeps only the tiny request"
        );
        // The bucket `set_budget` created for the real current period is
        // untouched and the limit carried into every bucket (no reset can
        // drop the cap).
        let others: Vec<&(String, f64, f64)> = buckets
            .iter()
            .filter(|(start, _, _)| !start.starts_with("2020-01"))
            .collect();
        assert_eq!(others.len(), 1);
        assert_eq!(others[0].2, 0.0, "the current bucket is unaffected");
        assert_eq!(others[0].1, 5.0, "the limit is carried forward");

        // And the API view shows the current period, not the straddled spend.
        let views = list_budgets(&pool, Tz::UTC, &user).await.expect("views");
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].limit_usd, 5.0);
        assert_eq!(views[0].used_usd, 0.0, "current bucket only");
        assert!(views[0].reset_at.is_some(), "day budgets reset");
        std::fs::remove_dir_all(&dir).ok();
    }
}
