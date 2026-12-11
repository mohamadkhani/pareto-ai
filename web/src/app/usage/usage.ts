import { ChangeDetectionStrategy, Component, computed, inject, signal } from '@angular/core';
import { AuthService } from '../auth/auth.service';
import { describeError, isForbidden } from '../catalog/errors';
import { formatUsd, formatUsdPrecise } from '../catalog/format';
import { UiBadge } from '../ui/badge';
import { UiBanner } from '../ui/banner';
import { UiButton } from '../ui/button';
import { UiCard } from '../ui/card';
import { UiEmpty } from '../ui/empty';
import { UiField } from '../ui/field';
import { UiInput } from '../ui/input';
import { UiSelect } from '../ui/select';
import { UiTable } from '../ui/table';
import { type TabItem, UiTabs } from '../ui/tabs';
import { UsersService } from '../users/users.service';
import type { UserView } from '../users/users.types';
import { UsageService } from './usage.service';
import type {
  ReportedCostCounters,
  UsageCounters,
  UsageDay,
  UsageGroup,
  UsageGroupBy,
  UsageReport,
  MyUsageReport,
} from './usage.types';

/** One rendered row: stable key, primary label, optional secondary detail. */
interface RowView {
  key: string;
  label: string;
  detail: string | null;
  totals: UsageCounters;
  /** Admin aggregate only; `null` on the self report. */
  reported: ReportedCostCounters | null;
}

/** Which report is loaded: the caller's own, or an admin aggregate. */
type Scope = 'me' | 'all' | string;

/** Turns a self-report's day rows into display rows. */
function dayRows(report: MyUsageReport): RowView[] {
  return report.days.map((day: UsageDay) => ({
    key: day.day,
    label: day.day,
    detail: null,
    totals: day,
    reported: null,
  }));
}

/** Turns an aggregate's group rows into display rows for the active grouping. */
function groupRows(report: UsageReport, groupBy: UsageGroupBy): RowView[] {
  return report.groups.map((group: UsageGroup) => groupRow(group, groupBy));
}

function groupRow(group: UsageGroup, groupBy: UsageGroupBy): RowView {
  const reported = {
    reported_cost_usd: group.reported_cost_usd,
    reported_cost_requests: group.reported_cost_requests,
  };
  // `''` (not null) is what the rollup stores for a deleted user, offering,
  // or credential; the joined display names are null in that case.
  switch (groupBy) {
    case 'day':
      return {
        key: group.day || '—',
        label: group.day || '—',
        detail: null,
        totals: group,
        reported,
      };
    case 'user':
      return {
        key: group.email || group.user_id || '—',
        label: group.email || group.user_id || '—',
        detail: null,
        totals: group,
        reported,
      };
    case 'offering': {
      const detail = [group.provider_name, group.route].filter(
        (part): part is string => part !== null && part !== '',
      );
      return {
        key: group.offering_id || '—',
        label: group.model_canonical_name || group.offering_id || '—',
        detail: detail.length === 0 ? null : detail.join(' · '),
        totals: group,
        reported,
      };
    }
    case 'credential':
      return {
        key: group.credential_id || '—',
        label: group.credential_name || group.credential_id || '—',
        detail: group.provider_name || null,
        totals: group,
        reported,
      };
  }
}

/** Column header for each admin grouping. */
const GROUP_HEADERS: Record<UsageGroupBy, string> = {
  day: 'Day',
  user: 'User',
  offering: 'Offering',
  credential: 'Credential',
};

/** Usage reports: what was spent, by day, user, offering, or credential. */
@Component({
  selector: 'app-usage',
  imports: [
    UiBadge,
    UiBanner,
    UiButton,
    UiCard,
    UiEmpty,
    UiField,
    UiInput,
    UiSelect,
    UiTable,
    UiTabs,
  ],
  templateUrl: './usage.html',
  styleUrl: './usage.sass',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class Usage {
  private readonly auth = inject(AuthService);
  private readonly usageService = inject(UsageService);
  private readonly usersService = inject(UsersService);

  protected readonly isAdmin = this.auth.isAdmin;
  protected readonly users = signal<UserView[]>([]);
  protected readonly scope = signal<Scope>('me');
  protected readonly groupBy = signal<UsageGroupBy>('day');
  protected readonly from = signal('');
  protected readonly to = signal('');
  protected readonly totals = signal<UsageCounters | null>(null);
  /**
   * The admin aggregate's provider-reported counters; `null` for the
   * self report, which never receives them.
   */
  protected readonly reportedTotals = signal<ReportedCostCounters | null>(null);
  protected readonly rows = signal<RowView[]>([]);
  protected readonly loading = signal(false);
  protected readonly loadError = signal<string | null>(null);
  protected readonly forbidden = signal(false);
  protected readonly actionError = signal<string | null>(null);

  protected readonly formatUsd = formatUsd;
  /** Tabs shown for the admin aggregate's grouping. */
  protected readonly groupTabs: readonly TabItem[] = [
    { id: 'day', label: 'Day' },
    { id: 'user', label: 'User' },
    { id: 'offering', label: 'Offering' },
    { id: 'credential', label: 'Credential' },
  ];

  /** The row-label column header follows the active report. */
  protected readonly keyHeader = computed(() =>
    this.scope() === 'me' ? 'Day' : GROUP_HEADERS[this.groupBy()],
  );

  constructor() {
    if (this.auth.isAdmin()) {
      void this.usersService
        .list()
        .then((users) => this.users.set(users))
        .catch((err: unknown) => {
          this.actionError.set(describeError(err, 'Loading accounts failed.'));
        });
    }
    void this.reload();
  }

  protected async reload(): Promise<void> {
    this.loading.set(true);
    this.loadError.set(null);
    try {
      const range = { from: this.from() || undefined, to: this.to() || undefined };
      const scope = this.scope();
      if (scope === 'me') {
        const report = await this.usageService.myUsage(range);
        this.totals.set(report.totals);
        this.reportedTotals.set(null);
        this.rows.set(dayRows(report));
      } else {
        const report = await this.usageService.adminUsage({
          ...range,
          user: scope === 'all' ? undefined : scope,
          groupBy: this.groupBy(),
        });
        this.totals.set(report.totals);
        this.reportedTotals.set(report.totals);
        this.rows.set(groupRows(report, this.groupBy()));
      }
    } catch (err) {
      if (isForbidden(err)) {
        this.forbidden.set(true);
      } else {
        this.loadError.set(describeError(err, 'Loading the usage report failed.'));
      }
    } finally {
      this.loading.set(false);
    }
  }

  protected onScopeChange(value: string): void {
    this.scope.set(value);
    void this.reload();
  }

  protected onGroupByChange(value: string): void {
    this.groupBy.set(value as UsageGroupBy);
    void this.reload();
  }

  /** Token counts with grouping separators. */
  protected formatTokens(value: number): string {
    return value.toLocaleString();
  }

  /**
   * The provider-reported cost, or '—' when nothing in the group reported one
   * (unknown is never `$0.00`). Adaptive precision, like the request log.
   */
  protected reportedText(reported: ReportedCostCounters | null): string {
    return formatUsdPrecise(reported?.reported_cost_usd ?? null);
  }

  /** How many rows contributed to the reported sum, e.g. "3 of 10 reported". */
  protected reportedShare(reported: ReportedCostCounters | null, requests: number): string {
    if (!reported?.reported_cost_requests) {
      return '';
    }
    return `${reported.reported_cost_requests} of ${requests} reported`;
  }
}
