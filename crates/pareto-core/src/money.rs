//! Engine money: cost computation and period math (M4).
//!
//! This is the engine half of the former `money` module (ADR 0008,
//! SPLIT_PLAN.md §1): the subset-aware provider-cost rule (D10/D22) and the
//! `Period` calendar with its local-day bucket keys. Dollar budgets, token
//! caps, the reservation ledger and the reconciler are the gateway's
//! accounting and live in `pareto_gateway::money`, which imports the period
//! math below.

use std::time::Duration;

use chrono::{DateTime, Datelike, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;

use crate::catalog::PriceRow;
use crate::upstream::sse::Usage;

/// A spend-cap period. `Total` accumulates forever and never resets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Period {
    Day,
    Week,
    Month,
    Total,
}

impl Period {
    /// Parses `day`/`week`/`month`/`total`; `None` for anything else.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "day" => Some(Self::Day),
            "week" => Some(Self::Week),
            "month" => Some(Self::Month),
            "total" => Some(Self::Total),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
            Self::Total => "total",
        }
    }
}

impl std::fmt::Display for Period {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Floor of [`reservation_ttl`]: the default headroom hold for requests whose
/// total timeout is shorter than ten minutes.
pub const MIN_RESERVATION_TTL: Duration = Duration::from_secs(10 * 60);
/// How often the reservation reconciler runs.
pub const RECONCILE_INTERVAL: Duration = Duration::from_secs(60);

/// The reservation age after which the reconciler releases an `open` row:
/// `max(10 min, timeout_total + 5 min)` — **strictly greater** than the
/// request's total timeout, so the reconciler can never race a live request
/// (review B1). Releasing only frees the headroom of crashed settlements;
/// actuals are booked even for a released reservation.
pub fn reservation_ttl(timeout_total: Duration) -> Duration {
    timeout_total
        .saturating_add(Duration::from_secs(5 * 60))
        .max(MIN_RESERVATION_TTL)
}

/// The `period_start` of every `total` row: `total` has no buckets and never
/// resets, so all its rows share one sentinel key.
pub const TOTAL_BUCKET: &str = "1970-01-01T00:00:00.000Z";

/// UTC timestamp in the shape this module writes (SQLite `strftime` shape).
pub fn ts(at: DateTime<Utc>) -> String {
    at.format(crate::time::TS_FMT).to_string()
}

/// The local-date day key (`YYYY-MM-DD`) of `at` in `tz`; the rollup key.
pub fn day_key(tz: Tz, at: DateTime<Utc>) -> String {
    at.with_timezone(&tz)
        .date_naive()
        .format("%Y-%m-%d")
        .to_string()
}

/// Converts a local wall-clock time in `tz` to UTC. Skipped wall times (a DST
/// spring-forward gap, e.g. midnight in America/Santiago) resolve to the
/// first instant after the gap.
fn local_to_utc(tz: Tz, naive: NaiveDateTime) -> DateTime<Utc> {
    let direct = tz
        .from_local_datetime(&naive)
        .earliest()
        .map(|value| value.with_timezone(&Utc));
    if let Some(value) = direct {
        return value;
    }
    // The wall time does not exist: the instant one hour later always does.
    let fallback = tz
        .from_local_datetime(&(naive + chrono::Duration::hours(1)))
        .earliest()
        .map(|value| value.with_timezone(&Utc));
    // Only unreachable for pathological timezone data; UTC keeps the ledger
    // moving instead of panicking on a request path.
    fallback.unwrap_or_else(|| Utc.from_utc_datetime(&naive))
}

/// Start (inclusive, UTC) of the `period` bucket containing `at`.
/// `None` for `Total`, which has no boundaries.
pub fn period_start(tz: Tz, period: Period, at: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let local = at.with_timezone(&tz).date_naive();
    let start_naive = match period {
        Period::Day => local.and_hms_opt(0, 0, 0),
        Period::Week => {
            let back = local.weekday().num_days_from_monday() as u64;
            (local - chrono::Duration::days(back as i64)).and_hms_opt(0, 0, 0)
        }
        Period::Month => local.with_day(1)?.and_hms_opt(0, 0, 0),
        Period::Total => return None,
    }?;
    Some(local_to_utc(tz, start_naive))
}

/// End (exclusive, UTC) of the `period` bucket containing `at`; the instant
/// the bucket resets. `None` for `Total`.
pub fn period_end(tz: Tz, period: Period, at: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let local = at.with_timezone(&tz).date_naive();
    let end_naive = match period {
        Period::Day => (local + chrono::Duration::days(1)).and_hms_opt(0, 0, 0),
        Period::Week => {
            let forward = 7 - local.weekday().num_days_from_monday() as i64;
            (local + chrono::Duration::days(forward)).and_hms_opt(0, 0, 0)
        }
        Period::Month => month_start_date(local.year(), local.month() + 1).and_hms_opt(0, 0, 0),
        Period::Total => return None,
    }?;
    Some(local_to_utc(tz, end_naive))
}

/// The first day of `month` of `year`, normalizing month 13 to January of the
/// next year.
fn month_start_date(year: i32, month: u32) -> chrono::NaiveDate {
    let (year, month) = if month == 13 {
        (year + 1, 1)
    } else {
        (year, month)
    };
    chrono::NaiveDate::from_ymd_opt(year, month, 1).unwrap_or(chrono::NaiveDate::MIN)
}

/// The ledger key of the `period` bucket containing `at`: the UTC start of
/// the bucket (the [`TOTAL_BUCKET`] sentinel for `total`). This is what
/// `budgets.period_start` / `token_caps.period_start` hold.
pub fn bucket_key(tz: Tz, period: Period, at: DateTime<Utc>) -> String {
    period_start(tz, period, at)
        .map(ts)
        .unwrap_or_else(|| TOTAL_BUCKET.to_string())
}

/// The end of `at`'s `period` bucket (the instant the row's counter would
/// reset — shown as `reset_at`); `None` for `total`.
pub fn bucket_end(tz: Tz, period: Period, at: DateTime<Utc>) -> Option<String> {
    period_end(tz, period, at).map(ts)
}

// ---------------------------------------------------------------------------
// Cost (decision D10, subset-aware per D22)
// ---------------------------------------------------------------------------

/// The outcome of pricing one request.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cost {
    /// USD cost; `None` when it cannot be computed (unpriced or unknown
    /// usage) — never a silent 0.
    pub cost_usd: Option<f64>,
    /// `true` when no used part was left unpriced: every used token has an
    /// applicable price (a subset may have inherited its superset's price,
    /// D22). `false` whenever `cost_usd` is `None`, and also when a used
    /// part had no applicable price and contributed 0 (the cost understates
    /// it).
    pub priced: bool,
}

