import { Component } from '@angular/core';
import { type ComponentFixture, TestBed } from '@angular/core/testing';
import { UiHelp } from './help';

@Component({
  imports: [UiHelp],
  template: `
    <ui-help label="About the pool">
      <p class="copy">A fixed member list, or the whole catalog by rule.</p>
      <p class="copy">At least one constraint is required.</p>
    </ui-help>
  `,
})
class HelpHost {}

describe('UiHelp', () => {
  async function create(): Promise<ComponentFixture<HelpHost>> {
    TestBed.configureTestingModule({ imports: [HelpHost] });
    await TestBed.compileComponents();
    const fixture = TestBed.createComponent(HelpHost);
    fixture.detectChanges();
    return fixture;
  }

  function help(root: HTMLElement): HTMLElement {
    const element = root.querySelector<HTMLElement>('ui-help');
    if (!element) {
      throw new Error('no help host');
    }
    return element;
  }

  function trigger(root: HTMLElement): HTMLButtonElement {
    const button = root.querySelector<HTMLButtonElement>('ui-help button');
    if (!button) {
      throw new Error('no help trigger');
    }
    return button;
  }

  function panel(root: HTMLElement): HTMLElement {
    const element = root.querySelector<HTMLElement>('ui-help .panel');
    if (!element) {
      throw new Error('no help panel');
    }
    return element;
  }

  /** jsdom has no PointerEvent, so the pointer type is attached to a MouseEvent. */
  function pointer(
    target: HTMLElement,
    type: 'pointerenter' | 'pointerleave',
    pointerType = 'mouse',
  ): void {
    const event = new MouseEvent(type);
    Object.defineProperty(event, 'pointerType', { value: pointerType });
    target.dispatchEvent(event);
  }

  it('starts collapsed and points aria-controls at the panel', async () => {
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;
    const button = trigger(root);

    expect(button.getAttribute('aria-label')).toBe('About the pool');
    expect(button.getAttribute('aria-expanded')).toBe('false');
    expect(button.getAttribute('aria-controls')).toBe(panel(root).id);
    expect(panel(root).hidden).toBe(true);
  });

  it('opens on click with the projected text and closes on a second click', async () => {
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;
    const button = trigger(root);

    button.click();
    fixture.detectChanges();

    expect(button.getAttribute('aria-expanded')).toBe('true');
    expect(panel(root).hidden).toBe(false);
    expect(panel(root).textContent).toContain('A fixed member list');
    expect(panel(root).textContent).toContain('At least one constraint is required.');

    button.click();
    fixture.detectChanges();

    expect(button.getAttribute('aria-expanded')).toBe('false');
    expect(panel(root).hidden).toBe(true);
  });

  it('opens on hover after the intent delay and closes when the pointer leaves', async () => {
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    vi.useFakeTimers();
    try {
      pointer(help(root), 'pointerenter');
      await vi.advanceTimersByTimeAsync(60);
      fixture.detectChanges();
      expect(panel(root).hidden).toBe(true);

      await vi.advanceTimersByTimeAsync(120);
      fixture.detectChanges();
      expect(panel(root).hidden).toBe(false);
      expect(trigger(root).getAttribute('aria-expanded')).toBe('true');

      pointer(help(root), 'pointerleave');
      fixture.detectChanges();
      expect(panel(root).hidden).toBe(true);
    } finally {
      vi.useRealTimers();
    }
  });

  it('ignores a pointer that only crosses the trigger', async () => {
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    vi.useFakeTimers();
    try {
      pointer(help(root), 'pointerenter');
      await vi.advanceTimersByTimeAsync(60);
      pointer(help(root), 'pointerleave');
      await vi.advanceTimersByTimeAsync(300);
      fixture.detectChanges();

      expect(panel(root).hidden).toBe(true);
    } finally {
      vi.useRealTimers();
    }
  });

  it('does not open on hover for a touch pointer', async () => {
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    vi.useFakeTimers();
    try {
      pointer(help(root), 'pointerenter', 'touch');
      await vi.advanceTimersByTimeAsync(300);
      fixture.detectChanges();

      expect(panel(root).hidden).toBe(true);
    } finally {
      vi.useRealTimers();
    }
  });

  it('closes on a click outside the disclosure', async () => {
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;
    const button = trigger(root);

    button.click();
    fixture.detectChanges();

    document.body.dispatchEvent(new MouseEvent('click', { bubbles: true }));
    fixture.detectChanges();

    expect(panel(root).hidden).toBe(true);
  });

  it('closes on Escape and keeps the event from reaching the dialog', async () => {
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    trigger(root).click();
    fixture.detectChanges();

    const escape = new KeyboardEvent('keydown', {
      key: 'Escape',
      bubbles: true,
      cancelable: true,
    });
    document.dispatchEvent(escape);
    fixture.detectChanges();

    expect(panel(root).hidden).toBe(true);
    expect(escape.defaultPrevented).toBe(true);
  });
});
