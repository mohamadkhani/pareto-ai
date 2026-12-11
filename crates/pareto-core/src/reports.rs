//! Reports (M4): the `usage_daily` rollup and the read queries behind
//! `GET /api/usage`, `GET /api/usage/me`, and `GET /api/logs`.
//!
//! `usage_daily` is keyed by (local day in `GATEWAY_TIMEZONE`, user, offering,
//! serving credential) and is maintained in two ways that are guaranteed to
//! agree:
//!
//! * **incrementally**, one UPSERT inside every settlement transaction (so a
//!   report is never stale — the acceptance curl sequence reads the spend
//!   right after the request that spent it), and
//! * **rebuilt**, idempotently, from `usage_events` by the background job
//!   ([`spawn_rollup_job`]) and the `gateway rebuild-rollups` command. The
//!   rebuild is the source of truth: it deletes and re-derives every row, so
//!   it can be run at any time, any number of times.
//!
//! Both use the same attribution: the day key comes from the request's
//! `started_at` (the period it started in — `occurred_at` for pre-M4 rows),
//! the serving credential from settlement (D76), and `COALESCE` keeps rows of
//! deleted users/offering/credentials visible as `''` instead of silently
//! dropping spend from the totals.
//!
//! Counter semantics (migration 0006): `requests` counts every `usage_events`
//! row — including pre-send refusals (402 budget, 429 token cap, 403 access),
//! which consumed nothing and were never priced. Refusals have their own
//! `refused_requests` counter and are excluded from `priced_requests`;
//! `refused_requests` + `priced_requests` + `unpriced_requests` +
//! `partial_requests` partition `requests` exactly.

use std::collections::HashMap;

use chrono::DateTime;
use chrono_tz::Tz;
use serde::Serialize;
use sqlx::SqlitePool;
use sqlx::sqlite::SqliteConnection;
use utoipa::ToSchema;

use crate::money;

/// How often the background rollup job rebuilds `usage_daily`.
pub const ROLLUP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// The counters of one report group; identical shape for totals and groups.
#[derive(Debug, Clone, Default, Serialize, ToSchema, sqlx::FromRow)]
pub struct UsageTotals {
    /// Every request that reached the chat pipeline — refusals included
    /// (see `refused_requests`). The four request counters below partition it.
    pub requests: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    /// Sum of the priced spend; requests with `cost_usd` NULL (unpriced) are
    /// excluded and counted in `unpriced_requests` — never added as 0.
    pub cost_usd: f64,
    /// Requests whose cost is complete (every used component priced).
    /// Refusals are excluded: they were never priced (see `refused_requests`).
    pub priced_requests: i64,
    /// Requests that could not be priced at all.
    pub unpriced_requests: i64,
    /// Requests whose cost is present but understated (`priced = 0`: a used
    /// component had no applicable price and contributed 0). Together with
    /// `refused_requests` the four counters partition `requests` (review m2).
    pub partial_requests: i64,
    /// Requests answered before anything was sent upstream (402 budget, 429
    /// token cap, 403 access, ...). They consumed nothing and were never
    /// priced, so they are counted here and never in `priced_requests`.
    pub refused_requests: i64,
}

/// The admin aggregate's counters: the shared [`UsageTotals`] plus the
/// provider-reported cost, which only `GET /api/usage` exposes. The
/// self-service report keeps the plain [`UsageTotals`].
#[derive(Debug, Clone, Default, Serialize, ToSchema, sqlx::FromRow)]
pub struct AdminUsageTotals {
    #[serde(flatten)]
    #[sqlx(flatten)]
    pub usage: UsageTotals,
    /// Sum of `reported_cost_usd` over the rows that reported one; `None` when
    /// none did, so an unknown total is never shown as `$0.00`.
    pub reported_cost_usd: Option<f64>,
    /// Rows that reported a cost — the denominator of the sum above.
    pub reported_cost_requests: i64,
}

/// One `usage_daily` group as `GET /api/usage` returns it. Which key fields
/// are set depends on `group_by` (`day`/`user`/`offering`/`credential`). The
/// display names are joined from the catalog so the console never has to
/// resolve ids itself: offering rows carry model and provider, credential
/// rows carry the credential label and its provider.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct UsageGroup {
    pub day: Option<String>,
    pub user_id: Option<String>,
    /// Email of the user. The engine leaves this `None`; a host with an
    /// account table (the gateway) fills it for a `user` grouping.
    pub email: Option<String>,
    pub offering_id: Option<String>,
    /// Canonical model name of the offering (`offering` grouping).
    pub model_id: Option<String>,
    pub model_canonical_name: Option<String>,
    /// Provider that owns the offering or credential.
    pub provider_id: Option<String>,
    pub provider_name: Option<String>,
    /// OpenRouter route slug of the offering; `''` when not route-specific
    /// (D71). Kept so two offerings of one model+provider stay distinct.
    pub route: Option<String>,
    /// Credential that served the requests (`credential` grouping).
    pub credential_id: Option<String>,
    pub credential_name: Option<String>,
    #[serde(flatten)]
    pub totals: AdminUsageTotals,
}

/// One row of `GET /api/usage/me`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct UsageDay {
    pub day: String,
    #[serde(flatten)]
    pub totals: UsageTotals,
}

/// The self-service usage report.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct MyUsageReport {
    pub totals: UsageTotals,
    /// One entry per local day with usage, ascending.
    pub days: Vec<UsageDay>,
}

/// The admin aggregate report.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct UsageReport {
    pub totals: AdminUsageTotals,
    pub groups: Vec<UsageGroup>,
}

/// How `GET /api/usage` groups its rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupBy {
    Day,
    User,
    Offering,
    Credential,
}

impl GroupBy {
    /// Parses the `group_by` query value; `None` for anything else.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "day" => Some(Self::Day),
            "user" => Some(Self::User),
            "offering" => Some(Self::Offering),
            "credential" => Some(Self::Credential),
            _ => None,
        }
    }
}

/// The values one settlement books into `usage_daily`.
#[derive(Debug, Clone)]
pub struct UsageRow<'a> {
    /// Local day key (from the request's start time).
    pub day: &'a str,
    /// `''` when the user was deleted.
    pub user_id: &'a str,
    /// `''` when the offering was deleted.
    pub offering_id: &'a str,
    /// `''` when the request had no serving credential (a pre-send refusal)
    /// or the credential was deleted.
    pub credential_id: &'a str,
    pub input_tokens: i64,
    pub output_tokens: i64,
    /// `None` when unpriced.
    pub cost_usd: Option<f64>,
    /// The provider's own cost when it reported one (D79, observational).
    pub reported_cost_usd: Option<f64>,
    /// Whether the cost is complete.
    pub priced: bool,
    /// The request was answered before anything was sent upstream: it
    /// consumed nothing and was never priced (counted in `refused_requests`).
    pub refused: bool,
}

/// One UPSERT into `usage_daily`, run inside the settlement transaction so
/// reports are fresh the moment the response leaves. Failure mode:
/// [`sqlx::Error`], which rolls the settlement back with everything else.
pub async fn record_usage(
    tx: &mut SqliteConnection,
    row: &UsageRow<'_>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO usage_daily \
           (day, user_id, offering_id, credential_id, input_tokens, output_tokens, requests, \
            cost_usd, unpriced_requests, priced_requests, partial_requests, refused_requests, \
            reported_cost_usd, reported_cost_requests) \
         VALUES (?, ?, ?, ?, ?, ?, 1, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT (day, user_id, offering_id, credential_id) DO UPDATE SET \
           input_tokens = input_tokens + excluded.input_tokens, \
           output_tokens = output_tokens + excluded.output_tokens, \
           requests = requests + excluded.requests, \
           cost_usd = cost_usd + excluded.cost_usd, \
           unpriced_requests = unpriced_requests + excluded.unpriced_requests, \
           priced_requests = priced_requests + excluded.priced_requests, \
           partial_requests = partial_requests + excluded.partial_requests, \
           refused_requests = refused_requests + excluded.refused_requests, \
           reported_cost_usd = reported_cost_usd + excluded.reported_cost_usd, \
           reported_cost_requests = reported_cost_requests + excluded.reported_cost_requests",
    )
    .bind(row.day)
    .bind(row.user_id)
    .bind(row.offering_id)
    .bind(row.credential_id)
    .bind(row.input_tokens)
    .bind(row.output_tokens)
    .bind(row.cost_usd.unwrap_or(0.0))
    // The four counters partition `requests`: a refusal is counted only in
    // `refused_requests`, everything else lands in exactly one of the other
    // three (migration 0006).
    .bind(i64::from(!row.refused && row.cost_usd.is_none()))
    .bind(i64::from(
        !row.refused && row.cost_usd.is_some() && row.priced,
    ))
    .bind(i64::from(
        !row.refused && row.cost_usd.is_some() && !row.priced,
    ))
    .bind(i64::from(row.refused))
    // A missing reported cost adds nothing and is never counted: the sum
    // stays the sum of the rows that actually reported one.
    .bind(row.reported_cost_usd.unwrap_or(0.0))
    .bind(i64::from(row.reported_cost_usd.is_some()))
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// What one [`rebuild_rollups`] run did.
#[derive(Debug, Clone, Copy, Serialize, ToSchema)]
pub struct RebuildStats {
    /// `usage_events` rows folded into the rollup.
    pub events: i64,
    /// `usage_daily` rows written.
    pub rows: i64,
}

