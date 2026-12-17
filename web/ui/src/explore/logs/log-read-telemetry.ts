import { isCancelled, trackExplore } from '../source';
import { ExploreHeld } from '../../telemetry/explore-results';

/** A Logs companion read: the facets' `fields` read or the patterns' `table` read. */
export type LogRead = 'facets' | 'patterns';
type Outcome = 'success' | 'failure' | 'cancelled';

/**
 * Runs `read` and sends one `explore.log_read_outcome` event when it ends, as Explore's trace
 * reads send `explore.trace_read_outcome`: which read, `success`, `failure` (a refusal or any other
 * error) or `cancelled` (the run moved on, or the page held the read for an earlier refusal's delay
 * and sent nothing), and its duration. It carries no log content.
 */
export async function observeLogRead<T>(
  read: LogRead,
  signal: AbortSignal,
  run: () => Promise<T>
): Promise<T> {
  const started = performance.now();
  const finish = (outcome: Outcome) => {
    try {
      trackExplore('explore.log_read_outcome', {
        read,
        outcome,
        durationMs: Math.round(performance.now() - started),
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
    finish(
      signal.aborted ||
        isCancelled(error) ||
        error instanceof ExploreHeld ||
        (error instanceof DOMException && error.name === 'AbortError')
        ? 'cancelled'
        : 'failure'
    );
    throw error;
  }
}
