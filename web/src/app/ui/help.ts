import {
  ChangeDetectionStrategy,
  Component,
  ElementRef,
  HostListener,
  OnDestroy,
  computed,
  inject,
  input,
  signal,
} from '@angular/core';

let nextHelpId = 0;

/** Hover intent: long enough to ignore a pointer crossing the icon, short enough to feel immediate. */
const HOVER_DELAY_MS = 140;

/**
 * Info trigger that discloses reference text in a popover. `label` names the
 * trigger for screen readers; the projected content is the panel body.
 *
 * Pointer hover previews the panel, a click pins it, and Escape or a click
 * outside dismisses it. Hover only counts for a mouse — a touch tap goes
 * straight to the click, so the panel never opens and closes in one gesture.
 *
 * The trigger is a real button with `aria-expanded` / `aria-controls`, so the
 * panel is a disclosure rather than a hover-only tooltip. Escape is consumed
 * here so the surrounding `ui-dialog` stays open: the panel belongs to the
 * form, not to a separate surface.
 */
@Component({
  selector: 'ui-help',
  templateUrl: './help.html',
  styleUrl: './help.sass',
  changeDetection: ChangeDetectionStrategy.OnPush,
  host: {
    '[class.stretch]': 'stretch()',
    '(pointerenter)': 'onPointerEnter($event)',
    '(pointerleave)': 'onPointerLeave($event)',
  },
})
export class UiHelp implements OnDestroy {
  /** Accessible name of the trigger, e.g. "About the routing strategy". */
  readonly label = input.required<string>();
  /**
   * Below 40rem the panel spans the nearest positioned ancestor instead of the
   * trigger. Use it when the trigger sits in a section header: the panel then
   * lines up with the section and cannot overflow a narrow viewport.
   */
  readonly stretch = input(false);

  readonly panelId = `ui-help-panel-${++nextHelpId}`;

  private readonly host = inject<ElementRef<HTMLElement>>(ElementRef);
  private hoverTimer: ReturnType<typeof setTimeout> | null = null;

  protected readonly pinned = signal(false);
  protected readonly hovered = signal(false);

  readonly open = computed(() => this.pinned() || this.hovered());

  ngOnDestroy(): void {
    this.cancelHover();
  }

  protected toggle(): void {
    this.pinned.update((pinned) => !pinned);
  }

  protected onPointerEnter(event: PointerEvent): void {
    if (event.pointerType !== 'mouse' || this.open()) {
      return;
    }
    this.cancelHover();
    this.hoverTimer = setTimeout(() => {
      this.hoverTimer = null;
      this.hovered.set(true);
    }, HOVER_DELAY_MS);
  }

  protected onPointerLeave(event: PointerEvent): void {
    if (event.pointerType !== 'mouse') {
      return;
    }
    this.cancelHover();
    this.hovered.set(false);
  }

  @HostListener('document:click', ['$event'])
  protected onDocumentClick(event: MouseEvent): void {
    if (!this.open()) {
      return;
    }
    const target = event.target;
    if (target instanceof Node && !this.host.nativeElement.contains(target)) {
      this.close();
    }
  }

  @HostListener('document:keydown.escape', ['$event'])
  protected onEscape(event: Event): void {
    if (!this.open()) {
      return;
    }
    // Keep the surrounding dialog open: the disclosure owns this Escape.
    event.preventDefault();
    event.stopPropagation();
    this.close();
  }

  private close(): void {
    this.cancelHover();
    this.pinned.set(false);
    this.hovered.set(false);
  }

  private cancelHover(): void {
    if (this.hoverTimer !== null) {
      clearTimeout(this.hoverTimer);
      this.hoverTimer = null;
    }
  }
}
