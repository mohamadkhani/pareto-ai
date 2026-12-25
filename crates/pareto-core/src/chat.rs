//! Chat data plane pipeline (M3+M5): `POST /v1/chat/completions`.
//!
//! One request runs validate → resolve offering → forward → stream → settle:
//!
//! * **Validate**: body size (handler-enforced, `GATEWAY_MAX_BODY_BYTES`,
//!   32 MiB by default; the message count is unbounded, see D62),
//!   `max_tokens` clamped to the offering's output limit, and
//!   `context_length_exceeded` before any upstream call when the estimated
//!   input plus `max_tokens` does not fit the offering's context.
//! * **Resolve**: enabled offerings of enabled providers and enabled models
//!   matching the requested model (`upstream_model_id`, internal `models.id`,
//!   or `canonical_name` case-insensitively) in a fixed deterministic order
//!   (creation order, id tiebreak), or — for the
//!   M5 `combo:<name>` namespace — the combo's member offerings in the combo's
//!   strategy order (`ordered` = stored list, `round_robin` = stable rotation
//!   persisted in `combo_models.rr_cursor` — advanced once per request that
//!   actually dispatches upstream, never for a pre-dispatch refusal —
//!   `weighted` = [`crate::routing`] scoring with the combo's weights and
//!   per-member weight multipliers).
//!   Credentials in cooldown are demoted to the end of the order on the
//!   fixed-order paths; the weighted strategy demotes them through the
//!   recent-failure penalty instead. The M5 circuit breaker
//!   ([`crate::breaker`], per (credential, offering)) excludes an open pair
//!   entirely; see its module docs for how it layers with the M3 cooldown.
//!   The caller's access policy (the host's [`crate::engine::ModelAccess`],
//!   loaded once per request) then filters the candidates: a candidate
//!   survives only when the policy allows its model, offering, and one of its
//!   credentials. Before forwarding, the request's estimate is reserved through
//!   the host's [`crate::quota::Quota`] seam (decision D7). The engine neither
//!   loads the access rows nor owns the reservation ledger.
//! * **Failover**: only before the first byte reaches the client — before the
//!   first upstream chunk is forwarded for streams, before the response is
//!   returned for buffered calls. `400`/`422` never fail over. A failure
//!   attributable to the credential (`upstream_auth` 401/403, `upstream_quota`
//!   402, `upstream_rate_limited` 429) first retries the **same offering with
//!   the next eligible credential** (ordered: not cooled and not breaker-open,
//!   then cooled; a credential that just failed is never retried in the same
//!   request), then moves to the next offering. Inside a combo an
//!   `upstream_auth` failure also advances to the next member — the member
//!   list is the operator's explicit fallback chain. `429` fails over at most
//!   once per request, honouring `Retry-After` as a cooldown on that
//!   credential.
//! * **Settle**: exactly one `usage_events` and one `request_logs` row per
//!   request (never one per attempt — a failed over request is not double
//!   spent), plus one `telemetry_attempts` sample per classified attempt
//!   (decision D26): a failure rescued by failover still teaches the router
//!   about the offering that failed. Upstream `usage` is authoritative; when
//!   missing, tokens are estimated `chars/4` from **content text only**
//!   (`choices[].message.content` / `delta.content`, plus `reasoning`; input
//!   from the message text) and `tokens_estimated` is set — never from JSON
//!   scaffolding or raw bytes, and only when a request was actually sent
//!   upstream (review M1/M3). The same transaction prices the request (M4,
//!   decisions D7/D10), settles the request's provider-cost reservation through
//!   the host's quota seam inside that same transaction, and books the
//!   `usage_daily` rollup. `cost_usd` is always provider cost.
//!   `decision_json` carries the M5 explanation: the chosen and attempted
//!   candidates, the leading ranked rows and a bounded sample per filter
//!   reason, with per-outcome counts for the omitted tail (D72), plus the
//!   routing block (strategy, combo, weights, round-robin cursor).
//!
//! Cancellation: the response body (or the awaiting handler for buffered
//! calls) holds a guard; when the client disconnects the guard signals the
//! runner, which drops the upstream response within milliseconds and settles
//! the rows as `client_disconnected` (status 499).
//!
//! Mid-stream failures cannot change the already-committed `200` status: they
//! surface in-band as one SSE `data: {"error": {...}}` event in the uniform
//! error shape, preceded by a blank line (`\n\n`) so it can never concatenate
//! onto a partial upstream line, followed by `data: [DONE]`, then the stream
//! ends.

// A handful of pipeline types (`Candidate`, `Credential`, `WireRequest`,
// `Decision`, `Settlement`, `RequestMeta`) are `pub` rather than `pub(crate)`
// so the gateway's HTTP tests can build them. They are engine internals, not a
// stable API.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use axum::body::Body;
use axum::http::StatusCode;
use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::stream;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;

use crate::aliases;
use crate::benchmarks;
use crate::catalog;
use crate::combos;
use crate::engine::{CallContext, CandidateRef, Engine, ModelAccess};
use crate::mix;
use crate::money;
use crate::rate_card::PriceRowCard;
use crate::reports;
use crate::routing::{self, Strategy};
use crate::telemetry;
use crate::upstream::detail::ErrorDetail;
use crate::upstream::sse::{self, SseInspector, Usage};
use crate::upstream::{
    Budget, FailureClass, TimeoutKind, UpstreamCall, UpstreamError, UpstreamStream,
};
use crate::usage::{Usage as SettledUsage, UsageHandle};

/// Largest buffered (non-streaming) response kept in memory.
pub const MAX_BUFFERED_RESPONSE: usize = 32 * 1024 * 1024;
/// Status recorded for a request whose client disconnected before completion.
const CLIENT_DISCONNECTED_STATUS: i64 = 499;
/// How many leading ranked candidates `decision_json` keeps so a "why not the
/// one above it" question stays answerable (D72).
const DECISION_TOP_RANKED: usize = 10;
/// Row budget for `decision_json`. The chosen candidate is unconditional;
/// attempted, ranked, and filter-sample rows fill the rest of it (D72).
const DECISION_MAX_ROWS: usize = 40;
/// How many rows to keep per filter reason before folding the rest into counts
/// (D72).
const DECISION_ROWS_PER_REASON: usize = 5;
/// Hard cap on the serialized decision. Every row except the chosen candidate
/// is droppable, so a catalog pool cannot recreate the unbounded payload (D72).
const DECISION_MAX_BYTES: usize = 64 * 1024;
/// Explanation length tried first when the rows alone exceed
/// [`DECISION_MAX_BYTES`]; the caps below shrink every row before the byte cap
/// gives up an attempt (D72).
const DECISION_MAX_EXPLANATION_CHARS: usize = 2_000;
/// Further explanation caps tried before the byte cap drops an attempt (D72).
const DECISION_EXPLANATION_FALLBACK_CAPS: [usize; 2] = [400, 80];
/// Bytes `reason` may take before it is cut. `reason` lists the failed
/// candidates, so a mass outage would otherwise exceed the whole record (D72).
const DECISION_MAX_REASON_BYTES: usize = 4 * 1024;
/// Failed candidates `reason` names before it summarizes the rest (D72).
const DECISION_MAX_REASON_FAILURES: usize = 10;

/// Everything the pipeline knows about the HTTP request around the body.
///
/// Built from [`CallContext`] inside [`execute`]; it is internal so the engine
/// never exposes a host's identity types.
#[derive(Debug, Clone)]
pub struct RequestMeta {
    /// Server-generated ledger key (the request-id middleware's stamp or a
    /// fresh UUID); joins both accounting rows and is what error bodies show.
    pub request_id: String,
    /// The client's optional `x-request-id` echo, preserved in
    /// `request_logs.client_request_id` and never used as a key (review B1).
    pub client_request_id: Option<String>,
    /// The budget owner: a gateway user id or a commercial account id.
    pub subject_id: String,
    /// The API key behind the request, when the host has one (M4).
    pub api_key_id: Option<String>,
    /// The client's optional `X-Session-Id`, used by sticky combos (D35).
    pub session_hint: Option<String>,
    /// Wall-clock request start: the period a request settles into (D7) and
    /// the rollup day key.
    pub started_at: String,
    pub method: String,
    pub path: String,
}

impl RequestMeta {
    /// Copies the host context into the pipeline's owned request view.
    fn from_context(ctx: &CallContext<'_>) -> Self {
        Self {
            request_id: ctx.request_id.to_string(),
            client_request_id: ctx.client_request_id.map(str::to_string),
            subject_id: ctx.subject_id.to_string(),
            api_key_id: ctx.api_key_id.map(str::to_string),
            session_hint: ctx.session_hint.map(str::to_string),
            started_at: ctx.started_at.clone(),
            method: ctx.method.to_string(),
            path: ctx.path.to_string(),
        }
    }
}

/// A pipeline failure in the taxonomy shape, ready for the error response.
#[derive(Debug, Clone)]
pub struct ChatFailure {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    /// Seconds to honour as `Retry-After` (upstream rate limits).
    pub retry_after: Option<u64>,
    /// Bounded, redacted provider text for the operator (D49). Never serialized
    /// into the client response: `into_api_error` and the in-band error event
    /// read only `code`, `message`, and `retry_after`.
    pub detail: Option<String>,
}

impl ChatFailure {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            retry_after: None,
            detail: None,
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", message)
    }

    pub fn internal() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "internal error",
        )
    }

    /// The uniform `{"error": {...}}` response for this failure.
    pub fn into_api_error(self, request_id: Option<String>) -> crate::error::ApiError {
        let mut error = crate::error::ApiError::custom(self.status, self.code, self.message)
            .with_request_id(request_id);
        if let Some(seconds) = self.retry_after {
            error = error.with_retry_after(seconds);
        }
        error
    }
}

/// What the handler does with a completed pipeline run.
pub enum ChatOutcome {
    /// Complete JSON response body (`stream: false`).
    Json(Bytes),
    /// SSE response body (`stream: true`); mid-stream failures arrive in-band.
    ///
    /// `usage` resolves after the settlement transaction commits, so an
    /// in-process caller can settle from the actual usage once the body ends
    /// (or is dropped on a disconnect) without buffering the proxied stream.
    Sse { body: Body, usage: UsageHandle },
}

// ---------------------------------------------------------------------------
// Request parsing and validation
// ---------------------------------------------------------------------------

#[derive(Debug, serde::Deserialize)]
struct RawRequest {
    model: Option<Value>,
    messages: Option<Value>,
    #[serde(default)]
    stream: bool,
    max_tokens: Option<i64>,
    /// Every other OpenAI-compatible field, forwarded untouched.
    #[serde(flatten)]
    extra: serde_json::Map<String, Value>,
}

#[derive(Debug)]
pub struct WireRequest {
    pub model: String,
    pub messages: Vec<Value>,
    pub stream: bool,
    pub max_tokens: Option<i64>,
    pub extra: serde_json::Map<String, Value>,
}

/// Output estimate for a request that does not set `max_tokens` (the M4
/// reservation formula needs one): bounded by the offering's output limit.
const DEFAULT_OUTPUT_ESTIMATE: i64 = 4096;

/// The reservation estimate, in tokens: message text over four (the content
/// estimator, review M1) plus the output budget — the request's clamped
/// `max_tokens`, or [`DEFAULT_OUTPUT_ESTIMATE`] clamped to the offering's
/// limit when the request sets none.
fn estimate_tokens(
    input_chars: usize,
    max_tokens: Option<i64>,
    offering_max_output: Option<i64>,
) -> (i64, i64) {
    let estimated_input = (input_chars / 4) as i64;
    let estimated_output = match max_tokens {
        Some(max) => max.max(0),
        None => offering_max_output
            .unwrap_or(DEFAULT_OUTPUT_ESTIMATE)
            .clamp(0, DEFAULT_OUTPUT_ESTIMATE),
    };
    (estimated_input, estimated_output)
}

/// Message-text characters of the request: the `content` of each message
/// (string or text parts). This is what the input estimate counts — never the
/// raw body bytes, which inflate UTF-8 text and count JSON scaffolding
/// (review M1).
fn message_text_chars(messages: &[Value]) -> usize {
    messages
        .iter()
        .filter_map(|message| message.get("content"))
        .map(sse::text_chars)
        .sum()
}

/// The `404 model_not_found` message for an unresolved model. When the
/// request came through an alias (D78), it names both the alias and the
/// target so the operator can see the broken link instead of a silent
/// fallback to another model.
fn missing_model_message(requested: &str, resolved: &str, alias_target: Option<&str>) -> String {
    match alias_target {
        Some(target) => format!(
            "the alias {requested:?} points at {target:?}, which no longer resolves to a model or combo"
        ),
        None => format!("no eligible offering serves model {resolved:?}"),
    }
}

/// Parses and validates the request body. Failure mode: `400 invalid_request`.
fn parse_request(raw: &[u8]) -> Result<WireRequest, ChatFailure> {
    let raw: RawRequest =
        serde_json::from_slice(raw).map_err(|_| ChatFailure::invalid("invalid request body"))?;

    let model = raw
        .model
        .as_ref()
        .and_then(Value::as_str)
        .filter(|model| !model.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(|| ChatFailure::invalid("`model` must be a non-empty string"))?;

    let messages = raw.messages.and_then(|value| match value {
        Value::Array(items) => Some(items),
        _ => None,
    });
    let messages = match messages {
        Some(messages) if messages.is_empty() => {
            return Err(ChatFailure::invalid("`messages` must not be empty"));
        }
        Some(messages) if messages.iter().any(|message| !message.is_object()) => {
            return Err(ChatFailure::invalid("each message must be an object"));
        }
        Some(messages) => messages,
        None => return Err(ChatFailure::invalid("`messages` must be an array")),
    };
    if raw.max_tokens.is_some_and(|max| max <= 0) {
        return Err(ChatFailure::invalid(
            "`max_tokens` must be a positive integer",
        ));
    }

    Ok(WireRequest {
        model,
        messages,
        stream: raw.stream,
        max_tokens: raw.max_tokens,
        extra: raw.extra,
    })
}

// ---------------------------------------------------------------------------
// Offering resolution
// ---------------------------------------------------------------------------

/// One provider credential selected for an offering.
#[derive(Debug, Clone)]
pub struct Credential {
    pub id: String,
    pub label: String,
    pub secret_cipher: String,
    pub headers_json: Option<String>,
    pub cooled: bool,
    /// Manual balance (advisory in v1, decision D8): feeds the low-quota
    /// penalty on the weighted path, never a hard gate.
    pub balance_usd: Option<f64>,
    pub balance_low_threshold: Option<f64>,
    /// Stored currency of `balance_usd`; non-USD values are advisory only.
    pub balance_currency: Option<String>,
}

/// One offering with everything needed to serve a request from it.
#[derive(Debug)]
pub struct Candidate {
    pub offering_id: String,
    pub model_id: String,
    pub canonical_name: String,
    pub upstream_model_id: String,
    pub provider_id: String,
    pub provider_name: String,
    pub base_url: String,
    /// OpenRouter upstream provider slug (`''` when the offering is unrouted,
    /// D71). Set together with `routing_json`.
    pub route: String,
    /// The sync marked this route removed (`route_removed_at`): OpenRouter no
    /// longer lists the provider (D71). It is excluded from routing but kept
    /// so its telemetry, usage, and admin settings survive.
    pub route_removed: bool,
    /// Body fragment merged into the upstream request to pin the provider, e.g.
    /// `{"provider":{"order":["azure"],"allow_fallbacks":false}}` (D71).
    pub routing_json: Option<String>,
    /// The offering and its provider are both enabled (D35 pools include
    /// disabled rows so the preview can explain them).
    pub enabled: bool,
    pub context_length: Option<i64>,
    pub max_output_tokens: Option<i64>,
    /// The model's declared input modalities (JSON array), for the capability
    /// filter. Unknown modalities pass every requirement.
    pub modalities_input: Option<String>,
    pub offering_headers_json: Option<String>,
    /// The provider's reported-cost mapping (D88), compiled once per
    /// candidate: the request headers sent on inference calls and the cost
    /// and frame-strip paths applied to responses. `None` keeps the built-in
    /// `usage.cost` / `usage.cost_usd` parser.
    pub reported_cost: Option<Arc<CandidateReportedCost>>,
    /// The credential that will serve the next attempt for this offering.
    /// Rotated in-request on a credential-attributable failure (see
    /// [`credential_attributable`]).
    pub credential: Option<Credential>,
    /// Every credential of this offering's provider that the caller may use
    /// (the access filter narrows this list before routing, D9), in the same
    /// deterministic preference order as [`ordered_credentials`] (not cooled
    /// and not breaker-open first, then cooled, then breaker-open). The first
    /// entry is `credential` when it was selected from this list.
    pub credentials: Vec<Credential>,
}

#[derive(Debug, sqlx::FromRow)]
struct OfferingJoin {
    offering_id: String,
    model_id: String,
    upstream_model_id: String,
    /// OpenRouter upstream provider slug; `''` for an unrouted offering (D71).
    offering_route: String,
    /// Body fragment merged into the upstream request (provider pinning).
    offering_routing_json: Option<String>,
    /// Sync-owned stale marker (D71): non-NULL means OpenRouter no longer
    /// lists this route, so it is excluded from routing.
    offering_route_removed_at: Option<String>,
    context_override: Option<i64>,
    max_output_override: Option<i64>,
    offering_headers_json: Option<String>,
    /// The provider's stored reported-cost mapping (`providers.reported_cost_json`).
    provider_reported_cost_json: Option<String>,
    canonical_name: String,
    context_length: Option<i64>,
    max_output_tokens: Option<i64>,
    modalities_input: Option<String>,
    provider_id: String,
    provider_name: String,
    base_url: String,
    offering_enabled: i64,
    provider_enabled: i64,
    model_enabled: i64,
}

const OFFERING_JOIN_COLUMNS: &str = "o.id AS offering_id, o.model_id, o.upstream_model_id, \
     o.route AS offering_route, o.routing_json AS offering_routing_json, \
     o.route_removed_at AS offering_route_removed_at, \
     o.context_override, o.max_output_override, o.headers_json AS offering_headers_json, \
     m.canonical_name, m.context_length, m.max_output_tokens, m.modalities_input, \
     pr.id AS provider_id, pr.name AS provider_name, pr.base_url, \
     pr.reported_cost_json AS provider_reported_cost_json, \
     o.enabled AS offering_enabled, pr.enabled AS provider_enabled, \
     m.enabled AS model_enabled \
     FROM offerings o \
     JOIN models m ON m.id = o.model_id \
     JOIN providers pr ON pr.id = o.provider_id";

/// The "can serve at all" predicate: the provider, the offering, and its model
/// are enabled. [`serving_offerings_query`] adds the route-removal filter; a
/// member preview keeps removed rows so it can report the `removed` reason
/// (D71).
const ENABLED_OFFERING_FILTER: &str = "pr.enabled = 1 AND o.enabled = 1 AND m.enabled = 1";

/// The serving query: candidates that are enabled and whose route the sync has
/// not removed. Built from [`OFFERING_JOIN_COLUMNS`] and
/// [`ENABLED_OFFERING_FILTER`] so the predicate exists once.
fn serving_offerings_query() -> String {
    format!(
        "SELECT {OFFERING_JOIN_COLUMNS} WHERE {ENABLED_OFFERING_FILTER} \
         AND o.route_removed_at IS NULL"
    )
}

/// Builds one candidate from its join row, picking the provider credential
/// (M3 cooldown demotion plus M5 breaker avoidance, see [`ordered_credentials`]).
fn build_candidate(
    breaker: &crate::breaker::BreakerRegistry,
    row: OfferingJoin,
    credentials: &mut HashMap<String, Vec<CredentialRow>>,
    now: &str,
) -> Candidate {
    let credentials = ordered_credentials(
        credentials
            .get(&row.provider_id)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
        &row.offering_id,
        now,
        breaker,
    );
    let credential = credentials.first().cloned();
    let reported_cost =
        compile_reported_cost(&row.provider_id, row.provider_reported_cost_json.as_deref());
    Candidate {
        offering_id: row.offering_id,
        model_id: row.model_id,
        canonical_name: row.canonical_name,
        upstream_model_id: row.upstream_model_id,
        provider_id: row.provider_id,
        provider_name: row.provider_name,
        base_url: row.base_url,
        route: row.offering_route,
        route_removed: row.offering_route_removed_at.is_some(),
        routing_json: row.offering_routing_json,
        enabled: row.offering_enabled == 1
            && row.provider_enabled == 1
            && row.model_enabled == 1
            && row.offering_route_removed_at.is_none(),
        context_length: row.context_override.or(row.context_length),
        max_output_tokens: row.max_output_override.or(row.max_output_tokens),
        modalities_input: row.modalities_input,
        offering_headers_json: row.offering_headers_json,
        reported_cost,
        credential,
        credentials,
    }
}

/// Compiles a provider's stored reported-cost mapping (D88). Corrupt or
/// invalid storage is logged and ignored: the provider falls back to the
/// built-in parser instead of failing requests.
fn compile_reported_cost(
    provider_id: &str,
    raw: Option<&str>,
) -> Option<Arc<CandidateReportedCost>> {
    let config = crate::reported_cost::parse(raw)?;
    match crate::reported_cost::CompiledReportedCost::compile(&config) {
        Ok(compiled) => Some(Arc::new(CandidateReportedCost {
            request_headers: config.request_headers,
            compiled: compiled.map(Arc::new),
        })),
        Err(error) => {
            tracing::warn!(provider_id, error = %error, "ignoring invalid reported_cost configuration");
            None
        }
    }
}

/// A candidate's compiled reported-cost mapping (D88): the plain request
/// headers sent on every inference call, and the cost/strip paths when the
/// provider configured any. The headers alone still need the candidate entry.
#[derive(Debug)]
pub struct CandidateReportedCost {
    pub request_headers: BTreeMap<String, String>,
    pub compiled: Option<Arc<crate::reported_cost::CompiledReportedCost>>,
}

impl Candidate {
    /// The provider label a decision or preview shows: the provider name, plus
    /// the route (upstream provider) when the offering is pinned to one (D71),
    /// so two routes of one provider stay distinguishable.
    fn provider_label(&self) -> String {
        match self.route.is_empty() {
            true => self.provider_name.clone(),
            false => format!("{} · {}", self.provider_name, self.route),
        }
    }
}

/// Drops the route-less aggregate offering of any model that also has a routed
/// (per-provider) offering: when the per-provider prices are known, routing
/// must pick a provider we can pin, not the aggregate that lets OpenRouter
/// choose (D71). Only *routable* routed siblings count — an offering, provider,
/// or model that is disabled cannot serve, so an all-disabled routed set must
/// not starve the model's aggregate. Member pools are left alone — the operator
/// picked those rows.
fn drop_superseded_aggregates(rows: Vec<OfferingJoin>) -> Vec<OfferingJoin> {
    let mut routed: HashSet<(String, String)> = HashSet::new();
    for row in &rows {
        if !row.offering_route.is_empty()
            && row.offering_enabled == 1
            && row.provider_enabled == 1
            && row.model_enabled == 1
            && row.offering_route_removed_at.is_none()
        {
            routed.insert((row.provider_id.clone(), row.upstream_model_id.clone()));
        }
    }
    if routed.is_empty() {
        return rows;
    }
    rows.into_iter()
        .filter(|row| {
            !(row.offering_route.is_empty()
                && routed.contains(&(row.provider_id.clone(), row.upstream_model_id.clone())))
        })
        .collect()
}

/// Loads the credentials of every candidate provider in **one** query
/// (`WHERE provider_id IN (...)`), grouped by provider with `ORDER BY id`
/// inside a provider — the same per-provider order the one-query-per-candidate
/// path used. Failure mode: `500 internal` on database errors.
async fn load_credentials(
    pool: &sqlx::SqlitePool,
    rows: &[OfferingJoin],
) -> Result<HashMap<String, Vec<CredentialRow>>, ChatFailure> {
    let mut provider_ids: Vec<&str> = rows.iter().map(|row| row.provider_id.as_str()).collect();
    provider_ids.sort_unstable();
    provider_ids.dedup();
    if provider_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = vec!["?"; provider_ids.len()].join(", ");
    let sql = format!(
        "SELECT id, provider_id, label, secret_cipher, headers_json, cooldown_until, balance_usd, \
                balance_low_threshold, balance_gate, balance_currency \
         FROM provider_credentials WHERE provider_id IN ({placeholders}) \
         ORDER BY provider_id, id"
    );
    let mut query = sqlx::query_as::<_, CredentialRow>(&sql);
    for provider_id in &provider_ids {
        query = query.bind(provider_id);
    }
    let credentials = query.fetch_all(pool).await.map_err(|e| {
        tracing::error!(error = %e, "resolving credentials failed");
        ChatFailure::internal()
    })?;
    let mut grouped: HashMap<String, Vec<CredentialRow>> = HashMap::new();
    for credential in credentials {
        grouped
            .entry(credential.provider_id.clone())
            .or_default()
            .push(credential);
    }
    Ok(grouped)
}

/// Resolves the requested plain model to candidates in the fixed M3 order:
/// creation order with id tiebreak (cooldown demotion and the weighted
/// strategy are applied by the caller).
///
/// One string names a model in three ways, because the three identifiers the
/// console and the catalog expose must all work: the offering's
/// `upstream_model_id` (the id `GET /v1/models` advertises), the catalog row's
/// internal `models.id` (what grants, token caps, and the admin pages store),
/// and the row's `canonical_name` (case-insensitive, D60). Failure mode: `500
/// internal` on database errors (the "no candidates" case is decided by the
/// caller).
async fn resolve_candidates(
    pool: &sqlx::SqlitePool,
    breaker: &crate::breaker::BreakerRegistry,
    requested: &str,
    now: &str,
) -> Result<Vec<Candidate>, ChatFailure> {
    let query = format!(
        "{} AND (o.upstream_model_id = ? OR m.id = ? OR m.canonical_name = ? COLLATE NOCASE) \
         ORDER BY o.created_at, o.id",
        serving_offerings_query()
    );
    let rows = sqlx::query_as::<_, OfferingJoin>(&query)
        .bind(requested)
        .bind(requested)
        .bind(requested)
        .fetch_all(pool)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "resolving offerings failed");
            ChatFailure::internal()
        })?;

    let mut credentials = load_credentials(pool, &rows).await?;
    let mut candidates = Vec::with_capacity(rows.len());
    for row in drop_superseded_aggregates(rows) {
        candidates.push(build_candidate(breaker, row, &mut credentials, now));
    }
    Ok(candidates)
}

