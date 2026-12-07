//! Provider model discovery: `POST /api/providers/{id}/discover-models`.
//!
//! The gateway asks the provider's own OpenAI-compatible `GET {base_url}/models`
//! endpoint (with the credential's merged headers and its secret as bearer
//! auth, the same machinery as the credential health probe) and materializes
//! the answer in the catalog:
//!
//! * every usable upstream model id becomes an `offerings` row under a catalog
//!   model. The model is resolved in this order: the exact same
//!   `canonical_name` ignoring ASCII case (`COLLATE NOCASE`), then a unique
//!   **external canonical id** from `model_registry` (models.dev
//!   `canonical_model_id`, then OpenRouter `hugging_face_id`; see D60), then a
//!   unique **catalog identity** ([`crate::model_identity::catalog_identity`]):
//!   the tail id with case and punctuation normalized and the path vendor
//!   dropped, keeping tier and build stamps. So
//!   `deepseek-ai/DeepSeek-V4.1-Flash-1017` and
//!   `deepseek/deepseek-v4.1-flash-1017` become one model with two offerings,
//!   while `deepseek-v4-flash` and `deepseek-v4-flash-0731` stay separate.
//!   Several models under one identity mean the operator keeps them apart, so a
//!   new row is created instead of guessing. A new model's `canonical_name` is
//!   the discovered id; `family`, modalities, context length and max output
//!   stay `NULL` unless a catalog connector supplied them, because the OpenAI
//!   list payload carries no such fields;
//! * the provider gets one `offerings` row per id (uniqued by
//!   `(provider_id, upstream_model_id, route)`; discovery only ever owns the
//!   route-less row, `route = ''`). New offerings are enabled, carry no
//!   overrides, no headers, and no price: unpriced is fine because routing
//!   already imputes missing prices.
//!
//! **Idempotent, and manual work always wins.** An existing offering is never
//! rewritten except for re-linking its `model_id` to the canonical model row
//! (the only field discovery owns); `context_override`,
//! `max_output_override`, `enabled`, `headers_json`, and its price row are
//! left exactly as the operator set them. An existing model row is never
//! updated at all, so admin-entered family, limits, modalities, and
//! capabilities survive every later discovery run.
//!
//! **All-or-nothing.** The upstream fetch happens before any write; the
//! materialization then runs in one transaction that also writes the
//! `provider.discover_models` audit row. Any database failure rolls the whole
//! batch back. A failed fetch (unreachable, timeout, 401/403, other non-2xx,
//! malformed payload) returns an `upstream_error` and writes nothing.
//!
//! **Dry run.** `dry_run = true` materializes inside the transaction only to
//! compute the summary, then rolls it back, so it writes no catalog rows. It
//! still records the audit row (with `dry_run: true`), which is the only
//! persistence of the attempt. This POST dry run is the preview; there is no
//! separate `GET` preview endpoint, so the accepted payload, parsing, and
//! counts cannot drift between two code paths.
//!
//! **Last load is persisted.** An apply run also writes the provider's
//! `last_discovery_at`, `last_discovery_created` (models inserted) and
//! `last_discovery_unchanged` (offerings that already matched), which
//! `GET /api/providers` exposes and the providers list renders. A dry run
//! never writes them: its transaction rolls back.
//!
//! Accepted payload shapes (documented because providers differ): an object
//! with a `data` array (OpenAI), an object with a `models` array, or a bare
//! array. Entries may be objects with a non-empty string `id` or plain
//! strings; unusable entries are ignored, duplicate ids are collapsed keeping
//! the first occurrence, and ids reserved for the `combo:` namespace, longer
//! than a model name may be, or a `:batch` tier variant are skipped. The id
//! filter is [`super::is_discoverable_model_id`], shared verbatim with the
//! OpenRouter price sync so both paths agree on the catalog. An empty array is
//! a valid answer
//! (`discovered: 0`); a non-empty array with no usable id, or a body that is
//! not one of the shapes above, is a malformed payload (`502`).

use std::collections::HashSet;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use utoipa::ToSchema;