/// Rebuilds `usage_daily` from `usage_events`, idempotently: the whole table
/// is deleted and re-derived in one transaction, so running it twice (or
/// after incremental updates) always converges on the same state. Pre-M4
/// rows without `started_at` attribute to their `occurred_at`.
///
/// The `usage_events` read happens **inside** the transaction, after its
/// write-first `DELETE` (review m1): the transaction holds SQLite's write
/// lock from the delete, so no settlement can commit between the read and
/// the rewrite — a settlement can never vanish from the rollup for the
/// duration of a rebuild.
///
/// Failure mode: [`sqlx::Error`]; the transaction keeps the old rollup when
/// the rebuild fails.
pub async fn rebuild_rollups(pool: &SqlitePool, tz: Tz) -> Result<RebuildStats, sqlx::Error> {
    #[derive(sqlx::FromRow)]
    struct Event {
        user_id: Option<String>,
        offering_id: Option<String>,
        credential_id: Option<String>,
        occurred_at: String,
        started_at: Option<String>,
        input_tokens: Option<i64>,
        output_tokens: Option<i64>,
        cost_usd: Option<f64>,
        reported_cost_usd: Option<f64>,
        priced: i64,
        refused: i64,
    }

    #[derive(Default)]
    struct Agg {
        input_tokens: i64,
        output_tokens: i64,
        requests: i64,
        cost_usd: f64,
        unpriced_requests: i64,
        priced_requests: i64,
        partial_requests: i64,
        refused_requests: i64,
        reported_cost_usd: f64,
        reported_cost_requests: i64,
    }

    let mut tx = pool.begin().await?;
    // Write-first (review m1): from the DELETE on, the transaction owns the
    // write lock and reads a snapshot no settlement can slip past.
    sqlx::query("DELETE FROM usage_daily")
        .execute(&mut *tx)
        .await?;
    let events = sqlx::query_as::<_, Event>(
        "SELECT user_id, offering_id, credential_id, occurred_at, started_at, input_tokens, \
                output_tokens, cost_usd, reported_cost_usd, priced, refused \
         FROM usage_events",
    )
    .fetch_all(&mut *tx)
    .await?;

    let mut rollup: HashMap<(String, String, String, String), Agg> = HashMap::new();
    for event in &events {
        let stamp = event.started_at.as_deref().unwrap_or(&event.occurred_at);
        let day = DateTime::parse_from_rfc3339(stamp)
            .map(|value| money::day_key(tz, value.to_utc()))
            // An unparseable stamp cannot be attributed to a local day; the
            // UTC date is the least surprising fallback.
            .unwrap_or_else(|_| event.occurred_at.chars().take(10).collect());
        let key = (
            day,
            event.user_id.clone().unwrap_or_default(),
            event.offering_id.clone().unwrap_or_default(),
            event.credential_id.clone().unwrap_or_default(),
        );
        let agg = rollup.entry(key).or_default();
        agg.input_tokens += event.input_tokens.unwrap_or(0);
        agg.output_tokens += event.output_tokens.unwrap_or(0);
        agg.requests += 1;
        agg.cost_usd += event.cost_usd.unwrap_or(0.0);
        // The same four-way partition as `record_usage` (migration 0006): a
        // refusal lands only in `refused_requests`, never in `priced_requests`.
        let refused = event.refused != 0;
        agg.refused_requests += i64::from(refused);
        agg.unpriced_requests += i64::from(!refused && event.cost_usd.is_none());
        agg.priced_requests += i64::from(!refused && event.cost_usd.is_some() && event.priced != 0);
        agg.partial_requests +=
            i64::from(!refused && event.cost_usd.is_some() && event.priced == 0);
        // Provider-reported cost: only rows that carry one add to the sum or
        // the counter (a missing value is unknown, never 0).
        if let Some(reported) = event.reported_cost_usd {
            agg.reported_cost_usd += reported;
            agg.reported_cost_requests += 1;
        }
    }

    for ((day, user_id, offering_id, credential_id), agg) in &rollup {
        sqlx::query(
            "INSERT INTO usage_daily \
               (day, user_id, offering_id, credential_id, input_tokens, output_tokens, requests, \
                cost_usd, unpriced_requests, priced_requests, partial_requests, refused_requests, \
                reported_cost_usd, reported_cost_requests) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(day)
        .bind(user_id)
        .bind(offering_id)
        .bind(credential_id)
        .bind(agg.input_tokens)
        .bind(agg.output_tokens)
        .bind(agg.requests)
        .bind(agg.cost_usd)
        .bind(agg.unpriced_requests)
        .bind(agg.priced_requests)
        .bind(agg.partial_requests)
        .bind(agg.refused_requests)
        .bind(agg.reported_cost_usd)
        .bind(agg.reported_cost_requests)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    Ok(RebuildStats {
        events: events.len() as i64,
        rows: rollup.len() as i64,
    })
}

/// The background rollup job: rebuilds [`ROLLUP_INTERVAL`]-ly. The
/// incremental UPSERTs keep reports fresh between runs; this heals any drift
/// (for example rows written while the process was down).
pub fn spawn_rollup_job(pool: SqlitePool, tz: Tz) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(ROLLUP_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            match rebuild_rollups(&pool, tz).await {
                Ok(stats) => tracing::debug!(events = stats.events, "usage rollup rebuilt"),
                Err(e) => tracing::error!(error = %e, "usage rollup rebuild failed"),
            }
        }
    })
}

// ---------------------------------------------------------------------------
// Queries
// ---------------------------------------------------------------------------

const GROUP_COLUMNS: &str = "SUM(requests), SUM(input_tokens), SUM(output_tokens), \
     SUM(cost_usd), SUM(priced_requests), SUM(unpriced_requests), SUM(partial_requests), \
     SUM(refused_requests)";

/// [`GROUP_COLUMNS`] plus the provider-reported cost columns the admin report
/// exposes. The self-service report keeps the plain set.
const ADMIN_GROUP_COLUMNS: &str = "SUM(requests), SUM(input_tokens), SUM(output_tokens), \
     SUM(cost_usd), SUM(priced_requests), SUM(unpriced_requests), SUM(partial_requests), \
     SUM(refused_requests), SUM(reported_cost_usd), SUM(reported_cost_requests)";

/// Flat decode shapes for the aggregate queries (the fixed column order of
/// [`GROUP_COLUMNS`], optionally preceded by the group key).
type GroupRow = (String, i64, i64, i64, f64, i64, i64, i64, i64);

/// The admin shape adds `SUM(reported_cost_usd)` and
/// `SUM(reported_cost_requests)` to [`GroupRow`].
type AdminGroupRow = (String, i64, i64, i64, f64, i64, i64, i64, i64, f64, i64);

/// Builds totals from the fixed column order of [`GROUP_COLUMNS`].
#[allow(clippy::too_many_arguments)]
fn totals_of(
    requests: i64,
    input_tokens: i64,
    output_tokens: i64,
    cost_usd: f64,
    priced_requests: i64,
    unpriced_requests: i64,
    partial_requests: i64,
    refused_requests: i64,
) -> UsageTotals {
    UsageTotals {
        requests,
        input_tokens,
        output_tokens,
        cost_usd,
        priced_requests,
        unpriced_requests,
        partial_requests,
        refused_requests,
    }
}

/// Builds the admin totals: the shared counters plus the reported-cost sum,
/// which is `None` when no row in the group reported one.
#[allow(clippy::too_many_arguments)]
fn admin_totals_of(
    requests: i64,
    input_tokens: i64,
    output_tokens: i64,
    cost_usd: f64,
    priced_requests: i64,
    unpriced_requests: i64,
    partial_requests: i64,
    refused_requests: i64,
    reported_cost_sum: f64,
    reported_cost_requests: i64,
) -> AdminUsageTotals {
    normalize_admin_totals(AdminUsageTotals {
        usage: totals_of(
            requests,
            input_tokens,
            output_tokens,
            cost_usd,
            priced_requests,
            unpriced_requests,
            partial_requests,
            refused_requests,
        ),
        reported_cost_usd: Some(reported_cost_sum),
        reported_cost_requests,
    })
}

fn sum_totals(totals: &[UsageTotals]) -> UsageTotals {
    totals.iter().fold(UsageTotals::default(), |mut acc, row| {
        acc.requests += row.requests;
        acc.input_tokens += row.input_tokens;
        acc.output_tokens += row.output_tokens;
        acc.cost_usd += row.cost_usd;
        acc.priced_requests += row.priced_requests;
        acc.unpriced_requests += row.unpriced_requests;
        acc.partial_requests += row.partial_requests;
        acc.refused_requests += row.refused_requests;
        acc
    })
}

fn sum_admin_totals(totals: &[AdminUsageTotals]) -> AdminUsageTotals {
    let base: Vec<UsageTotals> = totals.iter().map(|row| row.usage.clone()).collect();
    let mut reported_cost_usd = 0.0;
    let mut reported_cost_requests = 0;
    for row in totals {
        reported_cost_usd += row.reported_cost_usd.unwrap_or(0.0);
        reported_cost_requests += row.reported_cost_requests;
    }
    AdminUsageTotals {
        usage: sum_totals(&base),
        reported_cost_usd: (reported_cost_requests > 0).then_some(reported_cost_usd),
        reported_cost_requests,
    }
}

/// [`ADMIN_GROUP_COLUMNS`] with the names [`UsageTotals`] and
/// [`AdminUsageTotals`] decode, for the joined catalog queries that need named
/// columns.
const ADMIN_GROUP_COLUMNS_ALIASED: &str = "SUM(requests) AS requests, \
     SUM(input_tokens) AS input_tokens, SUM(output_tokens) AS output_tokens, \
     SUM(cost_usd) AS cost_usd, SUM(priced_requests) AS priced_requests, \
     SUM(unpriced_requests) AS unpriced_requests, SUM(partial_requests) AS partial_requests, \
     SUM(refused_requests) AS refused_requests, \
     SUM(reported_cost_usd) AS reported_cost_usd, \
     SUM(reported_cost_requests) AS reported_cost_requests";

/// One offering group with the catalog names joined from `offerings`,
/// `providers`, and `models`.
#[derive(sqlx::FromRow)]
struct OfferingGroupRow {
    offering_id: String,
    provider_id: Option<String>,
    provider_name: Option<String>,
    model_id: Option<String>,
    model_canonical_name: Option<String>,
    route: Option<String>,
    #[sqlx(flatten)]
    totals: AdminUsageTotals,
}

/// One credential group with the credential label and its provider's name.
#[derive(sqlx::FromRow)]
struct CredentialGroupRow {
    credential_id: String,
    credential_name: Option<String>,
    provider_id: Option<String>,
    provider_name: Option<String>,
    #[sqlx(flatten)]
    totals: AdminUsageTotals,
}

/// A decoded [`AdminUsageTotals`] uses the same `None`-when-nobody-reported
/// rule as [`admin_totals_of`]: `SUM` over the NOT NULL rollup column is
/// `0.0`, so the denominator alone decides whether the sum is known.
fn normalize_admin_totals(mut totals: AdminUsageTotals) -> AdminUsageTotals {
    if totals.reported_cost_requests == 0 {
        totals.reported_cost_usd = None;
    }
    totals
}

/// A group with no key fields: each arm sets only the ones its grouping uses.
fn blank_group(totals: AdminUsageTotals) -> UsageGroup {
    UsageGroup {
        day: None,
        user_id: None,
        email: None,
        offering_id: None,
        model_id: None,
        model_canonical_name: None,
        provider_id: None,
        provider_name: None,
        route: None,
        credential_id: None,
        credential_name: None,
        totals,
    }
}

