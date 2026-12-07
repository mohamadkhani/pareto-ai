//! Durable provider events for commercial consumers.
//!
//! The engine writes one row into `provider_events` in the same transaction as
//! the price or balance change that caused it (transactional outbox). A crash
//! between the change and a consumer read therefore cannot lose the event, and
//! a restart reads the same rows back. Consumers (the console's admin Telegram
//! bot) call [`pending`] and then [`mark_delivered`].
//!
//! `payload_json` is the versioned wire document; the table columns are the
//! query surface. This module carries provider costs only: no sale price,
//! credits, payment data, Telegram token, or console-specific formatting.
//!
//! A component that is absent from `old`/`new` is unknown; it is never a zero.

use serde::{Deserialize, Serialize};
use sqlx::{SqliteConnection, SqlitePool};

use crate::catalog::{PriceRow, SyncPrice};

/// Version of the `payload_json` document. Bump it when a field changes
/// meaning; consumers must reject an unknown major version rather than guess.
pub const SCHEMA_VERSION: u32 = 1;

/// Source recorded for balance events: the value came from the provider's
/// balance connector, not from a manual edit.
pub const BALANCE_SOURCE: &str = "provider_api";

/// The event types the engine emits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderEventKind {
    #[serde(rename = "provider.price_changed")]
    PriceChanged,
    #[serde(rename = "provider.balance_low")]
    BalanceLow,
    #[serde(rename = "provider.balance_fetch_failed")]
    BalanceFetchFailed,
}

impl ProviderEventKind {
    /// Every kind, for schema tests and consumers that iterate the set.
    pub const ALL: [Self; 3] = [
        Self::PriceChanged,
        Self::BalanceLow,
        Self::BalanceFetchFailed,
    ];

    /// The stable wire spelling (`provider.price_changed`, ...).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PriceChanged => "provider.price_changed",
            Self::BalanceLow => "provider.balance_low",
            Self::BalanceFetchFailed => "provider.balance_fetch_failed",
        }
    }
}

/// The provider an event belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderRef {
    pub id: String,
    pub name: String,
}

/// The credential an event belongs to. Absent for provider-wide events such as
/// the OpenRouter catalog sync that has no per-credential key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialRef {
    pub id: String,
    pub label: String,
}

/// The offering and model an event belongs to. `route` is the upstream
/// provider tag when the offering is a routed (per-provider) one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfferingRef {
    pub id: String,
    pub model_id: String,
    pub model_name: String,
    pub upstream_model_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
}

/// The price or balance components before and after an event.
///
/// Price and balance components share this shape so consumers parse one type.
/// Absent components are unknown. `currency` is always present; price amounts
/// are USD per 1M tokens (or a flat per-request fee), and a balance amount is
/// in the reported currency.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EventValues {
    pub currency: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_per_m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_per_m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_per_m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_per_m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_per_m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_fee: Option<f64>,
    /// The source published a negative ("variable price") component.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variable_price: Option<bool>,
    /// Remaining provider balance, in [`Currency`](Self::currency).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance_usd: Option<f64>,
    /// The provider stated the balance is usable. `None` for price events.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available: Option<bool>,
}

impl EventValues {
    /// The components of a price row already stored for an offering.
    pub fn from_price_row(row: &PriceRow) -> Self {
        Self {
            currency: row.currency.clone(),
            input_per_m: row.input_per_m,
            output_per_m: row.output_per_m,
            cache_read_per_m: row.cache_read_per_m,
            cache_write_per_m: row.cache_write_per_m,
            reasoning_per_m: row.reasoning_per_m,
            request_fee: row.request_fee,
            variable_price: Some(row.variable_price != 0),
            balance_usd: None,
            available: None,
        }
    }

