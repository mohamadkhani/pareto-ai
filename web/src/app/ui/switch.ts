import { ChangeDetectionStrategy, Component, input, model } from '@angular/core';

/**
 * Native button with `role="switch"`. Space/Enter work through the button, and
 * the visible label supplies the accessible name.
 */
@Component({
  selector: 'ui-switch',
  templateUrl: './switch.html',
  styleUrl: './switch.sass',
  changeDetection: ChangeDetectionStrategy.OnPush,
  host: { '[class.is-disabled]': 'disabled()' },
})
export class UiSwitch {
  readonly checked = model(false);
  readonly label = input<string>('');
  /**
   * Accessible name when the visible label is generic and the surrounding row
   * supplies the meaning, e.g. a switch labelled "Enabled" in a table row.
   */
  readonly ariaLabel = input<string>('');
  readonly disabled = input(false);

  protected toggle(): void {
    if (!this.disabled()) {
      this.checked.set(!this.checked());
    }
  }
}
