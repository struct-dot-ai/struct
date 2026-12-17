import type { MonitorThreshold, MonitorTimeseriesBucket, MonitorTimeseriesResult } from '../models';

export const TILE_WINDOW_SECONDS = 6 * 60 * 60;
export const TILE_BUCKET_SECONDS = 5 * 60;

/** One measurement, as a fraction of the window's width (0 to 1) and its value. */
export type TilePoint = {
  x: number;
  value: number;
  /** The first point after missing buckets: the line starts again here instead of joining them. */
  gap?: boolean;
};

export type TileLine = {
  /** The latest value, or null when there is none. */
  now: number | null;
  /** The values, oldest first. */
  points: TilePoint[];
  /** The drawing's top and bottom: the values and the limit with a quarter of room past it. */
  top: number;
  bottom: number;
  limit: number | null;
  /** Each firing in the window, as fractions of its width; overlapping ones are merged. */
  shades: Array<{ from: number; to: number }>;
};

type Latest = { value: number; at: number };

/** The last bucket that has a value: its value and when. */
function latest(buckets: readonly MonitorTimeseriesBucket[]): Latest | null {
  for (let index = buckets.length - 1; index >= 0; index -= 1) {
    const { value } = buckets[index];
    const at = Date.parse(buckets[index].at);
    if (typeof value === 'number' && Number.isFinite(value) && Number.isFinite(at)) {
      return { value, at };
    }
  }
  return null;
}

/** Whether `a` is further into firing than `b`, by the monitor's comparator. */
function worse(threshold: MonitorThreshold | null | undefined): (a: number, b: number) => boolean {
  const limit = threshold?.value ?? 0;
  switch (threshold?.comparator) {
    case 'lt':
    case 'lte':
      return (a, b) => a < b;
    case 'eq':
      return (a, b) => Math.abs(a - limit) < Math.abs(b - limit);
    case 'neq':
      return (a, b) => Math.abs(a - limit) > Math.abs(b - limit);
    case 'gt':
    case 'gte':
    case undefined:
      return (a, b) => a > b;
  }
}

function clamp(value: number, low: number, high: number) {
  return Math.min(high, Math.max(low, value));
}

/**
 * What a firing tile draws from its monitor's timeseries: the group furthest past the limit (or
 * the one line of an ungrouped monitor), the limit, and each firing in the six hours shaded.
 * Groups are compared at the same, latest time: a group that stopped reporting does not win.
 */
export function tileLine(result: MonitorTimeseriesResult, windowEnd: number): TileLine {
  const isWorse = worse(result.threshold);
  const candidates = [result.buckets, ...(result.groups ?? []).map((group) => group.buckets)].map(
    (buckets) => ({ buckets, last: latest(buckets) })
  );
  const newest = Math.max(...candidates.map(({ last }) => last?.at ?? -Infinity));
  let buckets = result.buckets;
  let now: number | null = null;
  for (const candidate of candidates) {
    const last = candidate.last;
    if (last?.at === newest && (now === null || isWorse(last.value, now))) {
      buckets = candidate.buckets;
      now = last.value;
    }
  }
  const windowMs = (result.windowSeconds || TILE_WINDOW_SECONDS) * 1000;
  const start = windowEnd - windowMs;
  // A bucket the server left out is missing too: more than one bucket's time between two values.
  const bucketMs = (result.bucketSeconds || TILE_BUCKET_SECONDS) * 1000;
  const points: TilePoint[] = [];
  let missing = false;
  let lastAt = -Infinity;
  for (const bucket of buckets) {
    const at = Date.parse(bucket.at);
    const { value } = bucket;
    if (typeof value === 'number' && Number.isFinite(value) && Number.isFinite(at)) {
      const gap = points.length > 0 && (missing || at - lastAt > bucketMs * 1.5);
      points.push({ x: clamp((at - start) / windowMs, 0, 1), value, ...(gap ? { gap } : {}) });
      missing = false;
      lastAt = at;
    } else {
      missing = true;
    }
  }
  const limit = result.threshold?.value ?? null;
  const values = points.map((point) => point.value);
  let top = Math.max(0, ...values, limit !== null && limit > 0 ? limit * 1.25 : 0);
  const bottom = Math.min(0, ...values, limit !== null && limit < 0 ? limit * 1.25 : 0);
  if (top <= bottom) {
    top = bottom + 1;
  }
  const spans: Array<{ from: number; to: number }> = [];
  for (const firing of result.firings) {
    if (firing.state === 'no_data') {
      continue;
    }
    const from = Math.max(0, (Date.parse(firing.startedAt) - start) / windowMs);
    const end = firing.endedAt ? Date.parse(firing.endedAt) : windowEnd;
    const to = Math.min(1, (end - start) / windowMs);
    if (Number.isFinite(from) && Number.isFinite(to) && to > from) {
      spans.push({ from, to });
    }
  }
  spans.sort((a, b) => a.from - b.from);
  const shades: TileLine['shades'] = [];
  for (const span of spans) {
    const last = shades[shades.length - 1];
    if (last && span.from <= last.to) {
      last.to = Math.max(last.to, span.to);
    } else {
      shades.push({ ...span });
    }
  }
  return { now, points, top, bottom, limit, shades };
}

const compact = new Intl.NumberFormat('en-US', { notation: 'compact', maximumFractionDigits: 1 });
const plain = new Intl.NumberFormat('en-US', { maximumSignificantDigits: 3 });

/** A number in few characters: 0.42, 3.8, 212, 1,500, 3.1M. */
export function formatNumber(value: number): string {
  return Math.abs(value) >= 10_000 ? compact.format(value) : plain.format(value);
}

/** "3.8 /s", "0.42%", "212 ms": a value with the unit the server names. */
export function formatValue(value: number, unit: string | null | undefined): string {
  const text = formatNumber(value);
  if (!unit) {
    return text;
  }
  return unit === '%' ? `${text}%` : `${text} ${unit}`;
}

/** "of 3", "of 1%": the limit beside the value. */
export function limitWords(limit: number, unit: string | null | undefined): string {
  return `of ${formatNumber(limit)}${unit === '%' ? '%' : ''}`;
}

/** Where `value` sits in a box `height` high: the drawing's top at 1, its bottom at height - 1. */
function yOf(line: TileLine, value: number, height: number) {
  const share = (clamp(value, line.bottom, line.top) - line.bottom) / (line.top - line.bottom);
  return height - share * (height - 2) - 1;
}

/** The SVG path of the line in a 600 by 34 box; it starts again after missing buckets. */
export function linePath(line: TileLine, width = 600, height = 34): string {
  return line.points
    .map(
      (point, index) =>
        `${index === 0 || point.gap ? 'M' : 'L'}${(point.x * width).toFixed(1)} ${yOf(line, point.value, height).toFixed(1)}`
    )
    .join(' ');
}

export function limitY(line: TileLine, height = 34): number | null {
  return line.limit === null ? null : yOf(line, line.limit, height);
}
