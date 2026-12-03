import { Component, signal } from '@angular/core';
import { type ComponentFixture, TestBed } from '@angular/core/testing';
import { UiField } from './field';
import type { SegmentedOption } from './segmented';
import { UiSegmented } from './segmented';

const options: readonly SegmentedOption[] = [
  { value: 'any', label: 'Any' },
  { value: 'free', label: 'Free only' },
  { value: 'paid', label: 'Paid only', disabled: true },
];

@Component({
  imports: [UiField, UiSegmented],
  template: `
    <ui-field label="Price class" controlId="combo-price-class">
      <ui-segmented [options]="options" [(value)]="value" />
    </ui-field>
  `,
})
class FieldHost {
  readonly options = options;
  readonly value = signal('any');
}

describe('UiSegmented', () => {
  async function create(value = 'any'): Promise<ComponentFixture<UiSegmented>> {
    TestBed.configureTestingModule({ imports: [UiSegmented] });
    await TestBed.compileComponents();
    const fixture = TestBed.createComponent(UiSegmented);
    fixture.componentRef.setInput('options', options);
    fixture.componentRef.setInput('value', value);
    fixture.componentRef.setInput('label', 'Price class');
    fixture.detectChanges();
    return fixture;
  }

  function radios(root: HTMLElement): HTMLButtonElement[] {
    return Array.from(root.querySelectorAll<HTMLButtonElement>('[role="radio"]'));
  }

  function keydown(button: HTMLButtonElement, key: string): void {
    button.dispatchEvent(new KeyboardEvent('keydown', { key, bubbles: true }));
  }

  it('marks the selected option and keeps one roving tab stop', async () => {
    const fixture = await create('free');
    const buttons = radios(fixture.nativeElement as HTMLElement);

    expect(buttons.map((button) => button.getAttribute('aria-checked'))).toEqual([
      'false',
      'true',
      'false',
    ]);
    expect(buttons.map((button) => button.getAttribute('tabindex'))).toEqual(['-1', '0', '-1']);
    expect(buttons[2].disabled).toBe(true);
  });

  it('selects an option on click and emits the new value', async () => {
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;
    const values: string[] = [];
    fixture.componentInstance.value.subscribe((value) => values.push(value));

    radios(root)[1].click();
    fixture.detectChanges();

    expect(values).toEqual(['free']);
    expect(radios(root)[1].getAttribute('aria-checked')).toBe('true');
  });

  it('moves the selection with the arrow keys and skips disabled options', async () => {
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    keydown(radios(root)[0], 'ArrowRight');
    fixture.detectChanges();
    expect(radios(root)[1].getAttribute('aria-checked')).toBe('true');

    // "paid" is disabled, so the next step wraps back to the first option.
    keydown(radios(root)[1], 'ArrowRight');
    fixture.detectChanges();
    expect(radios(root)[0].getAttribute('aria-checked')).toBe('true');

    keydown(radios(root)[0], 'End');
    fixture.detectChanges();
    expect(radios(root)[1].getAttribute('aria-checked')).toBe('true');
  });

  it('ignores clicks while the whole control is disabled', async () => {
    const fixture = await create();
    fixture.componentRef.setInput('disabled', true);
    fixture.detectChanges();
    const values: string[] = [];
    fixture.componentInstance.value.subscribe((value) => values.push(value));

    radios(fixture.nativeElement as HTMLElement)[1].click();
    fixture.detectChanges();

    expect(values).toEqual([]);
  });

  it('takes its accessible name from the surrounding field label', async () => {
    TestBed.configureTestingModule({ imports: [FieldHost] });
    await TestBed.compileComponents();
    const fixture = TestBed.createComponent(FieldHost);
    fixture.detectChanges();

    const root = fixture.nativeElement as HTMLElement;
    const group = root.querySelector('[role="radiogroup"]');
    const label = root.querySelector('.field > label');
    if (group === null || label === null) {
      throw new Error('no radiogroup or label');
    }
    expect(group.id).toBe('combo-price-class');
    expect(group.getAttribute('aria-labelledby')).toBe(label.id);
    expect(label.textContent).toContain('Price class');
    // A `for` attribute cannot point at a group; the label names it by id.
    expect(label.hasAttribute('for')).toBe(false);
  });
});
