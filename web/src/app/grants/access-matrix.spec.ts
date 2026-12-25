import { type ComponentFixture, TestBed } from '@angular/core/testing';
import { FetchMock, jsonResponse, noContentResponse } from '../../testing/fetch-mock';
import { waitFor, waitForText } from '../../testing/wait-for';
import type { Credential, Model, Offering, Provider } from '../catalog/catalog.types';
import { AccessMatrix } from './access-matrix';
import type { GrantView } from './grants.types';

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
    reported_cost: null,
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

/** Routes the catalog and the subject's grant list; the test queues writes. */
function setUpRoutes(fetchMock: FetchMock, grants: GrantView[]): void {
  fetchMock.respondTo('/api/models', () => jsonResponse(200, [modelFixture()]));
  fetchMock.respondTo('/api/offerings', () => jsonResponse(200, [offeringFixture()]));
  fetchMock.respondTo('/api/providers/p1/credentials', () =>
    jsonResponse(200, [credentialFixture()]),
  );
  fetchMock.respondTo('/api/providers', () => jsonResponse(200, [providerFixture()]));
  fetchMock.respondTo('/api/grants?', () => jsonResponse(200, grants));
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

describe('AccessMatrix', () => {
  let fetchMock: FetchMock;

  beforeEach(() => {
    fetchMock = new FetchMock();
    vi.stubGlobal('fetch', fetchMock.fetch);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  async function create(grants: GrantView[] = []): Promise<ComponentFixture<AccessMatrix>> {
    setUpRoutes(fetchMock, grants);
    TestBed.configureTestingModule({ imports: [AccessMatrix] });
    await TestBed.compileComponents();
    const fixture = TestBed.createComponent(AccessMatrix);
    fixture.componentRef.setInput('subjectType', 'user');
    fixture.componentRef.setInput('subjectId', 'u2');
    await waitFor(
      fixture,
      () => (fixture.nativeElement as HTMLElement).querySelector('tbody tr') !== null,
      'the model rows',
    );
    fixture.detectChanges();
    return fixture;
  }

  it('creates a model allow row when a row is set to Allow', async () => {
    fetchMock.respond(jsonResponse(201, grantFixture({ mode: 'allow' })));
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    const row = root.querySelector<HTMLElement>('tbody tr');
    if (row === null) {
      throw new Error('no model row');
    }
    clickSegment(row, 'Allow');
    await fixture.whenStable();
    fixture.detectChanges();

    const post = fetchMock.requests.find((request) => request.method === 'POST');
    expect(post?.url).toBe('/api/grants');
    expect(post?.body).toEqual({
      subject_type: 'user',
      subject_id: 'u2',
      resource_type: 'model',
      resource_id: 'm1',
      mode: 'allow',
    });
  });

  it('deletes a row when the cell is set back to Unset', async () => {
    fetchMock.respond(noContentResponse());
    const fixture = await create([grantFixture({ mode: 'allow' })]);
    const root = fixture.nativeElement as HTMLElement;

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
    fetchMock.respond(
      jsonResponse(201, grantFixture({ resource_type: 'pair', resource_id: 'm1\u001fc1' })),
    );
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    const credentialsTab = Array.from(
      root.querySelectorAll<HTMLElement>('button[role="tab"]'),
    ).find((candidate) => candidate.textContent?.trim() === 'Credentials');
    credentialsTab?.click();
    fixture.detectChanges();

    root.querySelector<HTMLButtonElement>('.expand')?.click();
    fixture.detectChanges();

    const pairRow = await waitFor(
      fixture,
      () => root.querySelector<HTMLElement>('.pair-row'),
      'the pair row',
    );
    expect(pairRow.textContent).toContain('openai/gpt-5');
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
    const fixture = await create([
      grantFixture({ id: 'g0', resource_type: 'model', resource_id: '*', mode: 'deny' }),
      grantFixture({ id: 'g1', resource_type: 'model', resource_id: 'm1', mode: 'allow' }),
    ]);
    const root = fixture.nativeElement as HTMLElement;

    await waitForText(fixture, root, '“All models” is Deny');
  });
});
