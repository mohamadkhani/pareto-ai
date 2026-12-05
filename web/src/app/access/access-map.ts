import { ChangeDetectionStrategy, Component, computed, inject, signal } from '@angular/core';
import { AuthService } from '../auth/auth.service';
import { describeError, isForbidden } from '../catalog/errors';
import { UiBadge } from '../ui/badge';
import { UiBanner } from '../ui/banner';
import { UiButton } from '../ui/button';
import { UiEmpty } from '../ui/empty';
import { UiField } from '../ui/field';
import { UiInput } from '../ui/input';
import { AccessGraph, type AccessGraphLink, type AccessGraphNode } from './access-graph';
import { AccessMapService } from './access-map.service';
import type { AccessMapEdge, AccessMapModel, AccessMapUser } from './access-map.types';

/**
 * Admin page wiring every account to the models it can actually reach. The
 * server builds the edges with the same candidates and grant evaluator the
 * request path uses (D73); this page only filters and renders them.
 */
@Component({
  selector: 'app-access-map',
  imports: [UiBadge, UiBanner, UiButton, UiEmpty, UiField, UiInput, AccessGraph],
  templateUrl: './access-map.html',
  styleUrl: './access-map.sass',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class AccessMapPage {
  private readonly auth = inject(AuthService);
  private readonly accessMap = inject(AccessMapService);

  protected readonly users = signal<AccessMapUser[]>([]);
  protected readonly models = signal<AccessMapModel[]>([]);
  private readonly edges = signal<AccessMapEdge[]>([]);
  protected readonly loading = signal(false);
  protected readonly loadError = signal<string | null>(null);
  protected readonly forbidden = signal(false);
  protected readonly search = signal('');
  protected readonly selectedLink = signal<AccessGraphLink | null>(null);

  private readonly usersById = computed(() => new Map(this.users().map((user) => [user.id, user])));
  private readonly modelsById = computed(
    () => new Map(this.models().map((model) => [model.id, model])),
  );

  protected readonly filteredUsers = computed(() => {
    const term = this.search().trim().toLowerCase();
    const users = this.users();
    if (term === '') {
      return users;
    }
    return users.filter(
      (user) =>
        user.email.toLowerCase().includes(term) || user.display_name.toLowerCase().includes(term),
    );
  });

  protected readonly filteredModels = computed(() => {
    const term = this.search().trim().toLowerCase();
    const models = this.models();
    if (term === '') {
      return models;
    }
    return models.filter(
      (model) =>
        model.canonical_name.toLowerCase().includes(term) ||
        (model.family ?? '').toLowerCase().includes(term),
    );
  });

  private readonly visibleUserIds = computed(
    () => new Set(this.filteredUsers().map((user) => user.id)),
  );
  private readonly visibleModelIds = computed(
    () => new Set(this.filteredModels().map((model) => model.id)),
  );

  /** Model ids reachable by at least one shown account (drops dead rows). */
  private readonly reachableModelIds = computed(() => {
    const ids = new Set<string>();
    for (const edge of this.edges()) {
      if (this.visibleUserIds().has(edge.user_id)) {
        ids.add(edge.model_id);
      }
    }
    return ids;
  });

  protected readonly leftNodes = computed<AccessGraphNode[]>(() =>
    this.filteredUsers().map((user) => ({
      id: user.id,
      label: user.email,
      sublabel: user.role,
    })),
  );

  protected readonly rightNodes = computed<AccessGraphNode[]>(() => {
    const reachable = this.reachableModelIds();
    return this.filteredModels()
      .filter((model) => reachable.has(model.id))
      .map((model) => ({ id: model.id, label: model.canonical_name }));
  });

  /** One connector per (user, reachable model); the reason names credentials. */
  protected readonly links = computed<AccessGraphLink[]>(() => {
    const users = this.usersById();
    const models = this.modelsById();
    const visibleUsers = this.visibleUserIds();
    const visibleModels = this.visibleModelIds();
    const result: AccessGraphLink[] = [];
    for (const edge of this.edges()) {
      if (!visibleUsers.has(edge.user_id) || !visibleModels.has(edge.model_id)) {
        continue;
      }
      const user = users.get(edge.user_id);
      const model = models.get(edge.model_id);
      if (user === undefined || model === undefined) {
        continue;
      }
      const via = edge.credentials
        .map((credential) => `${credential.provider_name} · ${credential.label}`)
        .join(', ');
      result.push({
        id: `${user.id}:${model.id}`,
        source: user.id,
        target: model.id,
        verdict: 'allow',
        reason: `${user.email} → ${model.canonical_name} via ${via}`,
      });
    }
    return result;
  });

  protected readonly allowedCountLabel = computed(() => {
    const count = this.links().length;
    return `${count} reachable ${count === 1 ? 'pair' : 'pairs'}`;
  });

  constructor() {
    if (this.auth.isAdmin()) {
      void this.reload();
    } else {
      this.forbidden.set(true);
    }
  }

  protected async reload(): Promise<void> {
    this.loading.set(true);
    this.loadError.set(null);
    try {
      const map = await this.accessMap.load();
      this.users.set(map.users);
      this.models.set(map.models);
      this.edges.set(map.edges);
    } catch (err) {
      this.loadError.set(
        isForbidden(err) ? 'Forbidden' : describeError(err, 'Loading access failed.'),
      );
    } finally {
      this.loading.set(false);
    }
  }

  protected onSearch(value: string | number | null): void {
    this.search.set(typeof value === 'string' ? value : '');
    this.selectedLink.set(null);
  }

  protected selectLink(link: AccessGraphLink): void {
    this.selectedLink.set(link);
  }
}
