import { ChangeDetectionStrategy, Component, computed, inject, signal } from '@angular/core';
import { ApiError } from '../api';
import { AliasesService } from './aliases.service';
import { AuthService } from '../auth/auth.service';
import { describeError } from '../catalog/errors';
import { formatCount } from '../catalog/format';
import {
  ANTHROPIC_MODEL_SUGGESTIONS,
  type AnthropicModelSuggestion,
} from './anthropic-suggestions';
import { UiBadge } from '../ui/badge';
import { UiBanner } from '../ui/banner';
import { UiButton } from '../ui/button';
import { UiCard } from '../ui/card';
import { type ComboboxOption, UiCombobox } from '../ui/combobox';
import { UiDialog } from '../ui/dialog';
import { UiEmpty } from '../ui/empty';
import { UiField } from '../ui/field';
import { UiInput } from '../ui/input';
import { UiSwitch } from '../ui/switch';
import { UiTable } from '../ui/table';
import type { AliasInput, ModelAlias, TargetSource } from './aliases.types';

type FormState = { mode: 'create' } | { mode: 'edit'; alias: ModelAlias };

/** The dialog draft; every field is a string or boolean the inputs can bind. */
interface AliasDraft {
  name: string;
  target: string;
  enabled: boolean;
}

function emptyDraft(name = ''): AliasDraft {
  return { name, target: '', enabled: true };
}

/** True for a name the server rejects with `invalid_name` (rule 6 of D78). */
function hasComboPrefix(name: string): boolean {
  return name.trim().toLowerCase().startsWith('combo:');
}

/**
 * Model aliases: alternate public names for a catalog model or a combo.
 *
 * The alias name is what a client sends as `model`; the server resolves it to
 * the target before the normal lookup, on both the OpenAI and Anthropic
 * surfaces. The Suggestions block is a dated static list of Anthropic model
 * ids, so a Claude Code install can be pointed here with no client edit; any
 * other name can still be added by hand.
 */
