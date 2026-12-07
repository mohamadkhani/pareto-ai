import {
  ChangeDetectionStrategy,
  Component,
  computed,
  effect,
  inject,
  input,
  signal,
} from '@angular/core';
import { ApiError } from '../api';
import { CatalogService } from '../catalog/catalog.service';
import type { Credential, Model, Offering, Provider } from '../catalog/catalog.types';
import { describeError } from '../catalog/errors';
import { UiBanner } from '../ui/banner';
import { UiEmpty } from '../ui/empty';
import { type SegmentedOption, UiSegmented } from '../ui/segmented';
import { UiTable } from '../ui/table';
import { type TabItem, UiTabs } from '../ui/tabs';
import { GrantsService } from './grants.service';
import {
  type GrantSubjectType,
  type GrantTriad,
  type GrantView,
  pairResourceId,
} from './grants.types';

/** A 409 duplicate gets its own message so the admin sees why it failed. */
function describeGrantError(err: unknown): string {
  if (err instanceof ApiError && err.code === 'conflict') {
    return 'This cell already changed. Refresh and try again.';
  }
  return describeError(err, 'Saving the access change failed.');
}

function asTriad(value: string): GrantTriad {
  return value === 'allow' || value === 'deny' ? value : 'unset';
}

/**
 * The access matrix for one subject: two axes and the (model, credential)
 * cells between them.
 *
 * The models tab is the model axis; the credentials tab is the credential axis.
 * A `pair` row under a credential is one cell. The server rule is: a `deny`
 * anywhere wins; otherwise the model must allow and the credential must allow,
 * or the pair must allow. `unset` is the absence of a row.
 *
 * Self-contained: it loads the catalog and the subject's grants, so the Access
 * page and the user drawer can both render it with just the subject inputs.
 */