use super::headers;
use super::{Actor, CatalogError, audit, get_provider, now_ts};
use crate::connectors::{self, ConnectorKind, PriceRefreshView};
use crate::probe::{DISCOVERY_TIMEOUT, ModelsFetchError, fetch_models_document_with_timeout};

/// Request body of `POST /api/providers/{id}/discover-models`.
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct DiscoveryInput {
    /// Credential to authenticate with. Defaults to the provider's first
    /// active credential (not in an unexpired cooldown, then oldest).
    pub credential_id: Option<String>,
    /// Preview only: compute the summary and write no catalog rows. Defaults
    /// to `false`.
    pub dry_run: Option<bool>,
}

/// What one discovery run found and changed.
#[derive(Debug, Serialize, ToSchema)]
pub struct DiscoverySummary {
    /// True when the run was a preview and wrote no catalog rows.
    pub dry_run: bool,
    /// The credential actually used (resolved, not necessarily the one sent).
    pub credential_id: String,
    /// Usable upstream model ids in the payload.
    pub discovered: usize,
    /// `models` rows inserted (by canonical_name).
    pub created_models: usize,
    /// `offerings` rows inserted for this provider.
    pub created_offerings: usize,
    /// Existing offerings whose `model_id` was re-linked to the canonical
    /// model row. Overrides, headers, enabled, and prices are untouched.
    pub updated_offerings: usize,
    /// Existing offerings that already matched the discovered model.
    pub unchanged: usize,
    /// The price refresh merged into a successful apply when the provider's
    /// catalog connector has `apply_on_discovery`. A dry run never has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prices: Option<PriceRefreshView>,
}

#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    #[error("provider has no credentials; add one before discovering models")]
    NoCredentials,
    #[error("{0}")]
    Upstream(String),
    #[error("the provider's /models payload is malformed: {0}")]
    Malformed(String),
}

impl DiscoveryError {
    /// Maps discovery failures onto the uniform error shape: missing
    /// provider/credential rows are `404`, a provider without credentials is
    /// `400`, and every upstream failure (timeout, unreachable, 401/403,
    /// malformed payload) is `502 upstream_error`.
    pub fn into_api_error(self, rid: Option<String>) -> crate::error::ApiError {
        use crate::error::ApiError;
        use axum::http::StatusCode;
        match self {
            Self::Catalog(e) => e.into_api_error(rid),
            Self::NoCredentials => ApiError::bad_request(self.to_string()).with_request_id(rid),
            Self::Upstream(message) | Self::Malformed(message) => {
                ApiError::custom(StatusCode::BAD_GATEWAY, "upstream_error", message)
                    .with_request_id(rid)
            }
            Self::Db(e) => ApiError::internal("model discovery", e).with_request_id(rid),
        }
    }
}

#[derive(Debug, sqlx::FromRow)]
struct ActiveCredential {
    id: String,
    secret_cipher: String,
    headers_json: Option<String>,
    cooldown_until: Option<String>,
}

/// Discovers the provider's models with the default 15s timeout.
///
/// Failure modes: [`DiscoveryError`] — `404` for an unknown provider or a
/// credential of another provider, `400` when the provider has no credential,
/// `502` for every upstream failure (and no catalog write happens).
pub async fn discover_models(
    pool: &SqlitePool,
    secrets: &crate::secrets::SecretBox,
    actor: &Actor<'_>,
    provider_id: &str,
    input: &DiscoveryInput,
) -> Result<DiscoverySummary, DiscoveryError> {
    discover_models_with_timeout(pool, secrets, actor, provider_id, input, DISCOVERY_TIMEOUT).await
}