/// The self-service report: totals plus one row per local day. `from`/`to`
/// are inclusive `YYYY-MM-DD` day keys. Failure mode: [`sqlx::Error`].
pub async fn usage_for_user(
    pool: &SqlitePool,
    user_id: &str,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<MyUsageReport, sqlx::Error> {
    let rows: Vec<GroupRow> = sqlx::query_as(&format!(
        "SELECT day, {GROUP_COLUMNS} FROM usage_daily \
             WHERE user_id = ?1 \
               AND (?2 IS NULL OR day >= ?2) AND (?3 IS NULL OR day <= ?3) \
             GROUP BY day ORDER BY day"
    ))
    .bind(user_id)
    .bind(from)
    .bind(to)
    .fetch_all(pool)
    .await?;

    let days: Vec<UsageDay> = rows
        .iter()
        .map(
            |(day, requests, input, output, cost, priced, unpriced, partial, refused)| UsageDay {
                day: day.clone(),
                totals: totals_of(
                    *requests, *input, *output, *cost, *priced, *unpriced, *partial, *refused,
                ),
            },
        )
        .collect();
    let totals = sum_totals(
        &days
            .iter()
            .map(|day| day.totals.clone())
            .collect::<Vec<_>>(),
    );
    Ok(MyUsageReport { totals, days })
}

/// The admin aggregate, grouped by day, user, offering, or credential
/// (optionally narrowed to one user). `from`/`to` are inclusive `YYYY-MM-DD`
/// day keys. Failure mode: [`sqlx::Error`].
pub async fn usage_admin(
    pool: &SqlitePool,
    user_id: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
    group_by: GroupBy,
) -> Result<UsageReport, sqlx::Error> {
    let groups: Vec<UsageGroup> = match group_by {
        GroupBy::Day => {
            let rows: Vec<AdminGroupRow> = sqlx::query_as(&format!(
                "SELECT day, {ADMIN_GROUP_COLUMNS} FROM usage_daily \
                     WHERE (?1 IS NULL OR user_id = ?1) \
                       AND (?2 IS NULL OR day >= ?2) AND (?3 IS NULL OR day <= ?3) \
                     GROUP BY day ORDER BY day"
            ))
            .bind(user_id)
            .bind(from)
            .bind(to)
            .fetch_all(pool)
            .await?;
            rows.iter()
                .map(
                    |(
                        day,
                        requests,
                        input,
                        output,
                        cost,
                        priced,
                        unpriced,
                        partial,
                        refused,
                        reported,
                        reported_count,
                    )| UsageGroup {
                        day: Some(day.clone()),
                        ..blank_group(admin_totals_of(
                            *requests,
                            *input,
                            *output,
                            *cost,
                            *priced,
                            *unpriced,
                            *partial,
                            *refused,
                            *reported,
                            *reported_count,
                        ))
                    },
                )
                .collect()
        }
        GroupBy::User => {
            // The user's email lives in the gateway's `users` table, which an
            // engine-only schema does not have. The aggregate is identity-
            // agnostic here; the gateway's usage route fills `email` from its
            // account table (SPLIT_PLAN.md §1.2).
            let rows: Vec<AdminGroupRow> = sqlx::query_as(&format!(
                "SELECT d.user_id, {ADMIN_GROUP_COLUMNS} FROM usage_daily d \
                 WHERE (?1 IS NULL OR d.user_id = ?1) \
                   AND (?2 IS NULL OR d.day >= ?2) AND (?3 IS NULL OR d.day <= ?3) \
                 GROUP BY d.user_id ORDER BY d.user_id"
            ))
            .bind(user_id)
            .bind(from)
            .bind(to)
            .fetch_all(pool)
            .await?;
            rows.iter()
                .map(
                    |(
                        id,
                        requests,
                        input,
                        output,
                        cost,
                        priced,
                        unpriced,
                        partial,
                        refused,
                        reported,
                        reported_count,
                    )| UsageGroup {
                        user_id: Some(id.clone()),
                        ..blank_group(admin_totals_of(
                            *requests,
                            *input,
                            *output,
                            *cost,
                            *priced,
                            *unpriced,
                            *partial,
                            *refused,
                            *reported,
                            *reported_count,
                        ))
                    },
                )
                .collect()
        }
        GroupBy::Offering => {
            // Join the catalog so the console can render "model · provider"
            // instead of an offering id (D76). A deleted offering does not
            // join and keeps its `''` id with no names, exactly like the
            // rollup keeps its spend visible.
            let rows: Vec<OfferingGroupRow> = sqlx::query_as(&format!(
                "SELECT d.offering_id, o.provider_id, p.name AS provider_name, \
                        o.model_id, m.canonical_name AS model_canonical_name, o.route, \
                        {ADMIN_GROUP_COLUMNS_ALIASED} \
                 FROM usage_daily d \
                 LEFT JOIN offerings o ON o.id = d.offering_id \
                 LEFT JOIN providers p ON p.id = o.provider_id \
                 LEFT JOIN models m ON m.id = o.model_id \
                 WHERE (?1 IS NULL OR d.user_id = ?1) \
                   AND (?2 IS NULL OR d.day >= ?2) AND (?3 IS NULL OR d.day <= ?3) \
                 GROUP BY d.offering_id, o.provider_id, p.name, o.model_id, \
                          m.canonical_name, o.route \
                 ORDER BY m.canonical_name, p.name, o.route, d.offering_id"
            ))
            .bind(user_id)
            .bind(from)
            .bind(to)
            .fetch_all(pool)
            .await?;
            rows.into_iter()
                .map(|row| UsageGroup {
                    offering_id: Some(row.offering_id),
                    provider_id: row.provider_id,
                    provider_name: row.provider_name,
                    model_id: row.model_id,
                    model_canonical_name: row.model_canonical_name,
                    route: row.route,
                    ..blank_group(normalize_admin_totals(row.totals))
                })
                .collect()
        }
        GroupBy::Credential => {
            // The credential grouping lives in the rollup key, not in a join
            // on `request_logs`: every settled request carries the credential
            // that served it, and a pre-send refusal keeps the `''` bucket.
            let rows: Vec<CredentialGroupRow> = sqlx::query_as(&format!(
                "SELECT d.credential_id, c.label AS credential_name, c.provider_id, \
                        p.name AS provider_name, {ADMIN_GROUP_COLUMNS_ALIASED} \
                 FROM usage_daily d \
                 LEFT JOIN provider_credentials c ON c.id = d.credential_id \
                 LEFT JOIN providers p ON p.id = c.provider_id \
                 WHERE (?1 IS NULL OR d.user_id = ?1) \
                   AND (?2 IS NULL OR d.day >= ?2) AND (?3 IS NULL OR d.day <= ?3) \
                 GROUP BY d.credential_id, c.label, c.provider_id, p.name \
                 ORDER BY c.label, d.credential_id"
            ))
            .bind(user_id)
            .bind(from)
            .bind(to)
            .fetch_all(pool)
            .await?;
            rows.into_iter()
                .map(|row| UsageGroup {
                    credential_id: Some(row.credential_id),
                    credential_name: row.credential_name,
                    provider_id: row.provider_id,
                    provider_name: row.provider_name,
                    ..blank_group(normalize_admin_totals(row.totals))
                })
                .collect()
        }
    };
    let totals = sum_admin_totals(
        &groups
            .iter()
            .map(|group| group.totals.clone())
            .collect::<Vec<_>>(),
    );
    Ok(UsageReport { totals, groups })
}

// ---------------------------------------------------------------------------
// Request logs (metadata only, decision D11)
// ---------------------------------------------------------------------------

use sqlx::{QueryBuilder, Sqlite};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use tokio::sync::broadcast;

/// Live lifecycle state of a request-log row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema, Default)]
#[serde(rename_all = "snake_case")]
pub enum LogLifecycle {
    /// Currently executing upstream or waiting on the stream.
    InFlight,
    /// Completed or refused; durable in `request_logs`.
    #[default]
    Settled,
}

/// One request-log entry: request metadata plus the settled usage counters.
/// Never carries request or response bodies. `decision_json` is omitted from
/// list/stream payloads and loaded on demand through
/// `GET /api/logs/{request_id}/decision` so list pages and SSE frames stay
/// compact.
#[derive(Debug, Clone, Serialize, ToSchema, sqlx::FromRow)]
pub struct RequestLogEntry {
    pub request_id: String,
    pub client_request_id: Option<String>,
    pub occurred_at: String,
    pub method: Option<String>,
    pub path: Option<String>,
    pub requested_model: Option<String>,
    pub resolved_offering_id: Option<String>,
    /// The provider that served the request (resolved through the offering).
    pub provider_id: Option<String>,
    pub provider_name: Option<String>,
    /// The OpenRouter upstream provider slug the offering pinned (D71); `None`
    /// for a direct provider or an unrouted offering.
    pub route: Option<String>,
    /// The model the offering resolves to, and the id sent upstream.
    pub model_id: Option<String>,
    pub model_canonical_name: Option<String>,
    pub model_upstream_model_id: Option<String>,
    /// The credential that served the request (D64).
    pub credential_id: Option<String>,
    pub credential_name: Option<String>,
    /// Always `None` in list and stream responses; kept optional for schema
    /// compatibility while the full routing decision is fetched on demand via
    /// `GET /api/logs/{request_id}/decision`.
    #[sqlx(skip)]
    pub decision_json: Option<String>,
    pub status: Option<i64>,
    pub error_class: Option<String>,
    /// The final failure's bounded, redacted provider text (D49).
    pub error_detail: Option<String>,
    /// The origin error's provider HTTP status and code (D64).
    pub upstream_status: Option<i64>,
    pub provider_error_code: Option<String>,
    pub bytes_in: Option<i64>,
    pub bytes_out: Option<i64>,
    pub user_id: Option<String>,
    pub api_key_id: Option<String>,
    /// Usage counters settled for this request, when a ledger row exists.
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cost_usd: Option<f64>,
    /// The provider's own cost, when it reported one (observational, D79; the
    /// ledger's `cost_usd` stays the number budgets use).
    pub reported_cost_usd: Option<f64>,
    pub tokens_estimated: Option<i64>,
    pub latency_ms: Option<i64>,
    /// Whether this request is still in flight or already settled.
    #[sqlx(skip)]
    pub lifecycle: LogLifecycle,
}

/// The routing decision of one request, loaded on demand when a row is
/// expanded in the console.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct LogDecisionResponse {
    pub request_id: String,
    pub decision_json: Option<String>,
}

/// One live SSE event emitted on `/api/logs/stream`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct LiveLogEvent {
    /// Monotonic event sequence number (also sent as the SSE `id:`).
    pub seq: u64,
    /// `"started"` when a request enters execution, `"settled"` when it
    /// completes or is refused.
    pub kind: &'static str,
    pub entry: RequestLogEntry,
}

