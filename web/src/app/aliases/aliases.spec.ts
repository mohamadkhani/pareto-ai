import { signal } from '@angular/core';
import { type ComponentFixture, TestBed } from '@angular/core/testing';
import {
  FetchMock,
  errorResponse,
  jsonResponse,
  noContentResponse,
} from '../../testing/fetch-mock';
import { AuthService, type User } from '../auth/auth.service';
import type { ModelAlias, TargetSource } from './aliases.types';
import { Aliases } from './aliases';

function authStub(role: 'admin' | 'user'): object {
  return {
    user: signal<User | null>({
      id: 'u1',
      email: 'admin@example.com',
      display_name: 'Admin',
      role,
      must_change_password: false,
    }),
    isAdmin: signal(role === 'admin'),
    csrfToken: signal<string | null>('csrf-1'),
  };
}

function aliasFixture(overrides: Partial<ModelAlias> = {}): ModelAlias {
  return {
    id: 'a1',
    name: 'fast-alias',
    target: 'openai/gpt-5',
    target_kind: 'model',
    owner: null,
    owner_email: null,
    enabled: true,
    resolves: true,
    editable: true,
    created_at: '2026-01-01T00:00:00.000Z',
    updated_at: '2026-01-01T00:00:00.000Z',
    ...overrides,
  };
}

const targets: TargetSource[] = [
  { id: 'openai/gpt-5', name: 'GPT-5' },
  { id: 'combo:fast', name: 'fast' },
];

/** Queues the two GETs `reload()` issues: aliases, then the callable targets. */
function queueLoad(
  fetchMock: FetchMock,
  aliases: ModelAlias[] = [],
  targetList: TargetSource[] = targets,
): void {
  fetchMock.respond(jsonResponse(200, { data: aliases }));
  fetchMock.respond(jsonResponse(200, { data: targetList }));
}

async function settle(fixture: ComponentFixture<Aliases>): Promise<void> {
  await new Promise((resolve) => setTimeout(resolve));
  await fixture.whenStable();
  fixture.detectChanges();
}

function typeInto(root: HTMLElement, selector: string, value: string): void {
  const input = root.querySelector<HTMLInputElement>(selector);
  if (input === null) {
    throw new Error(`no input matching ${selector}`);
  }
  input.value = value;
  input.dispatchEvent(new Event('input'));
  input.dispatchEvent(new Event('change'));
}

/** Picks a combobox option by its `data-value` (focus, then click the row). */
function comboboxInto(root: HTMLElement, selector: string, value: string): void {
  const input = root.querySelector<HTMLInputElement>(selector);
  if (!(input instanceof HTMLInputElement)) {
    throw new Error(`no combobox input matching ${selector}`);
  }
  input.dispatchEvent(new FocusEvent('focus'));
  const option = Array.from(root.querySelectorAll<HTMLElement>('[role="option"]')).find(
    (candidate) => candidate.dataset['value'] === value,
  );
  if (option === undefined) {
    throw new Error(`no combobox option with value ${value}`);
  }
  option.dispatchEvent(new MouseEvent('click', { bubbles: true }));
}

function submit(root: HTMLElement): void {
  const form = root.querySelector('dialog form');
  if (!(form instanceof HTMLFormElement)) {
    throw new Error('no form on the page');
  }
  form.dispatchEvent(new Event('submit'));
}

function buttonByLabel(scope: ParentNode, label: string): HTMLButtonElement {
  const button = Array.from(scope.querySelectorAll('button')).find(
    (candidate) => candidate.getAttribute('aria-label') === label,
  );
  if (button === undefined) {
    throw new Error(`no button labelled ${label}`);
  }
  return button;
}

function buttonByText(scope: ParentNode, text: string): HTMLButtonElement {
  const button = Array.from(scope.querySelectorAll('button')).find(
    (candidate) => candidate.textContent?.trim() === text,
  );
  if (button === undefined) {
    throw new Error(`no button labelled ${text}`);
  }
  return button;
}

function requestsTo(fetchMock: FetchMock, method: string, url: string) {
  return fetchMock.requests.filter((call) => call.method === method && call.url === url);
}

