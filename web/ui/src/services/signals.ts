import { rangeDuration, rangeLabel } from '../redesign/timeWords';
import type { TimeRangeState } from '../redesign/useTimeRange';
import { isRecord } from './documents';

/** How far back the services inventory looks, in seconds (`GET /api/telemetry/services`). */
export const INVENTORY_LOOKBACK_SECONDS = 7 * 86_400;
/** Shortest `since_seconds` accepted by `GET /api/telemetry/services`. */
export const MIN_SERVICES_LOOKBACK_SECONDS = 60;
/** Longest `since_seconds` accepted by `GET /api/telemetry/services` (30-day retention). */
export const MAX_SERVICES_LOOKBACK_SECONDS = 30 * 86_400;

export type SignalKey = 'traces' | 'logs' | 'metrics';

/** Record counts per signal for one service, from `GET /api/telemetry/services`. */
export type ServiceSignals = Partial<Record<SignalKey, number>>;

/** What time window signal record counts cover, and whether it matches the page's range. */
export type SignalsWindow = {
  sinceSeconds: number;
  shortLabel: string;
  longLabel: string;
  matchesRange: boolean;
};

const SIGNAL_ORDER: ReadonlyArray<{ key: SignalKey; label: string }> = [
  { key: 'traces', label: 'Traces' },
  { key: 'logs', label: 'Logs' },
  { key: 'metrics', label: 'Metrics' },
];

const fullCount = new Intl.NumberFormat('en-US');

/**
 * The `GET /api/telemetry/services` window for the page's selected time range. Relative ranges
 * between 1 minute and 30 days match the selected range; fixed windows and ranges under 1 minute
 * fall back to the 7-day inventory window because the endpoint only accepts `since_seconds`.
 */
export function signalsWindowFor(state: TimeRangeState): SignalsWindow {
  if ('range' in state) {
    const range = state.range.trim();
    const duration = rangeDuration(range);
    const seconds = duration !== null ? Math.round(duration / 1000) : null;
    if (
      seconds !== null &&
      seconds >= MIN_SERVICES_LOOKBACK_SECONDS &&
      seconds <= MAX_SERVICES_LOOKBACK_SECONDS
    ) {
      return {
        sinceSeconds: seconds,
        shortLabel: `last ${range}`,
        longLabel: rangeLabel(range).toLowerCase(),
        matchesRange: true,
      };
    }
  }
  return {
    sinceSeconds: INVENTORY_LOOKBACK_SECONDS,
    shortLabel: 'last 7d',
    longLabel: 'last 7 days',
    matchesRange: false,
  };
}

function signalCount(value: unknown): number | undefined {
  if (!isRecord(value)) {
    return undefined;
  }
  const { count } = value;
  return typeof count === 'number' && Number.isFinite(count) && count >= 0 ? count : undefined;
}

/** Parses a `GET /api/telemetry/services` answer into service names, per-signal counts and truncation. */
export function readServiceArrivals(data: unknown): {
  names: string[];
  byService: Map<string, ServiceSignals>;
  truncated: boolean;
} {
  const names: string[] = [];
  const byService = new Map<string, ServiceSignals>();
  if (!isRecord(data) || !Array.isArray(data.services)) {
    return { names, byService, truncated: false };
  }
  const seen = new Set<string>();
  for (const item of data.services as unknown[]) {
    if (!isRecord(item) || typeof item.serviceName !== 'string' || !item.serviceName) {
      continue;
    }
    const name = item.serviceName;
    if (!seen.has(name)) {
      seen.add(name);
      names.push(name);
    }
    const traces = signalCount(item.traces);
    const logs = signalCount(item.logs);
    const metrics = signalCount(item.metrics);
    const signals: ServiceSignals = {};
    if (traces !== undefined) signals.traces = traces;
    if (logs !== undefined) signals.logs = logs;
    if (metrics !== undefined) signals.metrics = metrics;
    if (Object.keys(signals).length) {
      byService.set(name, signals);
    }
  }
  return { names, byService, truncated: data.truncated === true };
}

/** Present signals for a service in display order: Traces, Logs, Metrics. */
export function signalEntries(
  signals: ServiceSignals | undefined
): Array<{ key: SignalKey; label: string; count: number }> {
  if (!signals) {
    return [];
  }
  return SIGNAL_ORDER.flatMap(({ key, label }) => {
    const count = signals[key];
    return typeof count === 'number' && Number.isFinite(count) ? [{ key, label, count }] : [];
  });
}

/** Full-precision tooltip text for a service's signal counts and the window they cover. */
export function signalsSummary(
  signals: ServiceSignals | undefined,
  window: SignalsWindow,
  truncated = false
): string {
  const entries = signalEntries(signals);
  if (!entries.length) {
    return truncated
      ? `Signal counts unavailable (${window.longLabel}; response truncated at 1,000 services)`
      : `No telemetry records in the ${window.longLabel}`;
  }
  const counts = entries
    .map(({ label, count }) => `${label}: ${fullCount.format(count)}`)
    .join(' · ');
  return `${counts} (${window.longLabel})`;
}