    /// The components a sync is about to store for an offering.
    pub fn from_sync_price(price: &SyncPrice) -> Self {
        Self {
            currency: price.currency.clone(),
            input_per_m: price.input_per_m,
            output_per_m: price.output_per_m,
            cache_read_per_m: price.cache_read_per_m,
            cache_write_per_m: price.cache_write_per_m,
            reasoning_per_m: price.reasoning_per_m,
            request_fee: price.request_fee,
            variable_price: Some(price.variable_price),
            balance_usd: None,
            available: None,
        }
    }

    /// The balance components a successful fetch reported. `available` says
    /// whether the provider considers the amount usable; an unknown amount is
    /// absent, never zero.
    pub fn balance(balance_usd: Option<f64>, available: bool, currency: &str) -> Self {
        Self {
            currency: currency.to_string(),
            balance_usd,
            available: Some(available),
            ..Self::default()
        }
    }

    /// The balance components stored before a fetch, if the credential has any
    /// recorded state yet. A never-fetched credential yields `None`.
    pub fn stored_balance(
        balance_usd: Option<f64>,
        available: Option<bool>,
        currency: Option<&str>,
    ) -> Option<Self> {
        if balance_usd.is_none() && available.is_none() {
            return None;
        }
        Some(Self {
            currency: currency.unwrap_or("USD").to_string(),
            balance_usd,
            available,
            ..Self::default()
        })
    }
}

/// One durable provider event: the outbox row's payload document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderEvent {
    pub schema_version: u32,
    pub id: String,
    #[serde(rename = "type")]
    pub kind: ProviderEventKind,
    /// When the engine emitted the event (UTC ISO-8601).
    pub occurred_at: String,
    /// When the change takes effect: the price fetch or balance fetch time.
    pub effective_at: String,
    pub source: String,
    pub provider: ProviderRef,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential: Option<CredentialRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offering: Option<OfferingRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old: Option<EventValues>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new: Option<EventValues>,
    /// The low threshold that was crossed (`provider.balance_low` only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold_usd: Option<f64>,
    /// The fetch error (`provider.balance_fetch_failed` only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A price change to record. `old` is the stored row before the sync and
/// `new` is the row the sync writes.
pub struct PriceChange<'a> {
    pub provider_id: &'a str,
    pub credential_id: Option<&'a str>,
    pub offering_id: &'a str,
    pub old: Option<&'a PriceRow>,
    pub new: &'a SyncPrice,
    pub source: &'a str,
    pub effective_at: &'a str,
}

/// A balance threshold crossing to record.
pub struct BalanceLow<'a> {
    pub provider_id: &'a str,
    pub credential_id: &'a str,
    pub old: Option<&'a EventValues>,
    pub new: &'a EventValues,
    pub threshold_usd: f64,
    pub effective_at: &'a str,
}

/// A failed balance fetch to record.
pub struct BalanceFetchFailed<'a> {
    pub provider_id: &'a str,
    pub credential_id: &'a str,
    pub old: Option<&'a EventValues>,
    pub error: &'a str,
    pub effective_at: &'a str,
}

/// Reads the price row an offering has now, if any, so a sync can report the
/// previous components. Runs inside the caller's transaction.
pub async fn current_price(
    conn: &mut SqliteConnection,
    offering_id: &str,
) -> Result<Option<PriceRow>, sqlx::Error> {
    sqlx::query_as::<_, PriceRow>(
        "SELECT offering_id, input_per_m, output_per_m, cache_read_per_m, \
                cache_write_per_m, reasoning_per_m, request_fee, variable_price, \
                currency, source, source_url, fetched_at, updated_by, created_at, updated_at \
         FROM prices WHERE offering_id = ?",
    )
    .bind(offering_id)
    .fetch_optional(conn)
    .await
}