/// Every serving offering as a router candidate, before any caller-access
/// filter: the same serving predicate and aggregate-superseding rule the
/// request path applies. The access map and the model listing filter this set
/// with the caller's policy, so a model that answers a request is never
/// missing from the listing.
///
/// Failure mode: `500 internal` on database errors.
pub async fn serving_candidates(
    pool: &sqlx::SqlitePool,
    breaker: &crate::breaker::BreakerRegistry,
) -> Result<Vec<Candidate>, ChatFailure> {
    let now = catalog::now_ts();
    let rows = sqlx::query_as::<_, OfferingJoin>(&format!(
        "{} ORDER BY o.created_at, o.id",
        serving_offerings_query()
    ))
    .fetch_all(pool)
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "resolving the available catalog failed");
        ChatFailure::internal()
    })?;
    let mut credentials = load_credentials(pool, &rows).await?;
    Ok(drop_superseded_aggregates(rows)
        .into_iter()
        .map(|row| build_candidate(breaker, row, &mut credentials, &now))
        .collect())
}

/// Whether `requested` (a plain model id, upstream id, canonical name, or
/// `combo:<name>`) resolves to at least one routable candidate **before** the
/// caller's access filter. Alias validation and the alias listing use it, so
/// "resolves" means exactly what the request path would resolve to.
///
/// Failure mode: `500 internal` on database errors.
pub async fn target_resolves(
    pool: &sqlx::SqlitePool,
    requested: &str,
) -> Result<bool, ChatFailure> {
    let breaker = crate::breaker::BreakerRegistry::new(crate::breaker::BreakerConfig::default());
    let now = catalog::now_ts();
    match requested.strip_prefix(combos::NAMESPACE) {
        Some(name) => match combos::load_by_name(pool, name).await {
            Ok(Some(combo)) if combo.enabled => match combo.pool {
                combos::Pool::All => Ok(!serving_candidates(pool, &breaker).await?.is_empty()),
                combos::Pool::Members => Ok(!resolve_members(pool, &breaker, &combo, &now, false)
                    .await?
                    .is_empty()),
            },
            Ok(_) => Ok(false),
            Err(e) => {
                tracing::error!(error = %e, "loading the combo failed");
                Err(ChatFailure::internal())
            }
        },
        None => Ok(!resolve_candidates(pool, &breaker, requested, &now)
            .await?
            .is_empty()),
    }
}

/// Resolves a combo's member offerings in member order. Members pointing at
/// missing or disabled offerings are dropped with a warning (their provider or
/// offering row is gone or switched off). With `include_removed`, a member
/// whose route the sync removed is kept so the preview can report why it
/// cannot serve (D71); the request path passes `false`. Failure mode: `500
/// internal` on database errors.
async fn resolve_members(
    pool: &sqlx::SqlitePool,
    breaker: &crate::breaker::BreakerRegistry,
    combo: &combos::Combo,
    now: &str,
    include_removed: bool,
) -> Result<Vec<Candidate>, ChatFailure> {
    let ids: Vec<&str> = combo
        .members
        .iter()
        .map(|member| member.offering_id.as_str())
        .collect();
    let placeholders = vec!["?"; ids.len()].join(", ");
    let route_filter = if include_removed {
        ""
    } else {
        " AND o.route_removed_at IS NULL"
    };
    let members_sql = format!(
        "SELECT {OFFERING_JOIN_COLUMNS} WHERE {ENABLED_OFFERING_FILTER}{route_filter} \
         AND o.id IN ({placeholders})"
    );
    let mut query = sqlx::query_as::<_, OfferingJoin>(&members_sql);
    for id in &ids {
        query = query.bind(id);
    }
    let rows = query.fetch_all(pool).await.map_err(|e| {
        tracing::error!(error = %e, "resolving combo members failed");
        ChatFailure::internal()
    })?;

    let mut credentials = load_credentials(pool, &rows).await?;
    let mut by_id: HashMap<String, Candidate> = HashMap::with_capacity(rows.len());
    for row in rows {
        let candidate = build_candidate(breaker, row, &mut credentials, now);
        by_id.insert(candidate.offering_id.clone(), candidate);
    }
    let mut candidates = Vec::with_capacity(combo.members.len());
    for member in &combo.members {
        match by_id.remove(&member.offering_id) {
            Some(candidate) => candidates.push(candidate),
            None => tracing::warn!(
                combo = %combo.name,
                offering_id = %member.offering_id,
                "combo member is missing or disabled; skipped"
            ),
        }
    }
    Ok(candidates)
}

/// Resolves every offering in the catalog (enabled or not) for a `pool = all`
/// combo, in the same stable creation order as plain models. Disabled rows are
/// kept so [`combos::resolve_pool`] can report them; the preview shares this
/// loader. Failure mode: `500 internal` on database errors.
async fn resolve_pool_candidates(state: &Engine, now: &str) -> Result<Vec<Candidate>, ChatFailure> {
    let rows = sqlx::query_as::<_, OfferingJoin>(&format!(
        "SELECT {OFFERING_JOIN_COLUMNS} ORDER BY o.created_at, o.id"
    ))
    .fetch_all(&state.pool)
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "resolving the catalog pool failed");
        ChatFailure::internal()
    })?;
    let mut credentials = load_credentials(&state.pool, &rows).await?;
    let mut candidates = Vec::with_capacity(rows.len());
    for row in drop_superseded_aggregates(rows) {
        candidates.push(build_candidate(&state.breaker, row, &mut credentials, now));
    }
    Ok(candidates)
}

