//! Stable raw-usage record and request-id lookup for in-process callers.
//!
//! The chat pipeline already writes one `usage_events` row per request. This
//! module exposes that row as a public, stable [`Usage`] type so a commercial
//! control plane can settle from the tokens the provider actually reported
//! (or from the flagged estimate) without reading the database schema.
//!
//! Boundary: [`Usage`] carries raw token counts, the provider's per-request
//! fee, and request metadata. It never carries a sale price, a customer
//! credit amount, a plan, or a payment.
//!
//! Lookup is read-only: calling [`lookup`] any number of times for one
//! `request_id` returns the same settled row and never creates a second
//! settlement or adds the request to a rollup twice.

use sqlx::SqlitePool;
use tokio::sync::oneshot;

/// One settled request's raw usage, as written by the chat pipeline.
///
/// Token counts are `Option`: `None` means the upstream reported no count and
/// no estimate was possible (a request that never reached an upstream), while
/// `Some(0)` means a known zero. [`Usage::is_missing`] makes that distinction
/// explicit. `estimated` is true when the token counts are the `chars/4`
/// fallback rather than the upstream's own `usage` object.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Usage {
    /// Server-generated ledger key; the same id the response and error bodies
    /// carry.
    pub request_id: String,
    /// Prompt tokens reported (or estimated) for the request.
    pub input_tokens: Option<i64>,
    /// Completion tokens reported (or estimated) for the request.
    pub output_tokens: Option<i64>,
    /// Prompt tokens served from the provider's cache.
    pub cache_read_tokens: Option<i64>,
    /// Prompt tokens written to the provider's cache.
    pub cache_write_tokens: Option<i64>,
    /// Reasoning tokens included in the completion.
    pub reasoning_tokens: Option<i64>,
    /// The provider's flat per-request fee in USD, when its price row has one.
    pub request_fee_usd: Option<f64>,
    /// The provider's own cost for the request in USD, when it reports one
    /// (OpenRouter's `usage.cost` or a compatible `usage.cost_usd`, D79/D82).
    /// Observational only: never a sale price or a customer credit, and never
    /// the number budgets enforce.
    pub reported_cost_usd: Option<f64>,
    /// True when the token counts are the `chars/4` fallback, not upstream
    /// `usage`; a caller that bills from usage must treat the value as an
    /// estimate.
    pub estimated: bool,
    /// The model id that served the request (`None` for a pre-dispatch
    /// refusal).
    pub model: Option<String>,
    /// The settled HTTP status (`200`, `499` for a client disconnect, or the
    /// refusal/failure status).
    pub status: Option<i64>,
    /// The request's wall-clock start, stored as UTC ISO-8601.
    pub started_at: Option<String>,
}

impl Usage {
    /// True when no token count is known: the request settled with missing
    /// usage, not with zero usage. `Some(0)` counts are known and return
    /// `false`.
    pub fn is_missing(&self) -> bool {
        self.input_tokens.is_none()
            && self.output_tokens.is_none()
            && self.cache_read_tokens.is_none()
            && self.cache_write_tokens.is_none()
            && self.reasoning_tokens.is_none()
    }
}

/// A settled usage row could not be read from the database.
#[derive(Debug, thiserror::Error)]
pub enum UsageError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
}

/// Looks up one settled request by its server-generated `request_id`.
///
/// The lookup is read-only: a duplicate lookup returns the same row and can
/// never create a second ledger row or double-count a rollup. `Ok(None)` means the
/// request has not settled yet (or the id is unknown); use [`UsageHandle`]
/// from a stream to wait for the settlement instead of polling.
pub async fn lookup(pool: &SqlitePool, request_id: &str) -> Result<Option<Usage>, UsageError> {
    let row = sqlx::query_as::<_, UsageRow>(
        "SELECT request_id, input_tokens, output_tokens, cache_read_tokens, \
         cache_write_tokens, reasoning_tokens, request_fee_usd, reported_cost_usd, \
         tokens_estimated, model_id, status, started_at \
         FROM usage_events WHERE request_id = ? LIMIT 1",
    )
    .bind(request_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(Usage::from))
}

/// A one-shot receiver for the settled usage of a streaming request.
///
/// The chat pipeline sends the value after settlement finishes; on a healthy
/// write the row is committed first, so awaiting [`UsageHandle::wait`] after
/// the response body ends (or after a disconnect drops it) yields the row a
/// later [`lookup`] will read. Awaiting before the body ends is not useful:
/// the stream is still running, and the handle intentionally does not buffer
/// proxy bytes.
#[derive(Debug)]
pub struct UsageHandle {
    rx: oneshot::Receiver<Usage>,
}

impl UsageHandle {
    pub(crate) fn new(rx: oneshot::Receiver<Usage>) -> Self {
        Self { rx }
    }

    /// Waits for the stream's settlement and returns the usage it booked.
    ///
    /// `None` only when the runner ended without producing a settlement (for
    /// example a panicked task); a settled disconnect still returns its row.
    pub async fn wait(self) -> Option<Usage> {
        self.rx.await.ok()
    }
}

#[derive(sqlx::FromRow)]
struct UsageRow {
    request_id: String,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
    reasoning_tokens: Option<i64>,
    request_fee_usd: Option<f64>,
    reported_cost_usd: Option<f64>,
    tokens_estimated: i64,
    model_id: Option<String>,
    status: Option<i64>,
    started_at: Option<String>,
}

impl From<UsageRow> for Usage {
    fn from(row: UsageRow) -> Self {
        Self {
            request_id: row.request_id,
            input_tokens: row.input_tokens,
            output_tokens: row.output_tokens,
            cache_read_tokens: row.cache_read_tokens,
            cache_write_tokens: row.cache_write_tokens,
            reasoning_tokens: row.reasoning_tokens,
            request_fee_usd: row.request_fee_usd,
            reported_cost_usd: row.reported_cost_usd,
            estimated: row.tokens_estimated != 0,
            model: row.model_id,
            status: row.status,
            started_at: row.started_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage() -> Usage {
        Usage {
            request_id: "req-1".to_string(),
            input_tokens: Some(0),
            output_tokens: Some(0),
            cache_read_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
            request_fee_usd: None,
            reported_cost_usd: None,
            estimated: false,
            model: Some("m".to_string()),
            status: Some(200),
            started_at: Some("2026-01-01T00:00:00.000Z".to_string()),
        }
    }

    #[test]
    fn zero_usage_is_not_missing_usage() {
        assert!(!usage().is_missing());
    }

    #[test]
    fn all_null_counts_are_missing_usage() {
        let missing = Usage {
            input_tokens: None,
            output_tokens: None,
            ..usage()
        };
        assert!(missing.is_missing());
    }
}
