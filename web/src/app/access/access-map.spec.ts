import { signal } from '@angular/core';
import { type ComponentFixture, TestBed } from '@angular/core/testing';
import { FetchMock, errorResponse, jsonResponse } from '../../testing/fetch-mock';
import { AuthService, type User } from '../auth/auth.service';
import type { AccessMapResponse } from './access-map.types';
import { AccessMapPage } from './access-map';

const admin: User = {
  id: 'admin',
  email: 'admin@example.com',
  display_name: 'Admin',
  role: 'admin',
  must_change_password: false,
};

function authStub(isAdmin = true): object {
  return {
    user: signal<User | null>(admin),
    isAdmin: signal(isAdmin),
  };
}

function mapFixture(overrides: Partial<AccessMapResponse> = {}): AccessMapResponse {
  return {
    users: [
      { id: 'u1', email: 'user@acme.example', display_name: 'User', role: 'user' },
      { id: 'admin', email: 'admin@example.com', display_name: 'Admin', role: 'admin' },
    ],
    models: [{ id: 'm1', canonical_name: 'acme/brain', family: 'brain' }],
    edges: [
      {
        user_id: 'u1',
        model_id: 'm1',
        credentials: [
          {
            id: 'c1',
            label: 'primary',
            provider_id: 'p1',
            provider_name: 'acme',
            reason: 'allow grant on credential acme · primary',
          },
        ],
      },
    ],
    ...overrides,
  };
}

describe('AccessMapPage', () => {
  let fetchMock: FetchMock;

  beforeEach(() => {
    fetchMock = new FetchMock();
    vi.stubGlobal('fetch', fetchMock.fetch);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  async function create(isAdmin = true): Promise<ComponentFixture<AccessMapPage>> {
    TestBed.configureTestingModule({
      imports: [AccessMapPage],
      providers: [{ provide: AuthService, useValue: authStub(isAdmin) }],
    });
    await TestBed.compileComponents();
    const fixture = TestBed.createComponent(AccessMapPage);
    await new Promise((resolve) => setTimeout(resolve));
    await fixture.whenStable();
    fixture.detectChanges();
    return fixture;
  }

  it('renders the server-built edges instead of recomputing access', async () => {
    fetchMock.respond(jsonResponse(200, mapFixture()));
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    expect(fetchMock.requests[0].url).toBe('/api/access-map');
    expect(fetchMock.requests[0].credentials).toBe('include');
    expect(root.textContent).toContain('user@acme.example');
    expect(root.textContent).toContain('acme/brain');
    expect(root.textContent).toContain('1 reachable pairs');
    expect(root.querySelector('app-access-graph')).not.toBeNull();
  });

  it('filters accounts and models without re-evaluating grants', async () => {
    fetchMock.respond(jsonResponse(200, mapFixture()));
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    const input = root.querySelector<HTMLInputElement>('input#access-map-search');
    expect(input).not.toBeNull();
    input!.value = 'acme';
    input!.dispatchEvent(new Event('input'));
    fixture.detectChanges();

    expect(root.textContent).toContain('user@acme.example');
    expect(root.textContent).not.toContain('admin@example.com');
    expect(root.textContent).toContain('1 reachable pairs');
  });

  it('shows a failed server read with a retry', async () => {
    fetchMock.respond(errorResponse(500, 'internal_error', 'The map could not be built.'));
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    expect(root.textContent).toContain('The map could not be built.');
    expect(root.textContent).toContain('Try again');
  });

  it('refuses to call the API for a non-admin session', async () => {
    const fixture = await create(false);
    const root = fixture.nativeElement as HTMLElement;

    expect(fetchMock.requests).toHaveLength(0);
    expect(root.textContent).toContain('Forbidden');
  });
});
