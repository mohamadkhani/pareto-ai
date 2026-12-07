import {
  ChangeDetectionStrategy,
  Component,
  computed,
  inject,
  signal,
  viewChild,
} from '@angular/core';
import { AuthService } from '../auth/auth.service';
import { describeError, isForbidden } from '../catalog/errors';
import { KeysService } from '../keys/keys.service';
import type { ApiKeyView } from '../keys/keys.types';
import { UiBanner } from '../ui/banner';
import { UiButton } from '../ui/button';
import { type ComboboxOption, UiCombobox } from '../ui/combobox';
import { UiEmpty } from '../ui/empty';
import { UiField } from '../ui/field';
import { UiSelect } from '../ui/select';
import { UsersService } from '../users/users.service';
import type { UserView } from '../users/users.types';
import { AccessMatrix } from './access-matrix';
import type { GrantSubjectType } from './grants.types';

/** Picks a subject, then hands it to the shared access matrix. */
@Component({
  selector: 'app-grants',
  imports: [AccessMatrix, UiBanner, UiButton, UiCombobox, UiEmpty, UiField, UiSelect],
  templateUrl: './grants.html',
  styleUrl: './grants.sass',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class Grants {
  private readonly auth = inject(AuthService);
  private readonly usersService = inject(UsersService);
  private readonly keysService = inject(KeysService);

  private readonly users = signal<UserView[]>([]);
  private readonly keys = signal<ApiKeyView[]>([]);
  protected readonly subjectType = signal<GrantSubjectType>('user');
  protected readonly keyOwnerId = signal('');
  protected readonly subjectId = signal('');
  protected readonly loading = signal(false);
  protected readonly loadError = signal<string | null>(null);
  protected readonly forbidden = signal(false);
  private readonly matrix = viewChild(AccessMatrix);

  protected readonly subjectOptions = computed<ComboboxOption[]>(() =>
    this.subjectType() === 'user'
      ? this.users().map((user) => ({ value: user.id, label: user.email }))
      : this.keys().map((key) => ({ value: key.id, label: `${key.name} (${key.prefix})` })),
  );

  protected readonly ownerOptions = computed<ComboboxOption[]>(() =>
    this.users().map((user) => ({ value: user.id, label: user.email })),
  );

  constructor() {
    if (this.auth.isAdmin()) {
      void this.reload();
    } else {
      this.forbidden.set(true);
    }
  }

  /** Reloads the subject list and, when one is chosen, its matrix. */
  protected async reload(): Promise<void> {
    this.loading.set(true);
    this.loadError.set(null);
    try {
      this.users.set(await this.usersService.list());
      await this.matrix()?.reload();
    } catch (err) {
      this.handleError(err);
    } finally {
      this.loading.set(false);
    }
  }

  protected onSubjectTypeChange(value: string): void {
    this.subjectType.set(value === 'api_key' ? 'api_key' : 'user');
    this.keyOwnerId.set('');
    this.subjectId.set('');
    this.keys.set([]);
  }

  /** API keys are fetched per owner; the key picker stays empty until then. */
  protected async onKeyOwnerChange(ownerId: string): Promise<void> {
    this.keyOwnerId.set(ownerId);
    this.subjectId.set('');
    if (ownerId === '') {
      this.keys.set([]);
      return;
    }
    try {
      this.keys.set(await this.keysService.list(ownerId));
    } catch (err) {
      this.loadError.set(describeError(err, 'Loading the account’s keys failed.'));
    }
  }

  protected onSubjectChange(subjectId: string): void {
    this.subjectId.set(subjectId);
  }

  protected selectedSubjectLabel(): string {
    if (this.subjectType() === 'user') {
      return this.users().find((user) => user.id === this.subjectId())?.email ?? this.subjectId();
    }
    const key = this.keys().find((item) => item.id === this.subjectId());
    return key === undefined ? this.subjectId() : `${key.name} (${key.prefix})`;
  }

  private handleError(err: unknown): void {
    if (isForbidden(err)) {
      this.forbidden.set(true);
      return;
    }
    this.loadError.set(describeError(err, 'Loading access failed.'));
  }
}
