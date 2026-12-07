import { signal } from '@angular/core';
import { type ComponentFixture, TestBed } from '@angular/core/testing';
import { FetchMock, jsonResponse, noContentResponse } from '../../testing/fetch-mock';
import { AuthService, type User } from '../auth/auth.service';
import type { Credential, Model, Offering, Provider } from '../catalog/catalog.types';
import type { UserView } from '../users/users.types';
import type { GrantView } from './grants.types';
import { Grants } from './grants';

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

function userFixture(overrides: Partial<UserView> = {}): UserView {
  return {
    id: 'u2',
    email: 'user@example.com',
    display_name: 'User',
    role: 'user',
    is_active: true,
    must_change_password: false,
    created_at: '2026-01-01T00:00:00.000Z',
    updated_at: '2026-01-01T00:00:00.000Z',
    last_login_at: null,
    ...overrides,
  };
}

function modelFixture(overrides: Partial<Model> = {}): Model {
  return {
    id: 'm1',
    canonical_name: 'openai/gpt-5',
    family: 'gpt-5',
    modalities_input: ['text'],
    modalities_output: ['text'],
    context_length: null,
    max_output_tokens: null,
    capabilities: [],
    enabled: true,
    created_at: '2026-01-01T00:00:00.000Z',
    updated_at: '2026-01-01T00:00:00.000Z',
    ...overrides,
  };
}

function providerFixture(overrides: Partial<Provider> = {}): Provider {
  return {
    id: 'p1',
    name: 'OpenAI',
    kind: 'openai_compatible',
    base_url: 'https://api.openai.com/v1',
    enabled: true,
    preset: null,
    last_discovery_at: null,
    last_discovery_created: null,
    last_discovery_unchanged: null,
    connectors: [],
    created_at: '2026-01-01T00:00:00.000Z',
    updated_at: '2026-01-01T00:00:00.000Z',
    ...overrides,
  };
}

function credentialFixture(overrides: Partial<Credential> = {}): Credential {
  return {
    id: 'c1',
    provider_id: 'p1',
    label: 'Primary',
    has_secret: true,
    secret_masked: '••••',
    header_names: [],
    max_concurrency: null,
    balance_usd: null,
    balance_source: 'manual',
    balance_updated_at: null,
    balance_updated_by: null,
    balance_low_threshold: null,
    balance_available: null,
    balance_currency: null,
    balance_error: null,
    balance_fetched_at: null,
    balance_gate: 'warn',
    status: 'unknown',
    last_tested_at: null,
    cooldown_until: null,
    created_at: '2026-01-01T00:00:00.000Z',
    updated_at: '2026-01-01T00:00:00.000Z',
    ...overrides,
  };
}

function offeringFixture(overrides: Partial<Offering> = {}): Offering {
  return {
    id: 'o1',
    provider_id: 'p1',
    model_id: 'm1',
    upstream_model_id: 'gpt-5',
    context_override: null,
    max_output_override: null,
    enabled: true,
    route: '',
    route_removed_at: null,
    header_names: [],
    created_at: '2026-01-01T00:00:00.000Z',
    updated_at: '2026-01-01T00:00:00.000Z',
    ...overrides,
  };
}

function grantFixture(overrides: Partial<GrantView> = {}): GrantView {
  return {
    id: 'g1',
    subject_type: 'user',
    subject_id: 'u2',
    resource_type: 'model',
    resource_id: 'm1',
    mode: 'allow',
    created_by: 'u1',
    created_at: '2026-01-01T00:00:00.000Z',
    ...overrides,
  };
}

/** Queues the five catalog reads; the sixth response is the subject's grants. */
function queueCatalog(fetchMock: FetchMock, grants: GrantView[] = []): void {
  fetchMock.respond(jsonResponse(200, [userFixture()]));
  fetchMock.respond(jsonResponse(200, [modelFixture()]));
  fetchMock.respond(jsonResponse(200, [offeringFixture()]));
  fetchMock.respond(jsonResponse(200, [providerFixture()]));
  fetchMock.respond(jsonResponse(200, [credentialFixture()]));
  fetchMock.respond(jsonResponse(200, grants));
}

function pickSubject(root: HTMLElement, label: string): void {
  const input = root.querySelector<HTMLInputElement>('#access-subject');
  if (!(input instanceof HTMLInputElement)) {
    throw new Error('no subject combobox');
  }
  input.dispatchEvent(new FocusEvent('focus'));
  input.value = label;
  input.dispatchEvent(new Event('input'));
  const option = Array.from(root.querySelectorAll<HTMLElement>('[role="option"]')).find(
    (candidate) => candidate.textContent?.trim() === label,
  );
  if (option === undefined) {
    throw new Error(`no subject option ${label}`);
  }
  option.dispatchEvent(new MouseEvent('click', { bubbles: true }));
}

function clickSegment(scope: ParentNode, label: string): void {
  const button = Array.from(scope.querySelectorAll('button')).find(
    (candidate) => candidate.textContent?.trim() === label,
  );
  if (button === undefined) {
    throw new Error(`no segment ${label}`);
  }
  button.click();
}

