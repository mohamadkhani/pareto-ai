import {
  ChangeDetectionStrategy,
  Component,
  DestroyRef,
  computed,
  inject,
  signal,
} from '@angular/core';
import { ActivatedRoute, RouterLink } from '@angular/router';
import { AuthService } from '../auth/auth.service';
import { CatalogService } from '../catalog/catalog.service';
import type { Provider } from '../catalog/catalog.types';
import { describeError, isForbidden } from '../catalog/errors';
import { formatTime, formatUsdPrecise } from '../catalog/format';
import { DecisionPanel } from '../routing/decision-panel';
import { parseDecision } from '../routing/routing.types';
import { type BadgeTone, UiBadge } from '../ui/badge';
import { UiBanner } from '../ui/banner';
import { UiButton } from '../ui/button';
import { type ComboboxOption, UiCombobox } from '../ui/combobox';
import { UiEmpty } from '../ui/empty';
import { UiField } from '../ui/field';
import { UiInput } from '../ui/input';
import { UiLinkButton } from '../ui/link-button';
import { UiSelect } from '../ui/select';
import { UiSpinner } from '../ui/spinner';
import { UiTable } from '../ui/table';
import { UsersService } from '../users/users.service';
import type { UserView } from '../users/users.types';
import { UsageService } from './usage.service';
import type { LiveLogEvent, LogAttempt, LogCursor, LogPage, RequestLogEntry } from './usage.types';

const PAGE_SIZE = 50;
const REQUEST_ID_DEBOUNCE_MS = 250;

/** Taxonomy codes an operator can filter on (D49). */
const ERROR_CLASSES = [
  'invalid_request',
  'upstream_auth',
  'upstream_quota',
  'upstream_rate_limited',
  'upstream_timeout',
  'upstream_stream_failed',
  'upstream_error',
  'internal',
] as const;

/** Settled statuses worth filtering on, including the common failures. */
const STATUSES = [200, 400, 401, 402, 403, 404, 422, 429, 500, 502, 503, 504] as const;

/**
 * The gateway's own pre-send refusals, keyed by settled status: the label, tone
 * and tooltip that name the refusal, and the taxonomy class that proves the
 * status is that refusal rather than something else.
 */
const GATEWAY_REFUSALS: ReadonlyMap<
  number,
  { code: string; label: string; tone: BadgeTone; title: string }
> = new Map([
  [
    402,
    {
      code: 'budget_exceeded',
      label: '402 budget',
      tone: 'danger',
      title: 'Refused: budget exceeded',
    },
  ],
  [
    429,
    {
      code: 'token_cap_exceeded',
      label: '429 cap',
      tone: 'warning',
      title: 'Refused: token cap exceeded',
    },
  ],
  [
    403,
    { code: 'access_denied', label: '403 access', tone: 'danger', title: 'Refused: access denied' },
  ],
]);

/** One settled-status badge: what it reads, its tone, and its tooltip. */
interface StatusBadge {
  label: string;
  tone: BadgeTone;
  title: string | null;
}

/**
 * The badge for a settled status (D64). A refusal is named only when the row's
 * taxonomy class is the gateway denial for that status — an upstream 429 is not
 * the token cap, and calling it one contradicts the origin error the same row
 * shows. Anything else gets the bare status, `—` when there is none.
 */
function statusBadgeOf(entry: RequestLogEntry): StatusBadge | null {
  if (entry.lifecycle === 'in_flight') {
    return {
      label: 'in flight',
      tone: 'info',
      title: 'Request is currently executing',
    };
  }
  if (entry.status === null) {
    return null;
  }
  const refusal = GATEWAY_REFUSALS.get(entry.status);
  if (refusal !== undefined && entry.error_class === refusal.code) {
    return { label: refusal.label, tone: refusal.tone, title: refusal.title };
  }
  return {
    label: String(entry.status),
    tone: entry.status >= 400 ? 'danger' : 'success',
    title: null,
  };
}

