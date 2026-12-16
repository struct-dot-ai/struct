/**
 * The `STRUCT_OBSERVATIONS` switch, read by `struct.init()`, the load-time entry and `withStruct`:
 * `off`, `false` or `0` (any case, surrounding space ignored) turns Observations off. It imports
 * nothing, so the Next.js config entry reads it without loading the runtime.
 */
const savedIsFinite = Number.isFinite;
const savedNumber = Number;
const savedMin = Math.min;
const savedMax = Math.max;

/** Default Observations configuration poll interval in milliseconds (2 s). */
export const DEFAULT_OBSERVATION_POLL_INTERVAL_MS = 2_000;

/** Minimum allowed Observations configuration poll interval in milliseconds (500 ms). */
export const MIN_OBSERVATION_POLL_INTERVAL_MS = 500;

/** Largest delay Node timers accept without overflowing to 1 ms. */
const MAX_TIMER_MS = 2_147_483_647;

/** Environment variable configuring the Observations poll interval in milliseconds. */
export const OBSERVATIONS_POLL_INTERVAL_ENV = 'STRUCT_OBSERVATIONS_POLL_INTERVAL_MS';

export function observationsSwitchedOff(value: string | undefined): boolean {
  if (typeof value !== 'string') return false;
  const normalized = value.trim().toLowerCase();
  return normalized === 'off' || normalized === 'false' || normalized === '0';
}

function clampPollInterval(ms: number): number | undefined {
  if (!savedIsFinite(ms) || ms <= 0) return undefined;
  return savedMin(savedMax(ms, MIN_OBSERVATION_POLL_INTERVAL_MS), MAX_TIMER_MS);
}

/**
 * Resolves the Observations configuration poll interval in milliseconds.
 *
 * Precedence: explicit `InitOptions.observationPollIntervalMs` >
 * `STRUCT_OBSERVATIONS_POLL_INTERVAL_MS` > default 2000 ms.
 * Positive finite values below `MIN_OBSERVATION_POLL_INTERVAL_MS` (500 ms) are
 * clamped to the lower bound. Invalid explicit or environment values use the
 * default; the environment is used only when the explicit option is undefined.
 */
export function resolveObservationPollIntervalMs(
  explicit: unknown,
  envValue: string | undefined
): number {
  if (explicit !== undefined) {
    if (typeof explicit === 'number') {
      const clamped = clampPollInterval(explicit);
      if (clamped !== undefined) return clamped;
    }
    return DEFAULT_OBSERVATION_POLL_INTERVAL_MS;
  }
  if (typeof envValue === 'string') {
    const trimmed = envValue.trim();
    if (trimmed !== '') {
      const parsed = savedNumber(trimmed);
      const clamped = clampPollInterval(parsed);
      if (clamped !== undefined) return clamped;
    }
  }
  return DEFAULT_OBSERVATION_POLL_INTERVAL_MS;
}

export type FileTracingMode = boolean | 'function' | 'file';

export type NormalizedFileTracingMode = 'off' | 'function' | 'file';

/** Validates an incoming `preserveFileTracing` option value; returns `undefined` when invalid. */
export function parseFileTracingMode(value: unknown): FileTracingMode | undefined {
  if (typeof value === 'boolean' || value === 'function' || value === 'file') return value;
  return undefined;
}

/** Normalizes `preserveFileTracing` (`true`/`'function'` -> `'function'`, `'file'` -> `'file'`, else `'off'`). */
export function normalizeFileTracingMode(value: unknown): NormalizedFileTracingMode {
  if (value === true || value === 'function') return 'function';
  if (value === 'file') return 'file';
  return 'off';
}
