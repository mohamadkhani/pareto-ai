import { type ComponentFixture, TestBed } from '@angular/core/testing';
import { FetchMock, errorResponse, jsonResponse } from '../../testing/fetch-mock';
import type { V1Model } from './available-models.types';
import { AvailableModels } from './available-models';

function v1Model(overrides: Partial<V1Model> = {}): V1Model {
  return {
    id: 'brain-1',
    name: 'Brain 1',
    context_length: 200000,
    max_output_tokens: 8192,
    modalities: { input: ['text', 'image'], output: ['text'] },
    price: {
      input_per_m: 1.25,
      output_per_m: 2.5,
      cache_read_per_m: null,
      cache_write_per_m: null,
      reasoning_per_m: null,
      request_fee: null,
      currency: 'USD',
    },
    reasoning: null,
    ...overrides,
  };
}

function typeInto(root: HTMLElement, selector: string, value: string): void {
  const input = root.querySelector<HTMLInputElement>(selector);
  if (input === null) {
    throw new Error(`no input matching ${selector}`);
  }
  input.value = value;
  input.dispatchEvent(new Event('input'));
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

describe('AvailableModels', () => {
  let fetchMock: FetchMock;

  beforeEach(() => {
    fetchMock = new FetchMock();
    vi.stubGlobal('fetch', fetchMock.fetch);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  async function create(): Promise<ComponentFixture<AvailableModels>> {
    TestBed.configureTestingModule({ imports: [AvailableModels] });
    await TestBed.compileComponents();
    const fixture = TestBed.createComponent(AvailableModels);
    // The page reads `/v1/models` from its constructor; let the fetch promise
    // chain (request → JSON → signal) settle before asserting on the DOM.
    await new Promise((resolve) => setTimeout(resolve));
    await fixture.whenStable();
    fixture.detectChanges();
    return fixture;
  }

  it('reads the grant-filtered /v1/models list and shows combos as their own kind', async () => {
    fetchMock.respond(
      jsonResponse(200, {
        data: [v1Model(), v1Model({ id: 'combo:smart', name: 'smart', context_length: 64000 })],
      }),
    );
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    expect(fetchMock.requests[0].url).toBe('/v1/models');
    expect(fetchMock.requests[0].method).toBe('GET');
    expect(fetchMock.requests[0].credentials).toBe('include');
    expect(root.textContent).toContain('brain-1');
    expect(root.textContent).toContain('combo:smart');
    expect(root.textContent).toContain('combo');
    expect(root.textContent).toContain('text, image → text');
    expect(root.textContent).toContain('in $1.25 · out $2.50');
  });

  it('uses the singular for a single model', async () => {
    fetchMock.respond(jsonResponse(200, { data: [v1Model()] }));
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    expect(root.textContent).toContain('1 model');
    expect(root.textContent).not.toContain('1 models');
  });

  it('keeps the reasoning chip grouped with the model name', async () => {
    fetchMock.respond(
      jsonResponse(200, {
        data: [v1Model({ reasoning: { supported: true, efforts: ['low'] } })],
      }),
    );
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    const title = root.querySelector('.model-title');
    expect(title?.textContent).toContain('Brain 1');
    expect(title?.textContent).toContain('reasoning');
  });

  it('copies the exact model id and acknowledges it', async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal('navigator', { clipboard: { writeText } });
    fetchMock.respond(jsonResponse(200, { data: [v1Model()] }));
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    const copy = buttonByLabel(root, 'Copy model id brain-1');
    copy.click();
    await new Promise((resolve) => setTimeout(resolve));
    await fixture.whenStable();
    fixture.detectChanges();

    expect(writeText).toHaveBeenCalledWith('brain-1');
    expect(copy.textContent?.trim()).toBe('Copied');
  });

  it('filters by id, name, or modality', async () => {
    fetchMock.respond(
      jsonResponse(200, {
        data: [
          v1Model(),
          v1Model({
            id: 'image-only',
            name: 'Image Only',
            modalities: { input: ['image'], output: ['image'] },
          }),
        ],
      }),
    );
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    typeInto(root, 'input#available-models-search', 'image-only');
    fixture.detectChanges();
    expect(root.textContent).toContain('image-only');
    expect(root.textContent).not.toContain('brain-1');
    expect(root.textContent).toContain('1 of 2 models');
  });

  it('explains an account with no access instead of showing an empty table', async () => {
    fetchMock.respond(jsonResponse(200, { data: [] }));
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    expect(root.textContent).toContain('No models available');
    expect(root.textContent).toContain('Ask an administrator');
  });

  it('surfaces a failed read with a retry', async () => {
    fetchMock.respond(errorResponse(500, 'internal_error', 'The model list could not be built.'));
    const fixture = await create();
    const root = fixture.nativeElement as HTMLElement;

    expect(root.textContent).toContain('The model list could not be built.');
    expect(root.textContent).toContain('Try again');
  });
});
