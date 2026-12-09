import { Injectable } from '@angular/core';
import { requestJson } from '../api';
import type {
  ErrorSummaryRow,
  LiveLogEvent,
  LogAttempt,
  LogCursor,
  LogDecisionResponse,
  LogPage,
  MyUsageReport,
  RequestLogEntry,
  UsageGroupBy,
  UsageReport,
} from './usage.types';

interface LogListResponse {
  entries: RequestLogEntry[];
  next_cursor?: LogCursor;
}

/** One report's inclusive date range, as `YYYY-MM-DD` day keys. */
export interface UsageRange {
  /** Inclusive start day; omitted means "from the beginning". */
  from?: string;
  /** Inclusive end day; omitted means "up to today". */
  to?: string;
}

/** The admin report's narrowing options. */
export interface AdminUsageQuery extends UsageRange {
  /** Narrow to one user id; omitted aggregates every account. */
  user?: string;
  /** Defaults to `day` server-side. */
  groupBy?: UsageGroupBy;
}

/** Filters for one page of request logs. */
export interface LogQuery {
  /** Maximum entries to return (1–200); the server defaults to 50. */
  limit: number;
  /** The previous page's `next_cursor` (`before_request_id`). */
  cursor?: LogCursor;
  /** Catch-up lower bound: only entries with `request_id > afterRequestId`. */
  afterRequestId?: string;
  /** Prefix or exact filter on `request_id` or `client_request_id`. */
  requestId?: string;
  /** Narrow to one user id. */
  user?: string;
  /** Exact settled status, e.g. `502`. */
  status?: number;
  /** Taxonomy code, e.g. `upstream_auth`. */
  errorClass?: string;
  /** Narrow to one provider id. */
  provider?: string;
  /** Narrow to one offering id. */
  offering?: string;
  /** Narrow to one OpenRouter route slug (D71). */
  route?: string;
}

/** Read access to the usage reports and the request logs. */
@Injectable({ providedIn: 'root' })
export class UsageService {
  /** The caller's own report (`GET /api/usage/me`): totals plus daily rows. */
  myUsage(range: UsageRange = {}): Promise<MyUsageReport> {
    return requestJson<MyUsageReport>(`/api/usage/me${queryString(range)}`);
  }

  /** The admin aggregate (`GET /api/usage`), grouped by day, user, offering, or credential. */
  adminUsage(query: AdminUsageQuery = {}): Promise<UsageReport> {
    const params = new URLSearchParams();
    if (query.user !== undefined) {
      params.set('user', query.user);
    }
    if (query.from !== undefined) {
      params.set('from', query.from);
    }
    if (query.to !== undefined) {
      params.set('to', query.to);
    }
    if (query.groupBy !== undefined) {
      params.set('group_by', query.groupBy);
    }
    const search = params.toString();
    return requestJson<UsageReport>(search === '' ? '/api/usage' : `/api/usage?${search}`);
  }

  /**
   * Loads one page of request logs, newest first, ordered by monotonic ULID
   * `request_id DESC`. `cursor` sends `before_request_id` so paging uses the
   * primary key index directly. Admin only.
   */
  async listLogs(query: LogQuery): Promise<LogPage> {
    const params = new URLSearchParams({ limit: String(query.limit) });
    if (query.cursor !== undefined) {
      params.set('before_request_id', query.cursor.before_request_id);
    }
    if (query.afterRequestId !== undefined) {
      params.set('after_request_id', query.afterRequestId);
    }
    if (query.requestId !== undefined && query.requestId.trim() !== '') {
      params.set('request_id', query.requestId.trim());
    }
    if (query.user !== undefined) {
      params.set('user', query.user);
    }
    if (query.status !== undefined) {
      params.set('status', String(query.status));
    }
    if (query.errorClass !== undefined) {
      params.set('error_class', query.errorClass);
    }
    if (query.provider !== undefined) {
      params.set('provider', query.provider);
    }
    if (query.offering !== undefined) {
      params.set('offering', query.offering);
    }
    if (query.route !== undefined) {
      params.set('route', query.route);
    }
    const response = await requestJson<LogListResponse>(`/api/logs?${params.toString()}`);
    return { entries: response.entries, next_cursor: response.next_cursor ?? null };
  }

  /** Loads the routing decision (`decision_json`) of one request on demand. Admin only. */
  async getDecision(requestId: string): Promise<string | null> {
    const response = await requestJson<LogDecisionResponse>(
      `/api/logs/${encodeURIComponent(requestId)}/decision`,
    );
    return response.decision_json;
  }

  /** Every attempt of one request, oldest first (D49). Admin only. */
  async listAttempts(requestId: string): Promise<LogAttempt[]> {
    return requestJson<LogAttempt[]>(`/api/logs/${encodeURIComponent(requestId)}/attempts`);
  }

  /**
   * Opens a live SSE connection to `/api/logs/stream`. When `EventSource` is
   * unavailable (for example in unit-test environments that do not stub it),
   * returns a no-op handle.
   */
  streamLogs(
    onEvent: (event: LiveLogEvent) => void,
    options: {
      afterRequestId?: string;
      onLagged?: () => void;
      onReconnect?: () => void;
    } = {},
  ): { close(): void } {
    if (typeof EventSource === 'undefined') {
      return { close: () => undefined };
    }
    const params = new URLSearchParams();
    if (options.afterRequestId !== undefined && options.afterRequestId !== '') {
      params.set('after_request_id', options.afterRequestId);
    }
    const qs = params.toString();
    const url = qs === '' ? '/api/logs/stream' : `/api/logs/stream?${qs}`;
    const source = new EventSource(url, { withCredentials: true });
    let openedOnce = false;
    source.addEventListener('open', () => {
      if (openedOnce) {
        options.onReconnect?.();
      }
      openedOnce = true;
    });
    const handle = (raw: MessageEvent<string>): void => {
      try {
        const parsed = JSON.parse(raw.data) as LiveLogEvent;
        if (parsed && typeof parsed === 'object' && parsed.entry) {
          onEvent(parsed);
        }
      } catch {
        // Ignore malformed frames.
      }
    };
    source.addEventListener('started', handle as EventListener);
    source.addEventListener('settled', handle as EventListener);
    if (options.onLagged !== undefined) {
      const onLagged = options.onLagged;
      source.addEventListener('lagged', () => onLagged());
    }
    return {
      close: () => source.close(),
    };
  }

  /** Failed attempts per provider in the last `hours` (D49). Admin only. */
  async errorSummary(hours = 24): Promise<ErrorSummaryRow[]> {
    return requestJson<ErrorSummaryRow[]>(`/api/errors/summary?hours=${hours}`);
  }
}

/** Appends `?from=&to=` when the range carries any bound. */
function queryString(range: UsageRange): string {
  const params = new URLSearchParams();
  if (range.from !== undefined) {
    params.set('from', range.from);
  }
  if (range.to !== undefined) {
    params.set('to', range.to);
  }
  const search = params.toString();
  return search === '' ? '' : `?${search}`;
}