/// The message text of a content string or text parts (for the auto session
/// key). Non-text parts are ignored.
fn message_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| {
                part.get("text")
                    .and_then(Value::as_str)
                    .or_else(|| part.get("content").and_then(Value::as_str))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The conversation opening for the auto session key: the first `system`
/// message and the first `user` message (D35).
fn conversation_opening(messages: &[Value]) -> (Option<String>, Option<String>) {
    let role = |message: &Value| {
        message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let system = messages
        .iter()
        .find(|message| role(message) == "system")
        .map(message_text);
    let user = messages
        .iter()
        .find(|message| role(message) == "user")
        .map(message_text);
    (system, user)
}

/// The sticky session key of a request, when the combo is sticky and a key
/// can be derived (see [`combos::session_key`]).
fn sticky_session_key(
    combo: &combos::Combo,
    meta: &RequestMeta,
    messages: &[Value],
) -> Option<String> {
    if !combo.stickiness_enabled {
        return None;
    }
    let subject = meta
        .api_key_id
        .as_deref()
        .unwrap_or(meta.subject_id.as_str());
    let (system, user) = conversation_opening(messages);
    combos::session_key(
        combo.stickiness_key_source,
        meta.session_hint.as_deref(),
        subject,
        system.as_deref(),
        user.as_deref(),
    )
}

/// Stable M3 demotion: candidates whose credential is in cooldown sink to the
/// end of the order, relative order kept.
fn demote_cooled(candidates: &mut [Candidate]) {
    candidates.sort_by_key(|candidate| {
        candidate
            .credential
            .as_ref()
            .is_some_and(|credential| credential.cooled)
    });
}

#[derive(Debug, sqlx::FromRow)]
struct CredentialRow {
    id: String,
    provider_id: String,
    label: String,
    secret_cipher: String,
    headers_json: Option<String>,
    cooldown_until: Option<String>,
    balance_usd: Option<f64>,
    balance_low_threshold: Option<f64>,
    balance_gate: String,
    /// Stored currency of `balance_usd` (D52): a non-USD balance is never
    /// gated on or used as a routing signal.
    balance_currency: Option<String>,
}

/// The provider's credentials for one offering in attempt order: not cooled
/// and not breaker-open first, then cooled ones (the M3 demotion), then
/// breaker-open ones (the caller excludes those). Id order inside each tier
/// keeps it deterministic. `rows` is one provider's slice from
/// [`load_credentials`], already in id order.
fn ordered_credentials(
    rows: &[CredentialRow],
    offering_id: &str,
    now: &str,
    breaker: &crate::breaker::BreakerRegistry,
) -> Vec<Credential> {
    let cooled = |row: &CredentialRow| {
        row.cooldown_until
            .as_deref()
            .is_some_and(|until| until > now)
    };
    let open = |row: &CredentialRow| breaker.is_open(&row.id, offering_id, Instant::now());
    let mut ordered: Vec<&CredentialRow> = rows.iter().filter(|row| !balance_blocks(row)).collect();
    ordered.sort_by_key(|row| (open(row), cooled(row)));
    ordered
        .into_iter()
        .map(|row| {
            warn_low_balance(row);
            Credential {
                id: row.id.clone(),
                label: row.label.clone(),
                secret_cipher: row.secret_cipher.clone(),
                headers_json: row.headers_json.clone(),
                cooled: cooled(row),
                balance_usd: row.balance_usd,
                balance_low_threshold: row.balance_low_threshold,
                balance_currency: row.balance_currency.clone(),
            }
        })
        .collect()
}

/// D42 balance gate: only a credential explicitly set to `block` whose stored
/// balance is at or below zero is skipped. The default `warn` gate never
/// changes routing, and an unavailable balance (`NULL`, `balance_available =
/// 0`) is unknown rather than zero, so it never blocks either. A balance stored
/// in another currency is not comparable to USD zero and is ignored (D52).
fn balance_blocks(row: &CredentialRow) -> bool {
    row.balance_gate == "block"
        && balance_is_usd(row)
        && row.balance_usd.is_some_and(|balance| balance <= 0.0)
}

/// A stored balance without a currency predates D52 and is USD.
fn balance_is_usd(row: &CredentialRow) -> bool {
    row.balance_currency
        .as_deref()
        .is_none_or(|currency| currency.eq_ignore_ascii_case("USD"))
}

/// The provider credential to use for one offering: the first entry of
/// [`ordered_credentials`] (not cooled and not breaker-open preferred,
/// then cooled). `None` when the provider has no credential at all.
#[cfg(test)]
fn pick_credential(
    rows: &[CredentialRow],
    offering_id: &str,
    now: &str,
    breaker: &crate::breaker::BreakerRegistry,
) -> Option<Credential> {
    ordered_credentials(rows, offering_id, now, breaker)
        .into_iter()
        .next()
}

/// The manual credential balance is **advisory** in v1 (decision D8): a
/// balance below its low threshold is warned about here, in the logs, and
/// never gates a request. A real balance sync later turns this into a gate.
fn warn_low_balance(row: &CredentialRow) {
    if !balance_is_usd(row) {
        return;
    }
    if let (Some(balance), Some(threshold)) = (row.balance_usd, row.balance_low_threshold)
        && balance < threshold
    {
        tracing::warn!(
            credential_id = %row.id,
            balance_usd = balance,
            low_threshold = threshold,
            "credential balance is below its low threshold (advisory only)"
        );
    }
}

/// Records a cooldown on the credential after an upstream 401/403/402/429.
/// Failures are logged and ignored: the cooldown is advisory, the response
/// must not depend on it.
async fn record_cooldown(
    pool: &sqlx::SqlitePool,
    credential_id: &str,
    cooldown: std::time::Duration,
) {
    let until = (chrono::Utc::now() + chrono::Duration::from_std(cooldown).unwrap_or_default())
        .format(crate::time::TS_FMT)
        .to_string();
    let result = sqlx::query(
        "UPDATE provider_credentials SET cooldown_until = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&until)
    .bind(catalog::now_ts())
    .bind(credential_id)
    .execute(pool)
    .await;
    if let Err(e) = result {
        tracing::error!(error = %e, credential_id, "recording cooldown failed");
    }
}

// ---------------------------------------------------------------------------
// Routing decision bookkeeping
// ---------------------------------------------------------------------------

/// One row of `decision_json`: a candidate considered, its price when known,
/// its M5 score breakdown and one-line explanation, and what happened to it.
#[derive(Debug, Clone)]
struct CandidateRecord {
    id: String,
    provider_id: String,
    /// The provider name plus the upstream route when pinned (e.g.
    /// `OpenRouter · azure`), as the decision and preview show it (D71).
    provider: String,
    /// The bare provider name, which the request log stores separately from
    /// the route it joins.
    provider_name: String,
    /// The upstream route slug, or `None` for an unrouted offering (D71).
    route: Option<String>,
    model_id: String,
    model: String,
    upstream_model_id: String,
    price: Option<Value>,
    credential_id: Option<String>,
    credential_name: Option<String>,
    outcome: &'static str,
    error_class: Option<&'static str>,
    status: Option<i64>,
    /// The mix price used for this candidate, when computable (D34).
    mix_price: Option<mix::MixPrice>,
    /// `mix`, `component_sum`, or `unpriced` — how the routing price was
    /// obtained.
    price_basis: &'static str,
    /// The M5 score breakdown for weighted candidates (None elsewhere).
    score: Option<routing::Score>,
    /// Why this candidate sits where it sits (set by the router or the
    /// skip sites; synthesized from the outcome otherwise).
    explanation: Option<String>,
    /// Every credential this request attempted for the candidate, in order.
    /// Additive to `decision_json`: the field is always present as an array
    /// (empty when the candidate was skipped), so older readers keep working.
    credential_attempts: Vec<CredentialAttempt>,
}

/// One credential attempt inside a candidate, for `decision_json`.
#[derive(Debug, Clone)]
struct CredentialAttempt {
    credential_id: String,
    /// `failed` or `chosen`.
    outcome: &'static str,
    error_class: Option<&'static str>,
    status: Option<i64>,
}

/// The `decision_json` routing block: which strategy decided the order and
/// with what configuration — the "why this model" context for the admin UI.
#[derive(Debug, Clone)]
struct RoutingInfo {
    /// `fixed_order` (plain models) or the combo's strategy name.
    strategy: &'static str,
    /// The combo name behind `combo:<name>`, when this request used one.
    combo: Option<String>,
    /// The effective scoring weights (weighted combos only).
    weights: Option<Value>,
    /// The named weight preset, when `weights_json` named one.
    preset: Option<String>,
    /// The token-mix profile whose blend supplied the price component
    /// (decision D34).
    mix_profile: Option<mix::MixProfileRef>,
    /// The round-robin cursor consumed by this request.
    rr_cursor: Option<i64>,
    /// The `pool = all` ordering axis (D71); absent for member pools.
    pool_sort: Option<&'static str>,
    /// How the pool picked among the providers of one model (D71).
    provider_selection: Option<&'static str>,
}

impl Default for RoutingInfo {
    fn default() -> Self {
        Self {
            strategy: "fixed_order",
            combo: None,
            weights: None,
            preset: None,
            mix_profile: None,
            rr_cursor: None,
            pool_sort: None,
            provider_selection: None,
        }
    }
}

/// The `decision_json.sticky` block (D35): whether stickiness was enabled, the
/// key source, the pin in force for this session, its age, and why a previous
/// pin was replaced.
#[derive(Debug, Clone, Default)]
struct StickyInfo {
    enabled: bool,
    key_source: Option<&'static str>,
    pinned: Option<String>,
    age_s: Option<i64>,
    replaced_why: Option<String>,
}

impl StickyInfo {
    fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "key_source": self.key_source,
            "pinned": self.pinned,
            "age_s": self.age_s,
            "replaced_why": self.replaced_why,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct Decision {
    candidates: Vec<CandidateRecord>,
    chosen_offering_id: Option<String>,
    reason: String,
    routing: RoutingInfo,
    sticky: StickyInfo,
    /// One telemetry sample per classified attempt (decision D26), written to
    /// `telemetry_attempts` with the settle transaction. Not part of
    /// `decision_json` — the candidate records already narrate the attempts.
    samples: Vec<telemetry::AttemptSample>,
}

/// The one-line explanation of a candidate that carries no router text yet,
/// composed from its outcome, position, and the terminal state.
fn explain_outcome(record: &CandidateRecord, chosen: Option<&str>, any_attempted: bool) -> String {
    match record.outcome {
        "chosen" => match record.error_class {
            Some(code) => format!("chosen: served the request, which ended with {code}"),
            None => "chosen: served the request".to_string(),
        },
        "failed" => format!(
            "tried and failed with {}{}",
            record.error_class.unwrap_or("unknown"),
            record
                .status
                .map(|status| format!(" (HTTP {status})"))
                .unwrap_or_default()
        ),
        "not_tried" => match chosen {
            Some(chosen) => format!("not reached: {chosen} served before this candidate"),
            // Review m5: candidates after exhausted failover were "not
            // reached" *because* attempts happened — never say none did.
            None => match any_attempted {
                true => "not reached: every attempted candidate failed before this one".to_string(),
                false => "not reached: no candidate was attempted".to_string(),
            },
        },
        "skipped_no_credential" => routing::Exclusion::NoCredential.explain(),
        "skipped_context" => routing::Exclusion::ContextExceeded.explain(),
        "skipped_breaker_open" => routing::Exclusion::BreakerOpen.explain(),
        _ => "not selected".to_string(),
    }
}

impl Decision {
    /// Serializes the routing decision stored in `request_logs.decision_json`.
    ///
    /// A catalog pool can consider thousands of offerings, so the record keeps
    /// the chosen candidate, attempted candidates in routing order, the leading
    /// ranked rows, and a small sample per filter reason; the rest fold into
    /// per-outcome `omitted` counts. The serialized record is capped at
    /// [`DECISION_MAX_BYTES`]: samples go first, then explanations shrink, then
    /// attempts, and finally the free-text `reason` (D72).
    fn to_json(&self) -> Value {
        let chosen = self.chosen_index();
        let reason = truncate_bytes(&self.reason, DECISION_MAX_REASON_BYTES);
        let mut truncated = reason.len() != self.reason.len();
        let mut kept = self.initial_kept_rows();
        let mut omitted = self.omitted_counts(&kept);
        let mut explanation_cap = None;
        let mut fallback_caps = DECISION_EXPLANATION_FALLBACK_CAPS.iter();
        loop {
            let value = self.build_json(&kept, &omitted, truncated, explanation_cap, &reason);
            if serialized_len(&value) <= DECISION_MAX_BYTES {
                return value;
            }
            // Samples and ranked rows give way first, highest index first.
            if let Some(position) = kept
                .iter()
                .rposition(|index| Some(*index) != chosen && !self.is_attempt(*index))
            {
                self.drop_row(&mut kept, &mut omitted, position);
                truncated = true;
                continue;
            }
            // Then every explanation shrinks, so attempts survive while their
            // credential trail still fits (D72).
            if explanation_cap.is_none() {
                explanation_cap = Some(DECISION_MAX_EXPLANATION_CHARS);
                truncated = true;
                continue;
            }
            if let Some(cap) = fallback_caps.next() {
                explanation_cap = Some(*cap);
                truncated = true;
                continue;
            }
            // Only the chosen row and attempts are left; give up attempts
            // before the chosen row and its reason.
            if let Some(position) = kept.iter().rposition(|index| Some(*index) != chosen) {
                self.drop_row(&mut kept, &mut omitted, position);
                truncated = true;
                continue;
            }
            // Only the chosen row is left; the free-text reason gives way.
            return fit_reason(value, &reason);
        }
    }

    /// Index of the row that represents the chosen candidate, if any.
    fn chosen_index(&self) -> Option<usize> {
        if let Some(chosen) = self.chosen_offering_id.as_deref()
            && let Some(index) = self
                .candidates
                .iter()
                .position(|record| record.id == chosen)
        {
            return Some(index);
        }
        self.candidates
            .iter()
            .position(|record| record.outcome == "chosen")
    }

    /// Rows the normal (pre-cap) budget keeps, in their original order.
    fn initial_kept_rows(&self) -> Vec<usize> {
        let total = self.candidates.len();
        // A plain model (no combo) keeps every candidate, including every
        // provider route (D71); the byte cap is its only bound.
        if self.routing.combo.is_none() {
            return (0..total).collect();
        }
        let mut keep = vec![false; total];
        let mut kept_count = 0;
        // The chosen row is unconditional.
        if let Some(index) = self.chosen_index() {
            keep[index] = true;
            kept_count += 1;
        }
        // Attempted rows fill the remaining budget in routing order; past it,
        // they are counted like any other omitted row.
        let mut index = 0;
        while index < total && kept_count < DECISION_MAX_ROWS {
            if !keep[index] && self.is_attempt(index) {
                keep[index] = true;
                kept_count += 1;
            }
            index += 1;
        }
        // The leading ranked rows answer "why not the one above the winner".
        for kept in keep.iter_mut().take(DECISION_TOP_RANKED) {
            if *kept || kept_count >= DECISION_MAX_ROWS {
                continue;
            }
            *kept = true;
            kept_count += 1;
        }
        // A sample per filter reason keeps each exclusion kind explainable.
        let mut per_reason: HashMap<&str, usize> = HashMap::new();
        for (index, record) in self.candidates.iter().enumerate() {
            if keep[index] && is_filter_reason(record.outcome) {
                *per_reason.entry(record.outcome).or_default() += 1;
            }
        }
        for (index, record) in self.candidates.iter().enumerate() {
            if keep[index] || kept_count >= DECISION_MAX_ROWS || !is_filter_reason(record.outcome) {
                continue;
            }
            let count = per_reason.entry(record.outcome).or_default();
            if *count >= DECISION_ROWS_PER_REASON {
                continue;
            }
            *count += 1;
            keep[index] = true;
            kept_count += 1;
        }
        (0..total).filter(|index| keep[*index]).collect()
    }

    /// Whether the row records an attempt: the chosen candidate or one that
    /// actually reached a credential. Attempts outrank samples and ranked rows
    /// and are only dropped after every explanation has been shortened (D72).
    fn is_attempt(&self, index: usize) -> bool {
        let record = &self.candidates[index];
        record.outcome == "failed" || !record.credential_attempts.is_empty()
    }

    /// Removes one kept row and counts it under its outcome.
    fn drop_row(
        &self,
        kept: &mut Vec<usize>,
        omitted: &mut BTreeMap<&'static str, usize>,
        position: usize,
    ) {
        let dropped = kept.remove(position);
        *omitted.entry(self.candidates[dropped].outcome).or_default() += 1;
    }

    /// Per-outcome counts of the candidates not in `kept`; together with
    /// `kept` they add up to the total considered.
    fn omitted_counts(&self, kept: &[usize]) -> BTreeMap<&'static str, usize> {
        let mut included = vec![false; self.candidates.len()];
        for index in kept {
            included[*index] = true;
        }
        let mut omitted = BTreeMap::new();
        for (index, record) in self.candidates.iter().enumerate() {
            if !included[index] {
                *omitted.entry(record.outcome).or_default() += 1;
            }
        }
        omitted
    }

    /// Builds the wire value for the chosen rows and their omitted counts.
    fn build_json(
        &self,
        kept: &[usize],
        omitted: &BTreeMap<&'static str, usize>,
        truncated: bool,
        explanation_cap: Option<usize>,
        reason: &str,
    ) -> Value {
        let any_attempted = self
            .candidates
            .iter()
            .any(|record| matches!(record.outcome, "failed" | "chosen"));
        let candidates = kept
            .iter()
            .map(|index| {
                let record = &self.candidates[*index];
                let mut explanation = record.explanation.clone().unwrap_or_else(|| {
                    explain_outcome(record, self.chosen_offering_id.as_deref(), any_attempted)
                });
                if let Some(cap) = explanation_cap {
                    explanation = truncate_text(&explanation, cap);
                }
                json!({
                    "id": record.id,
                    "provider": record.provider,
                    "model": record.model,
                    "upstream_model_id": record.upstream_model_id,
                    "price": record.price,
                    "mix_price": record.mix_price.as_ref().map(|mix| json!({
                        "per_m": mix.per_m,
                        "profile_id": self.routing.mix_profile.as_ref().map(|profile| &profile.profile_id),
                        "profile_name": self.routing.mix_profile.as_ref().map(|profile| &profile.profile_name),
                        "shares": {
                            "input": mix.effective_shares.input,
                            "output": mix.effective_shares.output,
                            "cache_read": mix.effective_shares.cache_read,
                            "cache_write": mix.effective_shares.cache_write,
                            "reasoning": mix.effective_shares.reasoning,
                        },
                    })),
                    "price_basis": record.price_basis,
                    "credential_id": record.credential_id,
                    "credential_attempts": record.credential_attempts.iter().map(|attempt| json!({
                        "credential_id": attempt.credential_id,
                        "outcome": attempt.outcome,
                        "error_class": attempt.error_class,
                        "status": attempt.status,
                    })).collect::<Vec<_>>(),
                    "outcome": record.outcome,
                    "error_class": record.error_class,
                    "status": record.status,
                    "score": record.score.as_ref().map(routing::Score::to_json),
                    "explanation": explanation,
                })
            })
            .collect::<Vec<_>>();
        let mut value = json!({
            "candidates": candidates,
            "chosen_offering_id": self.chosen_offering_id,
            "reason": reason,
            "routing": {
                "strategy": self.routing.strategy,
                "combo": self.routing.combo,
                "weights": self.routing.weights,
                "preset": self.routing.preset,
                "mix_profile": self.routing.mix_profile.as_ref().map(|profile| json!({
                    "profile_id": profile.profile_id,
                    "profile_name": profile.profile_name,
                })),
                "rr_cursor": self.routing.rr_cursor,
                "sort": self.routing.pool_sort,
                "provider_selection": self.routing.provider_selection,
            },
            "sticky": self.sticky.to_json(),
        });
        if !omitted.is_empty() {
            value["omitted"] = json!(omitted);
        }
        if truncated {
            value["truncated"] = json!(true);
        }
        value
    }
}

/// Whether an outcome represents a filter that ruled the candidate out, as
/// opposed to the untouched `not_tried` tail.
fn is_filter_reason(outcome: &str) -> bool {
    !matches!(outcome, "not_tried" | "chosen" | "failed")
}

/// Shortens free text to `cap` characters, adding an ellipsis when cut.
fn truncate_text(text: &str, cap: usize) -> String {
    let mut shortened = crate::upstream::detail::truncate_chars(text, cap);
    if shortened.chars().count() < text.chars().count() {
        shortened.push('…');
    }
    shortened
}

/// Shortens free text to at most `max` bytes without splitting a character,
/// adding an ellipsis when cut.
fn truncate_bytes(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max.saturating_sub('…'.len_utf8());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut shortened = text[..end].to_string();
    shortened.push('…');
    shortened
}

/// Size of the value as it is stored in `decision_json`.
fn serialized_len(value: &Value) -> usize {
    serde_json::to_vec(value)
        .map(|raw| raw.len())
        .unwrap_or(usize::MAX)
}

/// Cuts the free-text `reason` until the value fits [`DECISION_MAX_BYTES`].
///
/// The caller has already dropped or shortened every row, so `reason` is the
/// last field that can overflow the cap.
fn fit_reason(mut value: Value, reason: &str) -> Value {
    let mut budget = reason.len() / 2;
    while budget > 0 {
        value["reason"] = json!(truncate_bytes(reason, budget));
        value["truncated"] = json!(true);
        if serialized_len(&value) <= DECISION_MAX_BYTES {
            return value;
        }
        budget /= 2;
    }
    value["reason"] = json!("");
    value["truncated"] = json!(true);
    value
}

/// The one-line reason plus the chosen candidate's mix-price provenance
/// (decision D34), e.g. `mix $0.578/M at code-agent (8.1/0.4/91.5)`.
fn decision_reason_with_mix(decision: &Decision) -> String {
    let mut reason = decision_reason(decision);
    let chosen = decision.chosen_offering_id.as_deref().and_then(|chosen| {
        decision
            .candidates
            .iter()
            .find(|record| record.id == chosen)
            .and_then(|record| record.mix_price.as_ref())
    });
    if let Some(mix) = chosen {
        let name = decision
            .routing
            .mix_profile
            .as_ref()
            .map(|profile| profile.profile_name.as_str())
            .unwrap_or("?");
        reason.push_str(&format!(
            "; mix ${:.3}/M at {} ({})",
            mix.per_m,
            name,
            mix.shares_label()
        ));
    }
    reason
}

/// The one-line reason for `decision_json`, composed from the attempt
/// outcomes, the strategy, and the terminal state.
fn decision_reason(decision: &Decision) -> String {
    let mut failed: Vec<String> = Vec::new();
    let mut failed_rest = 0usize;
    for record in decision
        .candidates
        .iter()
        .filter(|record| record.outcome == "failed")
    {
        if failed.len() < DECISION_MAX_REASON_FAILURES {
            failed.push(format!(
                "{} failed with {}",
                record.id,
                record.error_class.unwrap_or("unknown")
            ));
        } else {
            failed_rest += 1;
        }
    }
    let mut reason = String::new();
    if !failed.is_empty() {
        reason.push_str(&summarized(&failed, failed_rest));
        reason.push_str("; ");
    }
    match &decision.chosen_offering_id {
        Some(chosen) => {
            let chosen_record = decision
                .candidates
                .iter()
                .find(|record| &record.id == chosen);
            match chosen_record.and_then(|record| record.error_class) {
                Some(code) => reason.push_str(&format!("{chosen} chosen, ended with {code}")),
                None => match (
                    decision.routing.strategy,
                    chosen_record.and_then(|record| record.score.as_ref()),
                ) {
                    ("weighted", Some(score)) => {
                        let scored = decision
                            .candidates
                            .iter()
                            .filter(|record| record.score.is_some())
                            .count();
                        reason.push_str(&format!(
                            "{chosen} chosen (best weighted score {:.4} of {scored} scored candidates)",
                            score.total
                        ));
                    }
                    ("round_robin", _) => {
                        reason.push_str(&format!(
                            "{chosen} chosen (next in the round-robin rotation)"
                        ));
                    }
                    _ => reason.push_str(&format!(
                        "{chosen} chosen (first eligible candidate in fixed order)"
                    )),
                },
            }
        }
        None => {
            let mut skips: Vec<String> = Vec::new();
            let mut skipped_rest = 0usize;
            for record in decision
                .candidates
                .iter()
                .filter(|record| record.outcome.starts_with("skipped"))
            {
                if skips.len() < DECISION_MAX_REASON_FAILURES {
                    skips.push(format!("{} {}", record.id, record.outcome));
                } else {
                    skipped_rest += 1;
                }
            }
            match (failed.is_empty(), skips.is_empty()) {
                (true, false) => reason.push_str(&format!(
                    "no eligible candidate ({})",
                    summarized(&skips, skipped_rest)
                )),
                _ => reason.push_str("no candidate left"),
            }
        }
    }
    reason
}

/// Joins `entries` and says how many more were left out, so `reason` stays
/// short when a mass outage fails every candidate (D72).
fn summarized(entries: &[String], rest: usize) -> String {
    let joined = entries.join(", ");
    if rest == 0 {
        joined
    } else {
        format!("{joined} and {rest} more")
    }
}

// ---------------------------------------------------------------------------
// The pipeline
// ---------------------------------------------------------------------------

/// One upstream attempt: which candidate, and the exact body to send it.
struct Attempt {
    decision_idx: usize,
    candidate: Candidate,
    body: Value,
    /// The offering's price row resolved during candidate resolution. The
    /// settlement reuses it when the request is served by this offering, so
    /// one request reads each price row once (docs/research/13-performance.md
    /// §2, §8.5). `None` means the offering is unpriced, not "not loaded".
    price: Option<catalog::PriceRow>,
    /// Index into `candidate.credentials` of the credential the next attempt
    /// uses. Starts at 0 and only advances on a credential-attributable
    /// failure, so no credential is retried in the same request.
    credential_cursor: usize,
}

/// The `decision_json` explanation fragment for the candidate's routing
/// price (D34): the mix, or the documented component-sum fallback.
fn price_note(
    mix_price: Option<&mix::MixPrice>,
    price: Option<&catalog::PriceRow>,
    profile: &mix::MixProfile,
) -> Option<String> {
    match mix_price {
        Some(mix) => Some(format!(
            "price from mix ${:.3}/M at {} ({})",
            mix.per_m,
            profile.name,
            mix.shares_label()
        )),
        None => scoring_price(price).map(|per_m| {
            format!("price from component sum ${per_m:.3}/M (input + output; no mix price)")
        }),
    }
}

/// The old per-component scoring price: input + output per million tokens,
/// used only when a mix price cannot be computed. A partial price is unknown,
/// never 0 (decision D10).
pub fn scoring_price(price: Option<&catalog::PriceRow>) -> Option<f64> {
    let price = price?;
    Some(price.input_per_m? + price.output_per_m?)
}

/// Whether the estimated input plus the output reservation fits the
/// offering's context window — the same content-only estimator as settlement
/// (review M1).
fn context_fits(candidate: &Candidate, input_chars: usize, max_tokens: Option<i64>) -> bool {
    match candidate.context_length {
        None => true,
        Some(context) => {
            let estimated_input = (input_chars / 4) as i64;
            estimated_input.saturating_add(max_tokens.unwrap_or(0)) <= context
        }
    }
}

/// Whether a candidate can actually serve this request right now: enabled,
/// with a usable credential that is neither cooled nor breaker-open, and
/// inside its context window. Sticky pins use the same test as the attempt
/// builder (D35).
fn candidate_ready(state: &Engine, candidate: &Candidate, parsed: &WireRequest) -> bool {
    if !candidate.enabled {
        return false;
    }
    let Some(credential) = &candidate.credential else {
        return false;
    };
    if credential.cooled {
        return false;
    }
    if state
        .breaker
        .is_open(&credential.id, &candidate.offering_id, Instant::now())
    {
        return false;
    }
    let max_tokens =
        crate::upstream::clamp_max_tokens(parsed.max_tokens, candidate.max_output_tokens);
    context_fits(candidate, message_text_chars(&parsed.messages), max_tokens)
}

/// Why a pinned offering is no longer eligible, if it is excluded by either
/// routing path.
fn sticky_excluded(
    offering_id: &str,
    pool_exclusions: &HashMap<String, combos::PoolExclusion>,
    weighted_exclusions: &HashMap<String, routing::Exclusion>,
) -> Option<String> {
    if let Some(excluded) = pool_exclusions.get(offering_id) {
        return Some(excluded.reason.as_str().to_string());
    }
    weighted_exclusions
        .get(offering_id)
        .map(|reason| reason.outcome().to_string())
}

/// The blended mix price of an offering at the combo's profile, when known.
fn offering_mix_price(
    offering_id: &str,
    mix_prices: &HashMap<String, Option<mix::MixPrice>>,
) -> Option<f64> {
    mix_prices
        .get(offering_id)
        .and_then(|price| price.as_ref())
        .map(|mix| mix.per_m)
}

/// Whether a pinned offering is more than `tolerance_pct` pricier than the
/// cheapest *ready* candidate **of the same model**, at the combo's mix profile
/// (D71). Comparing across models would move a pin off its chosen model whenever
/// another model is cheaper overall — which is the normal case for a
/// `sort = quality` pool — so only the pinned model's other providers compete.
/// Candidates excluded by either routing path are ignored too: a cheap row that
/// `pool_exclusions` or `weighted_exclusions` already dropped cannot become the
/// `best` that discards a valid pin. A pin whose price is unknown, or the
/// cheapest among its model's providers, is never over the tolerance. The
/// comparison keeps prompt caches warm while still moving off a provider whose
/// price jumped.
#[allow(clippy::too_many_arguments)]
pub fn pin_exceeds_tolerance(
    pinned_id: &str,
    pinned_model_id: &str,
    tolerance_pct: f64,
    candidates: &[Candidate],
    mix_prices: &HashMap<String, Option<mix::MixPrice>>,
    pool_exclusions: &HashMap<String, combos::PoolExclusion>,
    weighted_exclusions: &HashMap<String, routing::Exclusion>,
    state: &Engine,
    parsed: &WireRequest,
) -> bool {
    let Some(pinned) = offering_mix_price(pinned_id, mix_prices) else {
        return false;
    };
    let mut best: Option<f64> = None;
    for candidate in candidates {
        if candidate.model_id != pinned_model_id {
            continue;
        }
        if sticky_excluded(&candidate.offering_id, pool_exclusions, weighted_exclusions).is_some() {
            continue;
        }
        if !candidate_ready(state, candidate, parsed) {
            continue;
        }
        if let Some(price) = offering_mix_price(&candidate.offering_id, mix_prices) {
            best = Some(best.map_or(price, |current| current.min(price)));
        }
    }
    match best {
        Some(best) if best < pinned => (pinned - best) / best * 100.0 > tolerance_pct,
        _ => false,
    }
}

/// The tokens this request wants from a candidate's context window (the same
/// estimate the context filter uses), for the near-context penalty.
fn requested_tokens(input_chars: usize, max_tokens: Option<i64>) -> f64 {
    ((input_chars / 4) as i64).saturating_add(max_tokens.unwrap_or(0)) as f64
}

/// Required model capabilities derived from the request: image content parts
/// need a vision-capable model. Per-task routing categories are a non-goal
/// (spec M5), so this is the only requirement today.
fn needs_image_input(messages: &[Value]) -> bool {
    messages.iter().any(|message| match message.get("content") {
        Some(Value::Array(parts)) => parts.iter().any(|part| {
            part.get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind.starts_with("image"))
        }),
        _ => false,
    })
}

/// Whether the model accepts image input: its declared input modalities
/// include `image`, or it declares none (unknown capabilities pass, like the
/// imputed score components).
fn modalities_allow_image(raw: Option<&str>) -> bool {
    let Some(modalities) = raw.and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok()) else {
        return true;
    };
    modalities.is_empty() || modalities.iter().any(|modality| modality == "image")
}

/// Builds the M5 routing signal of one candidate for the `weighted`
/// strategy. Missing metrics stay `None` — the router imputes them at 0.5
/// and marks them.
#[allow(clippy::too_many_arguments)]
fn signal_for(
    state: &Engine,
    candidate: &Candidate,
    price: Option<&catalog::PriceRow>,
    mix_price: Option<&mix::MixPrice>,
    quality: Option<routing::QualityScore>,
    member_weight: f64,
    requested_tokens: f64,
    needs_image: bool,
    context_fit: bool,
) -> routing::CandidateSignal {
    let stats = state.telemetry.stats(&candidate.offering_id);
    let credential = candidate.credential.as_ref();
    let breaker_open = credential.is_some_and(|credential| {
        state
            .breaker
            .is_open(&credential.id, &candidate.offering_id, Instant::now())
    });
    let balance_ratio = match (
        credential.and_then(|credential| credential.balance_usd),
        credential.and_then(|credential| credential.balance_low_threshold),
    ) {
        // A non-USD balance is not comparable to a USD threshold, so it never
        // feeds the low-quota penalty (D52).
        (Some(balance), Some(threshold))
            if threshold > 0.0
                && credential.is_some_and(|credential| {
                    credential
                        .balance_currency
                        .as_deref()
                        .is_none_or(|currency| currency.eq_ignore_ascii_case("USD"))
                }) =>
        {
            Some((balance / threshold).clamp(0.0, 1.0))
        }
        _ => None,
    };
    let mut signal = routing::CandidateSignal::neutral(candidate.offering_id.clone());
    // The price component is the mix price (D34); the old input + output
    // component sum is the fallback when no mix can be computed.
    signal.price_per_m_usd = mix_price
        .map(|mix| mix.per_m)
        .or_else(|| scoring_price(price));
    signal.tokens_per_sec = stats.as_ref().and_then(|stats| stats.tokens_per_sec);
    // A resolved-but-imputed quality (the neutral model default) is a
    // missing component, scored as 0.5 and marked like the others.
    signal.quality = quality
        .filter(|quality| !quality.imputed)
        .map(|quality| quality.score);
    signal.quality_source = quality.map(|quality| quality.source.as_str());
    signal.failure_rate = stats.as_ref().and_then(|stats| stats.failure_rate);
    signal.latency_p95_ms = stats.as_ref().and_then(|stats| stats.latency_p95_ms);
    signal.latency_cv = stats
        .as_ref()
        .and_then(telemetry::OfferingStats::latency_cv);
    // Thin telemetry windows shrink speed/reliability toward 0.5 (decision
    // D27).
    signal.telemetry_samples = stats.as_ref().map(|stats| stats.samples);
    signal.member_weight = member_weight;
    signal.breaker_open = breaker_open;
    signal.breaker_recovering = credential.is_some_and(|credential| {
        state
            .breaker
            .is_recovering(&credential.id, &candidate.offering_id, Instant::now())
    });
    signal.credential_cooled = credential.is_some_and(|credential| credential.cooled);
    signal.balance_ratio = balance_ratio;
    signal.context_pressure = routing::context_pressure(requested_tokens, candidate.context_length);
    signal.has_credential = credential.is_some();
    signal.capability_fit =
        !needs_image || modalities_allow_image(candidate.modalities_input.as_deref());
    signal.context_fit = context_fit;
    signal
}

/// Narrows one candidate to the credentials its caller may use (D9/D59) and
/// re-points the serving credential at the first survivor.
///
/// Every offering of one provider shares that provider's credential list, and
/// the router had already picked the first entry for all of them. Dropping the
/// candidate on that one pick's verdict would silently remove every offering
/// of the provider when the caller is denied that credential, even though the
/// provider's other credentials (and therefore its other offerings) are
/// allowed. A deny on the model or the offering still drops the candidate,
/// because no credential choice can rescue it. Returns whether the candidate
/// survives.
pub fn narrow_to_allowed_credentials(access: &dyn ModelAccess, candidate: &mut Candidate) -> bool {
    // No credential means the pair is evaluated alone; the attempt path then
    // reports the missing credential separately, as before.
    if candidate.credentials.is_empty() {
        return access.allows(&CandidateRef {
            model_id: &candidate.model_id,
            offering_id: &candidate.offering_id,
            provider_id: &candidate.provider_id,
            credential_id: None,
        });
    }
    let mut credentials = std::mem::take(&mut candidate.credentials);
    credentials.retain(|credential| {
        access.allows(&CandidateRef {
            model_id: &candidate.model_id,
            offering_id: &candidate.offering_id,
            provider_id: &candidate.provider_id,
            credential_id: Some(credential.id.as_str()),
        })
    });
    candidate.credentials = credentials;
    candidate.credential = candidate.credentials.first().cloned();
    !candidate.credentials.is_empty()
}

/// Runs the full pipeline. Failure mode: every [`ChatFailure`] is ready for
/// the uniform error response; accounting rows are written before returning
/// (or before the first response byte, for streams).
pub async fn execute(
    state: &Engine,
    ctx: &CallContext<'_>,
    raw_body: Bytes,
) -> Result<ChatOutcome, ChatFailure> {
    let meta = RequestMeta::from_context(ctx);
    let meta = &meta;
    let started = Instant::now();
    let bytes_in = raw_body.len() as u64;

    let mut parsed = match parse_request(&raw_body) {
        Ok(parsed) => parsed,
        Err(failure) => {
            settle(
                state,
                &Settlement::rejected(meta, started, bytes_in, &failure),
            )
            .await;
            return Err(failure);
        }
    };
    let input_chars = message_text_chars(&parsed.messages);

    // D78: an enabled alias replaces `model` before normal resolution on both
    // surfaces. The client's own string stays the request log's
    // `requested_model`; the resolved target is what routes.
    let requested_model = parsed.model.clone();
    let alias_target = match aliases::resolve(&state.pool, &requested_model, ctx.subject_id).await {
        Ok(target) => target,
        Err(e) => {
            tracing::error!(error = %e, "resolving a model alias failed");
            let failure = ChatFailure::internal();
            settle(
                state,
                &Settlement::rejected_with_decision(
                    meta,
                    started,
                    bytes_in,
                    &failure,
                    Decision::default(),
                    &requested_model,
                ),
            )
            .await;
            return Err(failure);
        }
    };
    if let Some(target) = &alias_target {
        parsed.model = target.clone();
    }

    // M5: `combo:<name>` resolves to the combo's member offerings and the
    // combo's strategy; an unknown or disabled combo is `404 model_not_found`,
    // exactly like an unknown model.
    let now = catalog::now_ts();
    let combo = match parsed.model.strip_prefix(combos::NAMESPACE) {
        Some(name) => match combos::load_by_name(&state.pool, name).await {
            Ok(Some(combo)) if combo.enabled => Some(combo),
            Ok(_) => {
                let failure = ChatFailure::new(
                    StatusCode::NOT_FOUND,
                    "model_not_found",
                    missing_model_message(&requested_model, &parsed.model, alias_target.as_deref()),
                );
                settle(
                    state,
                    &Settlement::rejected_with_decision(
                        meta,
                        started,
                        bytes_in,
                        &failure,
                        Decision::default(),
                        &requested_model,
                    ),
                )
                .await;
                return Err(failure);
            }
            Err(e) => {
                tracing::error!(error = %e, "loading the combo failed");
                return Err(ChatFailure::internal());
            }
        },
        None => None,
    };

    let mut candidates = match &combo {
        Some(combo) if combo.pool == combos::Pool::All => {
            resolve_pool_candidates(state, &now).await?
        }
        Some(combo) => resolve_members(&state.pool, &state.breaker, combo, &now, false).await?,
        None => resolve_candidates(&state.pool, &state.breaker, &parsed.model, &now).await?,
    };
    if candidates.is_empty() {
        let failure = ChatFailure::new(
            StatusCode::NOT_FOUND,
            "model_not_found",
            missing_model_message(&requested_model, &parsed.model, alias_target.as_deref()),
        );
        settle(
            state,
            &Settlement::rejected_with_decision(
                meta,
                started,
                bytes_in,
                &failure,
                Decision::default(),
                &requested_model,
            ),
        )
        .await;
        return Err(failure);
    }

    // Access control (decisions D9 and D59): a candidate survives only when
    // the host's [`ModelAccess`] allows its model, offering, and one of its
    // credentials. The engine never loads the rows itself; the caller passes
    // the already-loaded policy in the [`CallContext`]. A request whose
    // candidates are all denied is a 403, never a 404.
    candidates.retain_mut(|candidate| narrow_to_allowed_credentials(ctx.access, candidate));
    if candidates.is_empty() {
        let failure = ChatFailure::new(
            StatusCode::FORBIDDEN,
            "access_denied",
            "the caller may not use the model, offering, or credential behind this request",
        );
        settle(
            state,
            &Settlement::rejected_with_decision(
                meta,
                started,
                bytes_in,
                &failure,
                Decision::default(),
                &requested_model,
            ),
        )
        .await;
        return Err(failure);
    }

    // The routing decision is recorded from here on: every candidate, its
    // price and M5 score when known, its one-line explanation, and what
    // happened to it.
    let mut prices: HashMap<String, Option<catalog::PriceRow>> = HashMap::new();
    // The effective token-mix profile (D34): a combo's `mix_profile`
    // overrides the global default. A resolution failure is logged and falls
    // back to the embedded `code-agent`, keeping routing deterministic.
    let default_mix = match state
        .mix_profiles
        .resolve_default(&state.pool, state.config.token_mix_profile.as_deref())
        .await
    {
        Ok(profile) => profile,
        Err(e) => {
            tracing::error!(error = %e, "resolving the default mix profile failed");
            mix::code_agent_profile()
        }
    };
    let mix_profile = match combo
        .as_ref()
        .and_then(|combo| combo.mix_profile.as_deref())
    {
        Some(selector) => match state
            .mix_profiles
            .resolve_selector(&state.pool, selector)
            .await
        {
            Ok(Some(profile)) => profile,
            Ok(None) => {
                tracing::warn!(
                    selector,
                    "the combo's mix profile is missing; using the default"
                );
                default_mix
            }
            Err(e) => {
                tracing::error!(error = %e, "resolving the combo's mix profile failed");
                default_mix
            }
        },
        None => default_mix,
    };
    let mut mix_prices: HashMap<String, Option<mix::MixPrice>> = HashMap::new();
    for candidate in &candidates {
        let price = match catalog::get_price(&state.pool, &candidate.offering_id).await {
            Ok(row) => row,
            Err(e) => {
                tracing::error!(error = %e, "reading price failed");
                None
            }
        };
        let mix_price = price
            .as_ref()
            .and_then(|price| mix::mix_price(price, &mix_profile));
        prices.insert(candidate.offering_id.clone(), price);
        mix_prices.insert(candidate.offering_id.clone(), mix_price);
    }

    let mut decision = Decision {
        candidates: Vec::with_capacity(candidates.len()),
        routing: RoutingInfo {
            combo: combo.as_ref().map(|combo| combo.name.clone()),
            mix_profile: Some(mix::MixProfileRef::from(&mix_profile)),
            ..RoutingInfo::default()
        },
        ..Decision::default()
    };
    // M5 strategy ordering: `ordered` and plain models keep their fixed
    // order, `round_robin` rotates over the members with the persisted
    // cursor, `weighted` scores the eligible pool and explains every
    // candidate. The M3 cooldown demotion applies on top of the fixed-order
    // paths; the weighted strategy demotes cooled credentials through the
    // recent-failure penalty instead (see `crate::routing`).
    let mut weighted_exclusions: HashMap<String, routing::Exclusion> = HashMap::new();
    let mut pool_exclusions: HashMap<String, combos::PoolExclusion> = HashMap::new();
    let mut weighted_scores: HashMap<String, routing::Score> = HashMap::new();
    let mut weighted_explanations: HashMap<String, String> = HashMap::new();
    if let Some(combo) = &combo {
        decision.routing.strategy = combo.strategy.as_str();
        match combo.strategy {
            Strategy::Ordered => {
                demote_cooled(&mut candidates);
            }
            Strategy::RoundRobin => {
                // Rotate from the persisted cursor. The cursor itself
                // advances only once the request actually dispatches (after
                // the attempts are built): a request refused before dispatch
                // must not consume the rotation (review nit).
                candidates = routing::rotate(candidates, combo.rr_cursor as usize);
                demote_cooled(&mut candidates);
            }
            Strategy::Weighted => {
                decision.routing.weights = Some(combo.weights.to_json());
                decision.routing.preset = combo.preset.map(str::to_owned);
                if combo.pool == combos::Pool::All {
                    decision.routing.pool_sort = Some(combo.pool_sort.as_str());
                    decision.routing.provider_selection = Some(combo.provider_selection.as_str());
                }

                let mut model_ids: Vec<String> = candidates
                    .iter()
                    .map(|candidate| candidate.model_id.clone())
                    .collect();
                model_ids.sort();
                model_ids.dedup();
                let quality = match benchmarks::quality_for_models(&state.pool, &model_ids).await {
                    Ok(quality) => quality,
                    Err(e) => {
                        tracing::error!(error = %e, "loading model quality failed");
                        HashMap::new()
                    }
                };
                let needs_image = needs_image_input(&parsed.messages);
                let member_weights: HashMap<&str, f64> = combo
                    .members
                    .iter()
                    .map(|member| (member.offering_id.as_str(), member.weight))
                    .collect();
                if combo.pool == combos::Pool::All {
                    // D35: resolve the whole catalog with the combo's
                    // constraints through the same engine the preview uses.
                    let offering_ids: Vec<String> = candidates
                        .iter()
                        .map(|candidate| candidate.offering_id.clone())
                        .collect();
                    // D67: capability facts belong to the offering.
                    let mut reasoning_by_offering =
                        catalog::capabilities::reasoning_for_offerings(&state.pool, &offering_ids)
                            .await
                            .unwrap_or_default();
                    let items: Vec<combos::PoolItem> = candidates
                        .iter()
                        .map(|candidate| {
                            let max_tokens = crate::upstream::clamp_max_tokens(
                                parsed.max_tokens,
                                candidate.max_output_tokens,
                            );
                            let mut signal = signal_for(
                                state,
                                candidate,
                                prices.get(&candidate.offering_id).and_then(Option::as_ref),
                                mix_prices
                                    .get(&candidate.offering_id)
                                    .and_then(Option::as_ref),
                                quality.get(&candidate.model_id).copied(),
                                1.0,
                                requested_tokens(input_chars, max_tokens),
                                needs_image,
                                context_fits(candidate, input_chars, max_tokens),
                            );
                            signal.enabled = candidate.enabled;
                            combos::PoolItem {
                                offering_id: candidate.offering_id.clone(),
                                model: candidate.canonical_name.clone(),
                                provider: candidate.provider_label(),
                                quality: quality.get(&candidate.model_id).copied().unwrap_or(
                                    routing::QualityScore {
                                        score: 0.5,
                                        source: routing::QualitySource::ModelDefault,
                                        imputed: true,
                                    },
                                ),
                                mix_price: mix_prices
                                    .get(&candidate.offering_id)
                                    .and_then(Option::as_ref)
                                    .cloned(),
                                is_free: prices
                                    .get(&candidate.offering_id)
                                    .and_then(Option::as_ref)
                                    .and_then(catalog::PriceRow::free_class),
                                signal,
                                reasoning: reasoning_by_offering.remove(&candidate.offering_id),
                                context_length: candidate.context_length,
                                route_removed: candidate.route_removed,
                            }
                        })
                        .collect();
                    let outcome = combos::resolve_pool(
                        items,
                        &combos::PoolConstraints::of(combo),
                        &combo.weights,
                        Some(combos::PoolOrdering::of(combo)),
                    );
                    for scored in &outcome.ordered {
                        weighted_scores
                            .insert(scored.item.offering_id.clone(), scored.score.clone());
                        weighted_explanations
                            .insert(scored.item.offering_id.clone(), scored.explanation.clone());
                    }
                    for excluded in &outcome.excluded {
                        pool_exclusions.insert(excluded.offering_id.clone(), excluded.clone());
                    }
                    let mut by_id: HashMap<String, Candidate> = candidates
                        .into_iter()
                        .map(|candidate| (candidate.offering_id.clone(), candidate))
                        .collect();
                    let mut reordered = Vec::with_capacity(by_id.len());
                    for scored in &outcome.ordered {
                        if let Some(candidate) = by_id.remove(&scored.item.offering_id) {
                            reordered.push(candidate);
                        }
                    }
                    for excluded in &outcome.excluded {
                        if let Some(candidate) = by_id.remove(&excluded.offering_id) {
                            reordered.push(candidate);
                        }
                    }
                    reordered.extend(by_id.into_values());
                    candidates = reordered;
                } else {
                    let signals: Vec<routing::CandidateSignal> = candidates
                        .iter()
                        .map(|candidate| {
                            let max_tokens = crate::upstream::clamp_max_tokens(
                                parsed.max_tokens,
                                candidate.max_output_tokens,
                            );
                            signal_for(
                                state,
                                candidate,
                                prices.get(&candidate.offering_id).and_then(Option::as_ref),
                                mix_prices
                                    .get(&candidate.offering_id)
                                    .and_then(Option::as_ref),
                                quality.get(&candidate.model_id).copied(),
                                member_weights
                                    .get(candidate.offering_id.as_str())
                                    .copied()
                                    .unwrap_or(1.0),
                                requested_tokens(input_chars, max_tokens),
                                needs_image,
                                context_fits(candidate, input_chars, max_tokens),
                            )
                        })
                        .collect();
                    let outcome = routing::weighted_order(signals, &combo.weights);
                    for scored in &outcome.ordered {
                        weighted_scores.insert(scored.id.clone(), scored.score.clone());
                        weighted_explanations.insert(scored.id.clone(), scored.explanation.clone());
                    }
                    for (id, reason) in &outcome.excluded {
                        weighted_exclusions.insert(id.clone(), *reason);
                    }
                    // Rebuild the candidate order: scored candidates first
                    // (best first), then the excluded ones in their original
                    // order — their records explain why they are out.
                    let mut by_id: HashMap<String, Candidate> = candidates
                        .into_iter()
                        .map(|candidate| (candidate.offering_id.clone(), candidate))
                        .collect();
                    let mut reordered = Vec::with_capacity(by_id.len());
                    for scored in &outcome.ordered {
                        if let Some(candidate) = by_id.remove(&scored.id) {
                            reordered.push(candidate);
                        }
                    }
                    for (id, _) in &outcome.excluded {
                        if let Some(candidate) = by_id.remove(id) {
                            reordered.push(candidate);
                        }
                    }
                    reordered.extend(by_id.into_values());
                    candidates = reordered;
                }
            }
        }
    } else {
        // Plain models keep the fixed M3 order (creation order, id
        // tiebreak), cooled credentials demoted last.
        demote_cooled(&mut candidates);
    }

    // D35 session stickiness: a valid pin is put first when its offering is
    // still eligible; otherwise the resolved pool already re-ordered the
    // candidates and the first ready one becomes the new pin. The write
    // happens after the attempt list is built (a request that dispatches no
    // upstream call must not move the pin).
    let mut sticky_key: Option<String> = None;
    let mut sticky_pinned: Option<String> = None;
    let mut sticky_age: Option<i64> = None;
    let mut sticky_write: Option<String> = None;
    let mut sticky_ttl = 0i64;
    if let Some(combo) = &combo {
        decision.sticky.enabled = combo.stickiness_enabled;
        decision.sticky.key_source = combo
            .stickiness_enabled
            .then(|| combo.stickiness_key_source.as_str());
        if combo.stickiness_enabled {
            sticky_ttl = combo.stickiness_ttl_seconds;
            sticky_key = sticky_session_key(combo, meta, &parsed.messages);
            if let Some(key) = &sticky_key {
                let mut pin = match combos::load_pin_any(&state.pool, &combo.id, key).await {
                    Ok(pin) => pin,
                    Err(e) => {
                        tracing::error!(error = %e, "loading the sticky pin failed");
                        None
                    }
                };
                if let Some(existing) = &pin
                    && existing.expires_at <= now
                {
                    decision.sticky.replaced_why = Some("expired".to_string());
                    pin = None;
                }
                if let Some(existing) = pin {
                    let pinned_index = candidates
                        .iter()
                        .position(|candidate| candidate.offering_id == existing.offering_id);
                    let excluded = sticky_excluded(
                        &existing.offering_id,
                        &pool_exclusions,
                        &weighted_exclusions,
                    );
                    let ready = pinned_index
                        .is_some_and(|index| candidate_ready(state, &candidates[index], &parsed));
                    if let (None, true) = (&excluded, ready) {
                        // D71: keep the pin while it is within the combo's
                        // price tolerance of the cheapest ready candidate *of
                        // the same model* (the pinned model's own providers);
                        // a cheaper provider of a different model cannot move
                        // a `sort = quality` pool off its chosen model.
                        let pinned_model_id = pinned_index
                            .and_then(|index| candidates.get(index))
                            .map(|candidate| candidate.model_id.clone())
                            .unwrap_or_default();
                        if pin_exceeds_tolerance(
                            &existing.offering_id,
                            &pinned_model_id,
                            combo.sticky_price_tolerance_pct,
                            &candidates,
                            &mix_prices,
                            &pool_exclusions,
                            &weighted_exclusions,
                            state,
                            &parsed,
                        ) {
                            decision.sticky.replaced_why = Some("price_moved".to_string());
                        } else {
                            if let Some(index) = pinned_index {
                                let candidate = candidates.remove(index);
                                candidates.insert(0, candidate);
                            }
                            sticky_age = combos::age_seconds(&existing.chosen_at, &now);
                            sticky_pinned = Some(existing.offering_id);
                        }
                    } else {
                        decision.sticky.replaced_why = Some(match excluded {
                            Some(reason) => reason,
                            None => "not_eligible".to_string(),
                        });
                    }
                }
                if sticky_pinned.is_none()
                    && let Some(candidate) = candidates
                        .iter()
                        .find(|candidate| candidate_ready(state, candidate, &parsed))
                {
                    sticky_write = Some(candidate.offering_id.clone());
                    sticky_pinned = Some(candidate.offering_id.clone());
                    sticky_age = Some(0);
                }
            }
        }
    }
    decision.sticky.pinned = sticky_pinned.clone();
    decision.sticky.age_s = sticky_age;

    let mut attempts: Vec<Attempt> = Vec::new();
    let mut first_output_estimate: Option<Option<i64>> = None;
    let mut context_rejected = false;
    for candidate in candidates {
        let price_row = prices.remove(&candidate.offering_id).flatten();
        let candidate_mix = mix_prices.remove(&candidate.offering_id).flatten();
        let price_basis = match (&candidate_mix, scoring_price(price_row.as_ref())) {
            (Some(_), _) => "mix",
            (None, Some(_)) => "component_sum",
            (None, None) => "unpriced",
        };
        let price = price_row.as_ref().map(|row| {
            json!({
                "input_per_m": row.input_per_m,
                "output_per_m": row.output_per_m,
                "cache_read_per_m": row.cache_read_per_m,
                "cache_write_per_m": row.cache_write_per_m,
                "reasoning_per_m": row.reasoning_per_m,
                "request_fee": row.request_fee,
                "currency": row.currency,
            })
        });
        let explanation = weighted_explanations
            .remove(&candidate.offering_id)
            .map(|text| {
                match price_note(candidate_mix.as_ref(), price_row.as_ref(), &mix_profile) {
                    Some(note) => format!("{text}; {note}"),
                    None => text,
                }
            });
        decision.candidates.push(CandidateRecord {
            id: candidate.offering_id.clone(),
            provider_id: candidate.provider_id.clone(),
            provider: candidate.provider_label(),
            provider_name: candidate.provider_name.clone(),
            route: (!candidate.route.is_empty()).then(|| candidate.route.clone()),
            model_id: candidate.model_id.clone(),
            model: candidate.canonical_name.clone(),
            upstream_model_id: candidate.upstream_model_id.clone(),
            price,
            credential_id: candidate.credential.as_ref().map(|c| c.id.clone()),
            credential_name: candidate.credential.as_ref().map(|c| c.label.clone()),
            outcome: "not_tried",
            error_class: None,
            status: None,
            mix_price: candidate_mix,
            price_basis,
            score: weighted_scores.remove(&candidate.offering_id),
            explanation,
            credential_attempts: Vec::new(),
        });
        let decision_idx = decision.candidates.len() - 1;

        // A catalog pool already filtered this candidate out; record its
        // constraint/filter reason.
        if let Some(excluded) = pool_exclusions.remove(&candidate.offering_id) {
            decision.candidates[decision_idx].outcome = excluded.reason.as_str();
            decision.candidates[decision_idx].explanation = Some(excluded.detail);
            if excluded.reason == combos::PoolReason::ContextExceeded {
                context_rejected = true;
            }
            continue;
        }
        // The weighted strategy already filtered this candidate out; record
        // the router's reason instead of re-deriving it.
        if let Some(reason) = weighted_exclusions.remove(&candidate.offering_id) {
            decision.candidates[decision_idx].outcome = reason.outcome();
            decision.candidates[decision_idx].explanation = Some(reason.explain());
            if reason == routing::Exclusion::ContextExceeded {
                context_rejected = true;
            }
            continue;
        }
        if candidate.credential.is_none() {
            decision.candidates[decision_idx].outcome = "skipped_no_credential";
            continue;
        }
        // `max_tokens` clamped to this offering's output limit; the estimated
        // input must fit the context minus that reservation, or this offering
        // is out before any upstream call.
        let max_tokens =
            crate::upstream::clamp_max_tokens(parsed.max_tokens, candidate.max_output_tokens);
        if !context_fits(&candidate, input_chars, max_tokens) {
            decision.candidates[decision_idx].outcome = "skipped_context";
            context_rejected = true;
            continue;
        }
        // M5 circuit breaker: an open (credential, offering) pair is
        // excluded for its cooldown window, with the reason recorded.
        if let Some(credential) = &candidate.credential
            && state
                .breaker
                .is_open(&credential.id, &candidate.offering_id, Instant::now())
        {
            decision.candidates[decision_idx].outcome = "skipped_breaker_open";
            decision.candidates[decision_idx].explanation = Some(format!(
                "{} (credential {}; {} consecutive failures)",
                routing::Exclusion::BreakerOpen.explain(),
                credential.id,
                // The failure streak, not `trips()` (times opened) — review
                // M2: the honesty surface printed the wrong number.
                state
                    .breaker
                    .consecutive(&credential.id, &candidate.offering_id),
            ));
            continue;
        }
        // D66: a combo may set the effort a client that names none gets, so
        // its `required_efforts` filter describes what is actually sent.
        let mut extra = parsed.extra.clone();
        if let Some(effort) = combo
            .as_ref()
            .and_then(|combo| combo.default_effort.as_deref())
            && !extra.contains_key("reasoning_effort")
            && !extra.contains_key("reasoning")
        {
            extra.insert(
                "reasoning_effort".to_string(),
                serde_json::Value::String(effort.to_string()),
            );
        }
        // D71: an offering's routing fragment pins the upstream provider (for
        // OpenRouter, `provider.order`). Invalid JSON is ignored, never fatal.
        let routing = candidate
            .routing_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
        let body = crate::upstream::build_body(
            &extra,
            &parsed.messages,
            &candidate.upstream_model_id,
            parsed.stream,
            max_tokens,
            routing.as_ref(),
        );
        if attempts.is_empty() {
            // The output estimate (M4's `max_tokens` term; see
            // `estimate_tokens`) comes from the first attempt's clamped
            // output budget; the USD estimate is priced later on the first
            // *priced* candidate (review m4).
            first_output_estimate = Some(max_tokens);
        }
        attempts.push(Attempt {
            decision_idx,
            candidate,
            body,
            price: price_row,
            credential_cursor: 0,
        });
    }

    // Persist the new pin only when this request will actually dispatch: a
    // request refused before dispatch must not move the session's pin.
    let mut sticky_run: Option<StickyRun> = None;
    if !attempts.is_empty()
        && let (Some(combo), Some(key)) = (&combo, &sticky_key)
    {
        if let Some(offering_id) = &sticky_write {
            match combos::upsert_pin(&state.pool, &combo.id, key, offering_id, sticky_ttl, &now)
                .await
            {
                Ok(_) => {}
                Err(e) => tracing::error!(error = %e, "writing the sticky pin failed"),
            }
        }
        sticky_run = Some(StickyRun {
            combo_id: combo.id.clone(),
            session_key: key.clone(),
            pinned: sticky_pinned.clone(),
            ttl_seconds: sticky_ttl,
        });
    }

    // The round-robin cursor advances once per request that actually
    // dispatches upstream (review nit): the refusals above consumed no
    // upstream call, so they must not consume the rotation either.
    if !attempts.is_empty()
        && let Some(combo) = &combo
        && combo.strategy == Strategy::RoundRobin
    {
        match combos::advance_cursor(&state.pool, &combo.id).await {
            Ok(next) => decision.routing.rr_cursor = Some(next),
            Err(e) => {
                tracing::error!(error = %e, "advancing the round-robin cursor failed");
                return Err(ChatFailure::internal());
            }
        }
    }

    if attempts.is_empty() {
        let failure = match context_rejected {
            true => ChatFailure::new(
                StatusCode::BAD_REQUEST,
                "context_length_exceeded",
                "estimated input plus max_tokens exceeds the model's context window",
            ),
            false => ChatFailure::new(
                StatusCode::NOT_FOUND,
                "model_not_found",
                missing_model_message(&requested_model, &parsed.model, alias_target.as_deref()),
            ),
        };
        decision.reason = decision_reason_with_mix(&decision);
        settle(
            state,
            &Settlement::rejected_with_decision(
                meta,
                started,
                bytes_in,
                &failure,
                decision,
                &requested_model,
            ),
        )
        .await;
        return Err(failure);
    }

    // The hard money stop (M4, decisions D7/D9): the reservation opens in
    // one write-first transaction *before* anything is forwarded. Only after
    // the budget/cap checks pass is the key's TPM bucket charged (review m6):
    // a `402`/`429`-refused request must not burn rate-limit quota, and a
    // later TPM refusal releases the reservation through its rejection
    // settlement. Either refusal settles its ledger rows like any rejection.
    let first = &attempts[0].candidate;
    let (estimated_input, estimated_output) = estimate_tokens(
        input_chars,
        first_output_estimate.flatten(),
        first.max_output_tokens,
    );
    // The reservation's USD estimate is priced on the first *priced*
    // candidate (review m4) — an unpriced first candidate must not reserve
    // 0 USD against a priced fallback. Documented residual (see `money`):
    // with no priced candidate at all the reservation holds 0 USD and the
    // request is metered by token caps only, and the output estimate is
    // capped at 4096 tokens when the request sets no `max_tokens`, so an
    // overshooting output can exceed the reserved USD — settlement books the
    // true actual either way.
    let estimate_usage = Usage {
        input_tokens: Some(estimated_input),
        output_tokens: Some(estimated_output),
        ..Usage::default()
    };
    let estimated_usd = attempts
        .iter()
        .find_map(|attempt| {
            money::compute_cost(attempt.price.as_ref(), Some(&estimate_usage)).cost_usd
        })
        .unwrap_or(0.0);
    let reservation = crate::quota::ReservationRequest {
        request_id: &meta.request_id,
        budget_owner: &meta.subject_id,
        model: &first.model_id,
        offering: &first.offering_id,
        api_key: meta.api_key_id.as_deref(),
        estimated_tokens: estimated_input.saturating_add(estimated_output),
        estimated_usd,
        started_at: chrono::DateTime::parse_from_rfc3339(&meta.started_at)
            .map(|value| value.to_utc())
            .unwrap_or_else(|_| chrono::Utc::now()),
    };
    if let Err(denied) = state.quota.reserve(&reservation).await {
        let failure = match denied {
            crate::quota::QuotaDenial::BudgetExhausted { period } => ChatFailure::new(
                StatusCode::PAYMENT_REQUIRED,
                "budget_exceeded",
                format!("the {period} spend limit is exhausted"),
            ),
            crate::quota::QuotaDenial::TokenCapExhausted { period, model } => ChatFailure::new(
                StatusCode::TOO_MANY_REQUESTS,
                "token_cap_exceeded",
                format!("the {period} token limit for model {model} is exhausted"),
            ),
            crate::quota::QuotaDenial::Refused {
                code,
                message,
                status,
                retry_after,
            } => ChatFailure {
                status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                code,
                message,
                retry_after,
                detail: None,
            },
            crate::quota::QuotaDenial::Unavailable => {
                tracing::error!("opening the reservation failed");
                ChatFailure::internal()
            }
        };
        settle(
            state,
            &Settlement::rejected_with_decision(
                meta,
                started,
                bytes_in,
                &failure,
                decision,
                &requested_model,
            ),
        )
        .await;
        return Err(failure);
    }
    // The TPM bucket is charged with the same estimate the reservation
    // booked (review m6: after the budget/cap checks). A refusal answers
    // `429` and its settlement releases the reservation above.
    if let Some(throttle) = ctx.throttle
        && let Err(wait) = throttle.charge_tokens(estimated_input.saturating_add(estimated_output))
    {
        let failure = ChatFailure {
            status: StatusCode::TOO_MANY_REQUESTS,
            code: "rate_limited",
            message: "the API key's token rate limit is exhausted".to_string(),
            retry_after: Some(wait.as_secs().max(1)),
            detail: None,
        };
        settle(
            state,
            &Settlement::rejected_with_decision(
                meta,
                started,
                bytes_in,
                &failure,
                decision,
                &requested_model,
            ),
        )
        .await;
        return Err(failure);
    }

    let (tx, mut rx) = mpsc::channel::<Result<Bytes, ChatFailure>>(8);
    let (cancel_tx, cancel_rx) = oneshot::channel();
    let (usage_tx, usage_rx) = oneshot::channel::<SettledUsage>();
    let guard = CancelOnDrop(Some(cancel_tx));
    let total = tokio::time::Instant::now() + state.config.timeout_total;
    // The resolved price rows travel to settlement: the chosen offering's
    // row is reused when it is still the same offering, so settlement never
    // re-reads it. An offering missing from the map (or a failover to one
    // outside the resolution set) falls back to a database read.
    let prices = attempts
        .iter()
        .map(|attempt| (attempt.candidate.offering_id.clone(), attempt.price.clone()))
        .collect();
    let initial = &attempts[0].candidate;
    let initial_cred = initial.credential.as_ref();
    let in_flight_guard = state.live_logs.begin_in_flight(
        in_flight_log_entry(meta, &requested_model, bytes_in, initial, initial_cred),
        Some(decision.to_json().to_string()),
    );
    let plan = Plan {
        parsed_stream: parsed.stream,
        attempts,
        decision,
        requested_model,
        bytes_in,
        input_chars,
        has_request_body: bytes_in > 0,
        requested_effort: parsed
            .extra
            .get("reasoning_effort")
            .and_then(serde_json::Value::as_str)
            .map(str::to_ascii_lowercase)
            .or_else(|| {
                combo
                    .as_ref()
                    .and_then(|combo| combo.default_effort.clone())
            }),
        sticky: sticky_run,
        prices,
    };
    let runner_state = state.clone();
    let runner_meta = meta.clone();
    tokio::spawn(async move {
        runner(
            runner_state,
            runner_meta,
            plan,
            in_flight_guard,
            tx,
            usage_tx,
            cancel_rx,
            started,
            total,
        )
        .await;
    });

    if !parsed.stream {
        // Buffered mode: nothing reaches the client before the full body is
        // in, so any attempt failure can still fail over inside the runner.
        let mut acc = Vec::new();
        while let Some(item) = rx.recv().await {
            match item {
                Ok(bytes) => acc.extend_from_slice(&bytes),
                Err(failure) => return Err(failure),
            }
        }
        drop(guard);
        return Ok(ChatOutcome::Json(Bytes::from(acc)));
    }

    // Streaming: the first item decides between an error response and the
    // committed SSE stream.
    match rx.recv().await {
        Some(Ok(first)) => {
            let rid = meta.request_id.clone();
            let rest = ReceiverStream::new(rx).map(move |item| match item {
                Ok(bytes) => Ok::<Bytes, std::convert::Infallible>(bytes),
                Err(failure) => Ok(in_band_error_bytes(&failure, &rid)),
            });
            let chained = stream::once(std::future::ready(Ok::<Bytes, std::convert::Infallible>(
                first,
            )))
            .chain(rest);
            // The guard rides inside the stream state: dropping the response
            // body drops it, which signals the runner to abort upstream.
            let body_stream = chained.map(move |item| {
                let _keep_alive = &guard;
                item
            });
            Ok(ChatOutcome::Sse {
                body: Body::from_stream(body_stream),
                usage: UsageHandle::new(usage_rx),
            })
        }
        Some(Err(failure)) => Err(failure),
        None => {
            tracing::error!(request_id = %meta.request_id, "runner ended without a result");
            Err(ChatFailure::internal())
        }
    }
}

/// Records rejection rows for failures that happen before the pipeline owns
/// the request (the handler's body-size limit).
pub async fn record_rejection(
    state: &Engine,
    ctx: &CallContext<'_>,
    bytes_in: u64,
    failure: &ChatFailure,
) {
    let meta = RequestMeta::from_context(ctx);
    settle(
        state,
        &Settlement::rejected(&meta, Instant::now(), bytes_in, failure),
    )
    .await;
}

// ---------------------------------------------------------------------------
// The runner task
// ---------------------------------------------------------------------------

/// The pin this request resolved, so a failover that serves from another
/// offering moves the session's pin there (D35).
struct StickyRun {
    combo_id: String,
    session_key: String,
    pinned: Option<String>,
    ttl_seconds: i64,
}

struct Plan {
    parsed_stream: bool,
    attempts: Vec<Attempt>,
    decision: Decision,
    requested_model: String,
    bytes_in: u64,
    /// Message-text characters, the input estimator's base (review M1).
    input_chars: usize,
    has_request_body: bool,
    /// The effort the request carried (client-sent, or the combo's default
    /// injected into the body), for capability observation (D67).
    requested_effort: Option<String>,
    sticky: Option<StickyRun>,
    /// Price rows resolved before dispatch, by offering id.
    prices: HashMap<String, Option<catalog::PriceRow>>,
}

/// How a run ended, before settlement.
enum RunEnd {
    /// The response body was produced (complete JSON, or a stream that is
    /// still being consumed).
    Delivered(RunResult),
    /// No response body was produced (or the stream failed mid-flight).
    Failed {
        result: RunResult,
        failure: ChatFailure,
    },
    /// The client hung up before completion.
    Disconnected(RunResult),
}

struct RunResult {
    decision: Decision,
    offering_id: Option<String>,
    model_id: Option<String>,
    usage: Option<Usage>,
    /// Content characters produced (never scaffolding), for estimation.
    output_chars: usize,
    bytes_out: u64,
    ttft_ms: Option<i64>,
    /// An upstream call was actually opened (`open()` returned a stream);
    /// only then may tokens be estimated (review M3).
    sent: bool,
}

/// A [`RunResult`] for the attempt currently owning the chosen slot.
#[allow(clippy::too_many_arguments)]
fn chosen_result(
    decision: &mut Decision,
    offering_id: &str,
    model_id: &str,
    usage: Option<Usage>,
    output_chars: usize,
    bytes_out: u64,
    ttft_ms: Option<i64>,
    sent: bool,
) -> RunResult {
    RunResult {
        decision: std::mem::take(decision),
        offering_id: Some(offering_id.to_string()),
        model_id: Some(model_id.to_string()),
        usage,
        output_chars,
        bytes_out,
        ttft_ms,
        sent,
    }
}

/// A [`RunResult`] attributed to the last candidate tried (failure paths).
#[allow(clippy::too_many_arguments)]
fn last_result(
    decision: &mut Decision,
    last: &Option<(String, String)>,
    usage: Option<Usage>,
    output_chars: usize,
    bytes_out: u64,
    ttft_ms: Option<i64>,
    sent: bool,
) -> RunResult {
    RunResult {
        decision: std::mem::take(decision),
        offering_id: last.as_ref().map(|(id, _)| id.clone()),
        model_id: last.as_ref().map(|(_, id)| id.clone()),
        usage,
        output_chars,
        bytes_out,
        ttft_ms,
        sent,
    }
}

/// One offering ready for a combo's pool resolution: the routing signal plus
/// the resolved quality and mix price the constraints are checked against.
///
/// Shared by the preview endpoint and `GET /v1/models`, so the combo a client
/// is told about is the combo the router would actually pick from.
pub(crate) async fn pool_items(
    state: &Engine,
    combo: &combos::Combo,
    candidates: &[crate::chat::Candidate],
    mix_profile: &mix::MixProfile,
) -> Vec<combos::PoolItem> {
    let mut model_ids: Vec<String> = candidates
        .iter()
        .map(|candidate| candidate.model_id.clone())
        .collect();
    model_ids.sort();
    model_ids.dedup();
    let quality = match benchmarks::quality_for_models(&state.pool, &model_ids).await {
        Ok(quality) => quality,
        Err(e) => {
            tracing::error!(error = %e, "loading model quality failed");
            HashMap::new()
        }
    };
    let member_weights: HashMap<&str, f64> = combo
        .members
        .iter()
        .map(|member| (member.offering_id.as_str(), member.weight))
        .collect();

    let offering_ids: Vec<String> = candidates
        .iter()
        .map(|candidate| candidate.offering_id.clone())
        .collect();
    // D67: capability facts belong to the offering, not the model row.
    let mut reasoning_by_offering =
        catalog::capabilities::reasoning_for_offerings(&state.pool, &offering_ids)
            .await
            .unwrap_or_default();

    let mut items = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let price = catalog::get_price(&state.pool, &candidate.offering_id)
            .await
            .ok()
            .flatten();
        let mix_price = price
            .as_ref()
            .and_then(|price| mix::mix_price(price, mix_profile));
        let quality_score =
            quality
                .get(&candidate.model_id)
                .copied()
                .unwrap_or(routing::QualityScore {
                    score: 0.5,
                    source: routing::QualitySource::ModelDefault,
                    imputed: true,
                });
        let mut signal = signal_for(
            state,
            candidate,
            price.as_ref(),
            mix_price.as_ref(),
            Some(quality_score),
            member_weights
                .get(candidate.offering_id.as_str())
                .copied()
                .unwrap_or(1.0),
            0.0,
            false,
            true,
        );
        signal.enabled = candidate.enabled;
        items.push(combos::PoolItem {
            offering_id: candidate.offering_id.clone(),
            model: candidate.canonical_name.clone(),
            provider: candidate.provider_label(),
            quality: quality_score,
            mix_price,
            is_free: price.as_ref().and_then(catalog::PriceRow::free_class),
            signal,
            reasoning: reasoning_by_offering.remove(&candidate.offering_id),
            context_length: candidate.context_length,
            route_removed: candidate.route_removed,
        });
    }
    items
}