describe('Grants', () => {
  let fetchMock: FetchMock;

  beforeEach(() => {
    fetchMock = new FetchMock();
    vi.stubGlobal('fetch', fetchMock.fetch);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  async function create(role: 'admin' | 'user' = 'admin'): Promise<ComponentFixture<Grants>> {
    TestBed.configureTestingModule({
      imports: [Grants],
      providers: [{ provide: AuthService, useValue: authStub(role) }],
    });
    await TestBed.compileComponents();
    const fixture = TestBed.createComponent(Grants);
    await fixture.whenStable();
    fixture.detectChanges();
    return fixture;
  }

  it('shows a forbidden state for non-admins without calling the API', async () => {
    const fixture = await create('user');
    const root = fixture.nativeElement as HTMLElement;

    expect(root.textContent).toContain('Forbidden');
    expect(fetchMock.requests).toHaveLength(0);
  });

  it('loads the catalog, then the subject grants after a pick', async () => {
    queueCatalog(fetchMock, [grantFixture()]);
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    expect(fetchMock.requests).toHaveLength(5);
    expect(root.textContent).toContain('Choose a subject');

    pickSubject(root, 'user@example.com');
    await fixture.whenStable();
    fixture.detectChanges();

    expect(fetchMock.requests).toHaveLength(6);
    expect(fetchMock.requests[5].url).toBe('/api/grants?subject_type=user&subject_id=u2');
    expect(root.textContent).toContain('openai/gpt-5');
  });

  it('creates a model allow row when a row is set to Allow', async () => {
    queueCatalog(fetchMock);
    fetchMock.respond(jsonResponse(201, grantFixture({ mode: 'allow' })));
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    pickSubject(root, 'user@example.com');
    await fixture.whenStable();
    fixture.detectChanges();

    const row = root.querySelector<HTMLElement>('tbody tr');
    if (row === null) {
      throw new Error('no model row');
    }
    clickSegment(row, 'Allow');
    await fixture.whenStable();
    fixture.detectChanges();

    const post = fetchMock.requests.find((request) => request.method === 'POST');
    expect(post?.url).toBe('/api/grants');
    expect(post?.headers.get('X-CSRF-Token')).toBe('csrf-1');
    expect(post?.body).toEqual({
      subject_type: 'user',
      subject_id: 'u2',
      resource_type: 'model',
      resource_id: 'm1',
      mode: 'allow',
    });
  });

  it('deletes a row when the cell is set back to Unset', async () => {
    queueCatalog(fetchMock, [grantFixture({ mode: 'allow' })]);
    fetchMock.respond(noContentResponse());
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    pickSubject(root, 'user@example.com');
    await fixture.whenStable();
    fixture.detectChanges();

    const row = root.querySelector<HTMLElement>('tbody tr');
    if (row === null) {
      throw new Error('no model row');
    }
    clickSegment(row, 'Unset');
    await fixture.whenStable();
    fixture.detectChanges();

    const remove = fetchMock.requests.find((request) => request.method === 'DELETE');
    expect(remove?.url).toBe('/api/grants/g1');
  });

  it('creates a pair row for one model under one credential', async () => {
    queueCatalog(fetchMock);
    fetchMock.respond(
      jsonResponse(201, grantFixture({ resource_type: 'pair', resource_id: 'm1\u001fc1' })),
    );
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    pickSubject(root, 'user@example.com');
    await fixture.whenStable();
    fixture.detectChanges();

    const credentialsTab = Array.from(
      root.querySelectorAll<HTMLElement>('button[role="tab"]'),
    ).find((candidate) => candidate.textContent?.trim() === 'Credentials');
    credentialsTab?.click();
    fixture.detectChanges();

    const expand = root.querySelector<HTMLButtonElement>('.expand');
    expand?.click();
    fixture.detectChanges();

    const pairRow = root.querySelector<HTMLElement>('.pair-row');
    expect(pairRow?.textContent).toContain('openai/gpt-5');
    if (pairRow === null) {
      throw new Error('no pair row');
    }
    clickSegment(pairRow, 'Allow');
    await fixture.whenStable();
    fixture.detectChanges();

    const post = fetchMock.requests.find((request) => request.method === 'POST');
    expect(post?.body).toEqual({
      subject_type: 'user',
      subject_id: 'u2',
      resource_type: 'pair',
      resource_id: 'm1\u001fc1',
      mode: 'allow',
    });
  });

  it('marks a specific row that a master deny shadows', async () => {
    queueCatalog(fetchMock, [
      grantFixture({ id: 'g0', resource_type: 'model', resource_id: '*', mode: 'deny' }),
      grantFixture({ id: 'g1', resource_type: 'model', resource_id: 'm1', mode: 'allow' }),
    ]);
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    pickSubject(root, 'user@example.com');
    await fixture.whenStable();
    fixture.detectChanges();

    expect(root.textContent).toContain('“All models” is Deny');
  });
});