/// [`discover_models`] with an explicit timeout, so tests can exercise the
/// timeout path without waiting 15 seconds.
pub async fn discover_models_with_timeout(
    pool: &SqlitePool,
    secrets: &crate::secrets::SecretBox,
    actor: &Actor<'_>,
    provider_id: &str,
    input: &DiscoveryInput,
    timeout: Duration,
) -> Result<DiscoverySummary, DiscoveryError> {
    let provider = get_provider(pool, provider_id)
        .await?
        .ok_or(CatalogError::NotFound("provider"))?;
    let credential = resolve_credential(pool, provider_id, input.credential_id.as_deref()).await?;

    let merged_headers = headers::merge_headers(
        secrets,
        credential
            .headers_json
            .as_deref()
            .map(|raw| (raw, credential.id.as_str())),
        None,
    )?;
    // Zeroized on drop: the plaintext secret lives only for the fetch.
    let secret = zeroize::Zeroizing::new(
        secrets
            .decrypt(&credential.secret_cipher, &credential.id)
            .map_err(CatalogError::from)?,
    );

    let raw = fetch_models_document_with_timeout(
        &provider.base_url,
        &merged_headers,
        Some(secret.as_str()),
        timeout,
    )
    .await
    .map_err(map_fetch_error)?;

    // A catalog connector, when present, supplies metadata on top of the ids.
    // A broken connector must not break discovery: fall back to the plain id
    // parser and log the reason (D42: connector failure never affects the
    // catalog).
    let mut entries =
        match connectors::enabled_config(pool, provider_id, ConnectorKind::Catalog).await {
            Ok(Some(config)) => match config.catalog.as_ref() {
                Some(catalog_config) => match serde_json::from_str::<serde_json::Value>(&raw)
                    .map_err(|error| error.to_string())
                    .and_then(|document| {
                        connectors::extract_discovery_entries(&document, catalog_config)
                            .map_err(|error| error.to_string())
                    }) {
                    Ok(entries) => entries,
                    Err(error) => {
                        tracing::warn!(
                            provider_id,
                            error,
                            "catalog connector metadata could not be read; discovering ids only"
                        );
                        Vec::new()
                    }
                },
                None => Vec::new(),
            },
            Ok(None) => Vec::new(),
            Err(error) => {
                tracing::warn!(provider_id, error = %error, "catalog connector could not be read");
                Vec::new()
            }
        };
    if entries.is_empty() {
        entries = parse_models_payload(&raw)?
            .into_iter()
            .map(|model_id| connectors::DiscoveryEntry {
                model_id,
                modalities_input: None,
                modalities_output: None,
                context_length: None,
                max_output_tokens: None,
                supported_parameters: None,
            })
            .collect();
    }

    let summary = apply(
        pool,
        secrets,
        actor,
        provider_id,
        &credential.id,
        &entries,
        input.dry_run.unwrap_or(false),
    )
    .await?;
    Ok(summary)
}

/// Resolves the credential discovery authenticates with. An explicit id must
/// belong to this provider. Otherwise the provider's first active credential
/// wins: not in an unexpired cooldown, then oldest (`created_at`, `id`); when
/// every credential is cooling, the oldest is still used because discovery is
/// an admin action, not request traffic.
async fn resolve_credential(
    pool: &SqlitePool,
    provider_id: &str,
    requested: Option<&str>,
) -> Result<ActiveCredential, DiscoveryError> {
    if let Some(id) = requested {
        let row = super::get_credential(pool, id)
            .await?
            .filter(|row| row.provider_id == provider_id)
            .ok_or(CatalogError::NotFound("credential"))?;
        return Ok(ActiveCredential {
            id: row.id,
            secret_cipher: row.secret_cipher,
            headers_json: row.headers_json,
            cooldown_until: row.cooldown_until,
        });
    }

    let rows = sqlx::query_as::<_, ActiveCredential>(
        "SELECT id, secret_cipher, headers_json, cooldown_until \
         FROM provider_credentials WHERE provider_id = ? ORDER BY created_at, id",
    )
    .bind(provider_id)
    .fetch_all(pool)
    .await?;
    let now = now_ts();
    let active = rows
        .iter()
        .position(|row| {
            row.cooldown_until
                .as_deref()
                .is_none_or(|until| until <= now.as_str())
        })
        .unwrap_or(0);
    rows.into_iter()
        .nth(active)
        .ok_or(DiscoveryError::NoCredentials)
}