#[allow(clippy::too_many_arguments)]
async fn runner(
    state: Engine,
    meta: RequestMeta,
    plan: Plan,
    in_flight_guard: reports::InFlightGuard,
    tx: mpsc::Sender<Result<Bytes, ChatFailure>>,
    usage_tx: oneshot::Sender<SettledUsage>,
    cancel: oneshot::Receiver<()>,
    started: Instant,
    total: tokio::time::Instant,
) {
    let Plan {
        parsed_stream,
        attempts,
        decision,
        requested_model,
        bytes_in,
        input_chars,
        has_request_body,
        requested_effort,
        sticky,
        prices,
    } = plan;
    let mut decision = decision;
    let end = match parsed_stream {
        true => run_streaming(&state, attempts, &mut decision, &tx, cancel, total).await,
        false => run_buffered(&state, attempts, &mut decision, &tx, cancel, total).await,
    };

    // Settlement runs before the terminal item is sent, so the rows exist
    // when the failure reaches the client.
    let (result, failure, status, error_class, error_detail) = match end {
        RunEnd::Delivered(result) => (result, None, 200i64, None, None),
        RunEnd::Failed { result, failure } => {
            // A stream that failed after its first byte was already committed
            // as 200; only failures before it can still change the status.
            let status = match result.bytes_out > 0 {
                true => 200i64,
                false => failure.status.as_u16() as i64,
            };
            let code: &'static str = failure.code;
            let detail = failure.detail.clone();
            (result, Some(failure), status, Some(code), detail)
        }
        RunEnd::Disconnected(result) => (
            result,
            None,
            CLIENT_DISCONNECTED_STATUS,
            Some("client_disconnected"),
            None,
        ),
    };
    let mut decision = result.decision;
    // D35: a failed pinned attempt that failed over moves the pin to the
    // offering that actually served the request. Failures before any
    // offering served leave the pin untouched.
    if let Some(sticky) = &sticky
        && decision.chosen_offering_id.is_some()
        && let Some(served) = &result.offering_id
        && sticky.pinned.as_deref() != Some(served.as_str())
    {
        let now = crate::catalog::now_ts();
        match combos::upsert_pin(
            &state.pool,
            &sticky.combo_id,
            &sticky.session_key,
            served,
            sticky.ttl_seconds,
            &now,
        )
        .await
        {
            Ok(_) => {
                decision.sticky.pinned = Some(served.clone());
                decision.sticky.age_s = Some(0);
            }
            Err(e) => tracing::error!(error = %e, "moving the sticky pin failed"),
        }
    }
    decision.reason = decision_reason_with_mix(&decision);
    let (settled_entry, settled_usage) = settle(
        &state,
        &Settlement {
            meta,
            requested_model: Some(requested_model),
            decision,
            offering_id: result.offering_id,
            model_id: result.model_id,
            usage: result.usage,
            output_chars: result.output_chars,
            sent: result.sent,
            status,
            error_class,
            error_detail,
            started,
            ttft_ms: result.ttft_ms,
            bytes_out: result.bytes_out,
            bytes_in,
            input_chars,
            requested_effort,
            has_request_body,
            prices,
        },
    )
    .await;
    // Hand the settled row to the in-process caller before the terminal item
    // closes the body: awaiting the handle after the stream ends is then
    // guaranteed to observe the row that a request-id lookup reads.
    let _ = usage_tx.send(settled_usage);
    in_flight_guard.complete(settled_entry);

    // A failure becomes the terminal channel item (an error response for
    // buffered calls, an in-band error event for streams). The send is raced
    // against the total deadline: a stalled reader must not pin the runner —
    // the rows are settled above either way (review m1).
    if let Some(failure) = failure {
        let _ = tokio::time::timeout_at(total, tx.send(Err(failure))).await;
    }
}

