import { hashKey } from '@tanstack/react-query';
import type { DashboardV1, HistogramPanel, SemanticRole, TimeRange } from './dashboard-v1';
import { queryRequest } from './dashboard-view-state';
import type { TelemetryQueryVariable } from './models';

type HistogramMarkerSource = { id: number; label: string; role: SemanticRole } & (
  | { value: number }
  | { readIndex: number | null }
);

export type HistogramBucket = { id: number; lower: number; upper: number; count: number };

export function histogramSources(
  panel: HistogramPanel,
  queries: DashboardV1['queries'],
  time: TimeRange,
  choices: TelemetryQueryVariable[]
) {
  const primary = queries?.[panel.query];
  if (primary?.result !== 'distribution' || primary.step !== undefined) {
    return undefined;
  }
  const requests = [queryRequest(primary, time, choices)];
  const names = [panel.query];
  const reads = new Map<string, number>();
  const markers: HistogramMarkerSource[] = (Array.isArray(panel.markers) ? panel.markers : []).map(
    (marker, id) => {
      const role = marker.role ?? 'threshold';
      if (marker.value !== undefined && Number.isFinite(marker.value)) {
        return { id, value: marker.value, label: marker.label ?? 'Reference', role };
      }
      const query = marker.query === undefined ? undefined : queries?.[marker.query];
      const label = marker.label ?? marker.query ?? 'Reference';
      if (query?.result !== 'scalar') {
        return { id, readIndex: null, label, role };
      }
      const request = queryRequest(query, time, choices);
      const key = hashKey([request]);
      let readIndex = reads.get(key);
      if (readIndex === undefined) {
        readIndex = requests.length;
        reads.set(key, readIndex);
        requests.push(request);
        names.push(marker.query ?? label);
      }
      return { id, readIndex, label, role };
    }
  );
  return { requests, names, markers };
}

export type HistogramSources = NonNullable<ReturnType<typeof histogramSources>>;

function record(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === 'object' && !Array.isArray(value);
}

export function histogramBuckets(result: Record<string, unknown>): HistogramBucket[] | null {
  if (result.step !== undefined || result.steps !== undefined || !Array.isArray(result.buckets)) {
    return null;
  }
  const buckets: HistogramBucket[] = [];
  for (const bucket of result.buckets as unknown[]) {
    if (!record(bucket)) {
      return null;
    }
    const { lower, upper, count } = bucket;
    if (
      typeof lower !== 'number' ||
      !Number.isFinite(lower) ||
      typeof upper !== 'number' ||
      !Number.isFinite(upper) ||
      upper < lower ||
      typeof count !== 'number' ||
      !Number.isInteger(count) ||
      count < 0 ||
      lower < (buckets[buckets.length - 1]?.upper ?? -Infinity)
    ) {
      return null;
    }
    buckets.push({ id: buckets.length, lower, upper, count });
  }
  return buckets;
}

export function histogramMarkerValue(result: Record<string, unknown>): number | undefined {
  if (!Array.isArray(result.rows) || result.rows.length !== 1) {
    return undefined;
  }
  const row: unknown = result.rows[0];
  if (!record(row) || row.group !== '' || !record(row.values)) {
    return undefined;
  }
  const values = Object.values(row.values);
  const value = values[0];
  return values.length === 1 && typeof value === 'number' && Number.isFinite(value)
    ? value
    : undefined;
}
