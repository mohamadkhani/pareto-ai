import {
  ChangeDetectionStrategy,
  Component,
  OnInit,
  computed,
  inject,
  input,
  output,
  signal,
} from '@angular/core';
import { CatalogService } from '../catalog/catalog.service';
import type { Model } from '../catalog/catalog.types';
import { describeError } from '../catalog/errors';
import { formatTime, formatUsd } from '../catalog/format';
import { AccessGraph, type AccessGraphLink, type AccessGraphNode } from '../access/access-graph';
import { AccessMapService } from '../access/access-map.service';
import type {
  AccessMapCredential,
  AccessMapEdge,
  AccessMapModel,
} from '../access/access-map.types';
import { AccessMatrix } from '../grants/access-matrix';
import { KeysService } from '../keys/keys.service';
import type { ApiKeyView, CreatedKey } from '../keys/keys.types';
import { MoneyService } from '../money/money.service';
import {
  MONEY_PERIODS,
  type BudgetView,
  type MoneyPeriod,
  type TokenCapView,
} from '../money/money.types';
import { UiBadge } from '../ui/badge';
import { UiBanner } from '../ui/banner';
import { UiButton } from '../ui/button';
import { type ComboboxOption, UiCombobox } from '../ui/combobox';
import { UiDialog } from '../ui/dialog';
import { UiEmpty } from '../ui/empty';
import { UiField } from '../ui/field';
import { UiInput } from '../ui/input';
import { UiMeter } from '../ui/meter';
import { UiSelect } from '../ui/select';
import { UiSpinner } from '../ui/spinner';
import { UiTable } from '../ui/table';
import { type TabItem, UiTabs } from '../ui/tabs';
import { UsersService } from './users.service';
import { MIN_PASSWORD_LEN, type UserView } from './users.types';

/** The drawer's tabs, in the order the task defines them. */
type DrawerTab = 'limits' | 'grants' | 'access' | 'keys' | 'overview';

/** The plaintext key shown once after creation. */
interface ShownKey {
  name: string;
  key: string;
}

/** How full a limit is, 0–100; a zero limit is fully locked. */
function percent(used: number, limit: number): number {
  if (limit <= 0) {
    return used > 0 ? 100 : 0;
  }
  return Math.min(100, Math.round((used / limit) * 100));
}

/** Tone for a percent-of-limit meter. */
function meterTone(value: number): 'accent' | 'warning' | 'danger' {
  return value >= 100 ? 'danger' : value >= 80 ? 'warning' : 'accent';
}

/** `model|period` key for one cap row. */
function capKey(modelId: string, period: MoneyPeriod): string {
  return `${modelId}|${period}`;
}

/** A numeric draft kept as the DOM string; empty or invalid means "not set". */
function draftNumber(raw: string | number | null): number | null {
  if (typeof raw === 'number') {
    return Number.isFinite(raw) ? raw : null;
  }
  if (raw === null || raw.trim() === '') {
    return null;
  }
  const parsed = Number(raw);
  return Number.isFinite(parsed) ? parsed : null;
}

/** `1 model` / `3 credentials`: a count with a singular/plural noun. */
function countLabel(count: number, noun: string): string {
  return `${count} ${noun}${count === 1 ? '' : 's'}`;
}

/**
 * The focused per-user path: limits, access, keys, and account state in a
 * right-edge drawer. Tabs load lazily and each keeps its own error; the access
 * tab renders the shared model × credential matrix.
 */