/// Parses an OpenAI-style models document into unique, usable upstream ids.
///
/// Accepts `{"data": [...]}`, `{"models": [...]}`, or a bare array; entries may
/// be `{"id": "..."}` objects or strings. Duplicate and unusable ids are
/// dropped. Failure mode: [`DiscoveryError::Malformed`] for invalid JSON, an
/// unsupported top-level shape, or a non-empty entry list with no usable id.
pub fn parse_models_payload(raw: &str) -> Result<Vec<String>, DiscoveryError> {
    use serde_json::Value;

    let value: Value = serde_json::from_str(raw)
        .map_err(|e| DiscoveryError::Malformed(format!("invalid JSON: {e}")))?;
    let entries = match value {
        Value::Array(entries) => entries,
        Value::Object(object) => object
            .get("data")
            .or_else(|| object.get("models"))
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| {
                DiscoveryError::Malformed(
                    "expected an object with a data or models array, or a bare array".to_string(),
                )
            })?,
        _ => {
            return Err(DiscoveryError::Malformed(
                "expected an object with a data or models array, or a bare array".to_string(),
            ));
        }
    };

    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for entry in entries.iter() {
        let candidate = match entry {
            Value::String(id) => Some(id.as_str()),
            Value::Object(object) => object.get("id").and_then(Value::as_str),
            _ => None,
        };
        let Some(id) = candidate.map(str::trim).filter(|id| !id.is_empty()) else {
            continue;
        };
        // Reserved/bogus names cannot become models; skip them instead of
        // failing the whole discovery run. The same filter runs in the
        // OpenRouter price sync (`catalog::is_discoverable_model_id`).
        if !super::is_discoverable_model_id(id) {
            continue;
        }
        if seen.insert(id.to_string()) {
            ids.push(id.to_string());
        }
    }

    if ids.is_empty() && !entries.is_empty() {
        return Err(DiscoveryError::Malformed(
            "no usable model ids (each entry needs a non-empty string id)".to_string(),
        ));
    }
    Ok(ids)
}

fn map_fetch_error(error: ModelsFetchError) -> DiscoveryError {
    match error {
        ModelsFetchError::Http(status @ (401 | 403)) => DiscoveryError::Upstream(format!(
            "the provider rejected the credential (HTTP {status}) for /models"
        )),
        ModelsFetchError::Http(status) => {
            DiscoveryError::Upstream(format!("the provider returned HTTP {status} for /models"))
        }
        ModelsFetchError::Timeout => {
            DiscoveryError::Upstream("the provider did not answer /models in time".to_string())
        }
        ModelsFetchError::Transport => {
            DiscoveryError::Upstream("the provider could not be reached".to_string())
        }
        ModelsFetchError::InvalidHeader(message) => DiscoveryError::Upstream(message),
    }
}

