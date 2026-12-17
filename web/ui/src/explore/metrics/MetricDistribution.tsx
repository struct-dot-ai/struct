import { useMemo } from 'react';
import { heatmapData, heatmapHeight } from '../../charts/heatmap-grid';
import { HeatmapPlot } from '../../charts/HeatmapPlot';
import type { TimeRange } from '../../dashboards/dashboard-v1';
import {
  isExploreRecord,
  type ExploreDocument,
  type ExploreRange,
} from '../../telemetry/explore-document';
import { formatValue } from '../../telemetry/metric-series';

type Bucket = { lower: number | null; upper: number | null; count: unknown };

const finite = (value: unknown): value is number =>
  typeof value === 'number' && Number.isFinite(value);

function readBuckets(value: unknown): Bucket[] | null {
  if (!Array.isArray(value)) {
    return null;
  }
  const buckets = (value as unknown[]).map((bucket) =>
    isExploreRecord(bucket) &&
    (bucket.lower === null || finite(bucket.lower)) &&
    (bucket.upper === null || finite(bucket.upper))
      ? { lower: bucket.lower, upper: bucket.upper, count: bucket.count }
      : null
  );
  return buckets.every((bucket) => bucket !== null) ? (buckets as Bucket[]) : null;
}

/**
 * Explicit histogram buckets hold values above `lower` up to and including `upper`.
 * The heatmap draws a histogram's own buckets as equal rows: explicit bounds usually grow
 * geometrically and the ends can be open (`null`), so rows sit at their index and the bucket
 * text gives the real bounds.
 */
function rowBuckets(buckets: Bucket[]) {
  return buckets.map((bucket, index) => ({ lower: index, upper: index + 1, count: bucket.count }));
}

function bucketText(bucket: Bucket, unit: string): string {
  if (bucket.lower === null && bucket.upper === null) {
    return 'Any value';
  }
  if (bucket.lower === null) {
    return `${formatValue(bucket.upper ?? 0, unit)} and below`;
  }
  if (bucket.upper === null) {
    return `Above ${formatValue(bucket.lower, unit)}`;
  }
  return `Above ${formatValue(bucket.lower, unit)} up to ${formatValue(bucket.upper, unit)}`;
}

/** The value axis ends: the lowest and highest bound, with `≤` or `>` for an open end. */
function edgeText(buckets: Bucket[], unit: string) {
  const first = buckets[0];
  const last = buckets[buckets.length - 1];
  const bound = (value: number | null, open: string, closed: number | null) =>
    value === null ? `${open} ${formatValue(closed ?? 0, unit)}` : formatValue(value, unit);
  const interior = (row: number) => {
    const value = buckets[row].lower;
    // Open-ended buckets already name their one boundary on the axis.
    if (
      value === null ||
      (row === 1 && first.lower === null) ||
      (row === buckets.length - 1 && last.upper === null)
    ) {
      return '';
    }
    return formatValue(value, unit);
  };
  if (buckets.length === 1 && first.lower === null && first.upper === null) {
    return { min: 'Any value', max: 'Any value', interior };
  }
  return {
    min: bound(first.lower, '≤', first.upper),
    max: bound(last.upper, '>', last.lower),
    interior,
  };
}

const PERCENTILES = ['p50', 'p90', 'p95', 'p99'] as const;

/**
 * A histogram metric's `distribution` result: a heatmap of its own buckets over time, with the
 * range's percentiles beside it. Without a step, or with more buckets than the heatmap's rows,
 * the summed buckets as a table.
 */
export function MetricDistributionView({
  payload,
  range,
  evalTime,
  unit,
  title,
}: {
  payload: ExploreDocument;
  range: ExploreRange;
  evalTime?: string | null;
  unit: string;
  title: string;
}) {
  const buckets = readBuckets(payload.buckets);
  const data = useMemo(() => {
    const own = readBuckets(payload.buckets);
    const time: TimeRange =
      'last' in range ? { range: range.last } : { from: range.start, to: range.end };
    return own && typeof payload.step === 'string'
      ? heatmapData({ ...payload, buckets: rowBuckets(own) }, time, evalTime, {
          min: 1,
          max: heatmapHeight,
        })
      : undefined;
  }, [payload, range, evalTime]);
  const requestedStep =
    typeof payload.requestedStep === 'string' && typeof payload.step === 'string'
      ? payload.requestedStep
      : undefined;
  if (!buckets) {
    return (
      <p role="status" className="text-muted-foreground text-sm">
        The query did not return the expected distribution format.
      </p>
    );
  }
  const percentiles = isExploreRecord(payload.percentiles) ? payload.percentiles : {};
  const skipped = finite(payload.skippedSeries) ? payload.skippedSeries : 0;
  return (
    <div className="grid gap-3 lg:grid-cols-[minmax(0,1fr)_12rem]">
      <div className="min-w-0 space-y-2">
        {requestedStep ? (
          <p role="status" className="text-xs">
            Time step widened from {requestedStep} to {String(payload.step)}.
          </p>
        ) : null}
        {!data && typeof payload.step === 'string' ? (
          <p role="status" className="text-muted-foreground text-xs">
            {buckets.length > heatmapHeight
              ? `This histogram has ${buckets.length} buckets, more than the heatmap's ${heatmapHeight} rows, so Explore shows the summed buckets.`
              : 'The heatmap could not draw these steps, so Explore shows the summed buckets.'}
          </p>
        ) : null}
        {data?.grid ? (
          <HeatmapPlot
            grid={data.grid}
            step={data.step}
            title={title}
            bucketText={(row) => bucketText(buckets[row], unit)}
            edges={edgeText(buckets, unit)}
          />
        ) : null}
        {data && !data.grid ? (
          <p className="text-muted-foreground text-sm">No points in this window.</p>
        ) : null}
        {!data ? (
          <table className="w-full text-left text-xs">
            <caption className="sr-only">{title} buckets</caption>
            <thead>
              <tr className="border-border border-b">
                <th scope="col" className="px-3 py-1.5">
                  Bucket
                </th>
                <th scope="col" className="px-3 py-1.5">
                  Count
                </th>
              </tr>
            </thead>
            <tbody>
              {buckets.map((bucket) => (
                <tr
                  key={JSON.stringify([bucket.lower, bucket.upper])}
                  className="border-border border-b"
                >
                  <td className="px-3 py-1.5">{bucketText(bucket, unit)}</td>
                  <td className="px-3 py-1.5 font-mono tabular-nums">
                    {typeof bucket.count === 'number' && !Number.isSafeInteger(bucket.count)
                      ? 'Count exceeds browser precision'
                      : String(bucket.count)}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        ) : null}
        {skipped > 0 ? (
          <p role="status" className="text-muted-foreground text-xs">
            {skipped} {skipped === 1 ? 'series has' : 'series have'} other bucket bounds and{' '}
            {skipped === 1 ? 'is' : 'are'} left out.
          </p>
        ) : null}
      </div>
      <dl
        aria-label="Percentiles over the range"
        className="grid grid-cols-2 gap-2 self-start text-xs"
      >
        {PERCENTILES.map((name) => {
          const value = percentiles[name];
          return (
            <div key={name} className="rounded-md border px-2 py-1.5">
              <dt className="text-muted-foreground uppercase">{name}</dt>
              <dd className="font-mono text-sm tabular-nums">
                {finite(value) ? formatValue(value, unit) : '—'}
              </dd>
            </div>
          );
        })}
      </dl>
    </div>
  );
}