/// Prices one settled usage against the offering's price row.
///
/// The five usage components are billed as the non-overlapping parts of
/// OpenAI-style usage (D22): `cache_read` is subtracted from `input` and
/// `reasoning` from `output`, every term clamped at zero. A part whose own
/// price is missing falls back to its superset's price (`cache_read` →
/// `input_per_m`, `reasoning` → `output_per_m`); a used part with no
/// applicable price contributes 0 and flags `priced = false`. Usage counts
/// are clamped to be non-negative here as well as at parse time (review M2),
/// and the result is clamped at zero, so no hostile input can credit a
/// budget.
///
/// Failure modes (all `cost_usd = None`, `priced = false`): no price row, a
/// price row with no known component at all, or a usage whose token counts
/// are entirely unknown. A request that consumed nothing (`usage` is `None`)
/// costs exactly 0 and is fully priced.
pub fn compute_cost(price: Option<&PriceRow>, usage: Option<&Usage>) -> Cost {
    let Some(usage) = usage else {
        return Cost {
            cost_usd: Some(0.0),
            priced: true,
        };
    };
    let Some(price) = price else {
        return Cost {
            cost_usd: None,
            priced: false,
        };
    };

    // Non-negative counts; a negative upstream count is garbage and clamps
    // to 0 (review M2).
    let count = |value: Option<i64>| value.unwrap_or(0).max(0);
    let input = count(usage.input_tokens);
    let output = count(usage.output_tokens);
    let cache_read = count(usage.cache_read_tokens);
    let cache_write = count(usage.cache_write_tokens);
    let reasoning = count(usage.reasoning_tokens);

    let any_usage_known = [
        usage.input_tokens,
        usage.output_tokens,
        usage.cache_read_tokens,
        usage.cache_write_tokens,
        usage.reasoning_tokens,
    ]
    .iter()
    .any(Option::is_some);
    let any_price_known = [
        price.input_per_m,
        price.output_per_m,
        price.cache_read_per_m,
        price.cache_write_per_m,
        price.reasoning_per_m,
    ]
    .iter()
    .any(Option::is_some)
        || price.request_fee.is_some();
    if !any_usage_known || !any_price_known {
        return Cost {
            cost_usd: None,
            priced: false,
        };
    }

    // Non-overlapping parts with their applicable prices (D22).
    let parts: [(i64, Option<f64>); 5] = [
        (input.saturating_sub(cache_read).max(0), price.input_per_m),
        (cache_read, price.cache_read_per_m.or(price.input_per_m)),
        (cache_write, price.cache_write_per_m),
        (output.saturating_sub(reasoning).max(0), price.output_per_m),
        (reasoning, price.reasoning_per_m.or(price.output_per_m)),
    ];

    let mut per_m = 0.0;
    let mut priced = true;
    for (tokens, part_price) in parts {
        match part_price {
            Some(part_price) => per_m += tokens as f64 * part_price,
            // No applicable price on a used part contributes 0 and marks the
            // cost incomplete (the spec's `priced = 0` flag).
            None if tokens > 0 => priced = false,
            None => {}
        }
    }
    // A missing `request_fee` means "no per-request fee": sources that charge
    // one publish it (OpenRouter emits a literal 0), so it never degrades
    // `priced` and only contributes when known. The result is clamped at
    // zero: a price row with a negative entry can only waive, never credit.
    let cost_usd = (per_m / 1_000_000.0 + price.request_fee.unwrap_or(0.0)).max(0.0);
    Cost {
        cost_usd: Some(cost_usd),
        priced,
    }
}