describe('Aliases', () => {
  let fetchMock: FetchMock;

  beforeEach(() => {
    fetchMock = new FetchMock();
    vi.stubGlobal('fetch', fetchMock.fetch);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  async function create(role: 'admin' | 'user' = 'admin'): Promise<ComponentFixture<Aliases>> {
    TestBed.configureTestingModule({
      imports: [Aliases],
      providers: [{ provide: AuthService, useValue: authStub(role) }],
    });
    await TestBed.compileComponents();
    const fixture = TestBed.createComponent(Aliases);
    await settle(fixture);
    return fixture;
  }

  it('lets a user see the global aliases read-only and their own editable', async () => {
    queueLoad(fetchMock, [
      aliasFixture({ name: 'global-name', owner: null, editable: false }),
      aliasFixture({ name: 'mine', owner: 'u1', editable: true }),
    ]);
    const fixture = await create('user');
    const root = fixture.nativeElement as HTMLElement;

    expect(requestsTo(fetchMock, 'GET', '/api/aliases')).toHaveLength(1);
    expect(root.textContent).toContain('global-name');
    expect(root.textContent).toContain('Global');
    expect(root.textContent).toContain('mine');
    expect(root.textContent).toContain('You');
    expect(root.textContent).not.toContain('Forbidden');
    expect(
      Array.from(root.querySelectorAll('button')).some(
        (button) => button.getAttribute('aria-label') === 'Edit alias global-name',
      ),
    ).toBe(false);
    expect(
      Array.from(root.querySelectorAll('button')).some(
        (button) => button.getAttribute('aria-label') === 'Edit alias mine',
      ),
    ).toBe(true);
  });

  it('lists aliases with their target, kind, and the unresolved warning', async () => {
    queueLoad(fetchMock, [
      aliasFixture(),
      aliasFixture({
        id: 'a2',
        name: 'broken-alias',
        target: 'combo:gone',
        target_kind: 'combo',
        enabled: false,
        resolves: false,
      }),
    ]);
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    expect(requestsTo(fetchMock, 'GET', '/api/aliases')).toHaveLength(1);
    expect(requestsTo(fetchMock, 'GET', '/v1/models')).toHaveLength(1);
    expect(root.textContent).toContain('fast-alias');
    expect(root.textContent).toContain('openai/gpt-5');
    expect(root.textContent).toContain('model');
    expect(root.textContent).toContain('combo:gone');
    expect(root.textContent).toContain('unresolved');
    expect(root.querySelector('.is-unresolved')).not.toBeNull();
  });

  it('shows a mapped suggestion with its target and leaves the rest unmapped', async () => {
    queueLoad(fetchMock, [
      aliasFixture({
        id: 'a3',
        name: 'claude-sonnet-5-5',
        target: 'combo:fast',
        target_kind: 'combo',
      }),
    ]);
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    const table = root.querySelector('section.suggestions table');
    const mapped = Array.from(table?.querySelectorAll('tr') ?? []).find((row) =>
      row.textContent?.includes('claude-sonnet-5-5'),
    );
    const unmapped = Array.from(table?.querySelectorAll('tr') ?? []).find((row) =>
      row.textContent?.includes('claude-haiku-4-5'),
    );

    expect(mapped?.textContent).toContain('Mapped');
    expect(mapped?.textContent).toContain('combo:fast');
    expect(unmapped?.textContent).toContain('Unmapped');
    expect(
      Array.from(unmapped?.querySelectorAll('button') ?? []).some(
        (button) => button.getAttribute('aria-label') === 'Map claude-haiku-4-5',
      ),
    ).toBe(true);
  });

  it("does not treat another account's personal alias as a global mapping", async () => {
    queueLoad(fetchMock, [
      aliasFixture({
        name: 'claude-sonnet-5-5',
        owner: 'u2',
        owner_email: 'user@example.test',
        editable: true,
      }),
    ]);
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    const table = root.querySelector('section.suggestions table');
    const row = Array.from(table?.querySelectorAll('tr') ?? []).find((candidate) =>
      candidate.textContent?.includes('claude-sonnet-5-5'),
    );
    expect(row?.textContent).toContain('Unmapped');
    expect(
      Array.from(row?.querySelectorAll('button') ?? []).some(
        (button) => button.getAttribute('aria-label') === 'Map claude-sonnet-5-5',
      ),
    ).toBe(true);
  });

  it('offers a personal override when a suggestion is mapped globally', async () => {
    queueLoad(fetchMock, [
      aliasFixture({
        name: 'claude-sonnet-5-5',
        owner: null,
        editable: false,
      }),
    ]);
    const fixture = await create('user');
    const root = fixture.nativeElement as HTMLElement;

    const personal = buttonByLabel(root, 'Create a personal alias for claude-sonnet-5-5');
    personal.click();
    fixture.detectChanges();

    expect(root.querySelector<HTMLInputElement>('#alias-name')?.value).toBe('claude-sonnet-5-5');
    expect(root.textContent).toContain('This alias is personal to you');
  });

  it('prefills the add dialog from an unmapped suggestion', async () => {
    queueLoad(fetchMock);
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    buttonByLabel(root, 'Map claude-haiku-4-5').click();
    fixture.detectChanges();

    expect(root.querySelector<HTMLInputElement>('#alias-name')?.value).toBe('claude-haiku-4-5');
    expect(root.textContent).toContain('New alias');
  });

  it('creates an alias from the dialog with the CSRF token', async () => {
    queueLoad(fetchMock);
    fetchMock.respond(jsonResponse(201, {}));
    queueLoad(fetchMock, [aliasFixture({ name: 'claude-kilo', target: 'combo:fast' })]);
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    buttonByText(root, 'New alias').click();
    fixture.detectChanges();
    typeInto(root, '#alias-name', 'claude-kilo');
    comboboxInto(root, '#alias-target', 'combo:fast');
    fixture.detectChanges();
    submit(root);
    await settle(fixture);

    const [call] = requestsTo(fetchMock, 'POST', '/api/aliases');
    expect(call.body).toEqual({ name: 'claude-kilo', target: 'combo:fast', enabled: true });
    expect(call.headers.get('X-CSRF-Token')).toBe('csrf-1');
    expect(root.textContent).toContain('Alias added.');
    expect(root.textContent).toContain('claude-kilo');
  });

  it('edits an alias and sends a PATCH', async () => {
    queueLoad(fetchMock, [aliasFixture()]);
    fetchMock.respond(jsonResponse(200, {}));
    queueLoad(fetchMock, [aliasFixture({ name: 'renamed-alias' })]);
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    buttonByLabel(root, 'Edit alias fast-alias').click();
    fixture.detectChanges();
    expect(root.querySelector<HTMLInputElement>('#alias-name')?.value).toBe('fast-alias');
    typeInto(root, '#alias-name', 'renamed-alias');
    fixture.detectChanges();
    submit(root);
    await settle(fixture);

    const [call] = requestsTo(fetchMock, 'PATCH', '/api/aliases/a1');
    expect(call.body).toEqual({
      name: 'renamed-alias',
      target: 'openai/gpt-5',
      enabled: true,
    });
    expect(call.headers.get('X-CSRF-Token')).toBe('csrf-1');
    expect(root.textContent).toContain('Alias saved.');
  });

  it('deletes an alias after confirmation', async () => {
    queueLoad(fetchMock, [aliasFixture()]);
    fetchMock.respond(noContentResponse());
    queueLoad(fetchMock);
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    buttonByLabel(root, 'Delete alias fast-alias').click();
    fixture.detectChanges();
    buttonByText(root, 'Delete alias').click();
    await settle(fixture);

    const [call] = requestsTo(fetchMock, 'DELETE', '/api/aliases/a1');
    expect(call.headers.get('X-CSRF-Token')).toBe('csrf-1');
    expect(root.textContent).toContain('Alias deleted.');
  });

  it('shows alias_name_taken on the name field and keeps the dialog open', async () => {
    queueLoad(fetchMock);
    fetchMock.respond(errorResponse(409, 'alias_name_taken', 'That name is already callable.'));
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    buttonByText(root, 'New alias').click();
    fixture.detectChanges();
    typeInto(root, '#alias-name', 'openai/gpt-5');
    comboboxInto(root, '#alias-target', 'combo:fast');
    fixture.detectChanges();
    submit(root);
    await settle(fixture);

    expect(root.textContent).toContain('That name is already callable.');
    expect(root.querySelector('#alias-name')).not.toBeNull();
    expect(requestsTo(fetchMock, 'POST', '/api/aliases')).toHaveLength(1);
    expect(requestsTo(fetchMock, 'GET', '/api/aliases')).toHaveLength(1);
  });

  it('rejects a combo: prefix before calling the API', async () => {
    queueLoad(fetchMock);
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    buttonByText(root, 'New alias').click();
    fixture.detectChanges();
    typeInto(root, '#alias-name', 'combo:fast');
    comboboxInto(root, '#alias-target', 'combo:fast');
    fixture.detectChanges();
    submit(root);
    await settle(fixture);

    expect(root.textContent).toContain('Alias names cannot start with combo:.');
    expect(requestsTo(fetchMock, 'POST', '/api/aliases')).toHaveLength(0);
  });

  it('explains an empty alias list but still shows the suggestions', async () => {
    queueLoad(fetchMock);
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    expect(root.textContent).toContain('No aliases yet');
    expect(root.textContent).toContain('Suggestions');
    expect(root.textContent).toContain('claude-sonnet-5-5');
  });

  it('surfaces a failed read with a retry', async () => {
    // The target list still succeeds, so the only rejection is the alias read.
    fetchMock.respondTo('/api/aliases', () =>
      errorResponse(500, 'internal_error', 'The alias list could not be read.'),
    );
    fetchMock.respond(jsonResponse(200, { data: targets }));
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    expect(root.textContent).toContain('The alias list could not be read.');
    expect(root.textContent).toContain('Try again');
  });
  it('creates a personal alias as a user without an owner field', async () => {
    queueLoad(fetchMock);
    fetchMock.respond(jsonResponse(201, {}));
    queueLoad(fetchMock, [aliasFixture({ name: 'mine', owner: 'u1', editable: true })]);
    const fixture = await create('user');
    const root = fixture.nativeElement as HTMLElement;

    buttonByText(root, 'New alias').click();
    fixture.detectChanges();
    expect(root.textContent).toContain('This alias is personal to you');
    typeInto(root, '#alias-name', 'mine');
    comboboxInto(root, '#alias-target', 'combo:fast');
    fixture.detectChanges();
    submit(root);
    await settle(fixture);

    const [call] = requestsTo(fetchMock, 'POST', '/api/aliases');
    expect(call.body).toEqual({ name: 'mine', target: 'combo:fast', enabled: true });
  });

  it('lets an admin create an alias for a chosen account', async () => {
    queueLoad(fetchMock);
    fetchMock.respond(
      jsonResponse(200, [
        {
          id: 'u2',
          email: 'user@example.test',
          display_name: 'User',
          role: 'user',
          is_active: true,
          must_change_password: false,
          created_at: '2026-01-01T00:00:00.000Z',
          updated_at: '2026-01-01T00:00:00.000Z',
          last_login_at: null,
        },
      ]),
    );
    fetchMock.respond(jsonResponse(201, {}));
    queueLoad(fetchMock, [aliasFixture({ name: 'theirs', owner: 'u2', editable: true })]);
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    buttonByText(root, 'New alias').click();
    fixture.detectChanges();
    typeInto(root, '#alias-name', 'theirs');
    const owner = root.querySelector<HTMLInputElement>('#alias-owner');
    owner?.dispatchEvent(new FocusEvent('focus'));
    await settle(fixture);
    comboboxInto(root, '#alias-owner', 'u2');
    comboboxInto(root, '#alias-target', 'combo:fast');
    fixture.detectChanges();
    submit(root);
    await settle(fixture);

    const [call] = requestsTo(fetchMock, 'POST', '/api/aliases');
    expect(call.body).toEqual({
      name: 'theirs',
      target: 'combo:fast',
      enabled: true,
      owner_user_id: 'u2',
    });
  });
});
