import { durationSeconds, epochMicros } from './telemetry-chart-time';
import type { TimeRange } from '../dashboards/dashboard-v1';

const maxBuckets = 100;
const maxSteps = 1500;
const maxCells = 60_000;
const microsPerSecond = 1_000_000n;
export const heatmapHeight = 200;
export const heatmapWidth = maxSteps;

type Bucket = { lower: number; upper: number };
type StepCounts = Array<number | null>;

export type HeatmapGrid = {
  buckets: Bucket[];
  columns: Array<StepCounts | undefined>;
  start: bigint;
  end: bigint;
  first: bigint;
  width: bigint;
  maxCount: number;
};

type HeatmapData = { step: string; requestedStep?: string; grid?: HeatmapGrid };

const isRecord = (value: unknown): value is Record<string, unknown> =>
  value !== null && typeof value === 'object' && !Array.isArray(value);
const isCount = (value: unknown): value is number =>
  typeof value === 'number' && Number.isSafeInteger(value) && value >= 0;
const isNumber = (value: unknown): value is number =>
  typeof value === 'number' && Number.isFinite(value);

/**
 * A heatmap's grid. A dashboard field distribution has 2 to 100 buckets; a histogram metric
 * keeps its own bounds, so its caller passes the rows the raster can draw (`limits`).
 */
export function heatmapData(
  result: unknown,
  time: TimeRange,
  evalTime?: string | null,
  limits: { min: number; max: number } = { min: 2, max: maxBuckets }
): HeatmapData | undefined {
  if (!isRecord(result)) {
    return undefined;
  }
  const { buckets, steps, step, requestedStep } = result;
  if (typeof step !== 'string' || !Array.isArray(buckets) || !Array.isArray(steps)) {
    return undefined;
  }
  const seconds = durationSeconds(step);
  if (
    !Number.isSafeInteger(seconds) ||
    seconds <= 0 ||
    (requestedStep !== undefined &&
      (typeof requestedStep !== 'string' || !(durationSeconds(requestedStep) < seconds)))
  ) {
    return undefined;
  }
  const labels = { step, requestedStep };
  if (!buckets.length && !steps.length) {
    return labels;
  }
  if (
    buckets.length < limits.min ||
    buckets.length > limits.max ||
    !steps.length ||
    steps.length > maxSteps
  ) {
    return undefined;
  }
  const rows: Bucket[] = [];
  for (const bucket of buckets as unknown[]) {
    if (
      !isRecord(bucket) ||
      !isNumber(bucket.lower) ||
      !isNumber(bucket.upper) ||
      !isCount(bucket.count) ||
      bucket.lower > bucket.upper ||
      (rows.length > 0 && bucket.lower !== rows[rows.length - 1].upper)
    ) {
      return undefined;
    }
    rows.push({ lower: bucket.lower, upper: bucket.upper });
  }
  const width = BigInt(seconds) * microsPerSecond;
  const relative = time.range !== undefined;
  const duration = relative ? durationSeconds(time.range) : 0;
  if (relative && (!Number.isSafeInteger(duration) || duration <= 0)) {
    return undefined;
  }
  const end = epochMicros(relative ? (evalTime ?? '') : time.to);
  const start =
    relative && end !== undefined
      ? end - BigInt(duration) * microsPerSecond
      : epochMicros(time.from ?? '');
  if (start === undefined || end === undefined || start >= end) {
    return undefined;
  }
  const first = start - (((start % width) + width) % width);
  const last = relative ? end : end - 1n;
  const length = Number((last - first) / width + 1n);
  if (length > maxSteps || length * rows.length > maxCells) {
    return undefined;
  }
  const columns: HeatmapGrid['columns'] = Array.from({ length }, () => undefined);
  let maxCount = 0;
  for (const entry of steps as unknown[]) {
    if (!isRecord(entry) || typeof entry.bucket !== 'string' || !Array.isArray(entry.counts)) {
      return undefined;
    }
    const at = epochMicros(entry.bucket);
    if (at === undefined || at < first || at > last || (at - first) % width !== 0n) {
      return undefined;
    }
    const column = Number((at - first) / width);
    if (columns[column] || entry.counts.length > rows.length) {
      return undefined;
    }
    const counts: StepCounts = [];
    for (const count of entry.counts as unknown[]) {
      if (count === null) {
        counts.push(null);
      } else if (isCount(count)) {
        counts.push(count);
        maxCount = Math.max(maxCount, count);
      } else {
        return undefined;
      }
    }
    columns[column] = counts;
  }
  return { ...labels, grid: { buckets: rows, columns, start, end, first, width, maxCount } };
}

export function timeBounds(grid: HeatmapGrid, column: number) {
  const at = grid.first + BigInt(column) * grid.width;
  const span = Number(grid.end - grid.start);
  return {
    at,
    x1: Math.max(0, Number(at - grid.start) / span),
    x2: Math.min(1, Number(at + grid.width - grid.start) / span),
  };
}

export function valueBounds(grid: HeatmapGrid, row: number) {
  const { lower, upper } = grid.buckets[row];
  const min = grid.buckets[0].lower;
  const max = grid.buckets[grid.buckets.length - 1].upper;
  if (min === max) {
    return { y1: 1 - (row + 1) / grid.buckets.length, y2: 1 - row / grid.buckets.length };
  }
  const span = max - min;
  const normalized = (value: number) =>
    Number.isFinite(span) ? (max - value) / span : (max / 2 - value / 2) / (max / 2 - min / 2);
  return { y1: normalized(upper), y2: normalized(lower) };
}

function rasterEdges(count: number, size: number, endAt: (index: number) => number) {
  const edges = [0];
  for (let index = 0; index < count; index++) {
    const end = Math.round(endAt(index) * size);
    edges.push(Math.max(edges[index] + 1, Math.min(size - (count - index - 1), end)));
  }
  return edges;
}

export function heatmapRaster(grid: HeatmapGrid) {
  const rowCount = grid.buckets.length;
  return {
    columns: rasterEdges(grid.columns.length, heatmapWidth, (index) => timeBounds(grid, index).x2),
    rows: rasterEdges(
      rowCount,
      heatmapHeight,
      (index) => valueBounds(grid, rowCount - index - 1).y2
    ),
  };
}

function rasterIndex(edges: number[], position: number) {
  const pixel = Math.floor(position * edges[edges.length - 1]);
  let first = 0;
  let last = edges.length - 2;
  while (first < last) {
    const middle = Math.floor((first + last) / 2);
    if (pixel < edges[middle + 1]) {
      last = middle;
    } else {
      first = middle + 1;
    }
  }
  return first;
}

export function heatmapCellAt(
  { columns, rows }: ReturnType<typeof heatmapRaster>,
  x: number,
  y: number
) {
  return { column: rasterIndex(columns, x), row: rows.length - 2 - rasterIndex(rows, y) };
}