/// Drop guard that ensures an in-flight request is removed from [`LiveLogHub`]
/// even if the runner task panics or settlement fails before committing.
pub struct InFlightGuard {
    hub: Arc<LiveLogHub>,
    request_id: Option<String>,
}

impl InFlightGuard {
    /// Marks the guard as cleanly settled so `Drop` is a no-op.
    pub fn complete(mut self, settled_entry: RequestLogEntry) {
        self.request_id = None;
        self.hub.record_settled(settled_entry);
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Some(request_id) = self.request_id.take() {
            self.hub.abort_in_flight(&request_id);
        }
    }
}

/// In-memory registry of in-flight requests and broadcast channel for live
/// request-log SSE subscribers.
pub struct LiveLogHub {
    seq: AtomicU64,
    in_flight: RwLock<BTreeMap<String, (RequestLogEntry, Option<String>)>>,
    tx: broadcast::Sender<LiveLogEvent>,
}

impl Default for LiveLogHub {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveLogHub {
    pub fn new() -> Self {
        Self::with_capacity(512)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity.max(1));
        Self {
            seq: AtomicU64::new(0),
            in_flight: RwLock::new(BTreeMap::new()),
            tx,
        }
    }

    /// Registers an in-flight request, broadcasts a `"started"` event, and
    /// returns an [`InFlightGuard`] that guarantees cleanup on drop.
    pub fn begin_in_flight(
        self: &Arc<Self>,
        entry: RequestLogEntry,
        decision_json: Option<String>,
    ) -> InFlightGuard {
        let request_id = entry.request_id.clone();
        self.record_started(entry, decision_json);
        InFlightGuard {
            hub: Arc::clone(self),
            request_id: Some(request_id),
        }
    }

    /// Registers an in-flight request and broadcasts a `"started"` event.
    pub fn record_started(&self, mut entry: RequestLogEntry, decision_json: Option<String>) {
        entry.lifecycle = LogLifecycle::InFlight;
        entry.decision_json = None;
        {
            let mut guard = self.in_flight.write().unwrap_or_else(|e| e.into_inner());
            guard.insert(entry.request_id.clone(), (entry.clone(), decision_json));
        }
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let _ = self.tx.send(LiveLogEvent {
            seq,
            kind: "started",
            entry,
        });
    }

    /// Removes the request from the in-flight map and broadcasts a `"settled"`
    /// event.
    pub fn record_settled(&self, mut entry: RequestLogEntry) {
        entry.lifecycle = LogLifecycle::Settled;
        entry.decision_json = None;
        {
            let mut guard = self.in_flight.write().unwrap_or_else(|e| e.into_inner());
            guard.remove(&entry.request_id);
        }
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let _ = self.tx.send(LiveLogEvent {
            seq,
            kind: "settled",
            entry,
        });
    }

    /// Evicts a leaked in-flight request (for example when `pool.begin()` fails
    /// or the runner task aborts) and emits a terminal `"settled"` event with
    /// status 500 / `"internal"` so connected clients clear the spinner.
    pub fn abort_in_flight(&self, request_id: &str) {
        let removed = {
            let mut guard = self.in_flight.write().unwrap_or_else(|e| e.into_inner());
            guard.remove(request_id)
        };
        if let Some((mut entry, _)) = removed {
            entry.lifecycle = LogLifecycle::Settled;
            entry.decision_json = None;
            if entry.status.is_none() {
                entry.status = Some(500);
            }
            if entry.error_class.is_none() {
                entry.error_class = Some("internal".to_string());
            }
            let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
            let _ = self.tx.send(LiveLogEvent {
                seq,
                kind: "settled",
                entry,
            });
        }
    }

    /// Current monotonic event sequence number.
    pub fn current_seq(&self) -> u64 {
        self.seq.load(Ordering::Relaxed)
    }

    /// Snapshot of currently in-flight requests, newest first (by ULID
    /// `request_id DESC`).
    pub fn list_in_flight(&self) -> Vec<RequestLogEntry> {
        let guard = self.in_flight.read().unwrap_or_else(|e| e.into_inner());
        guard
            .values()
            .rev()
            .map(|(entry, _)| entry.clone())
            .collect()
    }

    /// Looks up the provisional routing decision of an in-flight request.
    pub fn in_flight_decision(&self, request_id: &str) -> Option<Option<String>> {
        let guard = self.in_flight.read().unwrap_or_else(|e| e.into_inner());
        guard.get(request_id).map(|(_, decision)| decision.clone())
    }

    /// Subscribes to live request-log events.
    pub fn subscribe(&self) -> broadcast::Receiver<LiveLogEvent> {
        self.tx.subscribe()
    }
}

/// The exclusive ULID cursor of the last entry of a page.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct LogCursor {
    /// The last entry's `request_id` (ULID); the next page returns entries
    /// with `request_id < before_request_id`.
    pub before_request_id: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LogListResponse {
    pub entries: Vec<RequestLogEntry>,
    /// Cursor for the next (older) page; see [`LogCursor`].
    pub next_cursor: Option<LogCursor>,
}

/// Filters and cursor bounds for [`list_request_logs`].
#[derive(Debug, Default, Clone)]
pub struct LogFilter<'a> {
    pub user_id: Option<&'a str>,
    pub status: Option<i64>,
    pub error_class: Option<&'a str>,
    pub provider_id: Option<&'a str>,
    pub offering_id: Option<&'a str>,
    /// One OpenRouter upstream provider slug (`offerings.route`, D71).
    pub route: Option<&'a str>,
    /// Case-insensitive prefix (or exact match) on `request_id` or
    /// `client_request_id`.
    pub request_id_prefix: Option<&'a str>,
    pub limit: i64,
    /// Exclusive upper bound on `request_id` (`request_id < before_request_id`)
    /// for paging backward.
    pub before_request_id: Option<&'a str>,
    /// Exclusive lower bound on `request_id` (`request_id > after_request_id`)
    /// for catching up newer logs after an SSE reconnect.
    pub after_request_id: Option<&'a str>,
}

impl LogFilter<'_> {
    /// Checks whether an in-memory entry matches the active filters.
    pub fn matches_entry(&self, entry: &RequestLogEntry) -> bool {
        if let Some(u) = self.user_id
            && entry.user_id.as_deref() != Some(u)
        {
            return false;
        }
        if let Some(s) = self.status
            && entry.status != Some(s)
        {
            return false;
        }
        if let Some(ec) = self.error_class
            && entry.error_class.as_deref() != Some(ec)
        {
            return false;
        }
        if let Some(p) = self.provider_id
            && entry.provider_id.as_deref() != Some(p)
        {
            return false;
        }
        if let Some(o) = self.offering_id
            && entry.resolved_offering_id.as_deref() != Some(o)
        {
            return false;
        }
        if let Some(r) = self.route
            && entry.route.as_deref() != Some(r)
        {
            return false;
        }
        if let Some(prefix) = self.request_id_prefix {
            let needle = prefix.to_ascii_uppercase();
            let id_matches = entry.request_id.to_ascii_uppercase().starts_with(&needle);
            let client_matches = entry
                .client_request_id
                .as_ref()
                .is_some_and(|cid| cid.to_ascii_uppercase().starts_with(&needle));
            if !id_matches && !client_matches {
                return false;
            }
        }
        if let Some(before_id) = self.before_request_id
            && entry.request_id.as_str() >= before_id
        {
            return false;
        }
        if let Some(after_id) = self.after_request_id
            && entry.request_id.as_str() <= after_id
        {
            return false;
        }
        true
    }
}

/// One attempt of a request, as the operator sees it (D49): the taxonomy
/// outcome plus the provider's own status, code, and bounded redacted text,
/// with the failed attempt's target names (provider, model, credential) joined
/// from the catalog (D64).
#[derive(Debug, Clone, Serialize, ToSchema, sqlx::FromRow)]
pub struct AttemptEntry {
    pub id: i64,
    pub request_id: String,
    pub occurred_at: String,
    pub offering_id: String,
    /// The provider that owns the offering, and its name.
    pub provider_id: Option<String>,
    pub provider_name: Option<String>,
    /// The OpenRouter upstream provider slug the offering pinned (D71).
    pub route: Option<String>,
    /// The model the offering resolves to, and the id sent upstream.
    pub model_id: Option<String>,
    pub model_canonical_name: Option<String>,
    pub model_upstream_model_id: Option<String>,
    pub credential_id: Option<String>,
    /// The credential's label (D64).
    pub credential_name: Option<String>,
    /// Taxonomy code; `None` when the attempt completed.
    pub outcome: Option<String>,
    pub upstream_status: Option<i64>,
    pub provider_error_code: Option<String>,
    pub error_detail: Option<String>,
    pub latency_ms: Option<i64>,
    pub ttft_ms: Option<i64>,
    pub output_tokens: Option<i64>,
}

/// One provider's failed attempts in the window, for the dashboard card (D49).
#[derive(Debug, Clone, Serialize, ToSchema, sqlx::FromRow)]
pub struct ErrorSummaryRow {
    pub provider_id: String,
    pub provider_name: String,
    /// Failed attempts (including ones failover recovered).
    pub errors: i64,
    /// `occurred_at` of the most recent failure.
    pub last_at: String,
}