/// The outcome of one attempt: the open stream (first chunk read), or a
/// failure to classify before anything reached the client.
enum AttemptStart {
    Started {
        stream: UpstreamStream,
        first: Bytes,
        ttft_ms: i64,
        /// Redacts provider text taken from this stream (D49).
        redactor: Arc<crate::upstream::detail::Redactor>,
    },
    Failed(UpstreamError),
    Canceled,
}

/// Opens the call and reads the first body chunk under the first-byte budget.
/// Cancellation is honoured at every await so a disconnect aborts the
/// upstream within milliseconds.
async fn start_attempt(
    state: &Engine,
    attempt: &Attempt,
    cancel: &mut oneshot::Receiver<()>,
    total: tokio::time::Instant,
) -> AttemptStart {
    let Some(credential) = &attempt.candidate.credential else {
        // Filtered out before the attempt list was built.
        return AttemptStart::Failed(UpstreamError::Credential("no credential".to_string()));
    };
    let call = match UpstreamCall::build(
        &state.secrets,
        &crate::upstream::UpstreamTarget {
            base_url: &attempt.candidate.base_url,
            credential_id: &credential.id,
            secret_cipher: &credential.secret_cipher,
            credential_headers_json: credential.headers_json.as_deref(),
            offering_id: &attempt.candidate.offering_id,
            offering_headers_json: attempt.candidate.offering_headers_json.as_deref(),
            provider_headers: attempt
                .candidate
                .reported_cost
                .as_deref()
                .map(|mapping| &mapping.request_headers),
        },
        attempt.body.clone(),
    ) {
        Ok(call) => call,
        Err(e) => return AttemptStart::Failed(e),
    };

    let budget = Budget {
        first_byte: tokio::time::Instant::now() + state.config.timeout_first_byte,
        idle: state.config.timeout_idle,
        total,
    };
    let attempt_started = Instant::now();
    let opened = match or_cancel(cancel, state.upstream.open(&call, budget)).await {
        Wait::Canceled => return AttemptStart::Canceled,
        Wait::Done(opened) => opened,
    };
    let mut stream = match opened {
        Ok(stream) => stream,
        Err(e) => return AttemptStart::Failed(e),
    };
    match or_cancel(cancel, stream.next_chunk()).await {
        Wait::Canceled => AttemptStart::Canceled,
        Wait::Done(Ok(Some(first))) => AttemptStart::Started {
            redactor: stream.redactor(),
            stream,
            first,
            ttft_ms: attempt_started.elapsed().as_millis() as i64,
        },
        // A clean but empty body is a stream failure: nothing was sent, so
        // failover is allowed.
        Wait::Done(Ok(None)) => AttemptStart::Failed(UpstreamError::Body("empty body".to_string())),
        Wait::Done(Err(e)) => AttemptStart::Failed(e),
    }
}

/// Streaming attempt loop: failover only before the first chunk is forwarded.
async fn run_streaming(
    state: &Engine,
    attempts: Vec<Attempt>,
    decision: &mut Decision,
    tx: &mpsc::Sender<Result<Bytes, ChatFailure>>,
    mut cancel: oneshot::Receiver<()>,
    total: tokio::time::Instant,
) -> RunEnd {
    let mut last_failure: Option<ChatFailure> = None;
    let mut last: Option<(String, String)> = None;
    let mut rate_budget = 1i32;
    let mut sent = false;
    let combo_member = decision.routing.combo.is_some();

    'candidates: for mut attempt in attempts {
        let decision_idx = attempt.decision_idx;
        // One offering may have several credentials. A credential-attributable
        // failure (401/403, 402, 429) advances to the next eligible credential
        // of the same offering before the request moves to another offering;
        // the failed credential is never retried in this request.
        let (mut stream, first, ttft_ms, attempt_started, redactor) = 'credentials: loop {
            let candidate = &attempt.candidate;
            let attempt_started = Instant::now();
            last = Some((candidate.offering_id.clone(), candidate.model_id.clone()));
            match start_attempt(state, &attempt, &mut cancel, total).await {
                AttemptStart::Started {
                    stream,
                    first,
                    ttft_ms,
                    redactor,
                } => {
                    sent = true;
                    if let Some(credential) = candidate.credential.as_ref() {
                        decision.candidates[decision_idx].credential_id =
                            Some(credential.id.clone());
                        decision.candidates[decision_idx].credential_name =
                            Some(credential.label.clone());
                        record_credential_attempt(
                            decision,
                            decision_idx,
                            &credential.id,
                            "chosen",
                            None,
                            None,
                        );
                    }
                    break 'credentials (stream, first, ttft_ms, attempt_started, redactor);
                }
                AttemptStart::Canceled => {
                    return RunEnd::Disconnected(last_result(
                        decision, &last, None, 0, 0, None, sent,
                    ));
                }
                AttemptStart::Failed(e) => {
                    let Some(credential) = candidate.credential.as_ref() else {
                        let failure = ChatFailure::internal();
                        return RunEnd::Failed {
                            result: last_result(decision, &last, None, 0, 0, None, sent),
                            failure,
                        };
                    };
                    let class = e.classify();
                    let status = upstream_status(&e);
                    let error_detail = e.error_detail();
                    if let Some(cooldown) = class.cooldown {
                        record_cooldown(&state.pool, &credential.id, cooldown).await;
                    }
                    let credential_id = credential.id.clone();
                    decision.candidates[decision_idx].credential_id = Some(credential_id.clone());
                    decision.candidates[decision_idx].credential_name =
                        Some(credential.label.clone());
                    record_failure(decision, decision_idx, &class, status);
                    record_credential_attempt(
                        decision,
                        decision_idx,
                        &credential_id,
                        "failed",
                        Some(&class),
                        status,
                    );
                    record_breaker_failure(state, candidate, &class, error_detail.as_ref()).await;
                    push_attempt_sample(
                        &mut decision.samples,
                        candidate,
                        attempt_started,
                        Some(class.code),
                        None,
                        None,
                        status,
                        error_detail.as_ref(),
                    );
                    if credential_attributable(&class) {
                        let cursor = attempt.credential_cursor;
                        if let Some((next_index, next)) =
                            next_credential(state, &attempt.candidate, cursor)
                        {
                            let rate_ok = class.code != "upstream_rate_limited" || rate_budget > 0;
                            if rate_ok {
                                if class.code == "upstream_rate_limited" {
                                    rate_budget -= 1;
                                }
                                attempt.credential_cursor = next_index;
                                attempt.candidate.credential = Some(next);
                                continue 'credentials;
                            }
                        }
                    }
                    let failure = failure_from_class_with_detail(&class, error_detail.as_ref());
                    if can_fail_over(&class, &failure, &mut rate_budget, combo_member) {
                        last_failure = Some(failure);
                        continue 'candidates;
                    }
                    return RunEnd::Failed {
                        result: last_result(decision, &last, None, 0, 0, None, sent),
                        failure,
                    };
                }
            }
        };
        let candidate = &attempt.candidate;
        let offering_id = candidate.offering_id.clone();
        let model_id = candidate.model_id.clone();

        // The first chunk decides the boundary: inspect before forwarding, so
        // a protocol error on the very first chunk can still fail over.
        let mut inspector = SseInspector::with_mapping(
            candidate
                .reported_cost
                .as_ref()
                .and_then(|mapping| mapping.compiled.as_deref())
                .cloned(),
        );
        let first = Bytes::from(inspector.forward(&first));
        if inspector.overflowed {
            // Line-cap overflow is terminal even here: retrying could just
            // buffer the cap again per candidate (review M2).
            let class = UpstreamError::Body("response line too large".to_string()).classify();
            let detail = ErrorDetail {
                provider_code: None,
                detail: Some("the response line exceeded the size cap".to_string()),
            };
            record_failure(decision, decision_idx, &class, None);
            record_breaker_failure(state, candidate, &class, Some(&detail)).await;
            push_attempt_sample(
                &mut decision.samples,
                candidate,
                attempt_started,
                Some(class.code),
                Some(ttft_ms),
                attempt_output_tokens(None, inspector.output_chars),
                None,
                Some(&detail),
            );
            return RunEnd::Failed {
                result: last_result(decision, &last, None, 0, 0, None, sent),
                failure: failure_from_class_with_detail(&class, Some(&detail)),
            };
        }
        if inspector.protocol_error {
            let class = UpstreamError::Body("malformed SSE".to_string()).classify();
            let detail = inspector
                .provider_error
                .as_ref()
                .map(|error| error.detail(&redactor));
            record_failure(decision, decision_idx, &class, None);
            record_breaker_failure(state, candidate, &class, detail.as_ref()).await;
            push_attempt_sample(
                &mut decision.samples,
                candidate,
                attempt_started,
                Some(class.code),
                Some(ttft_ms),
                attempt_output_tokens(None, inspector.output_chars),
                None,
                detail.as_ref(),
            );
            let failure = failure_from_class_with_detail(&class, detail.as_ref());
            if can_fail_over(&class, &failure, &mut rate_budget, combo_member) {
                last_failure = Some(failure);
                continue;
            }
            return RunEnd::Failed {
                result: last_result(decision, &last, None, 0, 0, None, sent),
                failure,
            };
        }

        decision.candidates[decision_idx].outcome = "chosen";
        decision.candidates[decision_idx].error_class = None;
        decision.candidates[decision_idx].status = None;
        decision.chosen_offering_id = Some(offering_id.clone());

        // Forwarding starts here: from now on no failover is allowed.
        let first_len = first.len() as u64;
        let mut bytes_out = 0u64;
        match send_item(&mut cancel, tx, total, Ok(first)).await {
            Sent::Gone => {
                push_attempt_sample(
                    &mut decision.samples,
                    candidate,
                    attempt_started,
                    Some("client_disconnected"),
                    Some(ttft_ms),
                    attempt_output_tokens(None, inspector.output_chars),
                    None,
                    None,
                );
                return RunEnd::Disconnected(chosen_result(
                    decision,
                    &offering_id,
                    &model_id,
                    None,
                    0,
                    bytes_out,
                    Some(ttft_ms),
                    sent,
                ));
            }
            Sent::TimedOut => {
                let failure = total_timeout_failure();
                push_attempt_sample(
                    &mut decision.samples,
                    candidate,
                    attempt_started,
                    Some("upstream_timeout"),
                    Some(ttft_ms),
                    attempt_output_tokens(None, inspector.output_chars),
                    None,
                    None,
                );
                return RunEnd::Failed {
                    result: chosen_result(
                        decision,
                        &offering_id,
                        &model_id,
                        None,
                        0,
                        bytes_out,
                        Some(ttft_ms),
                        sent,
                    ),
                    failure,
                };
            }
            Sent::Ok => {}
        }
        bytes_out = first_len;

        let end = pump(
            &mut stream,
            &mut inspector,
            tx,
            &mut cancel,
            &mut bytes_out,
            total,
            &redactor,
        )
        .await;
        return match end {
            PumpEnd::Done => {
                record_breaker_success(state, candidate);
                push_attempt_sample(
                    &mut decision.samples,
                    candidate,
                    attempt_started,
                    None,
                    Some(ttft_ms),
                    attempt_output_tokens(inspector.usage.as_ref(), inspector.output_chars),
                    None,
                    None,
                );
                RunEnd::Delivered(chosen_result(
                    decision,
                    &offering_id,
                    &model_id,
                    inspector.usage.clone(),
                    inspector.output_chars,
                    bytes_out,
                    Some(ttft_ms),
                    sent,
                ))
            }
            PumpEnd::Failed {
                class,
                failure,
                detail,
            } => {
                // The chosen record keeps its outcome but records how the
                // stream ended; the response was already committed.
                decision.candidates[decision_idx].error_class = Some(failure.code);
                decision.candidates[decision_idx].status = Some(failure.status.as_u16() as i64);
                record_breaker_failure(state, candidate, &class, detail.as_ref()).await;
                push_attempt_sample(
                    &mut decision.samples,
                    candidate,
                    attempt_started,
                    Some(class.code),
                    Some(ttft_ms),
                    attempt_output_tokens(inspector.usage.as_ref(), inspector.output_chars),
                    None,
                    detail.as_ref(),
                );
                RunEnd::Failed {
                    result: chosen_result(
                        decision,
                        &offering_id,
                        &model_id,
                        inspector.usage.clone(),
                        inspector.output_chars,
                        bytes_out,
                        Some(ttft_ms),
                        sent,
                    ),
                    failure,
                }
            }
            PumpEnd::Disconnected => {
                push_attempt_sample(
                    &mut decision.samples,
                    candidate,
                    attempt_started,
                    Some("client_disconnected"),
                    Some(ttft_ms),
                    attempt_output_tokens(inspector.usage.as_ref(), inspector.output_chars),
                    None,
                    None,
                );
                RunEnd::Disconnected(chosen_result(
                    decision,
                    &offering_id,
                    &model_id,
                    inspector.usage.clone(),
                    inspector.output_chars,
                    bytes_out,
                    Some(ttft_ms),
                    sent,
                ))
            }
        };
    }

    // Every candidate failed before the first byte.
    RunEnd::Failed {
        result: last_result(decision, &last, None, 0, 0, None, sent),
        failure: last_failure.unwrap_or_else(ChatFailure::internal),
    }
}