/// Records one `provider.price_changed` row in the caller's transaction.
pub async fn record_price_changed(
    conn: &mut SqliteConnection,
    change: &PriceChange<'_>,
) -> Result<(), sqlx::Error> {
    let event = ProviderEvent {
        schema_version: SCHEMA_VERSION,
        id: crate::ulid::new_id(),
        kind: ProviderEventKind::PriceChanged,
        occurred_at: crate::catalog::now_ts(),
        effective_at: change.effective_at.to_string(),
        source: change.source.to_string(),
        provider: provider_ref(conn, change.provider_id).await?,
        credential: credential_ref(conn, change.credential_id).await?,
        offering: Some(offering_ref(conn, change.offering_id).await?),
        old: change.old.map(EventValues::from_price_row),
        new: Some(EventValues::from_sync_price(change.new)),
        threshold_usd: None,
        error: None,
    };
    insert(conn, &event).await
}

/// Records one `provider.balance_low` row for a threshold crossing.
pub async fn record_balance_low(
    conn: &mut SqliteConnection,
    change: &BalanceLow<'_>,
) -> Result<(), sqlx::Error> {
    let event = ProviderEvent {
        schema_version: SCHEMA_VERSION,
        id: crate::ulid::new_id(),
        kind: ProviderEventKind::BalanceLow,
        occurred_at: crate::catalog::now_ts(),
        effective_at: change.effective_at.to_string(),
        source: BALANCE_SOURCE.to_string(),
        provider: provider_ref(conn, change.provider_id).await?,
        credential: credential_ref(conn, Some(change.credential_id)).await?,
        offering: None,
        old: change.old.cloned(),
        new: Some(change.new.clone()),
        threshold_usd: Some(change.threshold_usd),
        error: None,
    };
    insert(conn, &event).await
}

/// Records one `provider.balance_fetch_failed` row. The last stored balance,
/// when there is one, stays in `old`; `new` is absent because the fetch did not
/// produce a value.
pub async fn record_balance_fetch_failed(
    conn: &mut SqliteConnection,
    change: &BalanceFetchFailed<'_>,
) -> Result<(), sqlx::Error> {
    let event = ProviderEvent {
        schema_version: SCHEMA_VERSION,
        id: crate::ulid::new_id(),
        kind: ProviderEventKind::BalanceFetchFailed,
        occurred_at: crate::catalog::now_ts(),
        effective_at: change.effective_at.to_string(),
        source: BALANCE_SOURCE.to_string(),
        provider: provider_ref(conn, change.provider_id).await?,
        credential: credential_ref(conn, Some(change.credential_id)).await?,
        offering: None,
        old: change.old.cloned(),
        new: None,
        threshold_usd: None,
        error: Some(change.error.to_string()),
    };
    insert(conn, &event).await
}

