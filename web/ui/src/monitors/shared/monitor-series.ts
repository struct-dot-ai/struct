import type { MonitorTimeseriesBucket, MonitorTimeseriesResult } from '../models';
import type { RangePoint } from '../../redesign/rangeChartSpec';

type Dimensions = Record<string, unknown> | null | undefined;

/** A group's identity: its keys and values, in key order ("" for the whole monitor). */
export function groupKey(dimensions: Dimensions): string {
  const entries = Object.entries(dimensions ?? {}).sort(([a], [b]) => a.localeCompare(b));
  return entries.length === 0 ? '' : JSON.stringify(entries.map(([key, value]) => [key, value]));
}

/** Buckets as chart points; a bucket with no value leaves a gap. */
export function bucketPoints(buckets: readonly MonitorTimeseriesBucket[]): RangePoint[] {
  return buckets.map((bucket) => ({
    at: Date.parse(bucket.at),
    value: typeof bucket.value === 'number' && Number.isFinite(bucket.value) ? bucket.value : null,
  }));
}

/** The last value read, or null when every bucket is empty. */
export function lastValue(points: readonly RangePoint[]): number | null {
  for (let index = points.length - 1; index >= 0; index -= 1) {
    const value = points[index].value;
    if (value !== null) {
      return value;
    }
  }
  return null;
}

/**
 * The points of one group: the group's own series when the monitor groups, else the monitor's
 * series. Null when the window has no series for that group.
 */
export function groupPoints(
  result: Pick<MonitorTimeseriesResult, 'buckets' | 'groups'>,
  dimensions: Dimensions
): RangePoint[] | null {
  const key = groupKey(dimensions);
  if (key === '') {
    return result.groups?.length ? null : bucketPoints(result.buckets);
  }
  const group = result.groups?.find((candidate) => groupKey(candidate.groupDimensions) === key);
  return group ? bucketPoints(group.buckets) : null;
}