/// Buffered attempt loop: the whole body is read per attempt and nothing
/// reaches the client before it is complete, so every failure may fail over
/// (subject to the never-retry classes and the 429-once budget).
async fn run_buffered(
    state: &Engine,
    attempts: Vec<Attempt>,
    decision: &mut Decision,
    tx: &mpsc::Sender<Result<Bytes, ChatFailure>>,
    mut cancel: oneshot::Receiver<()>,
    total: tokio::time::Instant,
) -> RunEnd {
    let mut last_failure: Option<ChatFailure> = None;
    let mut last: Option<(String, String)> = None;
    let mut rate_budget = 1i32;
    let mut sent = false;
    let combo_member = decision.routing.combo.is_some();

    'candidates: for mut attempt in attempts {
        let decision_idx = attempt.decision_idx;
        // Same credential rotation as the streaming loop: retry the offering
        // with its next eligible credential before moving on.
        let (mut stream, first, ttft_ms, attempt_started, redactor) = 'credentials: loop {
            let candidate = &attempt.candidate;
            let attempt_started = Instant::now();
            last = Some((candidate.offering_id.clone(), candidate.model_id.clone()));
            match start_attempt(state, &attempt, &mut cancel, total).await {
                AttemptStart::Started {
                    stream,
                    first,
                    ttft_ms,
                    redactor,
                } => {
                    sent = true;
                    if let Some(credential) = candidate.credential.as_ref() {
                        decision.candidates[decision_idx].credential_id =
                            Some(credential.id.clone());
                        decision.candidates[decision_idx].credential_name =
                            Some(credential.label.clone());
                        record_credential_attempt(
                            decision,
                            decision_idx,
                            &credential.id,
                            "chosen",
                            None,
                            None,
                        );
                    }
                    break 'credentials (stream, first, ttft_ms, attempt_started, redactor);
                }
                AttemptStart::Canceled => {
                    return RunEnd::Disconnected(last_result(
                        decision, &last, None, 0, 0, None, sent,
                    ));
                }
                AttemptStart::Failed(e) => {
                    let class = e.classify();
                    let status = upstream_status(&e);
                    let error_detail = e.error_detail();
                    let credential_id = candidate.credential.as_ref().map(|c| c.id.clone());
                    if let Some(credential) = &candidate.credential
                        && let Some(cooldown) = class.cooldown
                    {
                        record_cooldown(&state.pool, &credential.id, cooldown).await;
                    }
                    if let Some(credential_id) = &credential_id {
                        decision.candidates[decision_idx].credential_id =
                            Some(credential_id.clone());
                        decision.candidates[decision_idx].credential_name =
                            candidate.credential.as_ref().map(|c| c.label.clone());
                        record_credential_attempt(
                            decision,
                            decision_idx,
                            credential_id,
                            "failed",
                            Some(&class),
                            status,
                        );
                    }
                    record_failure(decision, decision_idx, &class, status);
                    record_breaker_failure(state, candidate, &class, error_detail.as_ref()).await;
                    push_attempt_sample(
                        &mut decision.samples,
                        candidate,
                        attempt_started,
                        Some(class.code),
                        None,
                        None,
                        status,
                        error_detail.as_ref(),
                    );
                    if credential_attributable(&class) {
                        let cursor = attempt.credential_cursor;
                        if let Some((next_index, next)) =
                            next_credential(state, &attempt.candidate, cursor)
                        {
                            let rate_ok = class.code != "upstream_rate_limited" || rate_budget > 0;
                            if rate_ok {
                                if class.code == "upstream_rate_limited" {
                                    rate_budget -= 1;
                                }
                                attempt.credential_cursor = next_index;
                                attempt.candidate.credential = Some(next);
                                continue 'credentials;
                            }
                        }
                    }
                    let failure = failure_from_class_with_detail(&class, error_detail.as_ref());
                    if can_fail_over(&class, &failure, &mut rate_budget, combo_member) {
                        last_failure = Some(failure);
                        continue 'candidates;
                    }
                    return RunEnd::Failed {
                        result: last_result(decision, &last, None, 0, 0, None, sent),
                        failure,
                    };
                }
            }
        };
        let candidate = &attempt.candidate;
        let offering_id = candidate.offering_id.clone();
        let model_id = candidate.model_id.clone();

        // Read the full body under the idle/total budgets. The client has
        // seen nothing yet, so any failure may fail over — except the cap
        // below, which is terminal (review m5).
        let mut buffer: Vec<u8> = Vec::with_capacity(first.len().min(MAX_BUFFERED_RESPONSE));
        let read_failure = if !push_bounded(&mut buffer, &first) {
            Some(UpstreamError::TooLarge)
        } else {
            loop {
                match or_cancel(&mut cancel, stream.next_chunk()).await {
                    Wait::Canceled => {
                        return RunEnd::Disconnected(last_result(
                            decision, &last, None, 0, 0, None, sent,
                        ));
                    }
                    Wait::Done(Ok(Some(chunk))) => {
                        if !push_bounded(&mut buffer, &chunk) {
                            break Some(UpstreamError::TooLarge);
                        }
                    }
                    Wait::Done(Ok(None)) => break None,
                    Wait::Done(Err(e)) => break Some(e),
                }
            }
        };
        let (usage, output_chars, failure, error_detail) = match read_failure {
            // A cap failure is terminal and the oversized buffer is never
            // parsed (review m5).
            Some(e) => {
                let detail = e.error_detail();
                (None, 0, Some(e), detail)
            }
            None => {
                let (usage, output_chars, provider_error) = sse::inspect_json_body(
                    &buffer,
                    candidate
                        .reported_cost
                        .as_ref()
                        .and_then(|mapping| mapping.compiled.as_deref()),
                );
                let error_detail = provider_error.map(|error| error.detail(&redactor));
                let failure = error_detail
                    .as_ref()
                    .map(|_| UpstreamError::Body("invalid JSON body".to_string()));
                (usage, output_chars, failure, error_detail)
            }
        };
        let Some(e) = failure else {
            record_breaker_success(state, candidate);
            decision.candidates[decision_idx].outcome = "chosen";
            decision.candidates[decision_idx].error_class = None;
            decision.candidates[decision_idx].status = None;
            decision.chosen_offering_id = Some(offering_id.clone());
            let bytes_out = buffer.len() as u64;
            let output_tokens = attempt_output_tokens(usage.as_ref(), output_chars);
            return match send_item(&mut cancel, tx, total, Ok(Bytes::from(buffer))).await {
                Sent::Ok => {
                    push_attempt_sample(
                        &mut decision.samples,
                        candidate,
                        attempt_started,
                        None,
                        Some(ttft_ms),
                        output_tokens,
                        None,
                        None,
                    );
                    RunEnd::Delivered(chosen_result(
                        decision,
                        &offering_id,
                        &model_id,
                        usage,
                        output_chars,
                        bytes_out,
                        Some(ttft_ms),
                        sent,
                    ))
                }
                Sent::Gone => {
                    push_attempt_sample(
                        &mut decision.samples,
                        candidate,
                        attempt_started,
                        Some("client_disconnected"),
                        Some(ttft_ms),
                        output_tokens,
                        None,
                        None,
                    );
                    RunEnd::Disconnected(chosen_result(
                        decision,
                        &offering_id,
                        &model_id,
                        usage,
                        output_chars,
                        bytes_out,
                        Some(ttft_ms),
                        sent,
                    ))
                }
                Sent::TimedOut => {
                    push_attempt_sample(
                        &mut decision.samples,
                        candidate,
                        attempt_started,
                        Some("upstream_timeout"),
                        Some(ttft_ms),
                        output_tokens,
                        None,
                        None,
                    );
                    RunEnd::Failed {
                        result: chosen_result(
                            decision,
                            &offering_id,
                            &model_id,
                            usage,
                            output_chars,
                            bytes_out,
                            Some(ttft_ms),
                            sent,
                        ),
                        failure: total_timeout_failure(),
                    }
                }
            };
        };

        let class = e.classify();
        let status = upstream_status(&e);
        record_failure(decision, decision_idx, &class, status);
        record_breaker_failure(state, candidate, &class, error_detail.as_ref()).await;
        push_attempt_sample(
            &mut decision.samples,
            candidate,
            attempt_started,
            Some(class.code),
            Some(ttft_ms),
            attempt_output_tokens(usage.as_ref(), output_chars),
            status,
            error_detail.as_ref(),
        );
        let failure = failure_from_class_with_detail(&class, error_detail.as_ref());
        if can_fail_over(&class, &failure, &mut rate_budget, combo_member) {
            last_failure = Some(failure);
            continue;
        }
        return RunEnd::Failed {
            result: last_result(decision, &last, usage, output_chars, 0, Some(ttft_ms), sent),
            failure,
        };
    }

    RunEnd::Failed {
        result: last_result(decision, &last, None, 0, 0, None, sent),
        failure: last_failure.unwrap_or_else(ChatFailure::internal),
    }
}

enum PumpEnd {
    Done,
    /// The stream failed mid-flight: its failure class (for breaker
    /// accounting, review M1), the client-visible failure, and the bounded
    /// provider detail for the operator (D49).
    Failed {
        class: FailureClass,
        failure: ChatFailure,
        detail: Option<ErrorDetail>,
    },
    Disconnected,
}

/// Forwards chunks as they arrive; the offending chunk of a malformed stream
/// is never forwarded — the in-band error replaces it. A stalled reader that
/// stops consuming is bounded by the total deadline (review m1).
#[allow(clippy::too_many_arguments)]
async fn pump(
    stream: &mut UpstreamStream,
    inspector: &mut SseInspector,
    tx: &mpsc::Sender<Result<Bytes, ChatFailure>>,
    cancel: &mut oneshot::Receiver<()>,
    bytes_out: &mut u64,
    total: tokio::time::Instant,
    redactor: &crate::upstream::detail::Redactor,
) -> PumpEnd {
    loop {
        let chunk = match or_cancel(cancel, stream.next_chunk()).await {
            Wait::Canceled => return PumpEnd::Disconnected,
            Wait::Done(result) => result,
        };
        match chunk {
            Err(e) => {
                let class = e.classify();
                let detail = e.error_detail();
                let failure = failure_from_class_with_detail(&class, detail.as_ref());
                return PumpEnd::Failed {
                    class,
                    failure,
                    detail,
                };
            }
            Ok(None) => {
                return match inspector.truncated() {
                    false => PumpEnd::Done,
                    true => {
                        let class = UpstreamError::Body("truncated stream".to_string()).classify();
                        let detail = text_detail("the stream ended without [DONE]");
                        PumpEnd::Failed {
                            class: class.clone(),
                            failure: failure_from_class_with_detail(&class, Some(&detail)),
                            detail: Some(detail),
                        }
                    }
                };
            }
            Ok(Some(bytes)) => {
                let bytes = Bytes::from(inspector.forward(&bytes));
                if inspector.failed() {
                    // A malformed payload or a line-buffer overflow (review
                    // M2): both end the stream in-band, never fail over.
                    let class =
                        UpstreamError::Body("malformed or oversized SSE".to_string()).classify();
                    let detail = inspector
                        .provider_error
                        .as_ref()
                        .map(|error| error.detail(redactor))
                        .or_else(|| {
                            inspector
                                .overflowed
                                .then(|| text_detail("the response line exceeded the size cap"))
                        });
                    return PumpEnd::Failed {
                        class: class.clone(),
                        failure: failure_from_class_with_detail(&class, detail.as_ref()),
                        detail,
                    };
                } else if !bytes.is_empty() {
                    // Withheld frames leave nothing to send for this chunk.
                    let len = bytes.len() as u64;
                    match send_item(cancel, tx, total, Ok(bytes)).await {
                        Sent::Ok => *bytes_out += len,
                        Sent::Gone => return PumpEnd::Disconnected,
                        Sent::TimedOut => {
                            let class = UpstreamError::Timeout {
                                kind: TimeoutKind::Total,
                            }
                            .classify();
                            let detail = text_detail("the request deadline elapsed");
                            return PumpEnd::Failed {
                                class: class.clone(),
                                failure: failure_from_class_with_detail(&class, Some(&detail)),
                                detail: Some(detail),
                            };
                        }
                    }
                }
            }
        }
    }
}

/// How a channel send ended.
enum Sent {
    /// The item reached the consumer.
    Ok,
    /// The client disconnected (cancel fired) or the consumer is gone.
    Gone,
    /// The total deadline passed while the consumer was not reading.
    TimedOut,
}

/// Sends one item to the consumer, racing client cancellation and the total
/// deadline. A reader that stops consuming must not pin the runner past the
/// budget — settlement must happen promptly (review m1).
async fn send_item(
    cancel: &mut oneshot::Receiver<()>,
    tx: &mpsc::Sender<Result<Bytes, ChatFailure>>,
    total: tokio::time::Instant,
    item: Result<Bytes, ChatFailure>,
) -> Sent {
    tokio::select! {
        _ = &mut *cancel => Sent::Gone,
        () = tokio::time::sleep_until(total) => Sent::TimedOut,
        result = tx.send(item) => match result {
            Ok(()) => Sent::Ok,
            Err(_) => Sent::Gone,
        },
    }
}

/// The failure for a run that ran out of its absolute total budget.
fn total_timeout_failure() -> ChatFailure {
    failure_from_class(
        &UpstreamError::Timeout {
            kind: TimeoutKind::Total,
        }
        .classify(),
    )
}

/// Appends `chunk` unless that would exceed the buffering cap. `false` means
/// the cap tripped: the buffer never overshoots by a chunk (review m5).
fn push_bounded(buffer: &mut Vec<u8>, chunk: &[u8]) -> bool {
    if buffer.len() + chunk.len() > MAX_BUFFERED_RESPONSE {
        return false;
    }
    buffer.extend_from_slice(chunk);
    true
}

/// Failover is allowed only before the first byte and never for 400/422.
/// A `429` advances at most once (the request-wide `rate_budget`); a
/// credential-attributable failure first rotates to the offering's next
/// credential (see [`credential_attributable`]). `upstream_auth` (401/403)
/// moves to another credential or offering because it is a credential fault,
/// never a caller fault; the failed credential itself is not retried.
fn can_fail_over(
    class: &FailureClass,
    failure: &ChatFailure,
    rate_budget: &mut i32,
    combo_member: bool,
) -> bool {
    let retryable =
        class.retryable_before_first_byte || (combo_member && class.code == "upstream_auth");
    if !retryable {
        return false;
    }
    if failure.code == "upstream_rate_limited" {
        if *rate_budget <= 0 {
            return false;
        }
        *rate_budget -= 1;
    }
    true
}

/// Whether a failure points at the credential rather than the offering:
/// authentication/authorization, quota, or rate limiting. These rotate to the
/// same offering's next credential first, then fall over to another offering.
fn credential_attributable(class: &FailureClass) -> bool {
    matches!(
        class.code,
        "upstream_auth" | "upstream_quota" | "upstream_rate_limited"
    )
}

/// The next credential of this offering after `from`, skipping credentials
/// whose (credential, offering) breaker is open. Deterministic: the ordered
/// list was built once per candidate. Never returns an index already tried.
fn next_credential(
    state: &Engine,
    candidate: &Candidate,
    from: usize,
) -> Option<(usize, Credential)> {
    candidate
        .credentials
        .iter()
        .enumerate()
        .skip(from + 1)
        .find(|(_, credential)| {
            !state
                .breaker
                .is_open(&credential.id, &candidate.offering_id, Instant::now())
        })
        .map(|(index, credential)| (index, credential.clone()))
}

/// Appends one credential attempt to the candidate's `decision_json` record.
fn record_credential_attempt(
    decision: &mut Decision,
    idx: usize,
    credential_id: &str,
    outcome: &'static str,
    class: Option<&FailureClass>,
    status: Option<i64>,
) {
    decision.candidates[idx]
        .credential_attempts
        .push(CredentialAttempt {
            credential_id: credential_id.to_string(),
            outcome,
            error_class: class.map(|class| class.code),
            status,
        });
}

/// The upstream's own HTTP status for the decision record, when it answered.
fn upstream_status(error: &UpstreamError) -> Option<i64> {
    match error {
        UpstreamError::Http { status, .. } => Some(i64::from(*status)),
        _ => None,
    }
}

fn record_failure(decision: &mut Decision, idx: usize, class: &FailureClass, status: Option<i64>) {
    decision.candidates[idx].outcome = "failed";
    decision.candidates[idx].error_class = Some(class.code);
    decision.candidates[idx].status = Some(status.unwrap_or(class.status.as_u16() as i64));
}

/// One failed attempt counts toward the (credential, offering) circuit
/// breaker (M5) — unless its class does not reflect the offering's service
/// (`invalid_request`, `internal`; review M1). No-op without a credential.
/// When the failure opens the pair, the trip is persisted with its cause (D50).
async fn record_breaker_failure(
    state: &Engine,
    candidate: &Candidate,
    class: &FailureClass,
    detail: Option<&ErrorDetail>,
) {
    if !class.counts_toward_breaker {
        return;
    }
    let Some(credential) = &candidate.credential else {
        return;
    };
    let sighting = state.breaker.record_failure(
        &credential.id,
        &candidate.offering_id,
        class.code,
        detail.and_then(|detail| detail.detail.as_deref()),
        Instant::now(),
    );
    if let Some(trip) = sighting.trip {
        persist_breaker_trip(state, candidate, &trip).await;
    }
}

/// Writes one trip row and prunes rows older than 30 days (D50). Failure mode:
/// a database error is logged and swallowed — breaker accounting must never
/// fail a request.
async fn persist_breaker_trip(state: &Engine, candidate: &Candidate, trip: &crate::breaker::Trip) {
    let occurred_at = crate::catalog::now_ts();
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(30))
        .format(crate::time::TS_FMT)
        .to_string();
    let mut tx = match state.pool.begin().await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!(error = %e, "breaker trip write failed");
            return;
        }
    };
    let result = async {
        sqlx::query("DELETE FROM breaker_trips WHERE occurred_at < ?")
            .bind(&cutoff)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO breaker_trips \
             (provider_id, credential_id, offering_id, occurred_at, consecutive_failures, \
              error_class, error_detail) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&candidate.provider_id)
        .bind(&trip.credential_id)
        .bind(&trip.offering_id)
        .bind(&occurred_at)
        .bind(i64::from(trip.consecutive_failures))
        .bind(trip.error_class)
        .bind(&trip.error_detail)
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    }
    .await;
    if let Err(e) = result {
        tracing::error!(
            error = %e,
            offering_id = %candidate.offering_id,
            "breaker trip write failed"
        );
    }
}

/// A completed response resets the pair's breaker streak (M5).
fn record_breaker_success(state: &Engine, candidate: &Candidate) {
    if let Some(credential) = &candidate.credential {
        state
            .breaker
            .record_success(&credential.id, &candidate.offering_id);
    }
}

/// The output tokens of one attempt for its telemetry sample: the upstream
/// `usage` count when present, else the same `chars/4` content estimate
/// settlement uses.
fn attempt_output_tokens(usage: Option<&Usage>, output_chars: usize) -> Option<i64> {
    match usage {
        Some(usage) => usage.output_tokens.or(Some((output_chars / 4) as i64)),
        None => Some((output_chars / 4) as i64),
    }
}

/// Records one classified attempt's telemetry sample (decision D26): every
/// attempt teaches the router, including failures rescued by failover.
/// `outcome` is the failure taxonomy code, `None` for a completed attempt.
#[allow(clippy::too_many_arguments)]
fn push_attempt_sample(
    samples: &mut Vec<telemetry::AttemptSample>,
    candidate: &Candidate,
    started: Instant,
    outcome: Option<&'static str>,
    ttft_ms: Option<i64>,
    output_tokens: Option<i64>,
    upstream_status: Option<i64>,
    detail: Option<&ErrorDetail>,
) {
    samples.push(telemetry::AttemptSample {
        offering_id: candidate.offering_id.clone(),
        credential_id: candidate.credential.as_ref().map(|c| c.id.clone()),
        outcome,
        latency_ms: Some(started.elapsed().as_millis() as i64),
        ttft_ms,
        output_tokens,
        upstream_status,
        provider_error_code: detail.and_then(|detail| detail.provider_code.clone()),
        error_detail: detail.and_then(|detail| detail.detail.clone()),
    });
}

/// Fixed, secret-free messages per taxonomy code; details go to the log.
fn failure_from_class(class: &FailureClass) -> ChatFailure {
    let message = match class.code {
        "invalid_request" => "the upstream rejected the request as invalid",
        "upstream_auth" => "the upstream rejected the gateway's credential",
        "upstream_quota" => "the upstream credential is out of quota",
        "upstream_rate_limited" => "the upstream is rate limiting requests",
        "upstream_timeout" => "the upstream timed out",
        "upstream_stream_failed" => "the upstream response stream failed",
        "internal" => "internal error",
        _ => "the upstream request failed",
    };
    let mut failure = ChatFailure::new(class.status, class.code, message);
    failure.retry_after = class.cooldown.map(|cooldown| cooldown.as_secs());
    failure
}

/// The same client-visible failure plus the operator-only detail (D49).
fn failure_from_class_with_detail(
    class: &FailureClass,
    detail: Option<&ErrorDetail>,
) -> ChatFailure {
    let mut failure = failure_from_class(class);
    failure.detail = detail.and_then(|detail| detail.detail.clone());
    failure
}

