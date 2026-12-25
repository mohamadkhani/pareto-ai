import { signal } from '@angular/core';
import { type ComponentFixture, TestBed } from '@angular/core/testing';
import { FetchMock, jsonResponse } from '../../testing/fetch-mock';
import { waitForText } from '../../testing/wait-for';
import { AuthService, type User } from '../auth/auth.service';
import type { Credential, Model, Offering, Provider } from '../catalog/catalog.types';
import type { UserView } from '../users/users.types';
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

function modelFixture(): Model {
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
  };
}

function providerFixture(): Provider {
  return {
    id: 'p1',
    name: 'OpenAI',
    kind: 'openai_compatible',
    base_url: 'https://api.openai.com/v1',
    enabled: true,
    preset: null,
    reported_cost: null,
    last_discovery_at: null,
    last_discovery_created: null,
    last_discovery_unchanged: null,
    connectors: [],
    created_at: '2026-01-01T00:00:00.000Z',
    updated_at: '2026-01-01T00:00:00.000Z',
  };
}

function credentialFixture(): Credential {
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
  };
}

function offeringFixture(): Offering {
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
  };
}

/** Routes the page and the matrix it renders. */
function setUpRoutes(fetchMock: FetchMock, users: UserView[]): void {
  fetchMock.respondTo('/api/users', () => jsonResponse(200, users));
  fetchMock.respondTo('/api/models', () => jsonResponse(200, [modelFixture()]));
  fetchMock.respondTo('/api/offerings', () => jsonResponse(200, [offeringFixture()]));
  fetchMock.respondTo('/api/providers/p1/credentials', () =>
    jsonResponse(200, [credentialFixture()]),
  );
  fetchMock.respondTo('/api/providers', () => jsonResponse(200, [providerFixture()]));
  fetchMock.respondTo('/api/grants?', () => jsonResponse(200, []));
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

  it('loads subjects, then renders the shared matrix after a pick', async () => {
    setUpRoutes(fetchMock, [userFixture()]);
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    expect(root.textContent).toContain('Choose a subject');
    expect(root.querySelector('app-access-matrix')).toBeNull();

    pickSubject(root, 'user@example.com');
    await waitForText(fixture, root, 'openai/gpt-5');

    expect(root.querySelector('app-access-matrix')).not.toBeNull();
  });
});