@Component({
  selector: 'app-aliases',
  imports: [
    UiBadge,
    UiBanner,
    UiButton,
    UiCard,
    UiCombobox,
    UiDialog,
    UiEmpty,
    UiField,
    UiInput,
    UiSwitch,
    UiTable,
  ],
  templateUrl: './aliases.html',
  styleUrl: './aliases.sass',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class Aliases {
  private readonly auth = inject(AuthService);
  private readonly aliasesService = inject(AliasesService);

  protected readonly aliases = signal<ModelAlias[]>([]);
  protected readonly targets = signal<TargetSource[]>([]);
  protected readonly loading = signal(false);
  protected readonly loadError = signal<string | null>(null);
  protected readonly forbidden = signal(false);
  protected readonly actionError = signal<string | null>(null);
  protected readonly notice = signal<string | null>(null);

  protected readonly formState = signal<FormState | null>(null);
  protected readonly draft = signal<AliasDraft>(emptyDraft());
  protected readonly attempted = signal(false);
  protected readonly saving = signal(false);
  protected readonly formError = signal<string | null>(null);
  /** Server-side field errors, cleared as soon as the operator edits the field. */
  private readonly serverNameError = signal<string | null>(null);
  private readonly serverTargetError = signal<string | null>(null);

  protected readonly togglingId = signal<string | null>(null);
  protected readonly deleteTarget = signal<ModelAlias | null>(null);
  protected readonly deleting = signal(false);
  protected readonly deleteError = signal<string | null>(null);

  protected readonly suggestions = ANTHROPIC_MODEL_SUGGESTIONS;
  protected readonly formatCount = formatCount;

  /** Aliases keyed by their NOCASE name, for the suggestion rows. */
  private readonly aliasByName = computed(
    () => new Map(this.aliases().map((alias) => [alias.name.toLowerCase(), alias])),
  );

  /**
   * The target picker: every callable id from `GET /v1/models`, which already
   * includes combos as `combo:<name>`. The draft target is kept as an option
   * when the target no longer resolves, so editing a broken alias still shows
   * its stored value.
   */
  protected readonly targetOptions = computed<readonly ComboboxOption[]>(() => {
    const options: ComboboxOption[] = this.targets().map((target) => ({
      value: target.id,
      label: target.id,
      searchText: target.name,
    }));
    const current = this.draft().target.trim();
    if (current !== '' && !options.some((option) => option.value === current)) {
      options.push({ value: current, label: current });
    }
    return options;
  });

  protected readonly formTitle = computed(() =>
    this.formState()?.mode === 'edit' ? 'Edit alias' : 'New alias',
  );

  protected readonly deleteTitle = computed(() => {
    const alias = this.deleteTarget();
    return alias === null ? 'Delete alias' : `Delete alias: ${alias.name}`;
  });

  protected readonly nameError = computed(() => {
    const server = this.serverNameError();
    if (server !== null) {
      return server;
    }
    if (!this.attempted()) {
      return '';
    }
    const name = this.draft().name.trim();
    if (name === '') {
      return 'This field is required.';
    }
    if (hasComboPrefix(name)) {
      return 'Alias names cannot start with combo:.';
    }
    return '';
  });

  protected readonly targetError = computed(() => {
    const server = this.serverTargetError();
    if (server !== null) {
      return server;
    }
    if (!this.attempted()) {
      return '';
    }
    return this.draft().target.trim() === '' ? 'Choose a model or combo.' : '';
  });

  constructor() {
    // Non-admins never call the API: it answers 403 and the read is audited.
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
      const [aliases, targets] = await Promise.all([
        this.aliasesService.list(),
        this.aliasesService.targets(),
      ]);
      this.aliases.set(aliases);
      this.targets.set(targets.data);
    } catch (err) {
      this.loadError.set(describeError(err, 'Loading the alias list failed.'));
    } finally {
      this.loading.set(false);
    }
  }

  /** The alias that already uses a suggestion's id, or null. */
  protected mappedAlias(id: string): ModelAlias | null {
    return this.aliasByName().get(id.toLowerCase()) ?? null;
  }

  // --- dialog --------------------------------------------------------------

  protected openCreate(): void {
    this.resetForm(emptyDraft());
    this.formState.set({ mode: 'create' });
  }

  /** Opens the create dialog with a suggestion's id prefilled. */
  protected openSuggestion(suggestion: AnthropicModelSuggestion): void {
    this.resetForm(emptyDraft(suggestion.id));
    this.formState.set({ mode: 'create' });
  }

  protected openEdit(alias: ModelAlias): void {
    this.resetForm({ name: alias.name, target: alias.target, enabled: alias.enabled });
    this.formState.set({ mode: 'edit', alias });
  }

  protected closeForm(): void {
    this.formState.set(null);
    this.formError.set(null);
    this.serverNameError.set(null);
    this.serverTargetError.set(null);
  }

  protected setName(value: string): void {
    this.serverNameError.set(null);
    this.draft.update((draft) => ({ ...draft, name: value }));
  }

  protected setTarget(value: string): void {
    this.serverTargetError.set(null);
    this.draft.update((draft) => ({ ...draft, target: value }));
  }

  protected setEnabled(enabled: boolean): void {
    this.draft.update((draft) => ({ ...draft, enabled }));
  }

  protected onSubmit(event: Event): void {
    event.preventDefault();
    void this.save();
  }

  protected async save(): Promise<void> {
    const state = this.formState();
    if (state === null || this.saving()) {
      return;
    }
    this.attempted.set(true);
    this.formError.set(null);
    if (this.nameError() !== '' || this.targetError() !== '') {
      return;
    }
    this.saving.set(true);
    try {
      const input: AliasInput = {
        name: this.draft().name.trim(),
        target: this.draft().target.trim(),
        enabled: this.draft().enabled,
      };
      if (state.mode === 'edit') {
        await this.aliasesService.update(state.alias.id, input);
      } else {
        await this.aliasesService.create(input);
      }
      this.formState.set(null);
      this.notice.set(state.mode === 'edit' ? 'Alias saved.' : 'Alias added.');
      await this.reload();
    } catch (err) {
      this.showSaveError(err);
    } finally {
      this.saving.set(false);
    }
  }

  protected async toggleEnabled(alias: ModelAlias, enabled: boolean): Promise<void> {
    this.togglingId.set(alias.id);
    this.actionError.set(null);
    this.notice.set(null);
    try {
      await this.aliasesService.update(alias.id, {
        name: alias.name,
        target: alias.target,
        enabled,
      });
      await this.reload();
    } catch (err) {
      this.actionError.set(describeError(err, 'Changing the alias failed.'));
    } finally {
      this.togglingId.set(null);
    }
  }

  // --- delete --------------------------------------------------------------

  protected askDelete(alias: ModelAlias): void {
    this.deleteTarget.set(alias);
    this.deleteError.set(null);
    this.actionError.set(null);
  }

  protected cancelDelete(): void {
    this.deleteTarget.set(null);
    this.deleteError.set(null);
  }

  protected async confirmDelete(): Promise<void> {
    const alias = this.deleteTarget();
    if (alias === null || this.deleting()) {
      return;
    }
    this.deleting.set(true);
    this.deleteError.set(null);
    try {
      await this.aliasesService.remove(alias.id);
      this.deleteTarget.set(null);
      this.notice.set('Alias deleted.');
      await this.reload();
    } catch (err) {
      this.deleteError.set(describeError(err, 'Deleting the alias failed.'));
    } finally {
      this.deleting.set(false);
    }
  }

  /**
   * Server errors name the offending field, so they stay on it: a taken name
   * or a bad name is `alias_name_taken` / `invalid_name`, a target that does
   * not route is `invalid_target`. Anything else is a page-level banner.
   */
  private showSaveError(err: unknown): void {
    if (err instanceof ApiError) {
      if (err.code === 'alias_name_taken' || err.code === 'invalid_name') {
        this.serverNameError.set(err.message);
        return;
      }
      if (err.code === 'invalid_target') {
        this.serverTargetError.set(err.message);
        return;
      }
    }
    this.formError.set(describeError(err, 'Saving the alias failed.'));
  }

  private resetForm(draft: AliasDraft): void {
    this.draft.set(draft);
    this.attempted.set(false);
    this.formError.set(null);
    this.serverNameError.set(null);
    this.serverTargetError.set(null);
    this.actionError.set(null);
    this.notice.set(null);
  }
}
