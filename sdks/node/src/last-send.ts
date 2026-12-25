/**
 * How long a stopping app keeps sending.
 *
 * `struct.shutdown()` and the preloads each have a time limit for a Struct that doesn't answer. While
 * Struct does answer, they go on past that limit: until it has been silent for three seconds, and at
 * most until nine seconds after the stop began. A preload that stops after `struct.shutdown()` has
 * what that left of the nine seconds, and at least its own limit.
 *
 * All of this is kept in the shared registry, because the app's telemetry and the SDK's can come from
 * different module formats.
 */
import { performance } from "node:perf_hooks";
import { clearTimeout, setTimeout } from "node:timers";

import { getGlobalState, peekGlobalState } from "./global-state.js";

const LIMITS = {
  /** As long as one export attempt waits for an answer (`EXPORT_ATTEMPT_TIMEOUT_MS`). */
  silenceMs: 3_000,
  /** Below the ten seconds Docker gives a container to stop. */
  longestMs: 9_000,
};

let limits = LIMITS;

/** Tests only: other limits; no argument restores them. */
export function setLastSendLimitsForTests(changed: Partial<typeof LIMITS> = {}): void {
  limits = { ...LIMITS, ...changed };
}

export const monotonicNow = performance.now.bind(performance);

type Kept = "answeredAt" | "shutdownMs";

/** Keeps a value in the shared registry. If the app froze that, a last send has only its own limit. */
function keep(name: Kept, value: number): void {
  try {
    getGlobalState()[name] = value;
  } catch {
    // Nothing is kept.
  }
}

function kept(name: Kept): number {
  try {
    return peekGlobalState()?.[name] ?? 0;
  } catch {
    return 0;
  }
}

/**
 * Struct took an export, or asked for it again in `retryInMs`. A retry further away than the silence
 * that ends the last send is no reason to wait for it.
 */
export function structAnswered(retryInMs = 0): void {
  if (retryInMs < limits.silenceMs) keep("answeredAt", monotonicNow());
}

/** `struct.shutdown()`, called at `startedAt`, has nothing more to send. */
export function shutdownSent(startedAt: number): void {
  keep("shutdownMs", Math.max(kept("shutdownMs"), monotonicNow() - startedAt));
}

/** When the stop began of which the preload's last send is the end. */
export function stopBegan(): number {
  return monotonicNow() - kept("shutdownMs");
}

/**
 * Calls `stop` when a last send that began at `startedAt` has to end: in `limitMs` from now, or later
 * while Struct answers. The wait keeps Node running only with `keepAlive`. Returns how to cancel it.
 */
export function limitLastSend(
  stop: () => void,
  limitMs: number,
  keepAlive: boolean,
  startedAt = monotonicNow()
): () => void {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const wait = (ms: number) => {
    timer = setTimeout(check, ms);
    if (!keepAlive) timer.unref();
  };
  const check = () => {
    const answeredAt = kept("answeredAt");
    const goesOnFor =
      answeredAt > startedAt
        ? Math.min(answeredAt + limits.silenceMs, startedAt + limits.longestMs) - monotonicNow()
        : 0;
    if (goesOnFor > 0) wait(goesOnFor);
    else stop();
  };
  if (limitMs > 0) wait(limitMs);
  else check();
  return () => clearTimeout(timer);
}