/// One page of request logs, newest first, ordered by monotonic ULID
/// `request_id DESC`. Dynamic SQL predicates are emitted only for active
/// filters so SQLite uses `PRIMARY KEY (request_id)` or the composite indexes
/// in `0025_request_logs_indexes.sql`. `decision_json` is omitted from the
/// list query and loaded on demand via [`get_request_decision`]. Each entry
/// carries the resolved target's names and ids (provider, route, model,
/// credential) joined from the catalog, so the console renders names without a
/// client-side lookup (D64, D71). Failure mode: [`sqlx::Error`].
pub async fn list_request_logs(
    pool: &SqlitePool,
    filter: &LogFilter<'_>,
) -> Result<LogListResponse, sqlx::Error> {
    let mut qb: QueryBuilder<'_, Sqlite> = QueryBuilder::new(
        "SELECT l.request_id, l.client_request_id, l.occurred_at, l.method, l.path, \
                l.requested_model, l.resolved_offering_id, l.status, \
                l.error_class, l.error_detail, l.bytes_in, l.bytes_out, l.user_id, l.api_key_id, \
                l.credential_id, l.upstream_status, l.provider_error_code, \
                o.provider_id, pr.name AS provider_name, o.route, o.model_id, \
                m.canonical_name AS model_canonical_name, \
                o.upstream_model_id AS model_upstream_model_id, \
                c.label AS credential_name, \
                u.input_tokens, u.output_tokens, u.cost_usd, u.reported_cost_usd, \
                u.tokens_estimated, u.latency_ms \
         FROM request_logs l \
         LEFT JOIN usage_events u ON u.request_id = l.request_id \
         LEFT JOIN offerings o ON o.id = l.resolved_offering_id \
         LEFT JOIN providers pr ON pr.id = o.provider_id \
         LEFT JOIN models m ON m.id = o.model_id \
         LEFT JOIN provider_credentials c ON c.id = l.credential_id \
         WHERE 1 = 1",
    );

    if let Some(user_id) = filter.user_id {
        qb.push(" AND l.user_id = ").push_bind(user_id);
    }
    if let Some(status) = filter.status {
        qb.push(" AND l.status = ").push_bind(status);
    }
    if let Some(error_class) = filter.error_class {
        qb.push(" AND l.error_class = ").push_bind(error_class);
    }
    if let Some(provider_id) = filter.provider_id {
        qb.push(" AND o.provider_id = ").push_bind(provider_id);
    }
    if let Some(offering_id) = filter.offering_id {
        qb.push(" AND l.resolved_offering_id = ")
            .push_bind(offering_id);
    }
    if let Some(route) = filter.route {
        qb.push(" AND o.route = ").push_bind(route);
    }
    if let Some(raw_prefix) = filter.request_id_prefix {
        let upper = raw_prefix.to_ascii_uppercase();
        let like_pattern = crate::ulid::like_prefix_pattern(&upper);
        if let Some(upper_bound) = crate::ulid::prefix_upper_bound(&upper) {
            qb.push(" AND ((l.request_id >= ")
                .push_bind(upper)
                .push(" AND l.request_id < ")
                .push_bind(upper_bound)
                .push(") OR UPPER(l.client_request_id) LIKE ")
                .push_bind(like_pattern)
                .push(" ESCAPE '\\')");
        } else {
            qb.push(" AND (l.request_id >= ")
                .push_bind(upper)
                .push(" OR UPPER(l.client_request_id) LIKE ")
                .push_bind(like_pattern)
                .push(" ESCAPE '\\')");
        }
    }
    if let Some(before_id) = filter.before_request_id {
        qb.push(" AND l.request_id < ").push_bind(before_id);
    }
    if let Some(after_id) = filter.after_request_id {
        qb.push(" AND l.request_id > ").push_bind(after_id);
    }

    qb.push(" ORDER BY l.request_id DESC LIMIT ")
        .push_bind(filter.limit);

    let entries = qb
        .build_query_as::<RequestLogEntry>()
        .fetch_all(pool)
        .await?;

    let next_cursor = match (entries.len() as i64 == filter.limit, entries.last()) {
        (true, Some(last)) => Some(LogCursor {
            before_request_id: last.request_id.clone(),
        }),
        _ => None,
    };
    Ok(LogListResponse {
        entries,
        next_cursor,
    })
}

/// Lists one page of request logs and prepends any matching in-flight requests
/// from [`LiveLogHub`] when querying the newest page (`before_request_id` is
/// `None`).
pub async fn list_request_logs_with_live(
    pool: &SqlitePool,
    live_logs: &LiveLogHub,
    filter: &LogFilter<'_>,
) -> Result<LogListResponse, sqlx::Error> {
    let mut report = list_request_logs(pool, filter).await?;
    if filter.before_request_id.is_none() {
        let mut in_flight: Vec<_> = live_logs
            .list_in_flight()
            .into_iter()
            .filter(|entry| filter.matches_entry(entry))
            .filter(|entry| {
                !report
                    .entries
                    .iter()
                    .any(|settled| settled.request_id == entry.request_id)
            })
            .collect();
        if !in_flight.is_empty() {
            in_flight.extend(report.entries);
            report.entries = in_flight;
        }
    }
    Ok(report)
}

/// Loads `decision_json` for a single request by exact id or unique ULID prefix.
/// Returns `Ok(None)` when no row matches.
pub async fn get_request_decision(
    pool: &SqlitePool,
    request_id_or_prefix: &str,
) -> Result<Option<LogDecisionResponse>, sqlx::Error> {
    if let Some((request_id, decision_json)) = sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT request_id, decision_json FROM request_logs WHERE request_id = ?",
    )
    .bind(request_id_or_prefix)
    .fetch_optional(pool)
    .await?
    {
        return Ok(Some(LogDecisionResponse {
            request_id,
            decision_json,
        }));
    }

    if let Some(prefix) = crate::ulid::normalize_prefix(request_id_or_prefix) {
        let mut rows = if let Some(upper_bound) = crate::ulid::prefix_upper_bound(&prefix) {
            sqlx::query_as::<_, (String, Option<String>)>(
                "SELECT request_id, decision_json FROM request_logs \
                 WHERE request_id >= ? AND request_id < ? \
                 ORDER BY request_id DESC LIMIT 2",
            )
            .bind(&prefix)
            .bind(&upper_bound)
            .fetch_all(pool)
            .await?
        } else {
            let pattern = crate::ulid::like_prefix_pattern(&prefix);
            sqlx::query_as::<_, (String, Option<String>)>(
                "SELECT request_id, decision_json FROM request_logs \
                 WHERE UPPER(request_id) LIKE ? ESCAPE '\\' \
                 ORDER BY request_id DESC LIMIT 2",
            )
            .bind(pattern)
            .fetch_all(pool)
            .await?
        };
        if rows.len() == 1 {
            let (request_id, decision_json) = rows.remove(0);
            return Ok(Some(LogDecisionResponse {
                request_id,
                decision_json,
            }));
        }
    }
    Ok(None)
}

/// Every attempt of one request in attempt order (D49). An unknown request id
/// yields an empty list; the request itself is checked by the caller when it
/// needs a 404.
pub async fn list_attempts(
    pool: &SqlitePool,
    request_id: &str,
) -> Result<Vec<AttemptEntry>, sqlx::Error> {
    sqlx::query_as::<_, AttemptEntry>(
        "SELECT t.id, t.request_id, t.occurred_at, t.offering_id, t.credential_id, t.outcome, \
                t.upstream_status, t.provider_error_code, t.error_detail, t.latency_ms, t.ttft_ms, \
                t.output_tokens, \
                o.provider_id, pr.name AS provider_name, o.route, o.model_id, \
                m.canonical_name AS model_canonical_name, \
                o.upstream_model_id AS model_upstream_model_id, \
                c.label AS credential_name \
         FROM telemetry_attempts t \
         LEFT JOIN offerings o ON o.id = t.offering_id \
         LEFT JOIN providers pr ON pr.id = o.provider_id \
         LEFT JOIN models m ON m.id = o.model_id \
         LEFT JOIN provider_credentials c ON c.id = t.credential_id \
         WHERE t.request_id = ? \
         ORDER BY t.id ASC",
    )
    .bind(request_id)
    .fetch_all(pool)
    .await
}

