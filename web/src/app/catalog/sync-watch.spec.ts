import type { SyncRun, SyncStatus } from './catalog.types';
import { describePriceSyncResult, pollPriceSync } from './sync-watch';

function run(overrides: Partial<SyncRun> = {}): SyncRun {
  return {
    id: 'run-1',
    source: 'openrouter',
    started_at: '2026-12-04T00:00:00.000Z',
    finished_at: '2026-12-04T00:01:00.000Z',
    status: 'success',
    model_count: 12,
    detail: null,
    ...overrides,
  };
}

function status(overrides: Partial<SyncStatus> = {}): SyncStatus {
  return {
    last_run: run(),
    running: false,
    running_since: null,
    snapshot_stale: false,
    ttl_hours: 24,
    ...overrides,
  };
}

describe('pollPriceSync', () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('polls until the run settles and reports every read', async () => {
    const reads = [status({ running: true }), status()];
    const read = vi.fn(async () => reads.shift() ?? status());
    const seen: SyncStatus[] = [];

    const settled = pollPriceSync(read, (next) => seen.push(next), { intervalMs: 10 });
    await vi.runAllTimersAsync();

    expect((await settled)?.running).toBe(false);
    expect(seen.map((entry) => entry.running)).toEqual([true, false]);
    expect(read).toHaveBeenCalledTimes(2);
  });

  it('gives up after five consecutive read failures', async () => {
    const read = vi.fn(async () => {
      throw new Error('unreachable');
    });
    const seen: SyncStatus[] = [];

    const settled = pollPriceSync(read, (next) => seen.push(next), { intervalMs: 10 });
    await vi.runAllTimersAsync();

    expect(await settled).toBeNull();
    expect(seen).toEqual([]);
    expect(read).toHaveBeenCalledTimes(5);
  });

  it('stops without reading when the caller is already gone', async () => {
    const read = vi.fn(async () => status());

    const settled = await pollPriceSync(read, () => undefined, {
      isCancelled: () => true,
    });

    expect(settled).toBeNull();
    expect(read).not.toHaveBeenCalled();
  });
});

describe('describePriceSyncResult', () => {
  it('reports a successful run with its model count', () => {
    expect(describePriceSyncResult(status(), 'run-1')).toEqual({
      notice: 'Price sync finished: 12 models imported.',
      error: null,
    });
  });

  it('reports a failed run with its recorded error', () => {
    const failed = status({
      last_run: run({ status: 'error', detail: { error: 'upstream 502' } }),
    });
    expect(describePriceSyncResult(failed, 'run-1')).toEqual({
      notice: null,
      error: 'upstream 502',
    });
  });

  it('reports the served previous snapshot for stale-if-error', () => {
    const stale = status({ last_run: run({ status: 'stale-if-error', detail: null }) });
    expect(describePriceSyncResult(stale, 'run-1').error).toBe(
      'The price sync failed; the previous snapshot is being served.',
    );
  });

  it('reports a run that recorded nothing', () => {
    expect(describePriceSyncResult(status({ last_run: null }), 'run-1')).toEqual({
      notice: null,
      error: 'The price sync finished without recording a run.',
    });
  });

  it('rejects a settled row that is not the run this page started', () => {
    expect(describePriceSyncResult(status(), 'another-run')).toEqual({
      notice: null,
      error: 'The price sync could not be recorded; check the server logs.',
    });
  });
});