@Component({
  selector: 'app-access-matrix',
  imports: [UiBanner, UiEmpty, UiSegmented, UiTable, UiTabs],
  templateUrl: './access-matrix.html',
  styleUrl: './access-matrix.sass',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class AccessMatrix {
  private readonly grantsService = inject(GrantsService);
  private readonly catalog = inject(CatalogService);

  readonly subjectType = input<GrantSubjectType>('user');
  readonly subjectId = input<string>('');

  private readonly models = signal<Model[]>([]);
  private readonly offerings = signal<Offering[]>([]);
  private readonly credentials = signal<Credential[]>([]);
  private readonly providers = signal<Provider[]>([]);
  private readonly grants = signal<GrantView[]>([]);

  protected readonly activeTab = signal('models');
  protected readonly loading = signal(false);
  protected readonly grantsLoading = signal(false);
  protected readonly loadError = signal<string | null>(null);
  protected readonly actionError = signal<string | null>(null);
  protected readonly busyKey = signal<string | null>(null);
  protected readonly expanded = signal<ReadonlySet<string>>(new Set());

  protected readonly tabs: readonly TabItem[] = [
    { id: 'models', label: 'Models' },
    { id: 'credentials', label: 'Credentials' },
  ];
  protected readonly triadOptions: readonly SegmentedOption[] = [
    { value: 'allow', label: 'Allow' },
    { value: 'deny', label: 'Deny' },
    { value: 'unset', label: 'Unset' },
  ];

  /** `resource_type:resource_id` → row, for the selected subject. */
  private readonly grantMap = computed<ReadonlyMap<string, GrantView>>(() => {
    const map = new Map<string, GrantView>();
    for (const grant of this.grants()) {
      map.set(`${grant.resource_type}:${grant.resource_id}`, grant);
    }
    return map;
  });

  protected readonly modelMaster = computed<GrantTriad>(
    () => this.grantMap().get('model:*')?.mode ?? 'unset',
  );
  protected readonly credentialMaster = computed<GrantTriad>(
    () => this.grantMap().get('credential:*')?.mode ?? 'unset',
  );

  /** Models routed through one provider, with a live route. */
  private readonly modelsByProvider = computed<ReadonlyMap<string, readonly Model[]>>(() => {
    const byId = new Map(this.models().map((model) => [model.id, model]));
    const ids = new Map<string, Set<string>>();
    for (const offering of this.offerings()) {
      if (offering.route_removed_at !== null) {
        continue;
      }
      const set = ids.get(offering.provider_id) ?? new Set<string>();
      set.add(offering.model_id);
      ids.set(offering.provider_id, set);
    }
    const result = new Map<string, Model[]>();
    for (const [providerId, modelIds] of ids) {
      result.set(
        providerId,
        [...modelIds]
          .map((id) => byId.get(id))
          .filter((model): model is Model => model !== undefined && model.enabled)
          .sort((a, b) => a.canonical_name.localeCompare(b.canonical_name)),
      );
    }
    return result;
  });

  constructor() {
    void this.loadCatalog();
    // A new subject reloads its grants and starts with every credential closed.
    effect(() => {
      const subjectId = this.subjectId();
      if (subjectId === '') {
        this.grants.set([]);
        return;
      }
      this.expanded.set(new Set());
      this.activeTab.set('models');
      void this.loadGrants();
    });
  }

  /** Reloads the catalog and this subject's grants (the page's Refresh). */
  async reload(): Promise<void> {
    await this.loadCatalog();
    if (this.subjectId() !== '') {
      await this.loadGrants();
    }
  }

  private async loadCatalog(): Promise<void> {
    this.loading.set(true);
    try {
      const [models, offerings, providers] = await Promise.all([
        this.catalog.listModels(),
        this.catalog.listOfferings(),
        this.catalog.listProviders(),
      ]);
      const credentials = (
        await Promise.all(providers.map((provider) => this.catalog.listCredentials(provider.id)))
      ).flat();
      this.models.set(models);
      this.offerings.set(offerings);
      this.providers.set(providers);
      this.credentials.set(credentials);
    } catch (err) {
      this.loadError.set(describeError(err, 'Loading the catalog failed.'));
    } finally {
      this.loading.set(false);
    }
  }

  private async loadGrants(): Promise<void> {
    this.grantsLoading.set(true);
    this.loadError.set(null);
    try {
      this.grants.set(
        await this.grantsService.list({
          subject_type: this.subjectType(),
          subject_id: this.subjectId(),
        }),
      );
    } catch (err) {
      this.loadError.set(describeError(err, 'Loading access failed.'));
    } finally {
      this.grantsLoading.set(false);
    }
  }

  protected triadForModel(modelId: string): GrantTriad {
    return this.grantMap().get(`model:${modelId}`)?.mode ?? 'unset';
  }

  protected triadForCredential(credentialId: string): GrantTriad {
    return this.grantMap().get(`credential:${credentialId}`)?.mode ?? 'unset';
  }

  protected triadForPair(modelId: string, credentialId: string): GrantTriad {
    return this.grantMap().get(`pair:${pairResourceId(modelId, credentialId)}`)?.mode ?? 'unset';
  }

  protected setModelMaster(value: string): void {
    void this.apply('model', '*', asTriad(value));
  }

  protected setModel(modelId: string, value: string): void {
    void this.apply('model', modelId, asTriad(value));
  }

  protected setCredentialMaster(value: string): void {
    void this.apply('credential', '*', asTriad(value));
  }

  protected setCredential(credentialId: string, value: string): void {
    void this.apply('credential', credentialId, asTriad(value));
  }

  protected setPair(modelId: string, credentialId: string, value: string): void {
    void this.apply('pair', pairResourceId(modelId, credentialId), asTriad(value));
  }

  /** Creates, replaces, or deletes the one row behind a cell. */
  private async apply(
    resourceType: GrantView['resource_type'],
    resourceId: string,
    next: GrantTriad,
  ): Promise<void> {
    if (this.subjectId() === '') {
      return;
    }
    const key = `${resourceType}:${resourceId}`;
    const existing = this.grantMap().get(key);
    if ((existing?.mode ?? 'unset') === next) {
      return;
    }
    this.busyKey.set(key);
    this.actionError.set(null);
    try {
      if (existing !== undefined) {
        await this.grantsService.remove(existing.id);
        this.grants.update((rows) => rows.filter((row) => row.id !== existing.id));
      }
      if (next !== 'unset') {
        const created = await this.grantsService.create({
          subject_type: this.subjectType(),
          subject_id: this.subjectId(),
          resource_type: resourceType,
          resource_id: resourceId,
          mode: next,
        });
        this.grants.update((rows) => [...rows, created]);
      }
    } catch (err) {
      this.actionError.set(describeGrantError(err));
      // The local copy may be stale after a conflict; re-read the subject.
      await this.loadGrants();
    } finally {
      this.busyKey.set(null);
    }
  }

  protected isBusy(key: string): boolean {
    return this.busyKey() === key;
  }

  protected isPairBusy(modelId: string, credentialId: string): boolean {
    return this.isBusy(`pair:${pairResourceId(modelId, credentialId)}`);
  }

  protected toggleExpanded(credentialId: string): void {
    const next = new Set(this.expanded());
    if (next.has(credentialId)) {
      next.delete(credentialId);
    } else {
      next.add(credentialId);
    }
    this.expanded.set(next);
  }

  protected isExpanded(credentialId: string): boolean {
    return this.expanded().has(credentialId);
  }

  protected modelsForCredential(credentialId: string): readonly Model[] {
    const credential = this.credentials().find((item) => item.id === credentialId);
    if (credential === undefined) {
      return [];
    }
    return this.modelsByProvider().get(credential.provider_id) ?? [];
  }

  /**
   * A note when the chosen value cannot add anything: a broader `deny` wins,
   * or a broader `allow` already covers it. The row is not deleted; the admin
   * sees why it has no effect and can set it to Unset.
   */
  protected modelNote(modelId: string): string {
    const state = this.triadForModel(modelId);
    if (state === 'unset') {
      return '';
    }
    const master = this.modelMaster();
    if (master === 'deny') {
      return 'Shadowed: “All models” is Deny.';
    }
    if (master === 'allow' && state === 'allow') {
      return 'Redundant: “All models” already allows it.';
    }
    return '';
  }

  protected credentialNote(credentialId: string): string {
    const state = this.triadForCredential(credentialId);
    if (state === 'unset') {
      return '';
    }
    const master = this.credentialMaster();
    if (master === 'deny') {
      return 'Shadowed: “All credentials” is Deny.';
    }
    if (master === 'allow' && state === 'allow') {
      return 'Redundant: “All credentials” already allows it.';
    }
    return '';
  }

  protected pairNote(modelId: string, credentialId: string): string {
    const state = this.triadForPair(modelId, credentialId);
    if (state === 'unset') {
      return '';
    }
    const modelDenied = this.modelMaster() === 'deny' || this.triadForModel(modelId) === 'deny';
    const credentialDenied =
      this.credentialMaster() === 'deny' || this.triadForCredential(credentialId) === 'deny';
    if (modelDenied || credentialDenied) {
      return state === 'deny' ? 'Redundant: already denied.' : 'Shadowed: a Deny wins.';
    }
    const modelAllows = this.modelMaster() === 'allow' || this.triadForModel(modelId) === 'allow';
    const credentialAllows =
      this.credentialMaster() === 'allow' || this.triadForCredential(credentialId) === 'allow';
    if (state === 'allow' && modelAllows && credentialAllows) {
      return 'Redundant: both sides already allow it.';
    }
    return '';
  }

  protected providerName(providerId: string): string {
    return this.providers().find((provider) => provider.id === providerId)?.name ?? providerId;
  }
}
