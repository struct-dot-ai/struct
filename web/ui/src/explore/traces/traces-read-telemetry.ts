import { failedResponse, isCancelled, trackExplore } from '../source';
import { ExploreHeld } from '../../telemetry/explore-results';

/**
 * A read of the Traces tab that `explore.trace_read_outcome` doesn't cover: the count over time,
 * the facets, the duration histogram, and an opened trace's own read.
 */
export type TracesTabRead = 'count' | 'facets' | 'duration' | 'trace';
type Outcome = 'success' | 'failure' | 'cancelled';

/**
 * Runs `read` and sends one `explore.traces_tab_read` event when it ends, as the Logs tab's
 * companions send `explore.log_read_outcome`: which read, `success`, `failure` or `cancelled` (a
 * newer run or a closed trace stopped it, or the page held it for an earlier refusal's delay and
 * sent nothing), its duration and, for a failure, the HTTP status (0 when there was no answer). It
 * carries no filter, ids or telemetry contents.
 */
export async function observeTracesTabRead<T>(
  read: TracesTabRead,
  signal: AbortSignal,
  run: () => Promise<T>
): Promise<T> {
  const started = performance.now();
  const finish = (outcome: Outcome, status?: number) => {
    try {
      trackExplore('explore.traces_tab_read', {
        read,
        outcome,
        durationMs: Math.round(performance.now() - started),
        ...(outcome === 'failure' ? { status: status ?? 0 } : {}),
      });
    } catch {
      // Telemetry never fails a read.
    }
  };
  try {
    const result = await run();
    finish('success');
    return result;
  } catch (error) {
    if (
      signal.aborted ||
      isCancelled(error) ||
      error instanceof ExploreHeld ||
      (error instanceof DOMException && error.name === 'AbortError')
    ) {
      finish('cancelled');
    } else {
      finish('failure', failedResponse(error)?.status ?? 0);
    }
    throw error;
  }
}
