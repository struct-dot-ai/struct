/**
 * Shared helpers for the backtest panel + sub-components.
 *
 * Most of this lived inline in ``MonitorBacktestPanel`` until the
 * panel split into per-region children (chart / table / headline).
 * Extracted so both the chart and the per-group sparklines can use
 * the same number/date formatters without duplicating them — getting
 * formatting subtly out of sync between the chart axis and the table
 * value column was a real risk during the rewrite.
 */

import type { MonitorThreshold } from '../../models';
import type { MonitorPreviewBucket } from '../backtest/models';
import { formatUtcTime } from '../../../redesign/timeWords';

/** The backtest shows every time in UTC, as the rest of the Monitors pages do. */
const utcClock = new Intl.DateTimeFormat('en-US', {
  timeZone: 'UTC',
  hour: '2-digit',
  minute: '2-digit',
  hourCycle: 'h23',
});
const utcDay = new Intl.DateTimeFormat('en-US', {
  timeZone: 'UTC',
  month: 'short',
  day: 'numeric',
});

// ---------------------------------------------------------------------------
// Comparator + threshold formatting
// ---------------------------------------------------------------------------

const COMPARATOR_SYMBOL: Record<string, string> = {
  gt: '>',
  lt: '<',
  gte: '>=',
  lte: '<=',
  eq: '=',
  neq: '!=',
};

export function formatThreshold(t: MonitorThreshold): string {
  return `${COMPARATOR_SYMBOL[t.comparator] ?? t.comparator} ${t.value}`;
}

/**
 * Where a threshold line's label sits. It hangs below its line in the upper half of the chart,
 * clear of labels along the top, and sits above it in the lower half, so a line on the floor
 * (a ``> 0`` threshold) keeps its label off the time axis. ``range`` is the y span shown,
 * ``[bottom, top]``.
 */
export function thresholdLabelPosition(
  value: number,
  [bottom, top]: readonly [number, number]
): 'insideTopRight' | 'insideBottomRight' {
  const span = top - bottom;
  return span > 0 && (value - bottom) / span >= 0.5 ? 'insideTopRight' : 'insideBottomRight';
}

/**
 * The y span a chart of these values shows, near enough to place a threshold's label: from 0
 * (or the lowest value) to the highest of the values and the threshold.
 */
export function valueRange(
  values: Iterable<number | null | undefined>,
  threshold: number
): [number, number] {
  let bottom = 0;
  let top = threshold;
  for (const value of values) {
    if (value != null && Number.isFinite(value)) {
      bottom = Math.min(bottom, value);
      top = Math.max(top, value);
    }
  }
  return [bottom, top];
}

// ---------------------------------------------------------------------------
// Duration formatting
// ---------------------------------------------------------------------------

export function formatDurationSeconds(seconds: number): string {
  if (seconds < 60) {
    return `${seconds}s`;
  }
  if (seconds < 3600) {
    return `${Math.round(seconds / 60)}m`;
  }
  if (seconds < 86400) {
    return `${Math.round(seconds / 3600)}h`;
  }
  return `${Math.round(seconds / 86400)}d`;
}

// ---------------------------------------------------------------------------
// Date formatting — chart axis (spans-aware) and short-row formats
// ---------------------------------------------------------------------------

/**
 * X-axis tick formatter that adapts to the visible window, in UTC:
 *
 * * < 24h  →  time only ("21:17")
 * * 1d–7d  →  short date and time ("Apr 28 21:17")
 * * 7d on  →  short date only ("Apr 28")
 *
 * Without this, ``toLocaleDateString`` produced the same string for
 * every tick within a day and recharts collapsed multiple ticks into
 * one — which is why a 17h backtest used to display only a single
 * "4/28/2026" tick.
 */
export function pickXTickFormatter(domain: [number, number]): (t: number) => string {
  const span = domain[1] - domain[0];
  const ONE_DAY = 86_400_000;
  const ONE_WEEK = 7 * ONE_DAY;
  if (span < ONE_DAY) {
    return (t: number) => utcClock.format(new Date(t));
  }
  if (span < ONE_WEEK) {
    return (t: number) => formatUtcTime(t);
  }
  return (t: number) => utcDay.format(new Date(t));
}

/** "Apr 22 01:00 UTC": short enough to sit inline in headers and table rows. Times are UTC. */
export function formatShortDate(d: Date): string {
  return `${formatUtcTime(d.getTime())} UTC`;
}

const MINUTE_MS = 60_000;
const HOUR_MS = 60 * MINUTE_MS;
const DAY_MS = 24 * HOUR_MS;
/** Steps between time-axis ticks, smallest first; each lands on round UTC times. */
const TICK_STEPS = [
  MINUTE_MS,
  5 * MINUTE_MS,
  10 * MINUTE_MS,
  15 * MINUTE_MS,
  30 * MINUTE_MS,
  HOUR_MS,
  3 * HOUR_MS,
  6 * HOUR_MS,
  12 * HOUR_MS,
  DAY_MS,
  2 * DAY_MS,
  7 * DAY_MS,
];

/**
 * The time axis's ticks: round UTC minutes, hours or days (at most about `count`), wherever the
 * browser is. Recharts would otherwise tick at every bucket, and a time scale at local hours.
 */