/** The request log: metadata and settled usage, never bodies. Admin only. */
@Component({
  selector: 'app-logs',
  imports: [
    DecisionPanel,
    RouterLink,
    UiBadge,
    UiBanner,
    UiButton,
    UiCombobox,
    UiEmpty,
    UiField,
    UiInput,
    UiLinkButton,
    UiSelect,
    UiSpinner,
    UiTable,
  ],
  templateUrl: './logs.html',
  styleUrl: './logs.sass',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class Logs {
  private readonly auth = inject(AuthService);
  private readonly usageService = inject(UsageService);
  private readonly usersService = inject(UsersService);
  private readonly catalog = inject(CatalogService);
  private readonly route = inject(ActivatedRoute);
  private readonly destroyRef = inject(DestroyRef);

  protected readonly users = signal<UserView[]>([]);
  protected readonly providers = signal<Provider[]>([]);
  protected readonly entries = signal<RequestLogEntry[]>([]);
  protected readonly userFilter = signal<string>('');
  protected readonly statusFilter = signal<string>('');
  protected readonly classFilter = signal<string>('');
  protected readonly providerFilter = signal<string>('');
  protected readonly requestIdFilter = signal<string>('');
  protected readonly routeFilter = signal<string>('');
  protected readonly loading = signal(false);
  protected readonly loadingMore = signal(false);
  protected readonly loadError = signal<string | null>(null);
  protected readonly forbidden = signal(false);
  protected readonly actionError = signal<string | null>(null);
  /** The server's `next_cursor`; null once paging has ended. */
  private readonly nextCursor = signal<LogCursor | null>(null);
  protected readonly hasMore = computed(() => this.nextCursor() !== null);
  protected readonly errorClasses = ERROR_CLASSES;
  protected readonly statuses = STATUSES;
  private liveStream: { close(): void } | null = null;
  private requestIdDebounceTimer: ReturnType<typeof setTimeout> | null = null;

  /** Searchable user filter options; the empty value is "All users". */
  protected readonly userOptions = computed<ComboboxOption[]>(() => [
    { value: '', label: 'All users' },
    ...this.users().map((user) => ({ value: user.id, label: user.email })),
  ]);

  /** Searchable provider filter options; the empty value is "All providers". */
  protected readonly providerOptions = computed<ComboboxOption[]>(() => [
    { value: '', label: 'All providers' },
    ...this.providers().map((provider) => ({ value: provider.id, label: provider.name })),
  ]);

  /**
   * Upstream-provider filter options (D71): the routes seen in the loaded page.
   * The selected route is always kept so filtering by one does not hide its own
   * option, and the empty value is "All upstream providers".
   */
  protected readonly routeOptions = computed<ComboboxOption[]>(() => {
    const seen = new Set<string>();
    for (const entry of this.entries()) {
      if (entry.route !== null && entry.route !== '') {
        seen.add(entry.route);
      }
    }
    const selected = this.routeFilter();
    if (selected !== '' && !seen.has(selected)) {
      seen.add(selected);
    }
    return [
      { value: '', label: 'All upstream providers' },
      ...[...seen].sort().map((route) => ({ value: route, label: route })),
    ];
  });

  /** The entry whose details are open. */
  protected readonly expandedId = signal<string | null>(null);
  private readonly entryById = computed(
    () => new Map(this.entries().map((entry) => [entry.request_id, entry])),
  );
  /** Lazy-loaded `decision_json` strings keyed by `request_id`. */
  private readonly decisionByRequest = signal<ReadonlyMap<string, string | null>>(new Map());
  protected readonly decisionLoading = signal<string | null>(null);

  /** The parsed `decision_json` of the expanded entry; null when unreadable. */
  protected readonly expandedDecision = computed(() => {
    const id = this.expandedId();
    if (id === null) {
      return null;
    }
    const inline = this.entryById().get(id)?.decision_json ?? null;
    const raw = inline ?? this.decisionByRequest().get(id) ?? null;
    return parseDecision(raw);
  });

  /** Attempts per request id, loaded the first time a row is opened (D49). */
  private readonly attemptsByRequest = signal<ReadonlyMap<string, LogAttempt[]>>(new Map());
  protected readonly attemptsLoading = signal<string | null>(null);
  protected readonly expandedAttempts = computed(
    () => this.attemptsByRequest().get(this.expandedId() ?? '') ?? [],
  );

  protected readonly formatTime = formatTime;

  constructor() {
    this.destroyRef.onDestroy(() => {
      this.liveStream?.close();
      this.liveStream = null;
      if (this.requestIdDebounceTimer !== null) {
        clearTimeout(this.requestIdDebounceTimer);
        this.requestIdDebounceTimer = null;
      }
    });
    // Non-admins never call the API: it would answer 403 and the read is audited.
    if (this.auth.isAdmin()) {
      // The dashboard's error card links here with `?provider=<id>`.
      this.providerFilter.set(this.route.snapshot.queryParamMap.get('provider') ?? '');
      this.requestIdFilter.set(this.route.snapshot.queryParamMap.get('request_id') ?? '');
      void this.reload();
      this.openLiveStream();
      void this.usersService
        .list()
        .then((users) => this.users.set(users))
        .catch((err: unknown) => {
          this.actionError.set(describeError(err, 'Loading accounts failed.'));
        });
      void this.catalog
        .listProviders()
        .then((providers) => this.providers.set(providers))
        .catch((err: unknown) => {
          this.actionError.set(describeError(err, 'Loading providers failed.'));
        });
    } else {
      this.forbidden.set(true);
    }
  }

  private openLiveStream(afterRequestId?: string): void {
    this.liveStream?.close();
    this.liveStream = this.usageService.streamLogs((event) => this.onLiveEvent(event), {
      afterRequestId,
      onLagged: () => {
        void this.catchUpNewest();
      },
      onReconnect: () => {
        void this.catchUpNewest();
      },
    });
  }

  private async catchUpNewest(): Promise<void> {
    const newestSettled = this.entries().find((e) => e.lifecycle !== 'in_flight');
    if (!newestSettled) {
      await this.reload();
      return;
    }
    try {
      const page = await this.usageService.listLogs({
        ...this.query(),
        afterRequestId: newestSettled.request_id,
      });
      if (page.next_cursor !== null) {
        // More than one page arrived during the gap; reload the first page cleanly.
        await this.reload();
        return;
      }
      for (let i = page.entries.length - 1; i >= 0; i -= 1) {
        this.upsertLiveEntry(page.entries[i]);
      }
    } catch {
      // Best-effort catch-up.
    }
  }

  private onLiveEvent(event: LiveLogEvent): void {
    const entry: RequestLogEntry = {
      ...event.entry,
      lifecycle: event.kind === 'started' ? 'in_flight' : 'settled',
    };
    this.upsertLiveEntry(entry);
    // If an operator already has this row expanded when it transitions from
    // in_flight to settled, refresh its decision and attempts.
    if (event.kind === 'settled' && this.expandedId() === entry.request_id) {
      const nextDecisions = new Map(this.decisionByRequest());
      nextDecisions.delete(entry.request_id);
      this.decisionByRequest.set(nextDecisions);
      const nextAttempts = new Map(this.attemptsByRequest());
      nextAttempts.delete(entry.request_id);
      this.attemptsByRequest.set(nextAttempts);
      void Promise.all([this.ensureAttempts(entry.request_id), this.ensureDecision(entry)]);
    }
  }

  private upsertLiveEntry(entry: RequestLogEntry): void {
    const current = this.entries();
    const index = current.findIndex((item) => item.request_id === entry.request_id);
    if (!this.matchesActiveFilters(entry)) {
      if (index !== -1) {
        const copy = current.slice();
        copy.splice(index, 1);
        this.entries.set(copy);
      }
      return;
    }
    if (index !== -1) {
      const copy = current.slice();
      copy[index] = {
        ...copy[index],
        ...entry,
        decision_json: entry.decision_json ?? copy[index].decision_json,
      };
      this.entries.set(copy);
      return;
    }
    // Insert in descending ULID `request_id` order near the top of the table.
    const copy = current.slice();
    const insertAt = copy.findIndex((item) => item.request_id < entry.request_id);
    if (insertAt === -1) {
      copy.unshift(entry);
    } else {
      copy.splice(insertAt, 0, entry);
    }
    this.entries.set(copy);
  }

  private matchesActiveFilters(entry: RequestLogEntry): boolean {
    const user = this.userFilter();
    if (user !== '' && entry.user_id !== user) {
      return false;
    }
    const provider = this.providerFilter();
    if (provider !== '' && entry.provider_id !== provider) {
      return false;
    }
    const status = this.statusFilter();
    if (status !== '' && entry.status !== Number(status)) {
      return false;
    }
    const errorClass = this.classFilter();
    if (errorClass !== '' && entry.error_class !== errorClass) {
      return false;
    }
    const reqFilter = this.requestIdFilter().trim().toUpperCase();
    if (reqFilter !== '') {
      const idMatch = entry.request_id.toUpperCase().startsWith(reqFilter);
      const clientMatch = (entry.client_request_id ?? '').toUpperCase().startsWith(reqFilter);
      if (!idMatch && !clientMatch) {
        return false;
      }
    }
    return true;
  }

  protected async reload(): Promise<void> {
    this.loading.set(true);
    this.loadError.set(null);
    try {
      const page = await this.usageService.listLogs(this.query());
      this.entries.set(page.entries);
      this.nextCursor.set(this.cursorOf(page));
      this.expandedId.set(null);
    } catch (err) {
      this.handleError(err);
    } finally {
      this.loading.set(false);
    }
  }

  protected async loadMore(): Promise<void> {
    const cursor = this.nextCursor();
    if (cursor === null || this.loadingMore()) {
      return;
    }
    this.loadingMore.set(true);
    this.loadError.set(null);
    try {
      // The composite cursor keeps entries that share one millisecond in order.
      const page = await this.usageService.listLogs({ ...this.query(), cursor });
      this.entries.set([...this.entries(), ...page.entries]);
      this.nextCursor.set(this.cursorOf(page));
    } catch (err) {
      this.handleError(err);
    } finally {
      this.loadingMore.set(false);
    }
  }

  protected onUserFilterChange(value: string): void {
    this.userFilter.set(value);
    void this.reload();
  }

  protected onStatusFilterChange(value: string): void {
    this.statusFilter.set(value);
    void this.reload();
  }

  protected onClassFilterChange(value: string): void {
    this.classFilter.set(value);
    void this.reload();
  }

  protected onProviderFilterChange(value: string): void {
    this.providerFilter.set(value);
    void this.reload();
  }

  protected onRequestIdFilterChange(value: string | number | null): void {
    this.requestIdFilter.set(value === null ? '' : String(value));
    if (this.requestIdDebounceTimer !== null) {
      clearTimeout(this.requestIdDebounceTimer);
    }
    this.requestIdDebounceTimer = setTimeout(() => {
      this.requestIdDebounceTimer = null;
      void this.reload();
    }, REQUEST_ID_DEBOUNCE_MS);
  }

  protected isInFlight(entry: RequestLogEntry): boolean {
    return entry.lifecycle === 'in_flight';
  }

  protected onRouteFilterChange(value: string): void {
    this.routeFilter.set(value);
    void this.reload();
  }

  /**
   * Narrows the log to the provider that served one row (the Provider cell).
   * Reuses the existing filter so the operator stays in context; the control
   * and the URL-less state agree because both drive `providerFilter`.
   */
  protected filterByProvider(providerId: string | null): void {
    if (providerId === null || providerId === this.providerFilter()) {
      return;
    }
    this.providerFilter.set(providerId);
    void this.reload();
  }

  /**
   * Narrows the log to the upstream provider (route) that served one row (D71).
   * The provider cell shows both the provider row and the pinned route slug.
   */
  protected filterByRoute(route: string | null): void {
    if (route === null || route === '' || route === this.routeFilter()) {
      return;
    }
    this.routeFilter.set(route);
    void this.reload();
  }

  /** Paging ends on a short page or when the server omits `next_cursor`. */
  private cursorOf(page: LogPage): LogCursor | null {
    return page.entries.length < PAGE_SIZE ? null : page.next_cursor;
  }

  private query(): {
    limit: number;
    user?: string;
    status?: number;
    errorClass?: string;
    provider?: string;
    requestId?: string;
    route?: string;
  } {
    const reqId = this.requestIdFilter().trim();
    return {
      limit: PAGE_SIZE,
      ...(this.userFilter() === '' ? {} : { user: this.userFilter() }),
      ...(this.statusFilter() === '' ? {} : { status: Number(this.statusFilter()) }),
      ...(this.classFilter() === '' ? {} : { errorClass: this.classFilter() }),
      ...(this.providerFilter() === '' ? {} : { provider: this.providerFilter() }),
      ...(reqId === '' ? {} : { requestId: reqId }),
      ...(this.routeFilter() === '' ? {} : { route: this.routeFilter() }),
    };
  }

  /**
   * A row that consumed nothing is highlighted and its cost reads '—': the
   * gateway refused the request before forwarding (402 budget, 429 cap, 403
   * access), or the upstream failed before any stream opened (see
   * `usage.types.ts`). The status alone decides this, because the ledger books
   * both as a refusal; the badge's wording is decided separately by
   * [`Logs.statusBadge`], which can tell the two apart.
   */
  protected isMoneyEvent(entry: RequestLogEntry): boolean {
    return entry.status === 402 || entry.status === 403 || entry.status === 429;
  }

  /** The badge for this row's settled status; see [`statusBadgeOf`]. */
  protected statusBadge(entry: RequestLogEntry): StatusBadge | null {
    return statusBadgeOf(entry);
  }

  /**
   * Whether the row carries a provider-side origin (D64): the provider's own HTTP
   * status, its error code, or its bounded redacted message. The gateway's own
   * pre-send refusals and rejections set none of the three, so the block stays
   * closed for them — and a provider failure whose class happens to share a name
   * with a gateway one (both use `invalid_request`) still shows its origin.
   */
  protected hasOriginError(entry: RequestLogEntry): boolean {
    return (
      entry.upstream_status !== null ||
      entry.provider_error_code !== null ||
      entry.error_detail !== null
    );
  }

  /** Opens/closes the details of one entry and loads its attempts and decision on demand. */
  protected async toggleDetails(entry: RequestLogEntry): Promise<void> {
    const open = this.expandedId() === entry.request_id;
    this.expandedId.set(open ? null : entry.request_id);
    if (!open) {
      await Promise.all([this.ensureAttempts(entry.request_id), this.ensureDecision(entry)]);
    }
  }

  private async ensureDecision(entry: RequestLogEntry): Promise<void> {
    if (entry.decision_json !== null || this.decisionByRequest().has(entry.request_id)) {
      return;
    }
    this.decisionLoading.set(entry.request_id);
    try {
      const decisionJson = await this.usageService.getDecision(entry.request_id);
      const next = new Map(this.decisionByRequest());
      next.set(entry.request_id, decisionJson);
      this.decisionByRequest.set(next);
    } catch {
      const next = new Map(this.decisionByRequest());
      next.set(entry.request_id, null);
      this.decisionByRequest.set(next);
    } finally {
      this.decisionLoading.set(null);
    }
  }

  private async ensureAttempts(requestId: string): Promise<void> {
    if (this.attemptsByRequest().has(requestId)) {
      return;
    }
    this.attemptsLoading.set(requestId);
    try {
      const attempts = await this.usageService.listAttempts(requestId);
      const next = new Map(this.attemptsByRequest());
      next.set(requestId, attempts);
      this.attemptsByRequest.set(next);
    } catch (err) {
      this.actionError.set(describeError(err, 'Loading the request attempts failed.'));
    } finally {
      this.attemptsLoading.set(null);
    }
  }

  /**
   * True when the ledger booked an amount for the row and it is not a pre-send
   * refusal (D64). A refusal consumed nothing and reads '—' rather than a
   * silent `$0.00`; an unpriced request booked no amount at all (D10), so both
   * show a dash.
   */
  protected hasCost(entry: RequestLogEntry): boolean {
    return !this.isMoneyEvent(entry) && entry.cost_usd !== null;
  }

  /**
   * Cost text for the row: the settled amount with adaptive precision, so a
   * sub-cent request does not collapse to `$0.00` (D64); '—' when there is no
   * amount (refusal, unpriced).
   */
  protected costText(entry: RequestLogEntry): string {
    return this.hasCost(entry) ? formatUsdPrecise(entry.cost_usd) : '—';
  }

  /**
   * The provider's own cost for the row (OpenRouter's `usage.cost`), or '—'
   * when it did not report one. Observational: the Cost column above is the
   * number budgets and reports enforce.
   */
  protected reportedCostText(entry: RequestLogEntry): string {
    const reported = this.reportedCost(entry);
    return reported === null ? '—' : formatUsdPrecise(reported);
  }

  /**
   * The reported cost as a usable number. `undefined` (a payload from a host
   * that predates the field) and non-finite values are unknown, never `NaN`.
   */
  private reportedCost(entry: RequestLogEntry): number | null {
    const value = entry.reported_cost_usd;
    return typeof value === 'number' && Number.isFinite(value) ? value : null;
  }

  /** `reported − computed`, or `null` unless both numbers exist. */
  private costDelta(entry: RequestLogEntry): number | null {
    const reported = this.reportedCost(entry);
    if (this.isMoneyEvent(entry) || entry.cost_usd === null || reported === null) {
      return null;
    }
    // Round away binary-float noise: 0.11 − 0.12 must read as one cent, not
    // as a sub-cent value with a different precision rule.
    return Math.round((reported - entry.cost_usd) * 1e6) / 1e6;
  }

  /** Signed difference from the computed cost, '' when unknown or zero. */
  protected deltaText(entry: RequestLogEntry): string {
    const delta = this.costDelta(entry);
    if (delta === null || delta === 0) {
      return '';
    }
    return `${delta > 0 ? '+' : '−'}${formatUsdPrecise(Math.abs(delta))}`;
  }

  /** Signed percentage of the computed cost; '' when it is unknown or zero. */
  protected deltaPercent(entry: RequestLogEntry): string {
    const delta = this.costDelta(entry);
    if (delta === null || delta === 0 || entry.cost_usd === null || entry.cost_usd === 0) {
      return '';
    }
    return `${delta > 0 ? '+' : '−'}${Math.abs((delta / entry.cost_usd) * 100).toFixed(1)}%`;
  }

  /** True when the provider charged more than we computed (our price is low). */
  protected deltaOver(entry: RequestLogEntry): boolean {
    return (this.costDelta(entry) ?? 0) > 0;
  }

  /**
   * The largest value each graph column scales against, over the rows currently
   * loaded (D64). Every metric column draws the same bar, so scaling each to its
   * own column keeps one column's numbers comparable with each other — the
   * question a scan of that column asks.
   */
  private readonly graphScale = computed(() => {
    const rows = this.entries();
    const largest = (pick: (entry: RequestLogEntry) => number | null): number =>
      rows.reduce((value, entry) => Math.max(value, pick(entry) ?? 0), 0);
    return {
      inputTokens: largest((entry) => entry.input_tokens),
      outputTokens: largest((entry) => entry.output_tokens),
      latency: largest((entry) => entry.latency_ms),
      cost: largest((entry) => (this.hasCost(entry) ? entry.cost_usd : null)),
    };
  });

  /**
   * One bar's fill, as a 0–100 share of the largest value in its column (D64).
   * A missing value, a zero row, or an all-zero column fills nothing.
   */
  private percentOf(value: number | null, scale: number): number {
    if (value === null || value <= 0 || scale <= 0) {
      return 0;
    }
    return Number(Math.min(100, (value / scale) * 100).toFixed(2));
  }

  protected inputTokensPercent(entry: RequestLogEntry): number {
    return this.percentOf(entry.input_tokens, this.graphScale().inputTokens);
  }

  protected outputTokensPercent(entry: RequestLogEntry): number {
    return this.percentOf(entry.output_tokens, this.graphScale().outputTokens);
  }

  protected latencyPercent(entry: RequestLogEntry): number {
    return this.percentOf(entry.latency_ms, this.graphScale().latency);
  }

  protected costPercent(entry: RequestLogEntry): number {
    return this.percentOf(this.hasCost(entry) ? entry.cost_usd : null, this.graphScale().cost);
  }

  /**
   * The resolved model's display text: `canonical · upstream`, with the
   * upstream id shown only when it differs from the canonical name (D64).
   * '—' when no model resolved (a pre-send refusal, or a deleted row).
   */
  protected resolvedModelText(entry: RequestLogEntry): string {
    const canonical = entry.model_canonical_name;
    if (canonical === null) {
      return '—';
    }
    const upstream = entry.model_upstream_model_id;
    return upstream !== null && upstream !== canonical ? `${canonical} · ${upstream}` : canonical;
  }

  /**
   * True when the requested model is worth its own line: the client asked for
   * something other than the canonical model that served, so a rewrite or an
   * alias is visible (D64).
   */
  protected showsRequestedModel(entry: RequestLogEntry): boolean {
    return entry.requested_model !== null && entry.requested_model !== entry.model_canonical_name;
  }

  /** One attempt's target model, same `canonical · upstream` shape (D64). */
  protected attemptModelText(attempt: LogAttempt): string {
    const canonical = attempt.model_canonical_name;
    if (canonical === null) {
      return '—';
    }
    const upstream = attempt.model_upstream_model_id;
    return upstream !== null && upstream !== canonical ? `${canonical} · ${upstream}` : canonical;
  }

  /**
   * Input tokens on the first line, output tokens under it (D64). A line whose
   * own count is unknown shows a dash: a missing count is never a measured zero.
   * The second line renders only when at least one count exists (the template).
   */
  protected inputTokensText(entry: RequestLogEntry): string {
    return entry.input_tokens === null ? '—' : `${entry.input_tokens} in`;
  }

  protected outputTokensText(entry: RequestLogEntry): string {
    return entry.output_tokens === null ? '—' : `${entry.output_tokens} out`;
  }

  protected userName(id: string | null): string {
    if (id === null) {
      return '—';
    }
    return this.users().find((user) => user.id === id)?.email ?? id;
  }

  /** `open_for_ms` is relative; show it as seconds still to wait, not a time. */
  protected attemptStatus(attempt: LogAttempt): string {
    return attempt.upstream_status === null ? '—' : String(attempt.upstream_status);
  }

  private handleError(err: unknown): void {
    if (isForbidden(err)) {
      this.forbidden.set(true);
      return;
    }
    this.loadError.set(describeError(err, 'Loading the request log failed.'));
  }
}
