/**
 * The bounded wait both browser authorizations use (`struct connect <app>` and
 * `struct connect custom-mcp --auth oauth`): every sleep and request fits in the time left, a brief
 * outage is retried, and an answer that arrives after the deadline is not accepted.
 */
import { setTimeout as sleep } from 'node:timers/promises';
import { ApiError } from '../api/errors.js';
import { CliError } from './runtime.js';

/** Too little time left to send a request at all: that is the timeout. */
export const MIN_REQUEST_MS = 100;

/** Polls in a row that may fail for a moment (the network, or a 5xx such as `session_store_unavailable`). */
export const MAX_TRANSIENT_FAILURES = 5;

/**
 * Poll until `isFinal` accepts an answer, within `deadline`. `poll` gets the time left as a function, to
 * measure it right before it sends (after any login renewal, which it awaits); when too little is left it
 * rejects with `timedOut()`. A failure once the deadline passed is `timedOut()`, whatever it was; before it,
 * `mapError` turns a refusal into the caller's own error (or returns undefined to keep the default handling);
 * the 6th transient failure in a row is thrown as it came.
 */
export async function pollUntil<T>(
  poll: (timeLeft: () => number) => Promise<T>,
  {
    deadline,
    intervalMs,
    isFinal,
    timedOut,
    mapError = () => undefined,
    now = Date.now,
  }: {
    deadline: number;
    /** Read before each sleep, so it may follow the last answer. */
    intervalMs: () => number;
    isFinal: (answer: T) => boolean;
    timedOut: () => CliError;
    mapError?: (error: unknown) => CliError | undefined;
    now?: () => number;
  }
): Promise<T> {
  let transientFailures = 0;
  for (let first = true; ; first = false) {
    if (!first) {
      await sleep(Math.min(intervalMs(), Math.max(0, deadline - now())));
    }
    if (deadline - now() < MIN_REQUEST_MS) throw timedOut();
    let answer: T;
    try {
      answer = await poll(() => deadline - now());
      transientFailures = 0;
    } catch (error) {
      // The deadline first: a refusal that arrives after it (a 404 once the session expired) is the timeout.
      if (now() >= deadline || (error instanceof CliError && error.code === 'timeout')) {
        throw timedOut();
      }
      const mapped = mapError(error);
      if (mapped) throw mapped;
      const transient =
        error instanceof CliError &&
        (error.code === 'network_error' || (error instanceof ApiError && error.status >= 500));
      if (transient && ++transientFailures <= MAX_TRANSIENT_FAILURES) continue;
      throw error;
    }
    // A result that arrives after the deadline is not accepted, final or not.
    if (now() >= deadline) throw timedOut();
    if (isFinal(answer)) return answer;
  }
}
