/**
 * Wire types for the M4 usage reports (`/api/usage/me`, `/api/usage`) and the
 * admin request-log viewer (`/api/logs`).
 *
 * The report counters are shared by totals and rows: the server flattens them
 * into each `days`/`groups` row (serde `flatten`), so a row is its key fields
 * plus the counters — not a nested `totals` object. Requests refused before
 * anything was sent upstream (402 budget, 429 token cap, 403 access) are
 * counted in `refused_requests` and never priced. Rows with a NULL cost are
 * "unpriced" and are never added as 0; "partial" rows are priced but
 * understated (a used component had no price). Log entries carry request
 * metadata and settled usage only — never bodies (decision D11).
 */

/** The counters of one report group; identical shape for totals and rows. */
export interface UsageCounters {
  requests: number;
  input_tokens: number;
  output_tokens: number;
  /** Sum of the priced spend; unpriced requests are excluded. */
  cost_usd: number;
  /** Requests whose cost is complete (every used component priced). */
  priced_requests: number;
  /** Requests that could not be priced at all. */
  unpriced_requests: number;
  /** Requests priced but understated (a used component had no price). */
  partial_requests: number;
  /**
   * Requests refused before anything was sent upstream (402 budget, 429
   * token cap, 403 access, ...). They consumed nothing and are excluded from
   * `priced_requests`; refused + priced + unpriced + partial == requests.
   */
  refused_requests: number;
}

/** One `GET /api/usage/me` day row: local day key plus flattened counters. */
export interface UsageDay extends UsageCounters {
  day: string;
}

/**
 * Admin-only provider-reported cost counters. `GET /api/usage/me` omits them:
 * a missing value is unknown, never `$0.00`, and the sum only covers the rows
 * that actually reported one.
 */
export interface ReportedCostCounters {
  /** Sum over the rows that reported a cost; `null` when none did. */
  reported_cost_usd: number | null;
  /** Rows that reported a cost — the denominator of the sum. */
  reported_cost_requests: number;
}

/** How `GET /api/usage` groups its rows. */
export type UsageGroupBy = 'day' | 'user' | 'offering' | 'credential';

/**
 * One `GET /api/usage` group row: which key fields are set depends on
 * `group_by` (`day`/`user`/`offering`/`credential`), plus flattened counters.
 * The server joins display names from the catalog, so offering rows carry the
 * model and provider and credential rows carry the credential label and its
 * provider.
 */
export interface UsageGroup extends UsageCounters, ReportedCostCounters {
  day: string | null;
  user_id: string | null;
  /** Email of the user, when grouping by user and the account still exists. */
  email: string | null;
  offering_id: string | null;
  model_id: string | null;
  model_canonical_name: string | null;
  provider_id: string | null;
  provider_name: string | null;
  /** OpenRouter route slug; `''` when the offering is not route-specific. */
  route: string | null;
  credential_id: string | null;
  credential_name: string | null;
}

/** The self-service usage report. */
export interface MyUsageReport {
  totals: UsageCounters;
  /** One entry per local day with usage, ascending. */
  days: UsageDay[];
}

/** The admin aggregate report. */
export interface UsageReport {
  totals: UsageCounters & ReportedCostCounters;
  groups: UsageGroup[];
}

/** Live lifecycle state of a request-log entry. */
export type LogLifecycle = 'in_flight' | 'settled';

/**
 * One request-log entry: request metadata plus the settled usage counters
 * when a ledger row exists. Never carries request or response bodies. The
 * resolved target's names and ids are joined server-side (D64), so the
 * console renders names instead of offering/credential GUIDs.
 */
export interface RequestLogEntry {
  request_id: string;
  client_request_id: string | null;
  occurred_at: string;
  method: string | null;
  path: string | null;
  requested_model: string | null;
  resolved_offering_id: string | null;
  /** The provider that served the request, resolved through the offering. */
  provider_id: string | null;
  provider_name: string | null;
  /**
   * The OpenRouter upstream provider slug the offering pinned (D71), e.g.
   * `azure`; null for a direct provider or an unrouted offering.
   */
  route: string | null;
  /** The model the offering resolves to, and the id sent upstream. */
  model_id: string | null;
  model_canonical_name: string | null;
  model_upstream_model_id: string | null;
  /** The credential that served the request (D64). */
  credential_id: string | null;
  credential_name: string | null;
  /**
   * JSON object with the routing decision, when inline; omitted from list and
   * stream payloads and loaded on demand via `GET /api/logs/{id}/decision`.
   */
  decision_json: string | null;
  status: number | null;
  error_class: string | null;
  /**
   * The final failure's bounded, redacted provider text (D49). Never the
   * provider's response body: the server keeps at most 512 characters after
   * removing secrets.
   */
  error_detail: string | null;
  /** The origin error's provider HTTP status and code (D64). */
  upstream_status: number | null;
  provider_error_code: string | null;
  bytes_in: number | null;
  bytes_out: number | null;
  user_id: string | null;
  api_key_id: string | null;
  input_tokens: number | null;
  output_tokens: number | null;
  cost_usd: number | null;
  /**
   * The provider's own cost for the request when it reports one (OpenRouter).
   * Observational: `cost_usd` is still the number budgets enforce.
   */
  reported_cost_usd: number | null;
  tokens_estimated: number | null;
  latency_ms: number | null;
  /** Whether the request is currently in flight or settled. */
  lifecycle: LogLifecycle;
}

/** Response from `GET /api/logs/{request_id}/decision`. */
export interface LogDecisionResponse {
  request_id: string;
  decision_json: string | null;
}

/** Live SSE payload emitted on `GET /api/logs/stream`. */
export interface LiveLogEvent {
  seq: number;
  kind: 'started' | 'settled';
  entry: RequestLogEntry;
}

/**
 * The ULID paging cursor: only entries strictly older than `before_request_id`
 * (`request_id < before_request_id`).
 */
export interface LogCursor {
  /** Only entries with a lower ULID `request_id` are returned. */
  before_request_id: string;
}

/** One page of request logs, newest first. */
export interface LogPage {
  entries: RequestLogEntry[];
  /** Position of the last entry of a full page; null when there is no next. */
  next_cursor: LogCursor | null;
}

/**
 * One attempt of a request (D49): the gateway's taxonomy outcome plus the
 * provider's own status, code, and bounded redacted text, with the failed
 * attempt's target names joined server-side (D64).
 */
export interface LogAttempt {
  id: number;
  request_id: string;
  occurred_at: string;
  offering_id: string;
  provider_id: string | null;
  provider_name: string | null;
  /** The OpenRouter upstream provider slug the attempt used (D71). */
  route: string | null;
  model_id: string | null;
  model_canonical_name: string | null;
  model_upstream_model_id: string | null;
  credential_id: string | null;
  credential_name: string | null;
  /** Taxonomy code; null when the attempt completed. */
  outcome: string | null;
  upstream_status: number | null;
  provider_error_code: string | null;
  error_detail: string | null;
  latency_ms: number | null;
  ttft_ms: number | null;
  output_tokens: number | null;
}

/** One provider's failed attempts in the dashboard window (D49). */
export interface ErrorSummaryRow {
  provider_id: string;
  provider_name: string;
  /** Failed attempts, including ones failover later recovered. */
  errors: number;
  /** `occurred_at` of the most recent failure. */
  last_at: string;
}
