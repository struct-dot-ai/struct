import { useId } from 'react';
import { useTheme } from 'next-themes';
import { DESIGN_CHART_PALETTE } from '../charts/chartDesign';
import { roleColors } from '../charts/telemetry-chart-colors';
import type { HistogramPanel } from './dashboard-v1';
import { heightPreset } from './dashboard-height';
import { cn } from '../cn';
import {
  type HistogramBucket,
  type HistogramSources,
  histogramBuckets,
  histogramMarkerValue,
} from './dashboard-histogram';
import { type DashboardPanelScope, overBudget, useDashboardPanelReads } from './dashboard-read';
import { DashboardQueryEmpty, DashboardQueryError } from './DashboardQueryState';

type Marker = { id: number; label: string; value: number; color: string };

const axisNumber = new Intl.NumberFormat(undefined, { maximumSignificantDigits: 6 });
const heights = { s: 'h-28', m: 'h-36', l: 'h-52' };

function bucketLabel({ lower, upper }: HistogramBucket, unit?: string) {
  return `${lower === upper ? lower : `${lower} to ${upper}`}${unit ? ` ${unit}` : ''}`;
}

function HistogramPlot({
  buckets,
  markers,
  title,
  panel,
  color,
}: {
  buckets: HistogramBucket[];
  markers: Marker[];
  title: string;
  panel: HistogramPanel;
  color: string;
}) {
  const gradientId = useId();
  const markerValues = markers.map(({ value }) => value);
  const lo = Math.min(buckets[0].lower, ...markerValues);
  const hi = Math.max(buckets[buckets.length - 1].upper, ...markerValues);
  const magnitude = Math.max(Math.abs(lo), Math.abs(hi), 1);
  const width = hi - lo;
  const maxCount = Math.max(1, ...buckets.map(({ count }) => count));
  const x = (value: number) => {
    if (lo === hi) {
      return 500;
    }
    const fraction = Number.isFinite(width)
      ? (value - lo) / width
      : (value / magnitude - lo / magnitude) / (hi / magnitude - lo / magnitude);
    return 8 + 984 * fraction;
  };
  const y = (count: number) => 98 - (count / maxCount) * 96;
  const unit = panel.unit;
  const [startTick, endTick] = [lo, hi].map((edge) => axisNumber.format(edge));
  const exactTicks = lo !== hi && startTick === endTick;

  return (
    <figure className="text-foreground/75 min-w-0 space-y-1.5">
      <div className="flex min-w-0 items-baseline justify-between gap-4 text-xs">
        <span>Count</span>
        <span className="min-w-0 truncate" title={unit}>
          {unit ? `Value (${unit})` : 'Value'}
        </span>
      </div>
      <div className="grid min-w-0 grid-cols-[auto_minmax(0,1fr)] gap-x-2 gap-y-1">
        <div className="flex flex-col justify-between text-right text-xs tabular-nums">
          <span>{axisNumber.format(maxCount)}</span>
          <span>0</span>
        </div>
        <svg
          role="img"
          aria-label={`${title} histogram, ${buckets.length} ${buckets.length === 1 ? 'bucket' : 'buckets'}`}
          className={cn(
            'border-border block w-full rounded-t-sm border-b',
            heights[heightPreset(panel.height)]
          )}
          viewBox="0 0 1000 100"
          preserveAspectRatio="none"
        >
          <defs>
            <linearGradient id={gradientId} x1="0" y1="0" x2="0" y2="1">
              <stop stopColor={color} />
              <stop offset="1" stopColor={color} stopOpacity={0.75} />
            </linearGradient>
          </defs>
          {buckets.map((bucket) => {
            const left = x(bucket.lower);
            const right = x(bucket.upper);
            const top = y(bucket.count);
            const label = `${bucketLabel(bucket, unit)}: ${bucket.count}`;
            if (left === right || bucket.count === 0) {
              return (
                <line
                  key={bucket.id}
                  x1={left}
                  x2={right}
                  y1={top}
                  y2={98}
                  stroke={color}
                  strokeOpacity={bucket.count === 0 ? 0.55 : 1}
                  strokeWidth={bucket.count === 0 ? 1 : 3}
                  vectorEffect="non-scaling-stroke"
                >
                  <title>{label}</title>
                </line>
              );
            }
            return (
              <rect
                key={bucket.id}
                x={left}
                width={right - left}
                y={top}
                height={98 - top}
                fill={`url(#${gradientId})`}
                stroke="var(--card)"
                strokeWidth={1}
                vectorEffect="non-scaling-stroke"
              >
                <title>{label}</title>
              </rect>
            );
          })}
          {markers.map(({ id, color: markerColor, label, value }) => (
            <line
              key={`marker-${id}`}
              x1={x(value)}
              x2={x(value)}
              y1={0}
              y2={98}
              stroke={markerColor}
              strokeWidth={2}
              strokeDasharray="4 3"
              vectorEffect="non-scaling-stroke"
            >
              <title>{`${label}: ${value}${unit ? ` ${unit}` : ''}`}</title>
            </line>
          ))}
        </svg>
        <div
          className={cn(
            'col-start-2 flex gap-2 text-xs tabular-nums',
            lo === hi ? 'justify-center' : 'justify-between'
          )}
        >
          <span className="truncate" title={String(lo)}>
            {exactTicks ? lo : startTick}
          </span>
          {lo !== hi ? (
            <span className="truncate" title={String(hi)}>
              {exactTicks ? hi : endTick}
            </span>
          ) : null}
        </div>
      </div>
      {markers.length ? (
        <ul aria-label="Reference markers" className="flex flex-wrap gap-x-4 gap-y-1 text-xs">
          {markers.map(({ id, value, label, color: markerColor }) => (
            <li key={id} className="inline-flex min-w-0 items-center gap-1.5">
              <span
                aria-hidden
                className="w-4 shrink-0 border-t-2 border-dashed"
                style={{ borderColor: markerColor }}
              />
              <span className="[overflow-wrap:anywhere]">
                {label}: {value}
                {unit ? ` ${unit}` : ''}
              </span>
            </li>
          ))}
        </ul>
      ) : null}
      <details className="text-xs">
        <summary className="w-fit cursor-pointer">Show bucket counts</summary>
        <div className="max-h-40 overflow-auto">
          <table className="w-full text-left tabular-nums" aria-label={`${title} bucket counts`}>
            <thead className="bg-card sticky top-0">
              <tr>
                <th scope="col">Bucket</th>
                <th scope="col" className="text-right">
                  Count
                </th>
              </tr>
            </thead>
            <tbody>
              {buckets.map((bucket) => (
                <tr key={bucket.id} className="border-border border-t">
                  <td>{bucketLabel(bucket, unit)}</td>
                  <td className="text-right">{bucket.count}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </details>
    </figure>
  );
}

export function DashboardHistogramPanel({
  panel,
  title,
  sources,
  scope,
}: {
  panel: HistogramPanel;
  title: string;
  sources: HistogramSources;
  scope: DashboardPanelScope;
}) {
  const { resolvedTheme } = useTheme();
  const palette = DESIGN_CHART_PALETTE[resolvedTheme === 'dark' ? 'dark' : 'light'];
  const { reads, retry } = useDashboardPanelReads(scope, 'sources', sources.requests);
  const primary = reads[0];
  const buckets = primary.data ? histogramBuckets(primary.data.result) : null;
  if (primary.isError || (primary.data && !buckets)) {
    return <DashboardQueryError error={primary.error} onRetry={retry} />;
  }
  if (!buckets) {
    return <p role="status">Loading panel…</p>;
  }

  const markers: Marker[] = [];
  let omitted = false;
  // The first omitted marker's dashboard read budget stop, said with the notice.
  let stopped: string | undefined;
  for (const marker of sources.markers) {
    const read =
      'readIndex' in marker && marker.readIndex !== null ? reads[marker.readIndex] : undefined;
    const value =
      'value' in marker ? marker.value : read?.data && histogramMarkerValue(read.data.result);
    if (value === undefined) {
      omitted ||= !read || read.isError || read.data !== undefined;
      stopped ??= read?.isError ? overBudget(read.error)?.message : undefined;
      continue;
    }
    markers.push({
      id: marker.id,
      label: marker.label,
      value,
      color: palette[roleColors[marker.role]],
    });
  }
  return (
    <div className="space-y-1.5">
      {reads.some(({ data }) => data?.namesUnchecked) ? (
        <p role="status">
          Some field or metric names couldn’t be verified. Results may be incomplete.
        </p>
      ) : null}
      {!buckets.length ? (
        <DashboardQueryEmpty text={panel.empty_text} />
      ) : (
        <>
          {omitted ? (
            <p role="status">
              Some reference markers couldn’t be shown.{stopped ? ` ${stopped}` : null}
            </p>
          ) : null}
          <HistogramPlot
            buckets={buckets}
            markers={markers}
            title={title}
            panel={panel}
            color={palette[roleColors.primary]}
          />
        </>
      )}
    </div>
  );
}