export function utcTicks([from, to]: [number, number], count = 5): number[] {
  const span = to - from;
  if (!(span > 0)) {
    return [];
  }
  const step =
    TICK_STEPS.find((each) => span / each <= count) ?? Math.ceil(span / count / DAY_MS) * DAY_MS;
  const ticks: number[] = [];
  for (let at = Math.ceil(from / step) * step; at <= to; at += step) {
    ticks.push(at);
  }
  return ticks;
}

// ---------------------------------------------------------------------------
// Number formatting — y-axis ticks + table value cells
// ---------------------------------------------------------------------------

/**
 * Compact y-axis tick formatter — keeps labels under ~4 chars so the
 * axis doesn't blow past its allotted width and clip on the left.
 * Token counts hit millions, latencies hit thousands of ms; raw
 * ``toString`` would produce "1,000,000" / "12,345" which won't fit.
 */
export function formatYTick(v: number): string {
  if (v === 0) {
    return '0';
  }
  const abs = Math.abs(v);
  if (abs >= 1_000_000) {
    return `${(v / 1_000_000).toLocaleString(undefined, { maximumFractionDigits: 1 })}M`;
  }
  if (abs >= 1_000) {
    return `${(v / 1_000).toLocaleString(undefined, { maximumFractionDigits: 1 })}K`;
  }
  if (abs < 1) {
    return v.toFixed(2);
  }
  return v.toLocaleString(undefined, { maximumFractionDigits: 1 });
}

/**
 * Compact for big numbers, two-decimal for small. Used in incident
 * row "peaked at X" and in the per-group table peak column.
 */
export function formatIncidentValue(v: number): string {
  if (Math.abs(v) >= 1000) {
    return v.toLocaleString(undefined, { maximumFractionDigits: 0 });
  }
  return v.toLocaleString(undefined, { maximumFractionDigits: 2 });
}

export function extractBacktestErrorMessage(exc: unknown): string {
  const detail = (exc as { response?: { data?: { detail?: unknown } } })?.response?.data?.detail;
  const detailMsg = (detail as { message?: unknown })?.message ?? detail;
  if (typeof detailMsg === 'string') {
    return detailMsg;
  }
  if (exc instanceof Error) {
    return exc.message;
  }
  return 'Backtest failed';
}

// ---------------------------------------------------------------------------
// Incident extraction — contiguous breach runs flattened to one record each
// ---------------------------------------------------------------------------

export type Incident = {
  startMs: number;
  endMs: number;
  peakValue: number;
  peakAt: number;
  /**
   * Number of breach buckets in this run. Duration = ``bucketCount ×
   * cadence_seconds`` (each bucket represents a window of that length,
   * so 2 adjacent 1m buckets cover 2m of wall clock — not 1m, which
   * is what ``endMs - startMs`` gives). Mirrors how the server
   * computes ``longest_firing_seconds`` so the two numbers agree.
   */
  bucketCount: number;
};

export function computeIncidents(buckets: readonly MonitorPreviewBucket[]): Incident[] {
  const out: Incident[] = [];
  let current: Incident | null = null;
  for (const bucket of buckets) {
    const at = new Date(bucket.at).getTime();
    if (bucket.breached && bucket.value !== null && bucket.value !== undefined) {
      if (!current) {
        current = {
          startMs: at,
          endMs: at,
          peakValue: bucket.value,
          peakAt: at,
          bucketCount: 1,
        };
      } else {
        current.endMs = at;
        current.bucketCount += 1;
        if (bucket.value > current.peakValue) {
          current.peakValue = bucket.value;
          current.peakAt = at;
        }
      }
    } else if (current) {
      out.push(current);
      current = null;
    }
  }
  if (current) {
    out.push(current);
  }
  // Most-recent first so the breach list scrolls naturally from
  // "what's happening now" down to historical breaches.
  return out.reverse();
}

// ---------------------------------------------------------------------------
// Group-color palette
// ---------------------------------------------------------------------------

/** The series ramp, `--series-0` to `--series-7` in `index.css`. */
const SERIES_STEPS = 8;

/** A group's colour: the grey series ramp, in order. */
export function colorForGroupIndex(idx: number): string {
  return `var(--series-${idx % SERIES_STEPS})`;
}

/**
 * Stable key for a group's dimensions object. The backend may emit
 * groups in any insertion order; the frontend keys legend toggles,
 * focus state, and hover state by this string so re-fetches don't
 * lose state when the underlying group object identity changes.
 *
 * Preserve existing single-axis keys. Composite tuples use an unambiguous
 * encoding that is also safe as a chart CSS variable and data key.
 */
export function groupKey(dimensions: Record<string, string>): string {
  const entries = Object.entries(dimensions).sort(([a], [b]) => a.localeCompare(b));
  if (entries.length <= 1) {
    return entries.map(([key, value]) => `${key}=${value}`).join('');
  }
  const bytes = new TextEncoder().encode(JSON.stringify(entries));
  return `group_${Array.from(bytes, (byte) => byte.toString(16).padStart(2, '0')).join('')}`;
}

/**
 * Display label for a group — single-axis case shows just the value
 * ("anthropic", "query_struct_telemetry"); composite groups show sorted
 * key=value pairs separately from the opaque identity.
 */
export function groupLabel(dimensions: Record<string, string>): string {
  const values = Object.values(dimensions);
  if (values.length === 0) {
    return '(unknown)';
  }
  if (values.length === 1) {
    return values[0];
  }
  return Object.entries(dimensions)
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([key, value]) => `${JSON.stringify(key)}=${JSON.stringify(value)}`)
    .join(', ');
}
