import {
  ChangeDetectionStrategy,
  Component,
  DestroyRef,
  computed,
  inject,
  signal,
} from '@angular/core';
import { requestJson } from '../api';
import { describeError } from '../catalog/errors';
import { formatCount, formatPricePerM } from '../catalog/format';
import { UiBadge } from '../ui/badge';
import { UiBanner } from '../ui/banner';
import { UiButton } from '../ui/button';
import { UiEmpty } from '../ui/empty';
import { UiField } from '../ui/field';
import { UiInput } from '../ui/input';
import { UiTable } from '../ui/table';
import type { V1Model, V1ModelList } from './available-models.types';

/**
 * Copies text, preferring the async clipboard and falling back to a hidden
 * textarea so a plain-HTTP LAN console (not a secure context) still works.
 */
async function copyText(text: string): Promise<void> {
  if (navigator.clipboard?.writeText !== undefined) {
    await navigator.clipboard.writeText(text);
    return;
  }
  const area = document.createElement('textarea');
  area.value = text;
  area.setAttribute('readonly', '');
  area.style.position = 'fixed';
  area.style.opacity = '0';
  document.body.appendChild(area);
  area.select();
  const copied = document.execCommand('copy');
  document.body.removeChild(area);
  if (!copied) {
    throw new Error('the browser refused the copy command');
  }
}

/**
 * The models the signed-in account may use. The list is the server's
 * `GET /v1/models`: the same grant-filtered view the request path enforces, so
 * copying an id here is enough to call it directly. Available to every role.
 */
@Component({
  selector: 'app-available-models',
  imports: [UiBadge, UiBanner, UiButton, UiEmpty, UiField, UiInput, UiTable],
  templateUrl: './available-models.html',
  styleUrl: './available-models.sass',
  changeDetection: ChangeDetectionStrategy.OnPush,
})
export class AvailableModels {
  protected readonly models = signal<V1Model[]>([]);
  protected readonly loading = signal(true);
  protected readonly loadError = signal<string | null>(null);
  protected readonly actionError = signal<string | null>(null);
  protected readonly search = signal('');
  /** The id copied most recently, for the "Copied" acknowledgement. */
  protected readonly copied = signal<string | null>(null);

  private readonly destroyRef = inject(DestroyRef);
  private copyTimer: ReturnType<typeof setTimeout> | null = null;

  protected readonly formatCount = formatCount;
  protected readonly formatPricePerM = formatPricePerM;

  protected readonly rows = computed(() => {
    const needle = this.search().trim().toLowerCase();
    if (needle === '') {
      return this.models();
    }
    return this.models().filter((model) => {
      const haystack = [
        model.id,
        model.name,
        model.modalities.input.join(' '),
        model.modalities.output.join(' '),
      ]
        .join(' ')
        .toLowerCase();
      return haystack.includes(needle);
    });
  });

  protected readonly resultSummary = computed(() => {
    const total = this.models().length;
    const shown = this.rows().length;
    if (total === 0) {
      return 'No models available';
    }
    const noun = total === 1 ? 'model' : 'models';
    return shown === total ? `${total} ${noun}` : `${shown} of ${total} models`;
  });

  constructor() {
    this.destroyRef.onDestroy(() => {
      if (this.copyTimer !== null) {
        clearTimeout(this.copyTimer);
      }
    });
    void this.reload();
  }

  protected async reload(): Promise<void> {
    this.loading.set(true);
    this.loadError.set(null);
    try {
      const response = await requestJson<V1ModelList>('/v1/models');
      this.models.set(response.data);
    } catch (err) {
      this.loadError.set(describeError(err, 'Loading the model list failed.'));
    } finally {
      this.loading.set(false);
    }
  }

  protected onSearch(value: string): void {
    this.search.set(value);
  }

  protected clearSearch(): void {
    this.search.set('');
  }

  protected isCombo(model: V1Model): boolean {
    return model.id.startsWith('combo:');
  }

  protected modalityText(model: V1Model): string {
    const input = model.modalities.input.join(', ');
    const output = model.modalities.output.join(', ');
    if (input === '' && output === '') {
      return '—';
    }
    return `${input} → ${output}`;
  }

  protected priceText(model: V1Model): string {
    if (model.price === null) {
      return '—';
    }
    return `in ${formatPricePerM(model.price.input_per_m)} · out ${formatPricePerM(
      model.price.output_per_m,
    )}`;
  }

  protected async copy(model: V1Model): Promise<void> {
    this.actionError.set(null);
    try {
      await copyText(model.id);
      this.copied.set(model.id);
      if (this.copyTimer !== null) {
        clearTimeout(this.copyTimer);
      }
      this.copyTimer = setTimeout(() => this.copied.set(null), 2000);
    } catch (err) {
      this.actionError.set(describeError(err, 'Copying the model id failed. Select it manually.'));
    }
  }
}