/// Total tokens of a settled usage (all five components, unknown = 0).
/// Non-negative and saturating: hostile counts can never make it negative or
/// wrap (review M2).
pub fn total_tokens(usage: &Usage) -> i64 {
    [
        usage.input_tokens,
        usage.output_tokens,
        usage.cache_read_tokens,
        usage.cache_write_tokens,
        usage.reasoning_tokens,
    ]
    .iter()
    .fold(0i64, |sum, count| {
        sum.saturating_add(count.unwrap_or(0).max(0))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(
        offering_id: &str,
        input: Option<f64>,
        output: Option<f64>,
        cache_read: Option<f64>,
        cache_write: Option<f64>,
        reasoning: Option<f64>,
        request_fee: Option<f64>,
    ) -> PriceRow {
        PriceRow {
            offering_id: offering_id.to_string(),
            input_per_m: input,
            output_per_m: output,
            cache_read_per_m: cache_read,
            cache_write_per_m: cache_write,
            reasoning_per_m: reasoning,
            request_fee,
            variable_price: 0,
            currency: "USD".to_string(),
            source: "manual".to_string(),
            source_url: None,
            fetched_at: None,
            updated_by: None,
            created_at: "2026-01-01T00:00:00.000Z".to_string(),
            updated_at: "2026-01-01T00:00:00.000Z".to_string(),
        }
    }

    #[test]
    fn cost_math_covers_every_price_component() {
        let price = row(
            "off",
            Some(2.5),
            Some(10.0),
            Some(0.5),
            Some(2.0),
            Some(5.0),
            Some(0.0004),
        );
        // Non-overlapping parts (D22): 1M uncached input, 1M cached input,
        // 1M cache-write, 1M plain output, 1M reasoning.
        let usage = Usage {
            input_tokens: Some(2_000_000),
            output_tokens: Some(2_000_000),
            cache_read_tokens: Some(1_000_000),
            cache_write_tokens: Some(1_000_000),
            reasoning_tokens: Some(1_000_000),
            reported_cost_usd: None,
        };
        // (2.5 + 0.5 + 2 + 10 + 5) + 0.0004
        let cost = compute_cost(Some(&price), Some(&usage));
        assert_eq!(cost.cost_usd, Some(20.0004));
        assert!(cost.priced);

        // Fully overlapping counts are billed once, never twice (review M3):
        // every input token is cached and every output token is reasoning.
        let overlapping = Usage {
            input_tokens: Some(1_000_000),
            output_tokens: Some(1_000_000),
            cache_read_tokens: Some(1_000_000),
            cache_write_tokens: Some(0),
            reasoning_tokens: Some(1_000_000),
            reported_cost_usd: None,
        };
        // 0*2.5 + 1M*0.5 + 0*2 + 0*10 + 1M*5 + 0.0004
        let cost = compute_cost(Some(&price), Some(&overlapping));
        assert_eq!(cost.cost_usd, Some(5.5004));
        assert!(cost.priced, "every part has an applicable price");
    }

    #[test]
    fn subset_prices_fall_back_to_their_superset_price() {
        // reasoning priced NULL + reasoning used → the row is still fully
        // priced when output_per_m exists (D22): the reasoning part falls
        // back to the output price. Same for cached input vs the input price.
        let price = row("off", Some(2.5), Some(10.0), None, None, None, None);
        let usage = Usage {
            input_tokens: Some(1_000_000),
            output_tokens: Some(1_000_000),
            cache_read_tokens: Some(1_000_000),
            cache_write_tokens: None,
            reasoning_tokens: Some(1_000_000),
            reported_cost_usd: None,
        };
        // 0*2.5 (all input cached) + 1M*2.5 (fallback) + 0*10 + 1M*10
        // (fallback)
        let cost = compute_cost(Some(&price), Some(&usage));
        assert_eq!(cost.cost_usd, Some(12.5));
        assert!(
            cost.priced,
            "missing subset prices inherit the superset price; no false priced=0"
        );

        // Without any applicable price the used part contributes 0 and flags
        // the row incomplete.
        let blank = row("off", None, None, None, None, None, None);
        let cost = compute_cost(Some(&blank), Some(&usage));
        assert_eq!(cost.cost_usd, None, "no known price at all is unpriced");
        assert!(!cost.priced);
    }

    #[test]
    fn hostile_usage_counts_never_credit_or_overflow() {
        // Negative and absurd counts (review M2): the cost can only debit and
        // the token sum is saturating — never negative, never a panic.
        let price = row("off", Some(2.5), Some(10.0), None, None, None, None);
        let hostile = Usage {
            input_tokens: Some(-5_000_000),
            output_tokens: Some(i64::MAX),
            cache_read_tokens: Some(i64::MIN),
            cache_write_tokens: None,
            reasoning_tokens: Some(i64::MAX),
            reported_cost_usd: None,
        };
        let cost = compute_cost(Some(&price), Some(&hostile))
            .cost_usd
            .expect("priced");
        assert!(cost.is_finite(), "no overflow: {cost}");
        assert!(cost >= 0.0, "hostile counts can only debit: {cost}");

        let total = total_tokens(&hostile);
        assert!(total >= 0, "saturating sum stays non-negative: {total}");
        assert_eq!(total, i64::MAX, "the sum saturates instead of wrapping");

        // The extreme edge: every count at i64::MAX still prices finitely.
        let extreme = Usage {
            input_tokens: Some(i64::MAX),
            output_tokens: Some(i64::MAX),
            cache_read_tokens: Some(i64::MAX),
            cache_write_tokens: Some(i64::MAX),
            reasoning_tokens: Some(i64::MAX),
            reported_cost_usd: None,
        };
        let cost = compute_cost(Some(&price), Some(&extreme))
            .cost_usd
            .expect("priced");
        assert!(cost.is_finite() && cost >= 0.0, "{cost}");
    }

    #[test]
    fn missing_components_contribute_zero_and_flag_the_row_incomplete() {
        // output priced, everything else unknown; only input+output used.
        let price = row("off", None, Some(10.0), None, None, None, None);
        let usage = Usage {
            input_tokens: Some(1_000_000),
            output_tokens: Some(1_000_000),
            ..Usage::default()
        };
        let cost = compute_cost(Some(&price), Some(&usage));
        assert_eq!(
            cost.cost_usd,
            Some(10.0),
            "unknown input price contributes 0"
        );
        assert!(!cost.priced, "a used component without price is priced=0");

        // The same row with no input usage is complete: the missing price is
        // never used.
        let usage = Usage {
            input_tokens: Some(0),
            output_tokens: Some(1_000_000),
            ..Usage::default()
        };
        let cost = compute_cost(Some(&price), Some(&usage));
        assert_eq!(cost.cost_usd, Some(10.0));
        assert!(cost.priced);
    }

    #[test]
    fn unpriced_rows_stay_null() {
        let usage = Usage {
            input_tokens: Some(10),
            output_tokens: Some(10),
            ..Usage::default()
        };
        // No price row at all.
        let cost = compute_cost(None, Some(&usage));
        assert_eq!(cost.cost_usd, None);
        assert!(!cost.priced);

        // A price row where nothing is known is still unpriced (unknown is
        // never 0).
        let blank = row("off", None, None, None, None, None, None);
        let cost = compute_cost(Some(&blank), Some(&usage));
        assert_eq!(cost.cost_usd, None);
        assert!(!cost.priced);
    }

    #[test]
    fn unknown_usage_cannot_be_priced() {
        let price = row("off", Some(1.0), Some(2.0), None, None, None, Some(0.0));
        let cost = compute_cost(Some(&price), Some(&Usage::default()));
        assert_eq!(cost.cost_usd, None);
        assert!(!cost.priced);
    }

    #[test]
    fn no_consumption_costs_exactly_zero() {
        let cost = compute_cost(None, None);
        assert_eq!(cost.cost_usd, Some(0.0));
        assert!(cost.priced);
    }

    #[test]
    fn request_fee_is_known_when_set_and_absent_means_no_fee() {
        let usage = Usage {
            input_tokens: Some(0),
            output_tokens: Some(0),
            ..Usage::default()
        };
        let with_fee = row("off", Some(1.0), Some(1.0), None, None, None, Some(0.002));
        let cost = compute_cost(Some(&with_fee), Some(&usage));
        assert_eq!(cost.cost_usd, Some(0.002));

        let no_fee = row("off", Some(1.0), Some(1.0), None, None, None, None);
        let cost = compute_cost(Some(&no_fee), Some(&usage));
        assert_eq!(cost.cost_usd, Some(0.0));
        assert!(
            cost.priced,
            "an absent request fee is 'no fee', not unknown"
        );
    }

    #[test]
    fn week_starts_on_monday() {
        let tz = Tz::UTC;
        // 2026-11-16 is a Monday; 2026-11-15 a Sunday.
        let sunday = Utc.with_ymd_and_hms(2026, 11, 15, 12, 0, 0).unwrap();
        let monday = Utc.with_ymd_and_hms(2026, 11, 16, 0, 0, 0).unwrap();
        assert_eq!(
            period_start(tz, Period::Week, sunday).unwrap().timestamp(),
            Utc.with_ymd_and_hms(2026, 11, 9, 0, 0, 0)
                .unwrap()
                .timestamp()
        );
        assert_eq!(
            period_end(tz, Period::Week, sunday).unwrap().timestamp(),
            monday.timestamp()
        );
        assert_eq!(
            period_start(tz, Period::Week, monday).unwrap().timestamp(),
            monday.timestamp()
        );
    }

    #[test]
    fn period_boundaries_follow_the_configured_timezone() {
        // Tehran is UTC+3:30 with no DST — local midnight is 20:30 UTC the
        // day before. The helpers return UTC instants.
        let tz: Tz = "Asia/Tehran".parse().expect("tz");
        let at = Utc.with_ymd_and_hms(2026, 11, 16, 12, 0, 0).unwrap();
        let start = period_start(tz, Period::Day, at).unwrap();
        let end = period_end(tz, Period::Day, at).unwrap();
        assert_eq!(
            start.format("%Y-%m-%d %H:%M").to_string(),
            "2026-11-15 20:30",
            "local 2026-11-16 00:00"
        );
        assert_eq!(
            end.format("%Y-%m-%d %H:%M").to_string(),
            "2026-11-16 20:30",
            "local 2026-11-17 00:00"
        );
        assert_eq!(day_key(tz, at), "2026-11-16");
        assert_eq!(day_key(tz, end), "2026-11-17");

        // Month boundaries are local too: local 2026-12-01 00:00.
        let month_end = period_end(tz, Period::Month, at).unwrap();
        assert_eq!(
            month_end.format("%Y-%m-%d %H:%M").to_string(),
            "2026-11-30 20:30"
        );
    }

    #[test]
    fn total_never_resets() {
        assert_eq!(period_start(Tz::UTC, Period::Total, Utc::now()), None);
        assert_eq!(period_end(Tz::UTC, Period::Total, Utc::now()), None);
    }

    #[test]
    fn bucket_keys_are_start_derived_and_total_uses_the_sentinel() {
        let tz = Tz::UTC;
        let started = Utc.with_ymd_and_hms(2026, 11, 16, 23, 59, 0).unwrap();
        assert_eq!(
            bucket_key(tz, Period::Day, started),
            "2026-11-16T00:00:00.000Z"
        );
        assert_eq!(bucket_key(tz, Period::Total, started), TOTAL_BUCKET);
        assert_eq!(
            bucket_end(tz, Period::Day, started).as_deref(),
            Some("2026-11-17T00:00:00.000Z")
        );
        assert_eq!(bucket_end(tz, Period::Total, started), None);

        // A request that starts at 23:59 keys to the 23:59 bucket even when
        // it settles after midnight: the bucket derives from the start, not
        // from the settlement clock (review M1).
        let settled_after = Utc.with_ymd_and_hms(2026, 11, 17, 0, 0, 5).unwrap();
        assert_eq!(
            bucket_key(tz, Period::Day, settled_after),
            "2026-11-17T00:00:00.000Z"
        );
    }

    #[test]
    fn reservation_ttl_always_exceeds_the_total_timeout() {
        // The reconciler can never race a live request (review B1).
        for timeout_total in [
            Duration::ZERO,
            Duration::from_secs(60),
            Duration::from_secs(600),
            Duration::from_secs(3_600),
        ] {
            let ttl = reservation_ttl(timeout_total);
            assert!(ttl > timeout_total, "{timeout_total:?} -> {ttl:?}");
            assert!(ttl >= MIN_RESERVATION_TTL, "{ttl:?}");
        }
    }
}
