import {
  ChangeDetectionStrategy,
  Component,
  ElementRef,
  computed,
  inject,
  input,
  model,
  viewChildren,
} from '@angular/core';
import { UI_FIELD } from './field';

export interface SegmentedOption {
  readonly value: string;
  readonly label: string;
  readonly disabled?: boolean;
}

let nextSegmentedId = 0;

/**
 * Exclusive multi-state control drawn as one joined bar. It is a `radiogroup`
 * of buttons, not a tab list: the options are alternative answers to one
 * question, not views. Arrow keys move the selection (skipping disabled
 * options), Home/End jump to the ends, and exactly one option is in the tab
 * order.
 *
 * Inside a `ui-field` the field label names the group; otherwise set `label`.
 */
@Component({
  selector: 'ui-segmented',
  templateUrl: './segmented.html',
  styleUrl: './segmented.sass',
  changeDetection: ChangeDetectionStrategy.OnPush,
  host: { '[class.is-disabled]': 'disabled()' },
})
export class UiSegmented {
  protected readonly field = inject(UI_FIELD, { optional: true });

  readonly options = input<readonly SegmentedOption[]>([]);
  readonly value = model<string>('');
  readonly disabled = input(false);
  /** Standalone accessible name; a surrounding `ui-field` label wins. */
  readonly label = input<string>('');
  readonly id = input<string>('');

  private readonly instanceId = ++nextSegmentedId;
  private readonly buttons = viewChildren<ElementRef<HTMLButtonElement>>('segment');

  protected readonly controlId = computed(
    () => this.id() || this.field?.id() || `ui-segmented-${this.instanceId}`,
  );
  protected readonly describedBy = computed(() => this.field?.describedBy() ?? null);
  protected readonly invalid = computed(() => this.field?.invalid() ?? false);
  protected readonly labelledBy = computed(() =>
    this.label() === '' ? (this.field?.labelId() ?? null) : null,
  );

  /** The option that owns the single tab stop: the value, else the first enabled. */
  protected readonly activeValue = computed<string | null>(() => {
    const options = this.options();
    const value = this.value();
    if (options.some((option) => option.value === value && option.disabled !== true)) {
      return value;
    }
    return options.find((option) => option.disabled !== true)?.value ?? null;
  });

  protected select(option: SegmentedOption): void {
    if (this.disabled() || option.disabled === true) {
      return;
    }
    this.value.set(option.value);
  }

  protected onKeydown(event: KeyboardEvent, option: SegmentedOption): void {
    const enabled = this.options().filter((candidate) => candidate.disabled !== true);
    if (enabled.length === 0) {
      return;
    }
    const current = enabled.indexOf(option);
    let next: SegmentedOption | undefined;
    switch (event.key) {
      case 'ArrowRight':
      case 'ArrowDown':
        next = enabled[(current + 1) % enabled.length];
        break;
      case 'ArrowLeft':
      case 'ArrowUp':
        next = enabled[(current - 1 + enabled.length) % enabled.length];
        break;
      case 'Home':
        next = enabled[0];
        break;
      case 'End':
        next = enabled[enabled.length - 1];
        break;
      default:
        return;
    }
    if (next === undefined) {
      return;
    }
    event.preventDefault();
    this.value.set(next.value);
    const index = this.options().indexOf(next);
    queueMicrotask(() => this.buttons()[index]?.nativeElement.focus());
  }
}