/// A synthetic detail for a failure that has no provider body (a truncation,
/// an oversized line, a deadline).
fn text_detail(message: &str) -> ErrorDetail {
    ErrorDetail {
        provider_code: None,
        detail: Some(message.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Cancellation
// ---------------------------------------------------------------------------

/// Signals the runner when the response body (or the awaiting handler) is
/// dropped — i.e. the client disconnected.
struct CancelOnDrop(Option<oneshot::Sender<()>>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

enum Wait<T> {
    Done(T),
    Canceled,
}

/// Awaits `future` until it completes or the client cancels.
async fn or_cancel<F: std::future::Future>(
    cancel: &mut oneshot::Receiver<()>,
    future: F,
) -> Wait<F::Output> {
    tokio::select! {
        _ = &mut *cancel => Wait::Canceled,
        output = future => Wait::Done(output),
    }
}

/// The in-band error event for a stream that failed after first byte: the
/// uniform error shape as one SSE `data:` event, then `[DONE]`. It is preceded
/// by a blank line so it can never concatenate onto a partial upstream line
/// (review m2).
fn in_band_error_bytes(failure: &ChatFailure, request_id: &str) -> Bytes {
    let payload = json!({
        "error": {
            "code": failure.code,
            "message": failure.message,
            "request_id": request_id,
        }
    });
    Bytes::from(format!("\n\ndata: {payload}\n\ndata: [DONE]\n\n"))
}

// ---------------------------------------------------------------------------
// Settlement
// ---------------------------------------------------------------------------

pub struct Settlement {
    pub meta: RequestMeta,
    pub requested_model: Option<String>,
    pub decision: Decision,
    pub offering_id: Option<String>,
    pub model_id: Option<String>,
    pub usage: Option<Usage>,
    /// Content characters produced (never scaffolding), for estimation.
    pub output_chars: usize,
    /// Message-text characters sent, for estimation (review M1).
    pub input_chars: usize,
    /// The `reasoning_effort` the caller sent (or the combo's default applied
    /// to the request), when there was one (D67).
    pub requested_effort: Option<String>,
    /// A request was actually sent upstream (an attempt opened its stream);
    /// only then may tokens be estimated (review M3).
    pub sent: bool,
    pub status: i64,
    pub error_class: Option<&'static str>,
    /// Bounded, redacted provider text for the final failure (D49).
    pub error_detail: Option<String>,
    pub started: Instant,
    pub ttft_ms: Option<i64>,
    pub bytes_out: u64,
    pub bytes_in: u64,
    pub has_request_body: bool,
    /// Price rows resolved before dispatch, by offering id. Settlement reuses
    /// the chosen offering's row instead of re-reading it; a missing entry is
    /// read from the database.
    pub prices: HashMap<String, Option<catalog::PriceRow>>,
}

impl Settlement {
    /// Rows for a request that never reached the routing stage.
    fn rejected(
        meta: &RequestMeta,
        started: Instant,
        bytes_in: u64,
        failure: &ChatFailure,
    ) -> Self {
        Self {
            meta: meta.clone(),
            requested_model: None,
            decision: Decision::default(),
            offering_id: None,
            model_id: None,
            usage: None,
            output_chars: 0,
            input_chars: 0,
            requested_effort: None,
            sent: false,
            status: failure.status.as_u16() as i64,
            error_class: Some(failure.code),
            error_detail: failure.detail.clone(),
            started,
            ttft_ms: None,
            bytes_out: 0,
            bytes_in,
            has_request_body: bytes_in > 0,
            prices: HashMap::new(),
        }
    }

    fn rejected_with_decision(
        meta: &RequestMeta,
        started: Instant,
        bytes_in: u64,
        failure: &ChatFailure,
        decision: Decision,
        requested_model: &str,
    ) -> Self {
        Self {
            requested_model: Some(requested_model.to_string()),
            decision,
            ..Self::rejected(meta, started, bytes_in, failure)
        }
    }
}

/// Records that `offering_id` served a request asking for `effort` and
/// answered with reasoning tokens. A failure here is logged, not propagated
/// as a request failure: the ledger write is what the caller depends on.
async fn observation(
    tx: &mut sqlx::SqliteConnection,
    request_id: &str,
    offering_id: &str,
    effort: &str,
) -> Result<(), sqlx::Error> {
    if let Err(e) = catalog::capabilities::observe_effort(&mut *tx, offering_id, effort).await {
        tracing::warn!(
            error = %e,
            request_id,
            offering_id,
            effort,
            "recording an observed reasoning effort failed"
        );
    }
    Ok(())
}

/// The token counts to store: upstream `usage` when present, else the `chars/4`
/// content estimate (flagged) — but only when a request was actually sent
/// upstream, never for pre-send failures (review M1/M3).
///
/// A usage object with no token count at all is not usable as usage: it is a
/// cost-only frame from a configured reported-cost path (D88) or an empty
/// `usage`. It falls through to the estimate with its reported cost kept, so
/// token caps and budgets are still charged from the estimate.
fn resolve_usage(settlement: &Settlement) -> (Option<Usage>, bool) {
    if let Some(usage) = &settlement.usage
        && has_token_counts(usage)
    {
        return (Some(usage.clone()), false);
    }
    let reported_cost_usd = settlement
        .usage
        .as_ref()
        .and_then(|usage| usage.reported_cost_usd);
    match settlement.sent {
        true => (
            Some(Usage {
                input_tokens: Some((settlement.input_chars / 4) as i64),
                output_tokens: Some((settlement.output_chars / 4) as i64),
                cache_read_tokens: None,
                cache_write_tokens: None,
                reasoning_tokens: None,
                reported_cost_usd,
            }),
            true,
        ),
        false => (None, false),
    }
}

/// True when a [`Usage`] carries at least one token count.
fn has_token_counts(usage: &Usage) -> bool {
    usage.input_tokens.is_some()
        || usage.output_tokens.is_some()
        || usage.cache_read_tokens.is_some()
        || usage.cache_write_tokens.is_some()
        || usage.reasoning_tokens.is_some()
}

/// The sample a settled request attributes its durable fields to: the last
/// attempt of the offering being settled, or `None` when that offering pushed
/// no sample (D64). Taking the last sample of all could pair this offering with
/// another attempt's credential.
fn settled_sample<'a>(
    samples: &'a [telemetry::AttemptSample],
    offering_id: Option<&str>,
) -> Option<&'a telemetry::AttemptSample> {
    let offering_id = offering_id?;
    samples
        .iter()
        .rev()
        .find(|attempt| attempt.offering_id == offering_id)
}

/// Writes the `usage_events` + `request_logs` pair, one `telemetry_attempts`
/// sample per classified attempt (decision D26), settles the request's
/// reservation (budgets and token caps, decision D7), and books the
/// `usage_daily` rollup — all in one transaction. Exactly one pair per
/// request (a failover never double-spends). Accounting failures are logged,
/// never surfaced: the response must not depend on the ledger.
///
/// The cost (M4) is priced from the *chosen* offering's `prices` row against
/// the settled usage (decision D10): an unknown price leaves `cost_usd` NULL
/// ("unpriced", never a silent 0) and a used component without price
/// contributes 0 and flags the row `priced = 0`. The reservation marks itself
/// `settled` (booking the actuals into the period the request started in) or
/// `released` when the request consumed nothing. A request that consumed
/// nothing (a pre-send refusal) is booked with `refused = 1` and cost 0.0:
/// reports count it in `refused_requests`, never in `priced_requests`
/// (migration 0006).
/// Builds the live in-flight [`reports::RequestLogEntry`] for a request that
/// is about to dispatch upstream.
fn in_flight_log_entry(
    meta: &RequestMeta,
    requested_model: &str,
    bytes_in: u64,
    initial: &Candidate,
    initial_cred: Option<&Credential>,
) -> reports::RequestLogEntry {
    reports::RequestLogEntry {
        request_id: meta.request_id.clone(),
        client_request_id: meta.client_request_id.clone(),
        occurred_at: meta.started_at.clone(),
        method: Some(meta.method.clone()),
        path: Some(meta.path.clone()),
        requested_model: Some(requested_model.to_string()),
        resolved_offering_id: Some(initial.offering_id.clone()),
        provider_id: Some(initial.provider_id.clone()),
        provider_name: Some(initial.provider_name.clone()),
        route: (!initial.route.is_empty()).then(|| initial.route.clone()),
        model_id: Some(initial.model_id.clone()),
        model_canonical_name: Some(initial.canonical_name.clone()),
        model_upstream_model_id: Some(initial.upstream_model_id.clone()),
        credential_id: initial_cred.map(|c| c.id.clone()),
        credential_name: initial_cred.map(|c| c.label.clone()),
        decision_json: None,
        status: None,
        error_class: None,
        error_detail: None,
        upstream_status: None,
        provider_error_code: None,
        bytes_in: Some(bytes_in as i64),
        bytes_out: None,
        user_id: Some(meta.subject_id.clone()),
        api_key_id: meta.api_key_id.clone(),
        input_tokens: None,
        output_tokens: None,
        cost_usd: None,
        reported_cost_usd: None,
        tokens_estimated: None,
        latency_ms: None,
        lifecycle: reports::LogLifecycle::InFlight,
    }
}

/// Builds the settled [`reports::RequestLogEntry`] directly from the in-memory
/// [`Settlement`] and its resolved candidate record, avoiding an extra database
/// read after commit.
#[allow(clippy::too_many_arguments)]
fn settled_log_entry(
    settlement: &Settlement,
    occurred_at: String,
    api_key_id: Option<String>,
    served_credential_id: Option<String>,
    upstream_status: Option<i64>,
    provider_error_code: Option<String>,
    usage: Option<&Usage>,
    cost_usd: Option<f64>,
    tokens_estimated: bool,
    latency_ms: i64,
) -> reports::RequestLogEntry {
    let chosen_record = settlement.offering_id.as_deref().and_then(|offering_id| {
        settlement
            .decision
            .candidates
            .iter()
            .find(|c| c.id == offering_id)
    });
    let credential_name =
        chosen_record.and_then(|c| match (&served_credential_id, &c.credential_id) {
            (Some(served), Some(rec_cred)) if served == rec_cred => c.credential_name.clone(),
            (None, _) => c.credential_name.clone(),
            _ => None,
        });
    reports::RequestLogEntry {
        request_id: settlement.meta.request_id.clone(),
        client_request_id: settlement.meta.client_request_id.clone(),
        occurred_at,
        method: Some(settlement.meta.method.clone()),
        path: Some(settlement.meta.path.clone()),
        requested_model: settlement.requested_model.clone(),
        resolved_offering_id: settlement.offering_id.clone(),
        provider_id: chosen_record.map(|c| c.provider_id.clone()),
        provider_name: chosen_record.map(|c| c.provider_name.clone()),
        route: chosen_record.and_then(|c| c.route.clone()),
        model_id: settlement
            .model_id
            .clone()
            .or_else(|| chosen_record.map(|c| c.model_id.clone())),
        model_canonical_name: chosen_record.map(|c| c.model.clone()),
        model_upstream_model_id: chosen_record.map(|c| c.upstream_model_id.clone()),
        credential_id: served_credential_id,
        credential_name,
        decision_json: None,
        status: Some(settlement.status),
        error_class: settlement.error_class.map(str::to_owned),
        error_detail: settlement.error_detail.clone(),
        upstream_status,
        provider_error_code,
        bytes_in: Some(settlement.bytes_in as i64),
        bytes_out: Some(settlement.bytes_out as i64),
        user_id: Some(settlement.meta.subject_id.clone()),
        api_key_id,
        input_tokens: usage.and_then(|u| u.input_tokens),
        output_tokens: usage.and_then(|u| u.output_tokens),
        cost_usd,
        reported_cost_usd: usage.and_then(|u| u.reported_cost_usd),
        tokens_estimated: Some(i64::from(tokens_estimated)),
        latency_ms: Some(latency_ms),
        lifecycle: reports::LogLifecycle::Settled,
    }
}

pub async fn settle(
    state: &Engine,
    settlement: &Settlement,
) -> (reports::RequestLogEntry, SettledUsage) {
    let (usage, tokens_estimated) = resolve_usage(settlement);
    let occurred_at = catalog::now_ts();
    let decision_json = settlement.decision.to_json().to_string();
    let latency_ms = settlement.started.elapsed().as_millis() as i64;
    let api_key_id = settlement.meta.api_key_id.clone();

    // The routing price row is reused when the request was served by the
    // offering it was resolved for. Only an offering outside the resolved set
    // (an unexpected failover) pays for the read.
    let price = match &settlement.offering_id {
        Some(offering_id) => match settlement.prices.get(offering_id) {
            Some(price) => price.clone(),
            None => match catalog::get_price(&state.pool, offering_id).await {
                Ok(price) => price,
                Err(e) => {
                    tracing::error!(error = %e, "reading the settled price failed");
                    None
                }
            },
        },
        None => None,
    };
    // The final attempt's identity and origin-error fields are copied onto
    // the durable request row (D64): the credential that served the request,
    // and the provider's own HTTP status / error code. Attribute them to the
    // offering being settled: two rare paths (a streaming `Failed` whose
    // candidate has no credential, and `Canceled`) push no final sample, so
    // `last()` alone could pair this offering with an earlier attempt's
    // credential/status. Fall back to the last sample for that offering; when
    // no sample matches, all three stay null.
    let last_attempt = settled_sample(
        &settlement.decision.samples,
        settlement.offering_id.as_deref(),
    );
    let served_credential_id = last_attempt.and_then(|attempt| attempt.credential_id.clone());
    let upstream_status = last_attempt.and_then(|attempt| attempt.upstream_status);
    let provider_error_code = last_attempt.and_then(|attempt| attempt.provider_error_code.clone());
    // The provider's flat request fee is part of the raw usage record (like
    // the token prices) and is never a sale price or credit amount. Unknown
    // stays None; a known zero stays 0.0.
    let request_fee_usd = usage.as_ref().and_then(|_| {
        price
            .as_ref()
            .and_then(|price| price.request_fee)
            .map(|fee| fee.max(0.0))
    });
    let cost = money::compute_cost(price.as_ref(), usage.as_ref());
    let started_at = chrono::DateTime::parse_from_rfc3339(&settlement.meta.started_at)
        .map(|value| value.to_utc())
        .unwrap_or_else(|_| chrono::Utc::now());
    let day = money::day_key(state.config.tz, started_at);

    let settled_entry = settled_log_entry(
        settlement,
        occurred_at.clone(),
        api_key_id.clone(),
        served_credential_id.clone(),
        upstream_status,
        provider_error_code.clone(),
        usage.as_ref(),
        cost.cost_usd,
        tokens_estimated,
        latency_ms,
    );
    let settled_usage = build_settled_usage(
        settlement,
        usage.as_ref(),
        tokens_estimated,
        request_fee_usd,
    );

    let mut tx = match state.pool.begin().await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!(
                error = %e,
                request_id = %settlement.meta.request_id,
                "usage accounting unavailable"
            );
            state.live_logs.record_settled(settled_entry.clone());
            return (settled_entry, settled_usage);
        }
    };

    let usage_result = sqlx::query(
        "INSERT INTO usage_events \
         (request_id, user_id, api_key_id, offering_id, model_id, credential_id, \
          input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, \
          tokens_estimated, request_fee_usd, reported_cost_usd, cost_usd, priced, refused, \
          started_at, latency_ms, ttft_ms, status, error_class, occurred_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&settlement.meta.request_id)
    .bind(&settlement.meta.subject_id)
    .bind(&api_key_id)
    .bind(&settlement.offering_id)
    .bind(&settlement.model_id)
    .bind(&served_credential_id)
    .bind(usage.as_ref().and_then(|usage| usage.input_tokens))
    .bind(usage.as_ref().and_then(|usage| usage.output_tokens))
    .bind(usage.as_ref().and_then(|usage| usage.cache_read_tokens))
    .bind(usage.as_ref().and_then(|usage| usage.cache_write_tokens))
    .bind(usage.as_ref().and_then(|usage| usage.reasoning_tokens))
    .bind(i64::from(tokens_estimated))
    .bind(request_fee_usd)
    .bind(usage.as_ref().and_then(|usage| usage.reported_cost_usd))
    .bind(cost.cost_usd)
    .bind(i64::from(cost.priced))
    // Refusal marker (migration 0006): `resolve_usage` books no usage
    // exactly when nothing was sent upstream — a pre-send refusal (402
    // budget, 429 token cap, 403 access, ...) that consumed nothing and was
    // never priced. Reports give it its own counter.
    .bind(i64::from(usage.is_none()))
    .bind(&settlement.meta.started_at)
    .bind(latency_ms)
    .bind(settlement.ttft_ms)
    .bind(settlement.status)
    .bind(settlement.error_class)
    .bind(&occurred_at)
    .execute(&mut *tx)
    .await
    .map(|_| ())
    .map_err(|e| e.to_string());

    let log_result = sqlx::query(
        "INSERT INTO request_logs \
         (request_id, client_request_id, occurred_at, method, path, requested_model, \
          resolved_offering_id, decision_json, status, error_class, bytes_in, bytes_out, user_id, \
          api_key_id, has_request_body, error_detail, credential_id, upstream_status, \
          provider_error_code) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&settlement.meta.request_id)
    .bind(&settlement.meta.client_request_id)
    .bind(&occurred_at)
    .bind(&settlement.meta.method)
    .bind(&settlement.meta.path)
    .bind(&settlement.requested_model)
    .bind(&settlement.offering_id)
    .bind(&decision_json)
    .bind(settlement.status)
    .bind(settlement.error_class)
    .bind(settlement.bytes_in as i64)
    .bind(settlement.bytes_out as i64)
    .bind(&settlement.meta.subject_id)
    .bind(&api_key_id)
    .bind(i64::from(settlement.has_request_body))
    .bind(&settlement.error_detail)
    .bind(&served_credential_id)
    .bind(upstream_status)
    .bind(&provider_error_code)
    .execute(&mut *tx)
    .await
    .map(|_| ())
    .map_err(|e| e.to_string());

    // The reservation, budgets, and token caps settle inside this same
    // transaction: the quota seam never begins or commits its own, so a
    // failure rolls back the ledger row and the charge together. The card is
    // provider cost only; `usage_events.cost_usd` above is the same value.
    let settled_model = settlement.model_id.as_deref().unwrap_or("");
    let card = PriceRowCard::new(settled_model, price.as_ref());
    let handle = crate::quota::ReservationHandle::new(
        settlement.meta.request_id.clone(),
        settlement.meta.subject_id.clone(),
        settled_model.to_string(),
        started_at,
    );
    let reserve_result = state
        .quota
        .settle(&mut tx, &handle, usage.as_ref(), &card)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());

    let rollup_result = reports::record_usage(
        &mut tx,
        &reports::UsageRow {
            day: &day,
            user_id: &settlement.meta.subject_id,
            offering_id: settlement.offering_id.as_deref().unwrap_or(""),
            credential_id: served_credential_id.as_deref().unwrap_or(""),
            input_tokens: usage
                .as_ref()
                .and_then(|usage| usage.input_tokens)
                .unwrap_or(0),
            output_tokens: usage
                .as_ref()
                .and_then(|usage| usage.output_tokens)
                .unwrap_or(0),
            cost_usd: cost.cost_usd,
            reported_cost_usd: usage.as_ref().and_then(|usage| usage.reported_cost_usd),
            priced: cost.priced,
            refused: usage.is_none(),
        },
    )
    .await
    .map_err(|e| e.to_string());

    // Per-attempt telemetry samples (decision D26) commit with the ledger:
    // every classified attempt teaches the router — including failures
    // rescued by failover, which the single request row cannot show.
    let telemetry_result = telemetry::record_attempts(
        &mut tx,
        &settlement.meta.request_id,
        &settlement.decision.samples,
    )
    .await
    .map_err(|e| e.to_string());

    // D67: a request that asked for an effort and came back with reasoning is
    // positive evidence about that offering, stored with the ledger so a
    // rollback never leaves a claim behind. Only additions, never removals.
    let observed_result = match (
        &settlement.requested_effort,
        &settlement.offering_id,
        settlement.status,
    ) {
        (Some(effort), Some(offering_id), 200)
            if usage
                .as_ref()
                .and_then(|usage| usage.reasoning_tokens)
                .is_some_and(|tokens| tokens > 0) =>
        {
            observation(&mut tx, &settlement.meta.request_id, offering_id, effort).await
        }
        _ => Ok(()),
    }
    .map_err(|e| e.to_string());

    let outcome = match (
        usage_result,
        log_result,
        reserve_result,
        rollup_result,
        telemetry_result,
        observed_result,
    ) {
        (Ok(_), Ok(_), Ok(_), Ok(_), Ok(_), Ok(_)) => {
            tx.commit().await.map(|_| ()).map_err(|e| e.to_string())
        }
        (Err(e), _, _, _, _, _)
        | (_, Err(e), _, _, _, _)
        | (_, _, Err(e), _, _, _)
        | (_, _, _, Err(e), _, _)
        | (_, _, _, _, Err(e), _)
        | (_, _, _, _, _, Err(e)) => Err(e),
    };
    if let Err(e) = outcome {
        tracing::error!(
            error = %e,
            request_id = %settlement.meta.request_id,
            "usage accounting write failed"
        );
    }

    state.live_logs.record_settled(settled_entry.clone());
    (settled_entry, settled_usage)
}

/// Builds the public raw-usage record from the settlement's resolved token
/// counts and provider request fee.
fn build_settled_usage(
    settlement: &Settlement,
    usage: Option<&Usage>,
    tokens_estimated: bool,
    request_fee_usd: Option<f64>,
) -> SettledUsage {
    SettledUsage {
        request_id: settlement.meta.request_id.clone(),
        input_tokens: usage.and_then(|usage| usage.input_tokens),
        output_tokens: usage.and_then(|usage| usage.output_tokens),
        cache_read_tokens: usage.and_then(|usage| usage.cache_read_tokens),
        cache_write_tokens: usage.and_then(|usage| usage.cache_write_tokens),
        reasoning_tokens: usage.and_then(|usage| usage.reasoning_tokens),
        request_fee_usd,
        reported_cost_usd: usage.and_then(|usage| usage.reported_cost_usd),
        estimated: tokens_estimated,
        model: settlement.model_id.clone(),
        status: Some(settlement.status),
        started_at: Some(settlement.meta.started_at.clone()),
    }
}

/// The offerings a saved combo would actually choose from right now: the same
/// catalog, the same member resolution, and the same [`combos::resolve_pool`]
/// constraints the preview and the runtime `weighted` path use. `GET
/// /v1/models` describes its combo entries from this, so a client is never
/// told about a capability only an ineligible member has — and never has a
/// capability hidden because some excluded member lacks it.
///
/// Returns the surviving candidates with the row ids access control needs and
/// the credentials the router could use for each. Failure mode: `500 internal`
/// on database errors.
pub async fn combo_effective_members(
    state: &Engine,
    combo: &combos::Combo,
) -> Result<Vec<combos::ComboMemberRef>, ChatFailure> {
    let now = crate::catalog::now_ts();
    let candidates = match combo.pool {
        combos::Pool::All => resolve_pool_candidates(state, &now).await?,
        combos::Pool::Members => {
            resolve_members(&state.pool, &state.breaker, combo, &now, false).await?
        }
    };
    let mix_profile = resolve_combo_mix_profile(state, combo).await;
    let items = pool_items(state, combo, &candidates, &mix_profile).await;
    let constraints = match combo.pool {
        combos::Pool::All => combos::PoolConstraints::of(combo),
        combos::Pool::Members => combos::PoolConstraints::default(),
    };
    let outcome = combos::resolve_pool(items, &constraints, &combo.weights, None);
    // `PoolItem` carries the canonical model name, not the ids; map each
    // survivor back through the candidates so callers get the model id and
    // the credential list the grant filter evaluates.
    let by_offering: HashMap<&str, &Candidate> = candidates
        .iter()
        .map(|candidate| (candidate.offering_id.as_str(), candidate))
        .collect();
    Ok(outcome
        .ordered
        .into_iter()
        .filter_map(|scored| {
            let candidate = by_offering.get(scored.item.offering_id.as_str())?;
            Some(combos::ComboMemberRef {
                model_id: candidate.model_id.clone(),
                offering_id: candidate.offering_id.clone(),
                credential_ids: candidate
                    .credentials
                    .iter()
                    .map(|credential| credential.id.clone())
                    .collect(),
            })
        })
        .collect())
}

/// The token-mix profile a saved combo prices against: its own selector when
/// that resolves, else the resolved default. Failures log and fall back, so a
/// missing profile never fails a listing.
async fn resolve_combo_mix_profile(state: &Engine, combo: &combos::Combo) -> mix::MixProfile {
    let default_mix = match state
        .mix_profiles
        .resolve_default(&state.pool, state.config.token_mix_profile.as_deref())
        .await
    {
        Ok(profile) => profile,
        Err(e) => {
            tracing::error!(error = %e, "resolving the default mix profile failed");
            mix::code_agent_profile()
        }
    };
    match combo.mix_profile.as_deref() {
        Some(selector) => match state
            .mix_profiles
            .resolve_selector(&state.pool, selector)
            .await
        {
            Ok(Some(profile)) => profile,
            Ok(None) | Err(_) => default_mix,
        },
        None => default_mix,
    }
}

/// Computes the D35 preview for a validated draft or saved combo. The
/// ranking half is exactly [`combos::resolve_pool`], the same function the
/// runtime `weighted` path calls; this function supplies the catalog, price,
/// quality, telemetry, and breaker inputs. It never writes anything (no pins,
/// no audit). Failure mode: `500 internal` on database errors.
pub async fn preview_combo(
    state: &Engine,
    combo: &combos::Combo,
    session_key: Option<&str>,
    limit: usize,
) -> Result<combos::PreviewResult, ChatFailure> {
    let now = crate::catalog::now_ts();
    let candidates = match combo.pool {
        combos::Pool::All => resolve_pool_candidates(state, &now).await?,
        combos::Pool::Members => {
            resolve_members(&state.pool, &state.breaker, combo, &now, true).await?
        }
    };

    let mix_profile = resolve_combo_mix_profile(state, combo).await;

    let items = pool_items(state, combo, &candidates, &mix_profile).await;

    let constraints = match combo.pool {
        combos::Pool::All => combos::PoolConstraints::of(combo),
        combos::Pool::Members => combos::PoolConstraints::default(),
    };
    let ordering = (combo.pool == combos::Pool::All).then(|| combos::PoolOrdering::of(combo));
    let outcome = combos::resolve_pool(items, &constraints, &combo.weights, ordering);
    let mut ordered = outcome.ordered;
    // For explicit members the strategy decides the order: ordered keeps the
    // stored member order, round_robin rotates it, weighted keeps the score
    // order above.
    if combo.pool == combos::Pool::Members {
        match combo.strategy {
            Strategy::Ordered => {
                let positions: HashMap<&str, usize> = combo
                    .members
                    .iter()
                    .enumerate()
                    .map(|(index, member)| (member.offering_id.as_str(), index))
                    .collect();
                ordered.sort_by_key(|scored| {
                    positions
                        .get(scored.item.offering_id.as_str())
                        .copied()
                        .unwrap_or(usize::MAX)
                });
            }
            Strategy::RoundRobin => {
                ordered = routing::rotate(ordered, combo.rr_cursor as usize);
            }
            Strategy::Weighted => {}
        }
    }
    // The score count is taken before truncation: the list shows `limit`
    // rows but every explanation says "#N of scored".
    let scored = ordered.len();
    ordered.truncate(limit.clamp(1, 100));

    let pinned = match (combo.stickiness_enabled, session_key) {
        (true, Some(key)) => combos::load_pin(&state.pool, &combo.id, key, &now)
            .await
            .ok()
            .flatten(),
        _ => None,
    };
    let sticky = combo.stickiness_enabled.then(|| combos::PreviewSticky {
        enabled: true,
        key_source: combo.stickiness_key_source.as_str().to_string(),
        session_key: session_key.map(str::to_owned),
        pinned: pinned.as_ref().map(|pin| pin.offering_id.clone()),
        age_s: pinned
            .as_ref()
            .and_then(|pin| combos::age_seconds(&pin.chosen_at, &now)),
    });

    Ok(combos::PreviewResult {
        profile: mix::MixProfileRef::from(&mix_profile),
        scored,
        candidates: ordered
            .into_iter()
            .map(|scored| combos::PreviewCandidate {
                offering_id: scored.item.offering_id,
                model: scored.item.model,
                provider: scored.item.provider,
                quality: scored.item.quality.score,
                quality_source: scored.item.quality.source.as_str().to_string(),
                mix_price: scored.item.mix_price.as_ref().map(|mix| mix.per_m),
                score: combos::PreviewScore::from(&scored.score),
                explanation: scored.explanation,
            })
            .collect(),
        excluded: outcome
            .excluded
            .into_iter()
            .map(|excluded| combos::PreviewExcluded {
                offering_id: excluded.offering_id,
                model: excluded.model,
                provider: excluded.provider,
                reason: excluded.reason.as_str().to_string(),
                detail: excluded.detail,
            })
            .collect(),
        sticky,
    })
}

#[cfg(any(test, feature = "test-support"))]
pub fn parse_for_measurement(raw: &[u8]) -> bool {
    parse_request(raw).is_ok()
}

/// Test-only: runs the real settlement transaction for one synthesized
/// successful request (the performance harness times it directly). The caller
/// must have inserted the matching `reservations` row and a priced offering.
#[cfg(any(test, feature = "test-support"))]
pub async fn settle_for_measurement(
    state: &Engine,
    request_id: &str,
    user_id: &str,
    offering_id: &str,
    model_id: &str,
) {
    let meta = RequestMeta {
        request_id: request_id.to_string(),
        client_request_id: None,
        subject_id: user_id.to_string(),
        api_key_id: None,
        session_hint: None,
        started_at: catalog::now_ts(),
        method: "POST".to_string(),
        path: "/v1/chat/completions".to_string(),
    };
    let decision = Decision {
        chosen_offering_id: Some(offering_id.to_string()),
        reason: "performance probe".to_string(),
        ..Decision::default()
    };
    let settlement = Settlement {
        meta,
        requested_model: Some("bench-model".to_string()),
        decision,
        offering_id: Some(offering_id.to_string()),
        model_id: Some(model_id.to_string()),
        usage: Some(Usage {
            input_tokens: Some(900),
            output_tokens: Some(300),
            cache_read_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
            reported_cost_usd: None,
        }),
        output_chars: 1200,
        input_chars: 3600,
        requested_effort: None,
        sent: true,
        status: 200,
        error_class: None,
        error_detail: None,
        started: Instant::now(),
        ttft_ms: Some(25),
        bytes_out: 1500,
        bytes_in: 4000,
        has_request_body: true,
        prices: HashMap::new(),
    };
    settle(state, &settlement).await;
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use serde_json::Value;

    /// A join row for `drop_superseded_aggregates` tests; the three enabled
    /// flags are independent so a test can disable any one of them.
    fn join_row(
        provider_id: &str,
        upstream: &str,
        route: &str,
        offering_enabled: i64,
        provider_enabled: i64,
        model_enabled: i64,
    ) -> OfferingJoin {
        OfferingJoin {
            offering_id: format!("{provider_id}-{upstream}-{route}"),
            model_id: "m".to_string(),
            upstream_model_id: upstream.to_string(),
            offering_route: route.to_string(),
            offering_routing_json: None,
            offering_route_removed_at: None,
            context_override: None,
            max_output_override: None,
            offering_headers_json: None,
            provider_reported_cost_json: None,
            canonical_name: upstream.to_string(),
            context_length: None,
            max_output_tokens: None,
            modalities_input: None,
            provider_id: provider_id.to_string(),
            provider_name: provider_id.to_string(),
            base_url: "https://example.test".to_string(),
            offering_enabled,
            provider_enabled,
            model_enabled,
        }
    }

    #[test]
    fn a_disabled_routed_sibling_does_not_drop_the_aggregate() {
        // A disabled route cannot serve, so it must not supersede the
        // aggregate (D71): otherwise the model has no candidate at all.
        let kept = drop_superseded_aggregates(vec![
            join_row("p", "gpt-4o", "", 1, 1, 1),
            join_row("p", "gpt-4o", "azure", 0, 1, 1),
        ]);
        assert_eq!(
            kept.len(),
            2,
            "a disabled routed sibling keeps the aggregate"
        );

        // A disabled provider or model disqualifies the routed sibling too.
        for (provider_enabled, model_enabled) in [(0, 1), (1, 0)] {
            let kept = drop_superseded_aggregates(vec![
                join_row("p", "gpt-4o", "", 1, 1, 1),
                join_row("p", "gpt-4o", "azure", 1, provider_enabled, model_enabled),
            ]);
            assert_eq!(kept.len(), 2, "a non-routable sibling keeps the aggregate");
        }

        // A route the sync marked removed (`route_removed_at`) cannot serve
        // either, so it must not supersede the aggregate.
        let mut removed = join_row("p", "gpt-4o", "azure", 1, 1, 1);
        removed.offering_route_removed_at = Some("2026-01-01T00:00:00.000Z".to_string());
        let kept = drop_superseded_aggregates(vec![join_row("p", "gpt-4o", "", 1, 1, 1), removed]);
        assert_eq!(kept.len(), 2, "a sync-removed sibling keeps the aggregate");

        // An enabled routed sibling does supersede the aggregate.
        let dropped = drop_superseded_aggregates(vec![
            join_row("p", "gpt-4o", "", 1, 1, 1),
            join_row("p", "gpt-4o", "azure", 1, 1, 1),
        ]);
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].offering_route, "azure");
    }

    fn candidate_record(id: &str, outcome: &'static str) -> CandidateRecord {
        CandidateRecord {
            id: id.to_string(),
            provider_id: "p1".to_string(),
            provider: "p1".to_string(),
            provider_name: "p1".to_string(),
            route: None,
            model_id: "m".to_string(),
            model: "m".to_string(),
            upstream_model_id: "upstream".to_string(),
            price: None,
            credential_id: None,
            credential_name: None,
            outcome,
            error_class: None,
            status: None,
            mix_price: None,
            price_basis: "unpriced",
            score: None,
            explanation: None,
            credential_attempts: Vec::new(),
        }
    }

    fn omitted_total(value: &Value) -> usize {
        value["omitted"]
            .as_object()
            .map(|counts| {
                counts
                    .values()
                    .map(|count| count.as_u64().unwrap_or_default() as usize)
                    .sum()
            })
            .unwrap_or_default()
    }

    fn combo_decision(chosen: &str) -> Decision {
        Decision {
            chosen_offering_id: Some(chosen.to_string()),
            routing: RoutingInfo {
                combo: Some("catalog-pool".to_string()),
                ..RoutingInfo::default()
            },
            ..Decision::default()
        }
    }

    // -----------------------------------------------------------------------
    // decision_json bounds (D72)
    // -----------------------------------------------------------------------

    #[test]
    fn catalog_pool_decision_is_bounded_and_counts_add_up() {
        let mut decision = combo_decision("off-900");
        for index in 0..1_000 {
            let outcome = match index {
                10..=109 => "skipped_context",
                _ => "not_tried",
            };
            decision
                .candidates
                .push(candidate_record(&format!("off-{index}"), outcome));
        }
        decision.candidates[700].outcome = "failed";
        decision.candidates[900].outcome = "chosen";

        let value = decision.to_json();
        let raw = value.to_string();
        let rows = value["candidates"].as_array().expect("candidates");

        assert!(rows.len() <= DECISION_MAX_ROWS, "{} rows", rows.len());
        assert!(raw.len() <= DECISION_MAX_BYTES, "{} bytes", raw.len());
        assert!(value.get("truncated").is_none(), "the row budget suffices");
        assert!(
            rows.iter().any(|row| row["id"] == "off-900"),
            "the chosen candidate is always kept"
        );
        assert!(
            rows.iter().any(|row| row["id"] == "off-700"),
            "an attempted candidate is always kept"
        );
        assert!(
            rows.iter().any(|row| row["id"] == "off-10"),
            "a filter rejection is sampled for its reason"
        );
        assert_eq!(omitted_total(&value) + rows.len(), 1_000);
        assert!(value["omitted"]["not_tried"].as_u64().unwrap_or(0) > 0);
        assert!(value["omitted"]["skipped_context"].as_u64().unwrap_or(0) > 0);
    }

    #[test]
    fn plain_model_decision_keeps_every_candidate() {
        let mut decision = Decision {
            chosen_offering_id: Some("off-0".to_string()),
            ..Decision::default()
        };
        // More rows than the row budget: a plain model with many provider
        // routes must still be stored whole.
        for index in 0..45 {
            let outcome = if index == 0 { "chosen" } else { "not_tried" };
            decision
                .candidates
                .push(candidate_record(&format!("off-{index}"), outcome));
        }

        let value = decision.to_json();
        let rows = value["candidates"].as_array().expect("candidates");

        assert_eq!(rows.len(), 45);
        assert!(value.get("omitted").is_none());
        assert!(value.get("truncated").is_none());
    }

    #[test]
    fn decision_truncates_to_the_byte_cap_and_keeps_the_chosen_row() {
        let mut decision = combo_decision("off-0");
        for index in 0..50 {
            let outcome = match index {
                0 => "chosen",
                1 => "failed",
                _ => "not_tried",
            };
            let mut record = candidate_record(&format!("off-{index}"), outcome);
            record.explanation = Some("x".repeat(8_000));
            if index < 2 {
                record.credential_attempts = vec![CredentialAttempt {
                    credential_id: format!("cred-{index}"),
                    outcome: if index == 0 { "chosen" } else { "failed" },
                    error_class: None,
                    status: Some(200),
                }];
            }
            decision.candidates.push(record);
        }

        let value = decision.to_json();
        let raw = value.to_string();
        let rows = value["candidates"].as_array().expect("candidates");

        assert!(raw.len() <= DECISION_MAX_BYTES, "{} bytes", raw.len());
        assert_eq!(value["truncated"], true);
        assert!(rows.len() < DECISION_TOP_RANKED, "{} rows", rows.len());
        let chosen = rows
            .iter()
            .find(|row| row["id"] == "off-0")
            .expect("the chosen candidate survives truncation");
        assert_eq!(chosen["credential_attempts"].as_array().unwrap().len(), 1);
        assert_eq!(omitted_total(&value) + rows.len(), 50);
    }

    #[test]
    fn mass_outage_attempts_fill_the_row_budget_instead_of_bypassing_it() {
        let mut decision = combo_decision("off-499");
        for index in 0..500 {
            let mut record = candidate_record(&format!("off-{index}"), "failed");
            record.credential_attempts = vec![CredentialAttempt {
                credential_id: format!("cred-{index}"),
                outcome: "failed",
                error_class: Some("unauthorized"),
                status: Some(401),
            }];
            decision.candidates.push(record);
        }
        decision.candidates[499].outcome = "chosen";

        let value = decision.to_json();
        let raw = value.to_string();
        let rows = value["candidates"].as_array().expect("candidates");

        assert!(rows.len() <= DECISION_MAX_ROWS, "{} rows", rows.len());
        assert!(raw.len() <= DECISION_MAX_BYTES, "{} bytes", raw.len());
        assert!(
            rows.iter().any(|row| row["id"] == "off-499"),
            "the chosen candidate survives"
        );
        assert_eq!(omitted_total(&value) + rows.len(), 500);
        assert!(value["omitted"]["failed"].as_u64().unwrap_or(0) > 0);
    }

    #[test]
    fn chosen_row_alone_is_shortened_to_fit_the_byte_cap() {
        let mut decision = combo_decision("off-0");
        let mut record = candidate_record("off-0", "chosen");
        record.explanation = Some("x".repeat(DECISION_MAX_BYTES * 2));
        decision.candidates.push(record);

        let value = decision.to_json();
        let raw = value.to_string();
        let rows = value["candidates"].as_array().expect("candidates");

        assert!(raw.len() <= DECISION_MAX_BYTES, "{} bytes", raw.len());
        assert_eq!(value["truncated"], true);
        assert_eq!(rows.len(), 1);
        let explanation = rows[0]["explanation"].as_str().expect("explanation");
        assert_eq!(
            explanation.chars().count(),
            DECISION_MAX_EXPLANATION_CHARS + 1
        );
        assert!(explanation.ends_with('…'));
    }

    #[test]
    fn a_reason_that_lists_every_failure_is_summarized() {
        let mut decision = combo_decision("off-0");
        for index in 0..200 {
            let mut record = candidate_record(&format!("off-{index}"), "failed");
            record.error_class = Some("upstream_error");
            decision.candidates.push(record);
        }

        let reason = decision_reason(&decision);

        assert!(
            reason.contains("off-0 failed with upstream_error"),
            "{reason}"
        );
        assert!(reason.contains("and 190 more"), "{reason}");
        assert!(reason.len() < 1_000, "{} bytes", reason.len());
    }

    #[test]
    fn a_reason_that_alone_exceeds_the_cap_is_cut() {
        let mut decision = combo_decision("off-0");
        decision
            .candidates
            .push(candidate_record("off-0", "chosen"));
        decision.reason = "y".repeat(DECISION_MAX_BYTES * 2);

        let value = decision.to_json();
        let raw = value.to_string();
        let rows = value["candidates"].as_array().expect("candidates");
        let reason = value["reason"].as_str().expect("reason");

        assert!(raw.len() <= DECISION_MAX_BYTES, "{} bytes", raw.len());
        assert_eq!(value["truncated"], true);
        assert_eq!(rows.len(), 1, "the chosen row survives the reason cut");
        assert!(reason.ends_with('…'), "the reason was cut");
    }

    #[test]
    fn attempts_survive_the_cap_until_every_explanation_is_shortened() {
        let mut decision = combo_decision("off-00");
        for index in 0..30 {
            let mut record = candidate_record(&format!("off-{index:02}"), "failed");
            record.explanation = Some("x".repeat(8_000));
            record.credential_attempts = vec![CredentialAttempt {
                credential_id: format!("cred-{index}"),
                outcome: "failed",
                error_class: Some("unauthorized"),
                status: Some(401),
            }];
            decision.candidates.push(record);
        }
        decision.candidates[0].outcome = "chosen";

        let value = decision.to_json();
        let raw = value.to_string();
        let rows = value["candidates"].as_array().expect("candidates");

        assert!(raw.len() <= DECISION_MAX_BYTES, "{} bytes", raw.len());
        assert_eq!(value["truncated"], true);
        assert_eq!(rows.len(), 30, "every attempt survives the cap");
        assert_eq!(omitted_total(&value), 0);
        for row in rows {
            let chars = row["explanation"]
                .as_str()
                .expect("explanation")
                .chars()
                .count();
            assert!(chars <= DECISION_MAX_EXPLANATION_CHARS, "{chars} chars");
        }
    }

    // -----------------------------------------------------------------------
    // Pure pipeline units
    // -----------------------------------------------------------------------

    /// D64: the durable credential/status/code come from the last attempt of
    /// the offering being settled, never from another attempt's last sample.
    #[test]
    fn settled_sample_follows_the_offering_being_settled() {
        let sample = |offering: &str, credential: &str| telemetry::AttemptSample {
            offering_id: offering.to_string(),
            credential_id: Some(credential.to_string()),
            outcome: None,
            latency_ms: None,
            ttft_ms: None,
            output_tokens: None,
            upstream_status: None,
            provider_error_code: None,
            error_detail: None,
        };

        // (a) The settled offering pushed samples: its last one is chosen, and
        // a later sample for the same offering wins over an earlier one.
        let samples = vec![
            sample("off2", "c2a"),
            sample("off1", "c1"),
            sample("off2", "c2b"),
        ];
        assert_eq!(
            settled_sample(&samples, Some("off2")).and_then(|s| s.credential_id.as_deref()),
            Some("c2b"),
        );

        // (b) Samples exist, but only for a different offering: no sample. The
        // old `samples.last()` would wrongly return off1's credential here.
        let other = vec![sample("off1", "c1"), sample("off1", "c1b")];
        assert!(settled_sample(&other, Some("off2")).is_none());

        // (c) Nothing settled, or no samples at all.
        assert!(settled_sample(&[], Some("off1")).is_none());
        assert!(settled_sample(&other, None).is_none());
    }

    #[test]
    fn parse_request_enforces_the_documented_limits() {
        let ok = parse_request(
            json!({"model": "m", "messages": [{"role": "user"}], "max_tokens": 5})
                .to_string()
                .as_bytes(),
        )
        .expect("valid");
        assert_eq!(ok.model, "m");
        assert_eq!(ok.messages.len(), 1);
        assert!(!ok.stream);
        assert_eq!(ok.max_tokens, Some(5));

        // D62: message count is not capped, so a long but small conversation
        // reaches the upstream instead of being refused locally.
        let long_history = (0..1000)
            .map(|i| json!({"role": "user", "content": format!("m{i}")}))
            .collect::<Vec<_>>();
        let parsed = parse_request(
            json!({"model": "m", "messages": long_history})
                .to_string()
                .as_bytes(),
        )
        .expect("a 1000-message conversation is accepted");
        assert_eq!(parsed.messages.len(), 1000);

        for (body, why) in [
            (json!({"messages": [{"role": "user"}]}), "missing model"),
            (
                json!({"model": "", "messages": [{"role": "user"}]}),
                "blank model",
            ),
            (json!({"model": "m"}), "missing messages"),
            (json!({"model": "m", "messages": []}), "empty messages"),
            (
                json!({"model": "m", "messages": ["not an object"]}),
                "non-object message",
            ),
            (
                json!({"model": "m", "messages": [{"role": "user"}], "max_tokens": 0}),
                "zero max_tokens",
            ),
            (
                json!({"model": "m", "messages": [{"role": "user"}], "stream": "yes"}),
                "non-bool stream",
            ),
        ] {
            assert!(
                parse_request(body.to_string().as_bytes()).is_err(),
                "{why} must be rejected"
            );
        }
        assert!(parse_request(b"not json").is_err());
    }

    #[test]
    fn failover_rules_match_the_spec() {
        let retryable = UpstreamError::Http {
            status: 500,
            retry_after: None,
            detail: None,
        }
        .classify();
        let rate_limited = UpstreamError::Http {
            status: 429,
            retry_after: None,
            detail: None,
        }
        .classify();
        let auth = UpstreamError::Http {
            status: 401,
            retry_after: None,
            detail: None,
        }
        .classify();

        let mut budget = 1;
        assert!(can_fail_over(
            &retryable,
            &failure_from_class(&retryable),
            &mut budget,
            false
        ));
        assert_eq!(budget, 1, "transient failures do not spend the 429 budget");
        assert!(can_fail_over(
            &rate_limited,
            &failure_from_class(&rate_limited),
            &mut budget,
            false
        ));
        assert_eq!(budget, 0);
        assert!(
            !can_fail_over(
                &rate_limited,
                &failure_from_class(&rate_limited),
                &mut budget,
                false
            ),
            "429 fails over at most once"
        );
        assert!(
            can_fail_over(&auth, &failure_from_class(&auth), &mut budget, false),
            "an auth failure advances to the next credential/offering"
        );
        // The combo flag is no longer needed for auth; it remains part of the
        // signature and the explicit member chain still advances.
        let mut budget = 1;
        assert!(can_fail_over(
            &auth,
            &failure_from_class(&auth),
            &mut budget,
            true
        ));
        assert!(credential_attributable(&auth));
        assert!(credential_attributable(&rate_limited));
        assert!(!credential_attributable(&retryable));
    }

    #[test]
    fn in_band_error_is_prefixed_with_a_blank_line() {
        // Review m2: the error frame must never concatenate onto a partial
        // upstream SSE line.
        let bytes = in_band_error_bytes(
            &ChatFailure::new(
                StatusCode::BAD_GATEWAY,
                "upstream_stream_failed",
                "the upstream response stream failed",
            ),
            "req-1",
        );
        let text = String::from_utf8(bytes.to_vec()).expect("utf8");
        assert!(text.starts_with("\n\ndata: {\"error\""), "{text}");
        assert!(text.contains("\"request_id\":\"req-1\""), "{text}");
        assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
    }

    #[test]
    fn estimation_applies_only_without_upstream_usage_and_only_after_send() {
        let meta = RequestMeta {
            request_id: "req-1".to_string(),
            client_request_id: Some("echo-1".to_string()),
            subject_id: "user-1".to_string(),
            api_key_id: None,
            session_hint: None,
            started_at: "2026-11-16T10:00:00.000Z".to_string(),
            method: "POST".to_string(),
            path: "/v1/chat/completions".to_string(),
        };
        let base = Settlement::rejected(&meta, Instant::now(), 400, &ChatFailure::invalid("x"));

        // No attempt: tokens stay NULL, nothing is estimated.
        let (usage, estimated) = resolve_usage(&base);
        assert!(usage.is_none());
        assert!(!estimated);

        // A request that never reached upstream (decrypt failure, connect
        // timeout, pre-send rejection) books NULL even when a candidate is
        // attributed to the failure — never a zero-row rollback and never a
        // fabricated estimate (review M3).
        let pre_send = Settlement {
            offering_id: Some("off-1".to_string()),
            input_chars: 404,
            output_chars: 400,
            sent: false,
            ..base
        };
        let (usage, estimated) = resolve_usage(&pre_send);
        assert!(usage.is_none(), "pre-send failures book no estimate");
        assert!(!estimated);

        // A request that was actually sent but got no usage: chars/4 from
        // content characters only, flagged (review M1).
        let sent = Settlement {
            sent: true,
            ..pre_send
        };
        let (usage, estimated) = resolve_usage(&sent);
        let usage = usage.expect("estimated");
        assert!(estimated);
        assert_eq!(usage.input_tokens, Some(101), "message-text chars / 4");
        assert_eq!(usage.output_tokens, Some(100), "content chars / 4");

        // Upstream usage is authoritative and never estimated.
        let exact = Settlement {
            usage: Some(Usage {
                input_tokens: Some(7),
                output_tokens: Some(8),
                cache_read_tokens: None,
                cache_write_tokens: None,
                reasoning_tokens: None,
                reported_cost_usd: None,
            }),
            ..sent
        };
        let (usage, estimated) = resolve_usage(&exact);
        assert!(!estimated);
        assert_eq!(usage.expect("usage").input_tokens, Some(7));
    }

    // -----------------------------------------------------------------------

    /// The batched credential load must keep the original per-provider
    /// preference and id ordering: first not breaker-open, then not cooled,
    /// then id order.
    #[test]
    fn credential_pick_prefers_healthy_then_cooled_then_breaker_open() {
        use crate::breaker::{BreakerConfig, BreakerRegistry};

        let breaker = BreakerRegistry::new(BreakerConfig {
            threshold: 1,
            cooldown: Duration::from_secs(60),
        });
        let row = |id: &str, cooled: bool| CredentialRow {
            id: id.to_string(),
            provider_id: "provider".to_string(),
            label: id.to_string(),
            secret_cipher: "cipher".to_string(),
            headers_json: None,
            cooldown_until: cooled.then(|| "2999-01-01T00:00:00Z".to_string()),
            balance_usd: None,
            balance_low_threshold: None,
            balance_gate: "warn".to_string(),
            balance_currency: None,
        };
        let now = "2026-01-01T00:00:00Z";

        // A cooled credential with a lower id sinks below a healthy one.
        let rows = vec![row("a", true), row("b", false)];
        assert_eq!(
            pick_credential(&rows, "offering", now, &breaker)
                .expect("credential")
                .id,
            "b"
        );
        assert!(pick_credential(&[], "offering", now, &breaker).is_none());

        // When all are cooled, the first in id order wins.
        let rows = vec![row("a", true), row("b", true)];
        let picked = pick_credential(&rows, "offering", now, &breaker).expect("credential");
        assert_eq!(picked.id, "a");
        assert!(picked.cooled);

        // An open breaker pair sinks below a closed one.
        breaker.record_failure("a", "offering", "upstream_error", None, Instant::now());
        let rows = vec![row("a", false), row("b", false)];
        assert_eq!(
            pick_credential(&rows, "offering", now, &breaker)
                .expect("credential")
                .id,
            "b"
        );
    }

    /// D42: `warn` is advisory even at a zero balance; `block` skips only a
    /// credential whose stored balance is at or below zero. An unavailable
    /// balance (NULL) is unknown and never blocks.
    #[test]
    fn balance_gate_warns_by_default_and_blocks_only_when_opted_in() {
        use crate::breaker::{BreakerConfig, BreakerRegistry};

        let breaker = BreakerRegistry::new(BreakerConfig {
            threshold: 1,
            cooldown: Duration::from_secs(60),
        });
        let row = |id: &str, balance: Option<f64>, gate: &str| CredentialRow {
            id: id.to_string(),
            provider_id: "provider".to_string(),
            label: id.to_string(),
            secret_cipher: "cipher".to_string(),
            headers_json: None,
            cooldown_until: None,
            balance_usd: balance,
            balance_low_threshold: None,
            balance_gate: gate.to_string(),
            balance_currency: None,
        };
        let now = "2026-01-01T00:00:00Z";

        // Warn (the default) keeps an exhausted credential in rotation.
        let rows = vec![row("a", Some(0.0), "warn")];
        assert_eq!(
            pick_credential(&rows, "offering", now, &breaker)
                .expect("warn never blocks")
                .id,
            "a"
        );

        // Block skips the exhausted credential and falls through to a healthy
        // one, even when the blocked id sorts first.
        let rows = vec![row("a", Some(-0.5), "block"), row("b", Some(4.0), "warn")];
        assert_eq!(
            pick_credential(&rows, "offering", now, &breaker)
                .expect("the healthy credential serves")
                .id,
            "b"
        );

        // All credentials blocked at zero: nothing is left to attempt.
        let rows = vec![row("a", Some(0.0), "block"), row("b", Some(0.0), "block")];
        assert!(pick_credential(&rows, "offering", now, &breaker).is_none());

        // An unavailable balance stores NULL; `block` must not read that as
        // zero and refuse traffic (D42).
        let rows = vec![row("a", None, "block")];
        assert_eq!(
            pick_credential(&rows, "offering", now, &breaker)
                .expect("unknown balance is not zero")
                .id,
            "a"
        );

        // A non-USD balance is not comparable to USD zero and is ignored by
        // both the gate and the low-quota warning (D52).
        let mut euro = row("a", Some(0.0), "block");
        euro.balance_currency = Some("EUR".to_string());
        let rows = vec![euro];
        assert_eq!(
            pick_credential(&rows, "offering", now, &breaker)
                .expect("a non-USD balance is ignored")
                .id,
            "a"
        );
    }
}