/// Failed attempts in the last `hours`, grouped by provider, worst first.
/// Reads `telemetry_attempts`, so the window is the retained telemetry sample
/// (the newest 200 rows per offering) — not an unbounded history (D49).
pub async fn error_summary(
    pool: &SqlitePool,
    hours: i64,
) -> Result<Vec<ErrorSummaryRow>, sqlx::Error> {
    let since = (chrono::Utc::now() - chrono::Duration::hours(hours))
        .format("%Y-%m-%dT%H:%M:%fZ")
        .to_string();
    sqlx::query_as::<_, ErrorSummaryRow>(
        "SELECT pr.id AS provider_id, pr.name AS provider_name, COUNT(*) AS errors, \
                MAX(t.occurred_at) AS last_at \
         FROM telemetry_attempts t \
         JOIN offerings o ON o.id = t.offering_id \
         JOIN providers pr ON pr.id = o.provider_id \
         WHERE t.outcome IS NOT NULL AND t.occurred_at >= ? \
         GROUP BY pr.id, pr.name \
         ORDER BY errors DESC, last_at DESC",
    )
    .bind(&since)
    .fetch_all(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `usage_daily` rows as the tests compare them.
    #[derive(Debug, PartialEq, sqlx::FromRow)]
    struct RollupRow {
        day: String,
        user_id: String,
        offering_id: String,
        input_tokens: i64,
        output_tokens: i64,
        requests: i64,
        cost_usd: f64,
        unpriced_requests: i64,
        priced_requests: i64,
        partial_requests: i64,
        refused_requests: i64,
        reported_cost_usd: f64,
        reported_cost_requests: i64,
    }
    use crate::catalog::PriceRow;
    use crate::money::compute_cost;
    use crate::upstream::sse::Usage;

    async fn pool() -> (std::path::PathBuf, SqlitePool) {
        let dir = std::env::temp_dir().join(format!("gateway-reports-{}", crate::ulid::new_id()));
        let pool = crate::test_support::open_gateway_db(
            &dir.join("gateway.db"),
            &crate::test_support::TestAudit,
        )
        .await
        .expect("open");
        (dir, pool)
    }

    async fn seed_user(pool: &SqlitePool) -> String {
        let id = crate::ulid::new_id();
        sqlx::query(
            "INSERT INTO users (id, email, display_name, password_hash, role, is_active) \
             VALUES (?, ?, 'R', 'x', 'user', 1)",
        )
        .bind(&id)
        .bind(format!("{id}@example.com"))
        .execute(pool)
        .await
        .expect("insert user");
        id
    }

    /// Creates one offering (with its provider and model) and returns its id.
    async fn seed_offering(pool: &SqlitePool, name: &str) -> String {
        let provider_id = crate::ulid::new_id();
        sqlx::query(
            "INSERT INTO providers (id, name, base_url) VALUES (?, ?, 'https://x.example/v1')",
        )
        .bind(&provider_id)
        .bind(format!("{name}-provider"))
        .execute(pool)
        .await
        .expect("insert provider");
        let model_id = crate::ulid::new_id();
        sqlx::query("INSERT INTO models (id, canonical_name) VALUES (?, ?)")
            .bind(&model_id)
            .bind(format!("{name}-model"))
            .execute(pool)
            .await
            .expect("insert model");
        let offering_id = crate::ulid::new_id();
        sqlx::query(
            "INSERT INTO offerings (id, provider_id, model_id, upstream_model_id) \
             VALUES (?, ?, ?, 'up')",
        )
        .bind(&offering_id)
        .bind(&provider_id)
        .bind(&model_id)
        .execute(pool)
        .await
        .expect("insert offering");
        offering_id
    }

    /// Creates one credential under the offering's provider and returns its id.
    async fn seed_credential(pool: &SqlitePool, offering_id: &str, label: &str) -> String {
        let provider_id: String =
            sqlx::query_scalar("SELECT provider_id FROM offerings WHERE id = ?")
                .bind(offering_id)
                .fetch_one(pool)
                .await
                .expect("offering provider");
        let id = crate::ulid::new_id();
        sqlx::query(
            "INSERT INTO provider_credentials (id, provider_id, label, secret_cipher) \
             VALUES (?, ?, ?, 'x')",
        )
        .bind(&id)
        .bind(&provider_id)
        .bind(label)
        .execute(pool)
        .await
        .expect("insert credential");
        id
    }

    /// Inserts one `usage_events` row the way settlement would.
    #[allow(clippy::too_many_arguments)]
    async fn seed_event(
        pool: &SqlitePool,
        request_id: &str,
        user_id: Option<&str>,
        offering_id: Option<&str>,
        started_at: &str,
        input: i64,
        output: i64,
        cost: Option<f64>,
        priced: bool,
    ) {
        sqlx::query(
            "INSERT INTO usage_events \
               (request_id, user_id, offering_id, model_id, input_tokens, output_tokens, \
                tokens_estimated, cost_usd, priced, started_at, occurred_at) \
             VALUES (?, ?, ?, NULL, ?, ?, 0, ?, ?, ?, ?)",
        )
        .bind(request_id)
        .bind(user_id)
        .bind(offering_id)
        .bind(input)
        .bind(output)
        .bind(cost)
        .bind(i64::from(priced))
        .bind(started_at)
        .bind(started_at)
        .execute(pool)
        .await
        .expect("insert event");
    }

    /// Inserts one `usage_events` row with the credential that served it (D76).
    #[allow(clippy::too_many_arguments)]
    async fn seed_credited_event(
        pool: &SqlitePool,
        request_id: &str,
        user_id: &str,
        offering_id: &str,
        credential_id: &str,
        started_at: &str,
        cost: f64,
    ) {
        sqlx::query(
            "INSERT INTO usage_events \
               (request_id, user_id, offering_id, credential_id, model_id, input_tokens, \
                output_tokens, tokens_estimated, cost_usd, priced, started_at, occurred_at) \
             VALUES (?, ?, ?, ?, NULL, 10, 5, 0, ?, 1, ?, ?)",
        )
        .bind(request_id)
        .bind(user_id)
        .bind(offering_id)
        .bind(credential_id)
        .bind(cost)
        .bind(started_at)
        .bind(started_at)
        .execute(pool)
        .await
        .expect("insert credited event");
    }

    /// Inserts one `usage_events` row the way settlement books a pre-send
    /// refusal: nothing consumed (tokens NULL), cost 0.0, fully "priced",
    /// `refused = 1` (migration 0006).
    async fn seed_refusal(
        pool: &SqlitePool,
        request_id: &str,
        user_id: Option<&str>,
        offering_id: Option<&str>,
        started_at: &str,
    ) {
        sqlx::query(
            "INSERT INTO usage_events \
               (request_id, user_id, offering_id, input_tokens, output_tokens, \
                tokens_estimated, cost_usd, priced, refused, started_at, occurred_at) \
             VALUES (?, ?, ?, NULL, NULL, 0, 0.0, 1, 1, ?, ?)",
        )
        .bind(request_id)
        .bind(user_id)
        .bind(offering_id)
        .bind(started_at)
        .bind(started_at)
        .execute(pool)
        .await
        .expect("insert refusal event");
    }

    #[tokio::test]
    async fn rollup_rebuild_is_idempotent() {
        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let off_a = seed_offering(&pool, "a").await;
        let off_b = seed_offering(&pool, "b").await;
        seed_event(
            &pool,
            "r1",
            Some(&user),
            Some(&off_a),
            "2026-11-16T10:00:00.000Z",
            100,
            50,
            Some(0.25),
            true,
        )
        .await;
        seed_event(
            &pool,
            "r2",
            Some(&user),
            Some(&off_a),
            "2026-11-16T11:00:00.000Z",
            10,
            5,
            Some(0.02),
            true,
        )
        .await;
        seed_event(
            &pool,
            "r3",
            Some(&user),
            Some(&off_b),
            "2026-11-15T10:00:00.000Z",
            7,
            3,
            None,
            false,
        )
        .await;

        let first = rebuild_rollups(&pool, Tz::UTC).await.expect("rebuild");
        assert_eq!(first.events, 3);
        assert_eq!(
            first.rows, 2,
            "two (day, user, offering, credential) buckets"
        );

        let rows: Vec<RollupRow> = sqlx::query_as(
            "SELECT day, user_id, offering_id, input_tokens, output_tokens, requests, \
                        cost_usd, unpriced_requests, priced_requests, partial_requests, refused_requests, reported_cost_usd, reported_cost_requests \
                 FROM usage_daily ORDER BY day, offering_id",
        )
        .fetch_all(&pool)
        .await
        .expect("rollup rows");
        assert_eq!(rows[0].day, "2026-11-15");
        assert_eq!(rows[0].requests, 1);
        assert!((rows[0].cost_usd - 0.0).abs() < 1e-9);
        assert_eq!(
            rows[0].unpriced_requests, 1,
            "the unpriced request is counted"
        );
        assert_eq!(rows[1].day, "2026-11-16");
        assert_eq!(rows[1].input_tokens, 110);
        assert_eq!(rows[1].output_tokens, 55);
        assert_eq!(rows[1].requests, 2);
        assert!((rows[1].cost_usd - 0.27).abs() < 1e-9);
        assert_eq!(rows[1].priced_requests, 2);

        // Rebuilding again converges on the same rows, and so does rebuilding
        // after incremental updates.
        let before = format!("{rows:?}");
        rebuild_rollups(&pool, Tz::UTC)
            .await
            .expect("second rebuild");
        rebuild_rollups(&pool, Tz::UTC)
            .await
            .expect("third rebuild");
        let after: Vec<RollupRow> = sqlx::query_as(
            "SELECT day, user_id, offering_id, input_tokens, output_tokens, requests, \
                    cost_usd, unpriced_requests, priced_requests, partial_requests, refused_requests, reported_cost_usd, reported_cost_requests \
             FROM usage_daily ORDER BY day, offering_id",
        )
        .fetch_all(&pool)
        .await
        .expect("rollup rows");
        assert_eq!(format!("{after:?}"), before, "the rebuild is idempotent");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn reports_reconcile_with_usage_events_totals() {
        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let off_a = seed_offering(&pool, "a").await;
        let off_b = seed_offering(&pool, "b").await;
        seed_event(
            &pool,
            "r1",
            Some(&user),
            Some(&off_a),
            "2026-11-16T10:00:00.000Z",
            100,
            50,
            Some(0.25),
            true,
        )
        .await;
        seed_event(
            &pool,
            "r2",
            Some(&user),
            Some(&off_a),
            "2026-11-16T11:00:00.000Z",
            10,
            5,
            Some(0.02),
            true,
        )
        .await;
        seed_event(
            &pool,
            "r3",
            Some(&user),
            Some(&off_b),
            "2026-11-15T10:00:00.000Z",
            7,
            3,
            None,
            false,
        )
        .await;
        seed_event(
            &pool,
            "r4",
            None,
            None,
            "2026-11-14T10:00:00.000Z",
            1,
            1,
            Some(0.0),
            true,
        )
        .await;

        rebuild_rollups(&pool, Tz::UTC).await.expect("rebuild");

        // The raw ledger totals, as the acceptance requires them asserted.
        let (events, input, output, cost, unpriced): (i64, i64, i64, Option<f64>, i64) =
            sqlx::query_as(
                "SELECT COUNT(*), COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0), \
                        SUM(cost_usd), COALESCE(SUM(cost_usd IS NULL), 0) FROM usage_events",
            )
            .fetch_one(&pool)
            .await
            .expect("ledger totals");

        let report = usage_admin(&pool, None, None, None, GroupBy::User)
            .await
            .expect("report");
        assert_eq!(report.totals.usage.requests, events);
        assert_eq!(report.totals.usage.input_tokens, input);
        assert_eq!(report.totals.usage.output_tokens, output);
        assert!((report.totals.usage.cost_usd - cost.unwrap_or(0.0)).abs() < 1e-9);
        assert_eq!(report.totals.usage.unpriced_requests, unpriced);

        // Grouped by day and by offering the totals must agree exactly.
        for group_by in [GroupBy::Day, GroupBy::Offering] {
            let report = usage_admin(&pool, None, None, None, group_by)
                .await
                .expect("report");
            assert_eq!(report.totals.usage.requests, events, "{group_by:?}");
            assert!((report.totals.usage.cost_usd - cost.unwrap_or(0.0)).abs() < 1e-9);
        }

        // The deleted-user bucket is still visible by user, as `''`.
        let report = usage_admin(&pool, None, None, None, GroupBy::User)
            .await
            .expect("report");
        assert!(
            report
                .groups
                .iter()
                .any(|group| group.user_id.as_deref() == Some(""))
        );

        // The self-service report only sees its own rows and sums to the
        // user's share of the ledger.
        let mine = usage_for_user(&pool, &user, None, None)
            .await
            .expect("mine");
        assert_eq!(mine.totals.requests, 3);
        assert!((mine.totals.cost_usd - 0.27).abs() < 1e-9);
        assert_eq!(mine.days.len(), 2);
        assert_eq!(mine.days[0].day, "2026-11-15");

        // Day-range filters are inclusive day keys.
        let ranged = usage_for_user(&pool, &user, Some("2026-11-16"), Some("2026-11-16"))
            .await
            .expect("ranged");
        assert_eq!(ranged.totals.requests, 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// D76: the offering grouping names its model and provider, and the
    /// credential grouping splits one offering's spend by the credential that
    /// served each request.
    #[tokio::test]
    async fn report_groups_name_the_offering_and_the_serving_credential() {
        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let off = seed_offering(&pool, "gpt").await;
        let primary = seed_credential(&pool, &off, "primary").await;
        let backup = seed_credential(&pool, &off, "backup").await;
        seed_credited_event(
            &pool,
            "c1",
            &user,
            &off,
            &primary,
            "2026-11-16T10:00:00.000Z",
            0.25,
        )
        .await;
        seed_credited_event(
            &pool,
            "c2",
            &user,
            &off,
            &backup,
            "2026-11-16T10:00:01.000Z",
            0.10,
        )
        .await;
        // A pre-send refusal never picked a credential and must stay visible
        // in the empty bucket instead of being dropped.
        seed_refusal(
            &pool,
            "c3",
            Some(&user),
            Some(&off),
            "2026-11-16T10:00:02.000Z",
        )
        .await;
        rebuild_rollups(&pool, Tz::UTC).await.expect("rebuild");

        let by_offering = usage_admin(&pool, None, None, None, GroupBy::Offering)
            .await
            .expect("offering report");
        assert_eq!(by_offering.groups.len(), 1);
        let group = &by_offering.groups[0];
        assert_eq!(group.offering_id.as_deref(), Some(off.as_str()));
        assert_eq!(group.model_canonical_name.as_deref(), Some("gpt-model"));
        assert_eq!(group.provider_name.as_deref(), Some("gpt-provider"));
        assert_eq!(
            group.route.as_deref(),
            Some(""),
            "a non-route offering keeps its empty route, not NULL"
        );
        assert_eq!(group.totals.usage.requests, 3);

        let by_credential = usage_admin(&pool, None, None, None, GroupBy::Credential)
            .await
            .expect("credential report");
        assert_eq!(by_credential.groups.len(), 3);
        assert_eq!(by_credential.totals.usage.requests, 3);
        assert!((by_credential.totals.usage.cost_usd - 0.35).abs() < 1e-9);
        let rows: Vec<(String, String, f64)> = by_credential
            .groups
            .iter()
            .map(|group| {
                (
                    group.credential_name.clone().unwrap_or_default(),
                    group.provider_name.clone().unwrap_or_default(),
                    group.totals.usage.cost_usd,
                )
            })
            .collect();
        assert!(rows.contains(&("primary".to_string(), "gpt-provider".to_string(), 0.25)));
        assert!(rows.contains(&("backup".to_string(), "gpt-provider".to_string(), 0.10)));
        let refused = by_credential
            .groups
            .iter()
            .find(|group| group.credential_id.as_deref() == Some(""))
            .expect("the empty credential bucket");
        assert_eq!(refused.credential_name, None);
        assert_eq!(refused.totals.usage.refused_requests, 1);
        assert!((refused.totals.usage.cost_usd - 0.0).abs() < 1e-9);

        // A deleted credential keeps its spend in the `''` bucket instead of
        // dropping it from the totals.
        sqlx::query("DELETE FROM provider_credentials WHERE id = ?")
            .bind(&backup)
            .execute(&pool)
            .await
            .expect("delete credential");
        // The next rebuild re-derives the rollup from the ledger, where the
        // deleted credential's FK already turned the id into NULL.
        rebuild_rollups(&pool, Tz::UTC).await.expect("rebuild");
        let orphaned = usage_admin(&pool, None, None, None, GroupBy::Credential)
            .await
            .expect("credential report");
        assert_eq!(orphaned.totals.usage.requests, 3);
        let orphaned_empty = orphaned
            .groups
            .iter()
            .find(|group| group.credential_id.as_deref() == Some(""))
            .expect("the empty credential bucket");
        assert_eq!(orphaned_empty.totals.usage.requests, 2);
        assert_eq!(orphaned_empty.totals.usage.refused_requests, 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn incremental_updates_match_a_full_rebuild() {
        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let off_a = seed_offering(&pool, "a").await;
        // Two settlements through the incremental UPSERT...
        for (request_id, cost, priced) in [("s1", Some(1.5), true), ("s2", None, false)] {
            let mut tx = pool.begin().await.expect("tx");
            sqlx::query(
                "INSERT INTO usage_events \
                   (request_id, user_id, offering_id, input_tokens, output_tokens, tokens_estimated, \
                    cost_usd, priced, started_at, occurred_at) \
                 VALUES (?, ?, ?, 10, 5, 0, ?, ?, ?, ?)",
            )
            .bind(request_id)
            .bind(&user)
            .bind(&off_a)
            .bind(cost)
            .bind(i64::from(priced))
            .bind("2026-11-16T10:00:00.000Z")
            .bind("2026-11-16T10:00:01.000Z")
            .execute(&mut *tx)
            .await
            .expect("event");
            record_usage(
                &mut tx,
                &UsageRow {
                    day: "2026-11-16",
                    user_id: &user,
                    offering_id: &off_a,
                    credential_id: "",
                    input_tokens: 10,
                    output_tokens: 5,
                    cost_usd: cost,
                    reported_cost_usd: None,
                    priced,
                    refused: false,
                },
            )
            .await
            .expect("record");
            tx.commit().await.expect("commit");
        }

        let incremental: Vec<RollupRow> = sqlx::query_as(
            "SELECT day, user_id, offering_id, input_tokens, output_tokens, requests, \
                        cost_usd, unpriced_requests, priced_requests, partial_requests, refused_requests, reported_cost_usd, reported_cost_requests \
                 FROM usage_daily",
        )
        .fetch_all(&pool)
        .await
        .expect("rows");

        rebuild_rollups(&pool, Tz::UTC).await.expect("rebuild");
        let rebuilt: Vec<RollupRow> = sqlx::query_as(
            "SELECT day, user_id, offering_id, input_tokens, output_tokens, requests, \
                    cost_usd, unpriced_requests, priced_requests, partial_requests, refused_requests, reported_cost_usd, reported_cost_requests \
             FROM usage_daily",
        )
        .fetch_all(&pool)
        .await
        .expect("rows");

        assert_eq!(format!("{incremental:?}"), format!("{rebuilt:?}"));
        assert_eq!(incremental.len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn request_logs_paginate_with_ulid_cursor_and_filter_by_prefix() {
        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let mut seeded_ids = Vec::new();
        for _ in 0..5 {
            let id = crate::ulid::new_id();
            sqlx::query(
                "INSERT INTO request_logs \
                 (request_id, occurred_at, method, path, status, user_id, decision_json) \
                 VALUES (?, ?, 'POST', '/v1/chat/completions', 200, ?, '{\"reason\":\"ok\"}')",
            )
            .bind(&id)
            .bind("2026-11-16T10:00:00.000Z")
            .bind(&user)
            .execute(&pool)
            .await
            .expect("log row");
            seeded_ids.push(id);
        }

        let mut collected = Vec::new();
        let mut before_request_id: Option<String> = None;
        loop {
            let page = list_request_logs(
                &pool,
                &LogFilter {
                    limit: 2,
                    before_request_id: before_request_id.as_deref(),
                    ..LogFilter::default()
                },
            )
            .await
            .expect("page");
            for entry in &page.entries {
                assert_eq!(entry.user_id.as_deref(), Some(user.as_str()));
                // `decision_json` is omitted from list queries and loaded on demand.
                assert!(entry.decision_json.is_none());
                collected.push(entry.request_id.clone());
            }
            match page.next_cursor {
                Some(cursor) => {
                    before_request_id = Some(cursor.before_request_id);
                }
                None => break,
            }
        }
        assert_eq!(collected.len(), 5, "no gaps and no repeats: {collected:?}");
        let expected: Vec<String> = seeded_ids.iter().rev().cloned().collect();
        assert_eq!(collected, expected, "ULIDs sort newest first");

        // Lazy decision lookup works with both the full ULID and a unique suffix/prefix.
        let target = &seeded_ids[2];
        let decision = get_request_decision(&pool, target)
            .await
            .expect("decision query")
            .expect("decision found");
        assert_eq!(decision.request_id, *target);
        assert_eq!(
            decision.decision_json.as_deref(),
            Some("{\"reason\":\"ok\"}")
        );

        // Catch-up query (`after_request_id`) returns only entries strictly newer than the cursor.
        let newer = list_request_logs(
            &pool,
            &LogFilter {
                limit: 10,
                after_request_id: Some(&seeded_ids[2]),
                ..LogFilter::default()
            },
        )
        .await
        .expect("after page");
        let newer_ids: Vec<String> = newer.entries.into_iter().map(|e| e.request_id).collect();
        assert_eq!(
            newer_ids,
            vec![seeded_ids[4].clone(), seeded_ids[3].clone()]
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn partial_prices_understate_the_cost_and_flag_it() {
        // The report's `cost_usd` carries the priced sum; unpriced rows are
        // counted, never added as 0, and a used component without price
        // marks the row incomplete.
        let price = PriceRow {
            offering_id: "off".to_string(),
            input_per_m: Some(1.0),
            output_per_m: None,
            cache_read_per_m: None,
            cache_write_per_m: None,
            reasoning_per_m: None,
            request_fee: None,
            variable_price: 0,
            currency: "USD".to_string(),
            source: "manual".to_string(),
            source_url: None,
            fetched_at: None,
            updated_by: None,
            created_at: "2026-01-01T00:00:00.000Z".to_string(),
            updated_at: "2026-01-01T00:00:00.000Z".to_string(),
        };
        let cost = compute_cost(
            Some(&price),
            Some(&Usage {
                input_tokens: Some(1_000_000),
                output_tokens: Some(500_000),
                ..Usage::default()
            }),
        );
        assert_eq!(
            cost.cost_usd,
            Some(1.0),
            "the unpriced output contributes 0"
        );
        assert!(!cost.priced, "a used component without price is incomplete");
    }

    #[tokio::test]
    async fn rollup_counters_partition_requests_by_price_completeness() {
        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let off = seed_offering(&pool, "a").await;
        // One fully priced, one unpriced (NULL cost), one partial
        // (priced = 0 with a non-NULL understated cost) — review m2.
        for (request_id, cost, priced) in [
            ("full", Some(0.25), true),
            ("none", None, false),
            ("part", Some(0.1), false),
        ] {
            seed_event(
                &pool,
                request_id,
                Some(&user),
                Some(&off),
                "2026-11-16T10:00:00.000Z",
                10,
                5,
                cost,
                priced,
            )
            .await;
            let mut tx = pool.begin().await.expect("tx");
            record_usage(
                &mut tx,
                &UsageRow {
                    day: "2026-11-16",
                    user_id: &user,
                    offering_id: &off,
                    credential_id: "",
                    input_tokens: 10,
                    output_tokens: 5,
                    cost_usd: cost,
                    reported_cost_usd: None,
                    priced,
                    refused: false,
                },
            )
            .await
            .expect("record");
            tx.commit().await.expect("commit");
        }

        // The incremental UPSERT counts the split...
        let incremental = usage_admin(&pool, None, None, None, GroupBy::Day)
            .await
            .expect("report");
        assert_eq!(incremental.totals.usage.requests, 3);
        assert_eq!(incremental.totals.usage.priced_requests, 1);
        assert_eq!(incremental.totals.usage.unpriced_requests, 1);
        assert_eq!(
            incremental.totals.usage.partial_requests, 1,
            "a priced=0 row with a non-NULL understated cost"
        );
        assert_eq!(
            incremental.totals.usage.priced_requests
                + incremental.totals.usage.unpriced_requests
                + incremental.totals.usage.partial_requests
                + incremental.totals.usage.refused_requests,
            incremental.totals.usage.requests,
            "the four counters partition requests"
        );

        // ...and the rebuild derives the same split from `usage_events`.
        rebuild_rollups(&pool, Tz::UTC).await.expect("rebuild");
        let rebuilt = usage_admin(&pool, None, None, None, GroupBy::Day)
            .await
            .expect("report");
        assert_eq!(rebuilt.totals.usage.partial_requests, 1);
        assert_eq!(rebuilt.totals.usage.priced_requests, 1);
        assert_eq!(rebuilt.totals.usage.unpriced_requests, 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A pre-send refusal (nothing consumed, never priced) gets its own
    /// counter and never inflates `priced_requests` (M4 UI-alignment finding
    /// 1) — incrementally and after a full rollup rebuild.
    #[tokio::test]
    async fn refusals_get_their_own_counter_and_flow_through_the_rebuild() {
        /// The counter split one report must show, however it was derived.
        async fn assert_counters(pool: &SqlitePool) {
            let report = usage_admin(pool, None, None, None, GroupBy::Day)
                .await
                .expect("report");
            assert_eq!(report.totals.usage.requests, 2, "requests counts every row");
            assert_eq!(report.totals.usage.priced_requests, 1);
            assert_eq!(
                report.totals.usage.refused_requests, 1,
                "the refusal has its own counter"
            );
            assert_eq!(report.totals.usage.unpriced_requests, 0);
            assert_eq!(report.totals.usage.partial_requests, 0);
            assert_eq!(
                report.totals.usage.priced_requests
                    + report.totals.usage.unpriced_requests
                    + report.totals.usage.partial_requests
                    + report.totals.usage.refused_requests,
                report.totals.usage.requests,
                "the four counters partition requests"
            );
        }

        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let off = seed_offering(&pool, "a").await;
        // One billable (fully priced) request and one refusal.
        seed_event(
            &pool,
            "sent",
            Some(&user),
            Some(&off),
            "2026-11-16T10:00:00.000Z",
            10,
            5,
            Some(0.25),
            true,
        )
        .await;
        seed_refusal(
            &pool,
            "refused",
            Some(&user),
            Some(&off),
            "2026-11-16T11:00:00.000Z",
        )
        .await;

        // The incremental UPSERT books the refusal the same way settlement
        // does (cost 0.0, "priced", nothing consumed)...
        for row in [
            UsageRow {
                day: "2026-11-16",
                user_id: &user,
                offering_id: &off,
                credential_id: "",
                input_tokens: 10,
                output_tokens: 5,
                cost_usd: Some(0.25),
                reported_cost_usd: None,
                priced: true,
                refused: false,
            },
            UsageRow {
                day: "2026-11-16",
                user_id: &user,
                offering_id: &off,
                credential_id: "",
                input_tokens: 0,
                output_tokens: 0,
                cost_usd: Some(0.0),
                reported_cost_usd: None,
                priced: true,
                refused: true,
            },
        ] {
            let mut tx = pool.begin().await.expect("tx");
            record_usage(&mut tx, &row).await.expect("record");
            tx.commit().await.expect("commit");
        }
        assert_counters(&pool).await;

        // ...and the rebuild derives the same split from `usage_events`.
        rebuild_rollups(&pool, Tz::UTC).await.expect("rebuild");
        assert_counters(&pool).await;
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Provider-reported cost: only rows that have one add to the sum and the
    /// counter, and a rebuild derives exactly what the incremental path did.
    #[tokio::test]
    async fn provider_reported_cost_sums_only_the_rows_that_reported_it() {
        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let off = seed_offering(&pool, "a").await;
        for (request_id, cost, reported) in [
            ("one", Some(0.10), Some(0.11)),
            ("two", Some(0.20), Some(0.22)),
            ("three", Some(0.30), None),
        ] {
            seed_event(
                &pool,
                request_id,
                Some(&user),
                Some(&off),
                "2026-11-16T10:00:00.000Z",
                10,
                5,
                cost,
                true,
            )
            .await;
            if let Some(reported) = reported {
                sqlx::query("UPDATE usage_events SET reported_cost_usd = ? WHERE request_id = ?")
                    .bind(reported)
                    .bind(request_id)
                    .execute(&pool)
                    .await
                    .expect("reported cost");
            }
            let mut tx = pool.begin().await.expect("tx");
            record_usage(
                &mut tx,
                &UsageRow {
                    day: "2026-11-16",
                    user_id: &user,
                    offering_id: &off,
                    credential_id: "",
                    input_tokens: 10,
                    output_tokens: 5,
                    cost_usd: cost,
                    reported_cost_usd: reported,
                    priced: true,
                    refused: false,
                },
            )
            .await
            .expect("record");
            tx.commit().await.expect("commit");
        }

        let assert_reported = |report: &UsageReport| {
            assert_eq!(report.totals.reported_cost_requests, 2);
            assert!(
                (report.totals.reported_cost_usd.expect("reported sum") - 0.33).abs() < 1e-9,
                "only the two reporting rows are summed"
            );
            assert_eq!(report.groups.len(), 1, "one local day");
            assert_eq!(report.groups[0].totals.reported_cost_requests, 2);
            assert!(
                (report.groups[0]
                    .totals
                    .reported_cost_usd
                    .expect("group sum")
                    - 0.33)
                    .abs()
                    < 1e-9
            );
        };

        let incremental = usage_admin(&pool, None, None, None, GroupBy::Day)
            .await
            .expect("report");
        assert_reported(&incremental);

        rebuild_rollups(&pool, Tz::UTC).await.expect("rebuild");
        let rebuilt = usage_admin(&pool, None, None, None, GroupBy::Day)
            .await
            .expect("report");
        assert_reported(&rebuilt);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A group whose rows never reported a cost exposes `null`, never `$0.00`.
    #[tokio::test]
    async fn an_unreported_cost_total_stays_null() {
        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let off = seed_offering(&pool, "a").await;
        seed_event(
            &pool,
            "sent",
            Some(&user),
            Some(&off),
            "2026-11-16T10:00:00.000Z",
            10,
            5,
            Some(0.25),
            true,
        )
        .await;

        // The report reads `usage_daily`, so fold the seeded event first.
        rebuild_rollups(&pool, Tz::UTC).await.expect("rebuild");

        for group_by in [GroupBy::Day, GroupBy::User, GroupBy::Offering] {
            let report = usage_admin(&pool, None, None, None, group_by)
                .await
                .expect("report");
            assert_eq!(report.totals.reported_cost_usd, None, "{group_by:?}");
            assert_eq!(report.totals.reported_cost_requests, 0, "{group_by:?}");
            assert_eq!(
                report.groups[0].totals.reported_cost_usd, None,
                "{group_by:?}"
            );
            assert_eq!(
                report.groups[0].totals.reported_cost_requests, 0,
                "{group_by:?}"
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    fn dummy_entry(request_id: &str, client_request_id: Option<&str>) -> RequestLogEntry {
        RequestLogEntry {
            request_id: request_id.to_string(),
            client_request_id: client_request_id.map(str::to_owned),
            occurred_at: "2026-11-20T00:00:00.000Z".to_string(),
            method: Some("POST".to_string()),
            path: Some("/v1/chat/completions".to_string()),
            requested_model: Some("openai/gpt-5".to_string()),
            resolved_offering_id: None,
            provider_id: None,
            provider_name: None,
            route: None,
            model_id: None,
            model_canonical_name: None,
            model_upstream_model_id: None,
            credential_id: None,
            credential_name: None,
            decision_json: None,
            status: None,
            error_class: None,
            error_detail: None,
            upstream_status: None,
            provider_error_code: None,
            bytes_in: Some(10),
            bytes_out: None,
            user_id: Some("u1".to_string()),
            api_key_id: None,
            input_tokens: None,
            output_tokens: None,
            cost_usd: None,
            reported_cost_usd: None,
            tokens_estimated: None,
            latency_ms: None,
            lifecycle: LogLifecycle::InFlight,
        }
    }

    #[test]
    fn live_log_hub_guard_evicts_leaked_in_flight_and_reports_lagged() {
        let hub = Arc::new(LiveLogHub::with_capacity(2));
        let mut rx = hub.subscribe();

        // Dropping `InFlightGuard` without `complete` removes the entry and broadcasts `settled`.
        let id = crate::ulid::new_id();
        {
            let _guard = hub.begin_in_flight(
                dummy_entry(&id, None),
                Some("{\"reason\":\"in-flight\"}".to_string()),
            );
            assert_eq!(hub.list_in_flight().len(), 1);
            assert_eq!(
                hub.in_flight_decision(&id),
                Some(Some("{\"reason\":\"in-flight\"}".to_string()))
            );
        }
        assert_eq!(
            hub.list_in_flight().len(),
            0,
            "dropped guard must evict the in-flight entry"
        );
        let started = rx.try_recv().expect("started event");
        assert_eq!(started.kind, "started");
        let settled = rx.try_recv().expect("settled event from guard drop");
        assert_eq!(settled.kind, "settled");
        assert_eq!(settled.entry.status, Some(500));

        // Overflowing the bounded broadcast ring surfaces `RecvError::Lagged`.
        for i in 0..5 {
            hub.record_settled(dummy_entry(&format!("01J0000000000000000000000{i}"), None));
        }
        let lagged = rx.try_recv();
        assert!(
            matches!(
                lagged,
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_))
            ),
            "expected Lagged, got {lagged:?}"
        );
    }

    #[tokio::test]
    async fn client_request_id_prefix_escapes_underscore_wildcards() {
        let (dir, pool) = pool().await;
        let user = seed_user(&pool).await;
        let id_underscore = crate::ulid::new_id();
        let id_other = crate::ulid::new_id();
        for (id, cid) in [(&id_underscore, "cli_live_1"), (&id_other, "cliXlive_1")] {
            sqlx::query(
                "INSERT INTO request_logs \
                 (request_id, client_request_id, occurred_at, method, path, status, user_id) \
                 VALUES (?, ?, '2026-11-20T00:00:00.000Z', 'POST', '/v1/chat/completions', 200, ?)",
            )
            .bind(id)
            .bind(cid)
            .bind(&user)
            .execute(&pool)
            .await
            .expect("insert log");
        }
        let page = list_request_logs(
            &pool,
            &LogFilter {
                limit: 10,
                request_id_prefix: Some("cli_live"),
                ..LogFilter::default()
            },
        )
        .await
        .expect("filtered");
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].request_id, id_underscore);
        std::fs::remove_dir_all(&dir).ok();
    }
}
