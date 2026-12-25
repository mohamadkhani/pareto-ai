//! "Test this offering": one real, tiny chat completion sent straight to an
//! offering's upstream with a chosen credential.
//!
//! The probe bypasses routing, grants, the breaker, and telemetry on purpose:
//! its job is to answer "does *this* model answer through *this* key", and a
//! router decision or a shared circuit state would blur that answer. It costs
//! real money, so the prompt and the output cap are fixed and small.
//!
//! A success requires an OpenAI-compatible body with at least one choice and a
//! non-empty answer; an HTTP 200 with a bare or malformed body is a failure.

use std::time::Duration;

use serde_json::json;

use crate::catalog::{self, CatalogError};
use crate::probe::ProbeResult;
use crate::secrets::SecretBox;
use crate::upstream::{Budget, UpstreamCall, UpstreamClient, UpstreamError, UpstreamTarget};

/// The fixed prompt. Short and cheap, and its answer says "the model ran".
const TEST_PROMPT: &str = "Reply with the single word OK.";

/// Output cap, so a provider that ignores the instruction cannot bill much.
const TEST_MAX_TOKENS: i64 = 16;

/// Whole-probe deadline, headers and body included.
const TEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Hard cap on the body kept in memory; a chat answer is far smaller.
const MAX_TEST_BODY: usize = 256 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum OfferingTestError {
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    /// The chosen credential belongs to another provider, so testing this
    /// offering with it would prove nothing.
    #[error("credential {0} does not belong to this offering's provider")]
    WrongProvider(String),
}

