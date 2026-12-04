import { runError, type SyncStatus } from './catalog.types';

/** How often a background price sync is polled for completion. */
const PRICE_SYNC_POLL_MS = 2000;

/** How many consecutive status reads may fail before polling gives up. */
const MAX_CONSECUTIVE_FAILURES = 5;

/** Options for {@link pollPriceSync}. */
export interface PriceSyncPollOptions {
  intervalMs?: number;
  /** Returns true when the caller no longer wants the result (e.g. page left). */
  isCancelled?: () => boolean;
}

/**
 * Polls the sync status endpoint until the background run settles.
 *
 * `onStatus` receives every successful read so the caller can render progress
 * (the spinner and the `running` badge). Transient read failures are retried;
 * after {@link MAX_CONSECUTIVE_FAILURES} in a row polling stops. Resolves with
 * the settled status, or `null` when polling was cancelled or gave up.
 */
export async function pollPriceSync(
  read: () => Promise<SyncStatus>,
  onStatus: (status: SyncStatus) => void,
  options: PriceSyncPollOptions = {},
): Promise<SyncStatus | null> {
  const intervalMs = options.intervalMs ?? PRICE_SYNC_POLL_MS;
  const isCancelled = options.isCancelled ?? (() => false);
  let failures = 0;
  for (;;) {
    if (isCancelled()) {
      return null;
    }
    try {
      const status = await read();
      failures = 0;
      if (isCancelled()) {
        return null;
      }
      onStatus(status);
      if (!status.running) {
        return status;
      }
    } catch {
      failures += 1;
      if (failures >= MAX_CONSECUTIVE_FAILURES) {
        return null;
      }
    }
    await new Promise<void>((resolve) => setTimeout(resolve, intervalMs));
  }
}

/** The notice or error a settled price sync produces. */
export interface PriceSyncOutcome {
  notice: string | null;
  error: string | null;
}

/**
 * Maps a settled run to the notice or error both pages show.
 *
 * `expectedRunId` is the run the page started (null when an already-running run
 * is being watched); a settled row with another id means this run could not be
 * recorded. The completed row is the only proof the sync happened, so the
 * mapping lives here instead of in each page.
 */
export function describePriceSyncResult(
  status: SyncStatus,
  expectedRunId: string | null,
): PriceSyncOutcome {
  const run = status.last_run;
  if (run === null) {
    return {
      notice: null,
      error: 'The price sync finished without recording a run.',
    };
  }
  if (expectedRunId !== null && run.id !== expectedRunId) {
    return {
      notice: null,
      error: 'The price sync could not be recorded; check the server logs.',
    };
  }
  const error = runError(run);
  if (run.status === 'error') {
    return {
      notice: null,
      error: error ?? 'The price sync failed and no snapshot was kept.',
    };
  }
  if (run.status === 'stale-if-error') {
    return {
      notice: null,
      error: `The price sync failed; the previous snapshot is being served.${
        error === null ? '' : ` ${error}`
      }`,
    };
  }
  return {
    notice: `Price sync finished: ${run.model_count} models imported.`,
    error: null,
  };
}
