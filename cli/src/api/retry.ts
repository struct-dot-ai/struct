/**
 * Repeating a request the server says is worth repeating.
 *
 * `permissions_propagating` (409) means the provider refused a role or policy that may still be
 * on its way (an IAM change takes up to about a minute to reach every AWS endpoint). The refusal
 * carries `retryAfterSeconds` and `retryWindowSeconds`: wait that long and try again until the
 * window has passed, then show the server's last message. The web app follows the same rule, so
 * the browser and the CLI give up at the same time.
 */

import { ApiError } from './errors.js';
import { info, isJsonOutput } from '../cli/runtime.js';

const RETRYABLE = 'permissions_propagating';

interface RetryDetail {
  retryAfterSeconds?: unknown;
  retryWindowSeconds?: unknown;
}

function seconds(value: unknown, fallback: number): number {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0 ? value : fallback;
}

export async function withPropagationRetry<T>(
  call: () => Promise<T>,
  sleep: (ms: number) => Promise<void> = (ms) => new Promise((resolve) => setTimeout(resolve, ms))
): Promise<T> {
  const started = Date.now();
  for (let attempt = 1; ; attempt++) {
    try {
      return await call();
    } catch (error) {
      if (!(error instanceof ApiError) || error.code !== RETRYABLE) {
        throw error;
      }
      const detail = (error.detail ?? {}) as RetryDetail;
      const after = seconds(detail.retryAfterSeconds, 10);
      const window = seconds(detail.retryWindowSeconds, 90);
      if ((Date.now() - started) / 1000 + after > window) {
        throw error;
      }
      if (!isJsonOutput()) {
        info(`Waiting for the new permissions to take effect (attempt ${attempt})…`);
      }
      await sleep(after * 1000);
    }
  }
}