/// Writes one event into the outbox. The caller must already be in the
/// transaction that makes the underlying change.
pub async fn insert(conn: &mut SqliteConnection, event: &ProviderEvent) -> Result<(), sqlx::Error> {
    let payload =
        serde_json::to_string(event).map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
    let offering_id = event.offering.as_ref().map(|offering| &offering.id);
    let model_id = event.offering.as_ref().map(|offering| &offering.model_id);
    sqlx::query(
        "INSERT INTO provider_events \
           (id, schema_version, kind, provider_id, credential_id, offering_id, \
            model_id, source, occurred_at, effective_at, payload_json) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&event.id)
    .bind(i64::from(event.schema_version))
    .bind(event.kind.as_str())
    .bind(&event.provider.id)
    .bind(event.credential.as_ref().map(|credential| &credential.id))
    .bind(offering_id)
    .bind(model_id)
    .bind(&event.source)
    .bind(&event.occurred_at)
    .bind(&event.effective_at)
    .bind(&payload)
    .execute(conn)
    .await?;
    Ok(())
}

/// The oldest undelivered events, parsed from `payload_json`. Consumers mark
/// each one delivered after acting on it.
pub async fn pending(pool: &SqlitePool, limit: i64) -> Result<Vec<ProviderEvent>, EventError> {
    let payloads: Vec<String> = sqlx::query_scalar(
        "SELECT payload_json FROM provider_events \
         WHERE delivered_at IS NULL ORDER BY occurred_at, id LIMIT ?",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    payloads
        .into_iter()
        .map(|payload| serde_json::from_str(&payload).map_err(EventError::Json))
        .collect()
}

/// Marks one event delivered. Returns whether the row existed and was still
/// pending, so a consumer can distinguish a lost row from a repeated call.
pub async fn mark_delivered(pool: &SqlitePool, id: &str, at: &str) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE provider_events SET delivered_at = ? \
         WHERE id = ? AND delivered_at IS NULL",
    )
    .bind(at)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Reads the provider's stable identity for the event payload.
async fn provider_ref(
    conn: &mut SqliteConnection,
    provider_id: &str,
) -> Result<ProviderRef, sqlx::Error> {
    let (id, name): (String, String) =
        sqlx::query_as("SELECT id, name FROM providers WHERE id = ?")
            .bind(provider_id)
            .fetch_one(&mut *conn)
            .await?;
    Ok(ProviderRef { id, name })
}

/// Reads the credential's label when the event has one.
async fn credential_ref(
    conn: &mut SqliteConnection,
    credential_id: Option<&str>,
) -> Result<Option<CredentialRef>, sqlx::Error> {
    let Some(credential_id) = credential_id else {
        return Ok(None);
    };
    let (id, label): (String, String) =
        sqlx::query_as("SELECT id, label FROM provider_credentials WHERE id = ?")
            .bind(credential_id)
            .fetch_one(&mut *conn)
            .await?;
    Ok(Some(CredentialRef { id, label }))
}

/// Reads the offering and model identity for the event payload.
async fn offering_ref(
    conn: &mut SqliteConnection,
    offering_id: &str,
) -> Result<OfferingRef, sqlx::Error> {
    let (id, model_id, model_name, upstream_model_id, route): (
        String,
        String,
        String,
        String,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT o.id, o.model_id, m.canonical_name, o.upstream_model_id, \
                NULLIF(o.route, '') \
         FROM offerings o JOIN models m ON m.id = o.model_id \
         WHERE o.id = ?",
    )
    .bind(offering_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(OfferingRef {
        id,
        model_id,
        model_name,
        upstream_model_id,
        route,
    })
}

/// A failure to read or parse the outbox. A malformed payload is reported,
/// never skipped silently.
#[derive(Debug, thiserror::Error)]
pub enum EventError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("stored provider event is not valid JSON: {0}")]
    Json(#[from] serde_json::Error),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::SyncPrice;

    fn price() -> EventValues {
        EventValues {
            currency: "USD".to_string(),
            input_per_m: Some(2.5),
            output_per_m: Some(10.0),
            cache_read_per_m: Some(1.25),
            cache_write_per_m: Some(6.25),
            reasoning_per_m: None,
            request_fee: Some(0.0004),
            variable_price: Some(false),
            balance_usd: None,
            available: None,
        }
    }

    fn provider() -> ProviderRef {
        ProviderRef {
            id: "p1".to_string(),
            name: "OpenRouter".to_string(),
        }
    }

    fn offering() -> OfferingRef {
        OfferingRef {
            id: "o1".to_string(),
            model_id: "m1".to_string(),
            model_name: "openai/gpt-4o".to_string(),
            upstream_model_id: "openai/gpt-4o".to_string(),
            route: None,
        }
    }

    /// Every kind serializes to its stable spelling and round-trips unchanged.
    #[test]
    fn each_event_type_round_trips_through_json() {
        let events = [
            ProviderEvent {
                schema_version: SCHEMA_VERSION,
                id: "01event".to_string(),
                kind: ProviderEventKind::PriceChanged,
                occurred_at: "2026-12-06T10:00:00.000Z".to_string(),
                effective_at: "2026-12-06T09:59:00.000Z".to_string(),
                source: "openrouter".to_string(),
                provider: provider(),
                credential: None,
                offering: Some(offering()),
                old: Some(EventValues {
                    input_per_m: Some(2.0),
                    output_per_m: Some(8.0),
                    ..price()
                }),
                new: Some(price()),
                threshold_usd: None,
                error: None,
            },
            ProviderEvent {
                schema_version: SCHEMA_VERSION,
                id: "02event".to_string(),
                kind: ProviderEventKind::BalanceLow,
                occurred_at: "2026-12-06T10:00:00.000Z".to_string(),
                effective_at: "2026-12-06T10:00:00.000Z".to_string(),
                source: BALANCE_SOURCE.to_string(),
                provider: provider(),
                credential: Some(CredentialRef {
                    id: "c1".to_string(),
                    label: "primary".to_string(),
                }),
                offering: None,
                old: Some(EventValues::balance(Some(12.34), true, "USD")),
                new: Some(EventValues::balance(Some(2.5), true, "USD")),
                threshold_usd: Some(5.0),
                error: None,
            },
            ProviderEvent {
                schema_version: SCHEMA_VERSION,
                id: "03event".to_string(),
                kind: ProviderEventKind::BalanceFetchFailed,
                occurred_at: "2026-12-06T10:00:00.000Z".to_string(),
                effective_at: "2026-12-06T10:00:00.000Z".to_string(),
                source: BALANCE_SOURCE.to_string(),
                provider: provider(),
                credential: Some(CredentialRef {
                    id: "c1".to_string(),
                    label: "primary".to_string(),
                }),
                offering: None,
                old: Some(EventValues::balance(Some(2.5), true, "USD")),
                new: None,
                threshold_usd: None,
                error: Some("connection timed out".to_string()),
            },
        ];

        for event in events {
            let value = serde_json::to_value(&event).expect("serialize");
            assert_eq!(value["schema_version"], SCHEMA_VERSION);
            assert_eq!(value["type"], event.kind.as_str());
            assert_eq!(value["id"], event.id);
            let parsed: ProviderEvent = serde_json::from_value(value).expect("parse");
            assert_eq!(parsed, event, "{} must round-trip", event.kind.as_str());
        }
    }

    /// The wire document carries the required names and omits absent parts
    /// instead of writing null placeholders.
    #[test]
    fn price_event_wire_shape_is_stable() {
        let event = ProviderEvent {
            schema_version: SCHEMA_VERSION,
            id: "01event".to_string(),
            kind: ProviderEventKind::PriceChanged,
            occurred_at: "2026-12-06T10:00:00.000Z".to_string(),
            effective_at: "2026-12-06T09:59:00.000Z".to_string(),
            source: "provider_api".to_string(),
            provider: provider(),
            credential: None,
            offering: Some(offering()),
            old: None,
            new: Some(price()),
            threshold_usd: None,
            error: None,
        };
        let value = serde_json::to_value(&event).expect("serialize");
        assert_eq!(value["provider"]["name"], "OpenRouter");
        assert_eq!(value["offering"]["model_name"], "openai/gpt-4o");
        assert_eq!(value["new"]["input_per_m"], 2.5);
        assert_eq!(value["new"]["currency"], "USD");
        assert!(value.get("old").is_none(), "an absent old state is omitted");
        assert!(value.get("credential").is_none());
        assert!(value.get("error").is_none());
    }

    #[test]
    fn kind_spellings_are_exhaustive() {
        let spellings: Vec<&str> = ProviderEventKind::ALL
            .iter()
            .map(|kind| kind.as_str())
            .collect();
        assert_eq!(
            spellings,
            vec![
                "provider.price_changed",
                "provider.balance_low",
                "provider.balance_fetch_failed"
            ]
        );
    }

    #[test]
    fn sync_price_maps_to_the_new_components() {
        let values = EventValues::from_sync_price(&SyncPrice {
            input_per_m: Some(1.0),
            output_per_m: Some(2.0),
            currency: "USD".to_string(),
            variable_price: true,
            ..SyncPrice::default()
        });
        assert_eq!(values.input_per_m, Some(1.0));
        assert_eq!(values.output_per_m, Some(2.0));
        assert_eq!(values.variable_price, Some(true));
        assert_eq!(values.balance_usd, None);
    }
}