@Component({
  selector: 'app-user-drawer',
  imports: [
    AccessGraph,
    AccessMatrix,
    UiBadge,
    UiBanner,
    UiButton,
    UiCombobox,
    UiDialog,
    UiEmpty,
    UiField,
    UiInput,
    UiMeter,
    UiSelect,
    UiSpinner,
    UiTable,
    UiTabs,
  ],
  templateUrl: './users-drawer.html',
  styleUrl: './users-drawer.sass',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class UserDrawer implements OnInit {
  private readonly money = inject(MoneyService);
  private readonly keysService = inject(KeysService);
  private readonly usersService = inject(UsersService);
  private readonly catalog = inject(CatalogService);
  private readonly accessMap = inject(AccessMapService);

  readonly user = input.required<UserView>();
  readonly closed = output<void>();
  readonly userChanged = output<UserView>();

  protected readonly tabs: readonly TabItem[] = [
    { id: 'limits', label: 'Limits' },
    { id: 'grants', label: 'Access' },
    { id: 'access', label: 'Access map' },
    { id: 'keys', label: 'Keys' },
    { id: 'overview', label: 'Overview' },
  ];

  protected readonly tab = signal<DrawerTab>('limits');
  protected readonly periods = MONEY_PERIODS;
  protected readonly minPasswordLength = MIN_PASSWORD_LEN;
  protected readonly formatTime = formatTime;
  protected readonly formatUsd = formatUsd;
  protected readonly percent = percent;

  protected readonly notice = signal<string | null>(null);
  protected readonly actionError = signal<string | null>(null);

  private readonly loaded = new Set<DrawerTab>();

  // --- Limits -------------------------------------------------------------

  protected readonly budgets = signal<BudgetView[]>([]);
  protected readonly caps = signal<TokenCapView[]>([]);
  protected readonly models = signal<Model[]>([]);
  protected readonly limitsLoading = signal(false);
  protected readonly limitsError = signal<string | null>(null);
  protected readonly budgetDraft = signal<Partial<Record<MoneyPeriod, string>>>({});
  protected readonly capDraft = signal<Readonly<Record<string, string>>>({});
  protected readonly savingBudget = signal<MoneyPeriod | null>(null);
  protected readonly savingCap = signal<string | null>(null);
  protected readonly removingCap = signal<string | null>(null);
  protected readonly newCap = signal<{
    modelId: string;
    period: MoneyPeriod;
    limit: string;
  }>({
    modelId: '',
    period: 'day',
    limit: '',
  });
  protected readonly addingCap = signal(false);

  // --- Access map ---------------------------------------------------------

  protected readonly accessRows = signal<AccessMapEdge[]>([]);
  protected readonly accessModels = signal<AccessMapModel[]>([]);
  protected readonly accessLoading = signal(false);
  protected readonly accessError = signal<string | null>(null);
  protected readonly selectedLink = signal<AccessGraphLink | null>(null);

  /** The server already dropped denied and unroutable triples. */
  protected readonly accessibleRows = computed(() => this.accessRows());

  private readonly accessModelsById = computed(
    () => new Map(this.accessModels().map((model) => [model.id, model])),
  );

  /** The distinct credentials through which any reachable model is served. */
  protected readonly accessCredentials = computed(() => {
    const seen = new Map<string, AccessMapCredential>();
    for (const edge of this.accessibleRows()) {
      for (const credential of edge.credentials) {
        if (!seen.has(credential.id)) {
          seen.set(credential.id, credential);
        }
      }
    }
    return [...seen.values()];
  });

  /** Left column: credentials that reach at least one model. */
  protected readonly accessLeftNodes = computed<AccessGraphNode[]>(() =>
    this.accessCredentials().map((credential) => ({
      id: credential.id,
      label: `${credential.provider_name} · ${credential.label}`,
      sublabel: countLabel(
        this.accessibleRows().filter((edge) =>
          edge.credentials.some((item) => item.id === credential.id),
        ).length,
        'model',
      ),
    })),
  );

  /** Right column: the reachable models. */
  protected readonly accessRightNodes = computed<AccessGraphNode[]>(() => {
    const models = this.accessModelsById();
    return this.accessibleRows().map((edge) => ({
      id: edge.model_id,
      label: models.get(edge.model_id)?.canonical_name ?? edge.model_id,
      sublabel: countLabel(edge.credentials.length, 'credential'),
    }));
  });

  /** One connector per (credential, model) the account can reach. */
  protected readonly accessLinks = computed<AccessGraphLink[]>(() => {
    const models = this.accessModelsById();
    return this.accessibleRows().flatMap((edge) => {
      const model = models.get(edge.model_id);
      return edge.credentials.map((credential) => ({
        id: `${credential.id}:${edge.model_id}`,
        source: credential.id,
        target: edge.model_id,
        verdict: 'allow' as const,
        reason: `${credential.provider_name} · ${credential.label} → ${
          model?.canonical_name ?? edge.model_id
        }: ${credential.reason}`,
      }));
    });
  });

  protected readonly accessibleModelCount = computed(() => this.accessibleRows().length);
  protected readonly accessibleCredentialCount = computed(() => this.accessCredentials().length);

  /** Model options for the token-cap model picker, searchable by name/family. */
  protected readonly capModelOptions = computed<ComboboxOption[]>(() =>
    this.models().map((model) => ({
      value: model.id,
      label: model.canonical_name,
      searchText: model.family ?? '',
    })),
  );

  // --- Keys ---------------------------------------------------------------

  protected readonly keys = signal<ApiKeyView[]>([]);
  protected readonly keysLoading = signal(false);
  protected readonly keysError = signal<string | null>(null);
  protected readonly keyName = signal('');
  protected readonly creatingKey = signal(false);
  protected readonly createdKey = signal<ShownKey | null>(null);
  protected readonly copied = signal(false);
  protected readonly revokeTarget = signal<ApiKeyView | null>(null);
  protected readonly revoking = signal(false);

  // --- Overview -----------------------------------------------------------

  protected readonly resetOpen = signal(false);
  protected readonly newPassword = signal('');
  protected readonly resetting = signal(false);
  protected readonly deactivateArmed = signal(false);
  protected readonly savingActive = signal(false);

  ngOnInit(): void {
    this.ensureLoaded(this.tab());
  }

  protected onTab(tab: string): void {
    this.tab.set(tab as DrawerTab);
    this.notice.set(null);
    this.actionError.set(null);
    this.ensureLoaded(this.tab());
  }

  protected close(): void {
    this.closed.emit();
  }

  protected onClosed(): void {
    this.closed.emit();
  }

  private ensureLoaded(tab: DrawerTab): void {
    if (this.loaded.has(tab)) {
      return;
    }
    this.loaded.add(tab);
    switch (tab) {
      case 'limits':
        void this.loadLimits();
        break;
      case 'grants':
        // The shared access matrix loads its own catalog and grants.
        break;
      case 'access':
        void this.loadAccess();
        break;
      case 'keys':
        void this.loadKeys();
        break;
      case 'overview':
        break;
    }
  }

  // --- Limits methods -----------------------------------------------------

  protected async loadLimits(): Promise<void> {
    this.limitsLoading.set(true);
    this.limitsError.set(null);
    try {
      const userId = this.user().id;
      const [budgets, caps, models] = await Promise.all([
        this.money.listBudgets(userId),
        this.money.listTokenCaps(userId),
        this.catalog.listModels().catch(() => [] as Model[]),
      ]);
      this.budgets.set(budgets);
      this.caps.set(caps);
      this.models.set(models);
      const draft: Partial<Record<MoneyPeriod, string>> = {};
      const capsDraft: Record<string, string> = {};
      for (const period of MONEY_PERIODS) {
        const limit = budgets.find((budget) => budget.period === period)?.limit_usd;
        draft[period] = limit === undefined ? '' : String(limit);
      }
      for (const cap of caps) {
        capsDraft[capKey(cap.model_id, cap.period)] = String(cap.limit_tokens);
      }
      this.budgetDraft.set(draft);
      this.capDraft.set(capsDraft);
    } catch (err) {
      this.limitsError.set(describeError(err, 'Loading limits failed.'));
    } finally {
      this.limitsLoading.set(false);
    }
  }

  protected budgetOf(period: MoneyPeriod): BudgetView | undefined {
    return this.budgets().find((budget) => budget.period === period);
  }

  protected budgetValue(period: MoneyPeriod): string {
    return this.budgetDraft()[period] ?? '';
  }

  protected onBudgetInput(period: MoneyPeriod, value: string | number | null): void {
    this.budgetDraft.update((draft) => ({
      ...draft,
      [period]: value === null ? '' : String(value),
    }));
  }

  /** Saves one budget; an empty draft keeps the stored limit (D20). */
  protected async saveBudget(period: MoneyPeriod): Promise<void> {
    const value = draftNumber(this.budgetValue(period));
    if (value === null || value < 0) {
      return;
    }
    if (this.budgetOf(period)?.limit_usd === value) {
      return;
    }
    this.savingBudget.set(period);
    this.actionError.set(null);
    try {
      await this.money.setBudget(this.user().id, period, { limit_usd: value });
      this.notice.set(`${period} budget saved.`);
      await this.loadLimits();
    } catch (err) {
      this.actionError.set(describeError(err, 'Saving the budget failed.'));
    } finally {
      this.savingBudget.set(null);
    }
  }

  protected async clearBudget(period: MoneyPeriod): Promise<void> {
    this.savingBudget.set(period);
    this.actionError.set(null);
    try {
      await this.money.clearBudget(this.user().id, period);
      this.notice.set(`${period} budget removed (unlimited).`);
      await this.loadLimits();
    } catch (err) {
      this.actionError.set(describeError(err, 'Removing the budget failed.'));
    } finally {
      this.savingBudget.set(null);
    }
  }

  protected capValue(cap: TokenCapView): string {
    return this.capDraft()[capKey(cap.model_id, cap.period)] ?? '';
  }

  protected onCapInput(cap: TokenCapView, value: string | number | null): void {
    const key = capKey(cap.model_id, cap.period);
    this.capDraft.update((draft) => ({
      ...draft,
      [key]: value === null ? '' : String(value),
    }));
  }

  protected async saveCap(cap: TokenCapView): Promise<void> {
    const value = draftNumber(this.capValue(cap));
    if (value === null || value < 0) {
      return;
    }
    if (cap.limit_tokens === value) {
      return;
    }
    const key = capKey(cap.model_id, cap.period);
    this.savingCap.set(key);
    this.actionError.set(null);
    try {
      await this.money.setTokenCap(this.user().id, cap.model_id, cap.period, {
        limit_tokens: value,
      });
      this.notice.set('Token cap saved.');
      await this.loadLimits();
    } catch (err) {
      this.actionError.set(describeError(err, 'Saving the token cap failed.'));
    } finally {
      this.savingCap.set(null);
    }
  }

  protected async removeCap(cap: TokenCapView): Promise<void> {
    const key = capKey(cap.model_id, cap.period);
    this.removingCap.set(key);
    this.actionError.set(null);
    try {
      await this.money.clearTokenCap(this.user().id, cap.model_id, cap.period);
      this.notice.set('Token cap removed (unlimited).');
      await this.loadLimits();
    } catch (err) {
      this.actionError.set(describeError(err, 'Removing the token cap failed.'));
    } finally {
      this.removingCap.set(null);
    }
  }

  protected setNewCapModel(value: string): void {
    this.newCap.update((draft) => ({ ...draft, modelId: value }));
  }

  protected setNewCapPeriod(value: string): void {
    this.newCap.update((draft) => ({ ...draft, period: value as MoneyPeriod }));
  }

  protected setNewCapLimit(value: string | number | null): void {
    this.newCap.update((draft) => ({
      ...draft,
      limit: value === null ? '' : String(value),
    }));
  }

  protected async addCap(): Promise<void> {
    const draft = this.newCap();
    const limit = draftNumber(draft.limit);
    if (draft.modelId === '' || limit === null || limit < 0) {
      return;
    }
    this.addingCap.set(true);
    this.actionError.set(null);
    try {
      await this.money.setTokenCap(this.user().id, draft.modelId, draft.period, {
        limit_tokens: limit,
      });
      this.notice.set('Token cap added.');
      this.newCap.set({ modelId: '', period: 'day', limit: '' });
      await this.loadLimits();
    } catch (err) {
      this.actionError.set(describeError(err, 'Adding the token cap failed.'));
    } finally {
      this.addingCap.set(false);
    }
  }

  protected capPercent(cap: TokenCapView): number {
    return percent(cap.used_tokens, cap.limit_tokens);
  }

  protected capTone(cap: TokenCapView): 'accent' | 'warning' | 'danger' {
    return meterTone(this.capPercent(cap));
  }

  protected budgetPercent(budget: BudgetView): number {
    return percent(budget.used_usd, budget.limit_usd);
  }

  protected budgetTone(budget: BudgetView): 'accent' | 'warning' | 'danger' {
    return meterTone(this.budgetPercent(budget));
  }

  protected formatTokens(value: number): string {
    return value.toLocaleString();
  }

  protected modelName(modelId: string): string {
    return this.models().find((model) => model.id === modelId)?.canonical_name ?? modelId;
  }

  // --- Access map methods -------------------------------------------------

  protected async loadAccess(): Promise<void> {
    this.accessLoading.set(true);
    this.accessError.set(null);
    this.selectedLink.set(null);
    try {
      // The server owns the verdict; this drawer only renders one account's
      // slice of the same access map the full page uses.
      const map = await this.accessMap.load(this.user().id);
      this.accessRows.set(map.edges);
      this.accessModels.set(map.models);
    } catch (err) {
      this.accessError.set(describeError(err, 'Loading the access map failed.'));
    } finally {
      this.accessLoading.set(false);
    }
  }

  protected selectLink(link: AccessGraphLink): void {
    this.selectedLink.set(link);
  }

  // --- Keys methods -------------------------------------------------------

  protected async loadKeys(): Promise<void> {
    this.keysLoading.set(true);
    this.keysError.set(null);
    try {
      this.keys.set(await this.keysService.list(this.user().id));
    } catch (err) {
      this.keysError.set(describeError(err, 'Loading API keys failed.'));
    } finally {
      this.keysLoading.set(false);
    }
  }

  protected setKeyName(value: string | number | null): void {
    this.keyName.set(typeof value === 'string' ? value : '');
  }

  protected async createKey(): Promise<void> {
    const name = this.keyName().trim();
    if (name === '') {
      return;
    }
    this.creatingKey.set(true);
    this.actionError.set(null);
    try {
      const created: CreatedKey = await this.keysService.create(this.user().id, { name });
      this.createdKey.set({ name: created.api_key.name, key: created.key });
      this.copied.set(false);
      this.keyName.set('');
      await this.loadKeys();
    } catch (err) {
      this.actionError.set(describeError(err, 'Creating the key failed.'));
    } finally {
      this.creatingKey.set(false);
    }
  }

  protected async copyKey(): Promise<void> {
    const created = this.createdKey();
    if (created === null) {
      return;
    }
    try {
      await navigator.clipboard.writeText(created.key);
      this.copied.set(true);
    } catch {
      this.copied.set(false);
    }
  }

  protected dismissKey(): void {
    this.createdKey.set(null);
    this.copied.set(false);
  }

  protected async revokeKey(): Promise<void> {
    const key = this.revokeTarget();
    if (key === null) {
      return;
    }
    this.revoking.set(true);
    this.actionError.set(null);
    try {
      await this.keysService.revoke(key.id);
      this.revokeTarget.set(null);
      this.notice.set('Key revoked.');
      await this.loadKeys();
    } catch (err) {
      this.actionError.set(describeError(err, 'Revoking the key failed.'));
    } finally {
      this.revoking.set(false);
    }
  }

  protected isExpired(key: ApiKeyView): boolean {
    return key.expires_at !== null && Date.parse(key.expires_at) <= Date.now();
  }

  // --- Overview methods ---------------------------------------------------

  protected setNewPassword(value: string | number | null): void {
    this.newPassword.set(typeof value === 'string' ? value : '');
  }

  protected async resetPassword(): Promise<void> {
    const password = this.newPassword();
    if (password.length < MIN_PASSWORD_LEN) {
      this.actionError.set(`Use at least ${MIN_PASSWORD_LEN} characters.`);
      return;
    }
    this.resetting.set(true);
    this.actionError.set(null);
    try {
      const updated = await this.usersService.update(this.user().id, { password });
      this.newPassword.set('');
      this.resetOpen.set(false);
      this.notice.set('Password reset. Existing keys and sessions were revoked.');
      this.userChanged.emit(updated);
      if (this.loaded.has('keys')) {
        await this.loadKeys();
      }
    } catch (err) {
      this.actionError.set(describeError(err, 'Resetting the password failed.'));
    } finally {
      this.resetting.set(false);
    }
  }

  /** Activates or deactivates the account; deactivation needs two clicks. */
  protected async setActive(active: boolean): Promise<void> {
    if (!active && !this.deactivateArmed()) {
      this.deactivateArmed.set(true);
      return;
    }
    this.savingActive.set(true);
    this.actionError.set(null);
    try {
      const updated = await this.usersService.update(this.user().id, { is_active: active });
      this.deactivateArmed.set(false);
      this.notice.set(active ? 'Account activated.' : 'Account deactivated.');
      this.userChanged.emit(updated);
    } catch (err) {
      this.actionError.set(describeError(err, 'Saving the account failed.'));
    } finally {
      this.savingActive.set(false);
    }
  }
}