/// Materializes the discovered entries in one transaction and audits the run.
/// A dry run rolls the catalog changes back and records only the audit row.
/// Metadata from a catalog connector fills a **new** model row only; an
/// existing model keeps every non-NULL value the operator set.
async fn apply(
    pool: &SqlitePool,
    secrets: &crate::secrets::SecretBox,
    actor: &Actor<'_>,
    provider_id: &str,
    credential_id: &str,
    entries: &[connectors::DiscoveryEntry],
    dry_run: bool,
) -> Result<DiscoverySummary, DiscoveryError> {
    let now = now_ts();
    let mut tx = pool.begin().await?;
    let mut models = super::identity::load_index(&mut tx).await?;
    let mut summary = DiscoverySummary {
        dry_run,
        credential_id: credential_id.to_string(),
        discovered: entries.len(),
        created_models: 0,
        created_offerings: 0,
        updated_offerings: 0,
        unchanged: 0,
        prices: None,
    };

    for entry in entries {
        let upstream_id = &entry.model_id;
        let existing: Option<(String, String)> = sqlx::query_as(
            "SELECT id, model_id FROM offerings \
             WHERE provider_id = ? AND upstream_model_id = ? AND route = ''",
        )
        .bind(provider_id)
        .bind(upstream_id)
        .fetch_optional(&mut *tx)
        .await?;

        let model_id = match models.resolve(upstream_id) {
            crate::model_identity::IdentityMatch::Exact(id)
            | crate::model_identity::IdentityMatch::Unique(id) => id,
            crate::model_identity::IdentityMatch::Ambiguous if existing.is_some() => {
                // An operator already linked this offering to a model. An
                // ambiguous identity cannot prove a different link, so keep it
                // and create nothing.
                if let Some((offering_id, model_id)) = &existing {
                    tracing::warn!(
                        provider_id,
                        upstream_model_id = %upstream_id,
                        offering_id = %offering_id,
                        model_id = %model_id,
                        "ambiguous model identity; keeping the existing offering's model"
                    );
                }
                summary.unchanged += 1;
                continue;
            }
            crate::model_identity::IdentityMatch::Ambiguous
            | crate::model_identity::IdentityMatch::Unknown => {
                let id = crate::ulid::new_id();
                sqlx::query(
                    "INSERT INTO models \
                       (id, canonical_name, modalities_input, modalities_output, \
                        context_length, max_output_tokens, created_at, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&id)
                .bind(upstream_id)
                .bind(modalities_json(entry.modalities_input.as_deref()))
                .bind(modalities_json(entry.modalities_output.as_deref()))
                .bind(entry.context_length)
                .bind(entry.max_output_tokens)
                .bind(&now)
                .bind(&now)
                .execute(&mut *tx)
                .await
                .map_err(|e| {
                    super::map_write(e, "a model with this canonical_name already exists")
                })?;
                models.insert(&id, upstream_id);
                summary.created_models += 1;
                id
            }
        };

        let resolved_offering = existing
            .as_ref()
            .map(|(offering_id, _)| offering_id.to_string());
        let inserted_offering = match existing {
            Some((offering_id, existing_model_id)) if existing_model_id != model_id => {
                // The only offering field discovery owns: keep overrides,
                // headers, enabled, and prices exactly as configured.
                sqlx::query("UPDATE offerings SET model_id = ?, updated_at = ? WHERE id = ?")
                    .bind(&model_id)
                    .bind(&now)
                    .bind(&offering_id)
                    .execute(&mut *tx)
                    .await?;
                summary.updated_offerings += 1;
                None
            }
            Some(_) => {
                summary.unchanged += 1;
                None
            }
            None => {
                let new_offering_id = crate::ulid::new_id();
                sqlx::query(
                    "INSERT INTO offerings \
                       (id, provider_id, model_id, upstream_model_id, enabled, created_at, updated_at) \
                     VALUES (?, ?, ?, ?, 1, ?, ?)",
                )
                .bind(&new_offering_id)
                .bind(provider_id)
                .bind(&model_id)
                .bind(upstream_id)
                .bind(&now)
                .bind(&now)
                .execute(&mut *tx)
                .await
                .map_err(|e| {
                    super::map_write(
                        e,
                        "this provider already has an offering for that upstream_model_id",
                    )
                })?;
                summary.created_offerings += 1;
                Some(new_offering_id)
            }
        };

        // D67: what this provider just said about the entry is a claim about
        // *its* offering. A provider that lists no parameters stores nothing.
        if let Some(offering_id) = resolved_offering.or(inserted_offering) {
            let declared = super::capabilities::declared_from_params(Some(
                &serde_json::json!({ "supported_parameters": entry.supported_parameters }),
            ));
            super::capabilities::replace_declared(&mut tx, &offering_id, declared.as_ref()).await?;
        }
    }

    let detail = serde_json::json!({
        "dry_run": dry_run,
        "credential_id": credential_id,
        "discovered": summary.discovered,
        "created_models": summary.created_models,
        "created_offerings": summary.created_offerings,
        "updated_offerings": summary.updated_offerings,
        "unchanged": summary.unchanged,
    });
    if dry_run {
        tx.rollback().await?;
        let mut audit_tx = pool.begin().await?;
        audit(
            &mut audit_tx,
            actor,
            "provider.discover_models",
            "provider",
            provider_id,
            &detail,
        )
        .await?;
        audit_tx.commit().await?;
    } else {
        // Persist the result for the providers list ("Last load"), so it
        // survives a page reload. Only an apply run writes this: a dry run
        // rolls the whole transaction back below.
        sqlx::query(
            "UPDATE providers SET last_discovery_at = ?, last_discovery_created = ?, \
               last_discovery_unchanged = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&now)
        .bind(summary.created_models as i64)
        .bind(summary.unchanged as i64)
        .bind(&now)
        .bind(provider_id)
        .execute(&mut *tx)
        .await?;
        audit(
            &mut tx,
            actor,
            "provider.discover_models",
            "provider",
            provider_id,
            &detail,
        )
        .await?;
        tx.commit().await?;

        // D42: after a real apply, a catalog connector with
        // `apply_on_discovery` refreshes prices. A failure is reported inside
        // the merged object and never fails the discovery itself.
        summary.prices = connectors::refresh_prices_for_discovery(
            pool,
            secrets,
            actor,
            provider_id,
            credential_id,
        )
        .await;
    }
    Ok(summary)
}

/// Serializes a modality list for `models.modalities_*`; `None` stays NULL.
fn modalities_json(modalities: Option<&[String]>) -> Option<String> {
    modalities.map(|items| {
        serde_json::Value::Array(
            items
                .iter()
                .map(|item| serde_json::Value::String(item.clone()))
                .collect(),
        )
        .to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_shapes_are_accepted_and_ids_are_deduplicated() {
        let ids = parse_models_payload(
            r#"{"data":[{"id":"alpha"},{"id":" alpha "},{"id":"beta"},{"id":""},{"nope":1}]}"#,
        )
        .expect("openai shape");
        assert_eq!(ids, ["alpha", "beta"]);

        let ids = parse_models_payload(r#"{"models":[{"id":"gamma"}]}"#).expect("models shape");
        assert_eq!(ids, ["gamma"]);

        let ids = parse_models_payload(r#"[{"id":"delta"},"epsilon"]"#).expect("bare array");
        assert_eq!(ids, ["delta", "epsilon"]);

        let ids = parse_models_payload("[]").expect("empty is valid");
        assert!(ids.is_empty());

        let ids = parse_models_payload(r#"{"data":[{"id":"combo:shadow"},{"id":"ok"}]}"#)
            .expect("reserved ids are skipped, not fatal");
        assert_eq!(ids, ["ok"]);
    }

    #[test]
    fn the_shared_id_filter_skips_batch_but_keeps_free_variants() {
        assert!(super::super::is_discoverable_model_id("openai/gpt-4o"));
        assert!(super::super::is_discoverable_model_id("openai/gpt-4o:free"));
        assert!(!super::super::is_discoverable_model_id(
            "openai/gpt-4o:batch"
        ));
        assert!(!super::super::is_discoverable_model_id(
            "openai/gpt-4o:BATCH"
        ));
        assert!(!super::super::is_discoverable_model_id("combo:shadow"));
        assert!(!super::super::is_discoverable_model_id("   "));
        assert!(!super::super::is_discoverable_model_id(&"x".repeat(201)));

        // The parser applies the same filter discovery uses.
        let ids = parse_models_payload(
            r#"{"data":[{"id":"a/base"},{"id":"a/base:batch"},{"id":"a/base:free"}]}"#,
        )
        .expect("parse");
        assert_eq!(ids, ["a/base", "a/base:free"]);
    }

    #[test]
    fn malformed_payloads_are_rejected() {
        for raw in [
            "not json",
            r#"{"nope":[]}"#,
            "42",
            r#"{"data":[{"nope":1},""]}"#,
        ] {
            let error = parse_models_payload(raw).expect_err("must reject");
            assert!(
                matches!(error, DiscoveryError::Malformed(_)),
                "{raw}: {error}"
            );
        }
    }
}