/// Runs the probe and returns the outcome; the caller records it.
///
/// Fails only when the catalog rows are missing or mismatched — every upstream
/// failure is an `ok: false` result with a redacted summary, exactly like the
/// credential health probe.
pub async fn test_offering(
    pool: &sqlx::SqlitePool,
    secrets: &SecretBox,
    client: &UpstreamClient,
    offering_id: &str,
    credential_id: &str,
) -> Result<ProbeResult, OfferingTestError> {
    let offering = catalog::get_offering(pool, offering_id)
        .await?
        .ok_or(CatalogError::NotFound("offering"))?;
    let provider = catalog::get_provider(pool, &offering.provider_id)
        .await?
        .ok_or(CatalogError::NotFound("provider"))?;
    let credential = catalog::get_credential(pool, credential_id)
        .await?
        .ok_or(CatalogError::NotFound("credential"))?;
    if credential.provider_id != offering.provider_id {
        return Err(OfferingTestError::WrongProvider(credential.id));
    }

    // The same body builder as the data plane, so an offering pinned to one
    // upstream provider (D71) is tested through that route, not the default.
    let routing = offering
        .routing_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
    let body = crate::upstream::build_body(
        &serde_json::Map::new(),
        &[json!({ "role": "user", "content": TEST_PROMPT })],
        &offering.upstream_model_id,
        false,
        Some(TEST_MAX_TOKENS),
        routing.as_ref(),
    );
    // The provider's reported-cost request headers ride along, so the probe
    // sends the same headers as real traffic (D88).
    let compiled =
        crate::reported_cost::parse(provider.reported_cost_json.as_deref()).and_then(|config| {
            match crate::reported_cost::CompiledReportedCost::compile(&config) {
                Ok(compiled) => compiled,
                Err(error) => {
                    tracing::warn!(
                        provider_id = %provider.id,
                        error = %error,
                        "ignoring invalid reported_cost configuration"
                    );
                    None
                }
            }
        });
    let provider_headers = compiled.as_ref().map(|compiled| &compiled.request_headers);
    let call = match UpstreamCall::build(
        secrets,
        &UpstreamTarget {
            base_url: &provider.base_url,
            credential_id: &credential.id,
            secret_cipher: &credential.secret_cipher,
            credential_headers_json: credential.headers_json.as_deref(),
            offering_id: &offering.id,
            offering_headers_json: offering.headers_json.as_deref(),
            provider_headers,
        },
        body,
    ) {
        Ok(call) => call,
        // `build` fails only on decrypting or header-material problems, which
        // are our configuration and never contain usable provider text.
        Err(UpstreamError::Credential(_)) => {
            return Ok(ProbeResult {
                ok: false,
                http_status: None,
                latency_ms: 0,
                error: Some("credential material unusable".to_string()),
            });
        }
        Err(error) => return Ok(failure(&error, 0)),
    };

    let now = tokio::time::Instant::now();
    let budget = Budget {
        first_byte: now + TEST_TIMEOUT,
        idle: TEST_TIMEOUT,
        total: now + TEST_TIMEOUT,
    };
    let started = std::time::Instant::now();
    let mut stream = match client.open(&call, budget).await {
        Ok(stream) => stream,
        Err(error) => {
            return Ok(failure(&error, started.elapsed().as_millis() as u64));
        }
    };

    let mut buffer: Vec<u8> = Vec::new();
    loop {
        match stream.next_chunk().await {
            Ok(Some(chunk)) => {
                if buffer.len() + chunk.len() > MAX_TEST_BODY {
                    return Ok(ProbeResult {
                        ok: false,
                        http_status: Some(200),
                        latency_ms: started.elapsed().as_millis() as u64,
                        error: Some("the test response was larger than expected".to_string()),
                    });
                }
                buffer.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(error) => {
                return Ok(failure(&error, started.elapsed().as_millis() as u64));
            }
        }
    }
    let latency_ms = started.elapsed().as_millis() as u64;
    Ok(match answer_text(&buffer) {
        Ok(()) => ProbeResult {
            ok: true,
            http_status: Some(200),
            latency_ms,
            error: None,
        },
        Err(message) => ProbeResult {
            ok: false,
            http_status: Some(200),
            latency_ms,
            error: Some(message),
        },
    })
}

/// Maps an upstream failure onto the probe shape, keeping the provider's own
/// HTTP status (the routing-mapped status would hide, say, a 401).
fn failure(error: &UpstreamError, latency_ms: u64) -> ProbeResult {
    let http_status = match error {
        UpstreamError::Http { status, .. } => Some(i64::from(*status)),
        _ => None,
    };
    let error = error
        .error_detail()
        .and_then(|detail| detail.detail)
        .unwrap_or_else(|| error.to_string());
    ProbeResult {
        ok: false,
        http_status,
        latency_ms,
        error: Some(error),
    }
}

/// Accepts only an OpenAI-compatible answer: `choices` with at least one entry
/// whose message carries a non-empty text. Newlines and whitespace do not count.
fn answer_text(body: &[u8]) -> Result<(), String> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| "the provider did not return JSON".to_string())?;
    let choices = value
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "the response has no choices".to_string())?;
    let text = choices
        .first()
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("content"))
        .and_then(content_text)
        .unwrap_or_default();
    if text.trim().is_empty() {
        return Err("the model answered with no text".to_string());
    }
    Ok(())
}

/// `content` is a string in the usual case and an array of parts for some
/// vision-capable providers; both yield text.
fn content_text(content: &serde_json::Value) -> Option<String> {
    if let Some(text) = content.as_str() {
        return Some(text.to_string());
    }
    let parts = content.as_array()?;
    let joined: String = parts
        .iter()
        .filter_map(|part| part.get("text").and_then(serde_json::Value::as_str))
        .collect();
    Some(joined)
}

#[cfg(test)]
mod tests {
    use super::answer_text;

    #[test]
    fn only_a_real_answer_passes() {
        assert!(answer_text(br#"{"choices":[{"message":{"content":"OK"}}]}"#).is_ok());
        assert!(
            answer_text(br#"{"choices":[{"message":{"content":[{"text":"O"},{"text":"K"}]}}]}"#)
                .is_ok()
        );
        // 200 with a body that carries no answer is a failure, not a success.
        assert!(answer_text(br#"{"choices":[]}"#).is_err());
        assert!(answer_text(br#"{"choices":[{"message":{"content":"  "}}]}"#).is_err());
        assert!(answer_text(br#"{"error":{"message":"nope"}}"#).is_err());
        assert!(answer_text(b"not json").is_err());
    }
}
