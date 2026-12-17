import { type ReactNode, useState } from 'react';
import { useTheme } from 'next-themes';
import { DESIGN_CHART_PALETTE } from '../charts/chartDesign';
import { roleColors, roleTextColors, seriesDashPatterns } from '../charts/telemetry-chart-colors';
import { durationSeconds } from '../charts/telemetry-chart-time';
import type { StatPanel } from './dashboard-v1';
import { type DashboardPanelScope, useDashboardPanelReads } from './dashboard-read';
import { DashboardQueryEmpty, DashboardQueryError } from './DashboardQueryState';
import type { TelemetryQueryRequest } from './models';

const trendColors = [roleColors.primary, roleColors.secondary, roleColors.tertiary];
type Palette = (typeof DESIGN_CHART_PALETTE)['light'];

export type StatRequests = {
  primary: TelemetryQueryRequest;
  comparison?: TelemetryQueryRequest | null;
  trend?: TelemetryQueryRequest | null;
};

type Row = { group?: string; values?: Record<string, number | null> };
type SeriesPoint = Row & { bucket: string };
type TrendRange = { last?: string; start?: string; end?: string };
const outputKey = (group: string | undefined, name: string) => JSON.stringify([group ?? '', name]);
const outputLabel = (group: string | undefined, name: string) =>
  group ? `${group} · ${name}` : name;
const deltaFormat = new Intl.NumberFormat(undefined, { signDisplay: 'exceptZero' });

function StatTrend({
  points,
  range,
  step,
  evalTime,
  palette,
}: {
  points: SeriesPoint[];
  range: TrendRange;
  step: string;
  evalTime?: string | null;
  palette: Palette;
}) {
  const [highlightedKey, setHighlightedKey] = useState<string | null>(null);
  const byOutput = new Map<string, { label: string; points: Array<[number, number]> }>();
  let min = Infinity;
  let max = -Infinity;
  let first = Infinity;
  let last = -Infinity;
  for (const { bucket, group, values } of points) {
    const at = Date.parse(bucket);
    if (!Number.isFinite(at)) {
      continue;
    }
    first = Math.min(first, at);
    last = Math.max(last, at);
    for (const [name, value] of Object.entries(values ?? {})) {
      if (value === null || !Number.isFinite(value)) {
        continue;
      }
      const key = outputKey(group, name);
      const series = byOutput.get(key) ?? { label: outputLabel(group, name), points: [] };
      series.points.push([at, value]);
      byOutput.set(key, series);
      min = Math.min(min, value);
      max = Math.max(max, value);
    }
  }
  if (!byOutput.size) {
    return <p className="mt-2">No trend data in this window.</p>;
  }

  const end = Date.parse(range.end ?? evalTime ?? '');
  const start = range.last
    ? end - durationSeconds(range.last) * 1000
    : Date.parse(range.start ?? '');
  const left = Number.isFinite(start) ? start : first;
  const right = Number.isFinite(end) ? end : last;
  const stepMs = durationSeconds(step) * 1000;
  const magnitude = Math.max(Math.abs(min), Math.abs(max), 1);
  const lower = min / magnitude;
  const upper = max / magnitude;
  const series = [...byOutput].map(([key, entry], index) => {
    const color = palette[trendColors[index] ?? roleColors.other];
    const grayIndex = index - trendColors.length;
    const dash =
      grayIndex > 0
        ? seriesDashPatterns[grayIndex % seriesDashPatterns.length].join(' ')
        : undefined;
    let previous = -Infinity;
    const path = entry.points
      .map(([at, value]) => {
        const x = 2 + 156 * Math.max(0, Math.min(1, (at - left) / Math.max(1, right - left)));
        const y = lower === upper ? 16 : 30 - (28 * (value / magnitude - lower)) / (upper - lower);
        const mark = at - previous === stepMs ? 'L' : 'M';
        previous = at;
        return `${mark}${x.toFixed(2)},${y.toFixed(2)}${mark === 'M' ? 'h0.01' : ''}`;
      })
      .join(' ');
    return { key, label: entry.label, color, dash, path };
  });
  const crowded = series.length > trendColors.length + 1;
  const highlighted = crowded ? series.find(({ key }) => key === highlightedKey) : undefined;
  const plotted = highlighted
    ? [...series.filter(({ key }) => key !== highlighted.key), highlighted]
    : series;
  return (
    <figure className="mt-3 space-y-1">
      <svg
        viewBox="0 0 160 32"
        preserveAspectRatio="none"
        className="block h-8 w-full"
        role="img"
        aria-label="Trend over this panel’s window"
      >
        {plotted.map(({ key, path, color, dash }) => (
          <path
            key={key}
            d={path}
            fill="none"
            stroke={color}
            strokeLinecap="round"
            strokeDasharray={dash}
            opacity={highlighted && key !== highlighted.key ? 0.2 : undefined}
            strokeWidth="1.5"
            vectorEffect="non-scaling-stroke"
          />
        ))}
      </svg>
      <figcaption className="text-foreground flex max-h-16 flex-wrap gap-x-3 gap-y-1 overflow-auto text-xs">
        {series.map(({ key, label, color, dash }) => {
          const content = (
            <>
              <svg aria-hidden className="h-0.5 w-3 shrink-0" viewBox="0 0 12 2">
                <path d="M0 1h12" stroke={color} strokeWidth="2" strokeDasharray={dash} />
              </svg>
              <span className="break-all">{label}</span>
            </>
          );
          return crowded ? (
            <button
              key={key}
              type="button"
              aria-pressed={highlighted?.key === key}
              onClick={() => setHighlightedKey(highlighted?.key === key ? null : key)}
              className="inline-flex min-w-0 cursor-pointer items-center gap-1.5 text-left hover:underline focus-visible:outline-2 focus-visible:-outline-offset-1 focus-visible:outline-current aria-pressed:underline"
            >
              {content}
            </button>
          ) : (
            <span key={key} className="inline-flex min-w-0 items-center gap-1.5">
              {content}
            </span>
          );
        })}
      </figcaption>
    </figure>
  );
}

export function DashboardStatPanel({
  panel,
  requests,
  scope,
}: {
  panel: StatPanel;
  requests: StatRequests;
  scope: DashboardPanelScope;
}) {
  const { resolvedTheme } = useTheme();
  const palette = DESIGN_CHART_PALETTE[resolvedTheme === 'dark' ? 'dark' : 'light'];
  const {
    reads: [primary, comparison],
    retry,
  } = useDashboardPanelReads(scope, 'value', [requests.primary, requests.comparison]);
  const {
    reads: [trend],
    retry: retryTrend,
  } = useDashboardPanelReads(scope, 'trend', [requests.trend]);
  if (requests.comparison === null || requests.trend === null) {
    return <p role="alert">Could not load this panel.</p>;
  }
  const failure = [primary, comparison].find((read) => read.isError);
  if (failure) {
    return <DashboardQueryError error={failure.error} onRetry={retry} />;
  }
  if (!primary.data || (requests.comparison && !comparison.data)) {
    return <p role="status">Loading panel…</p>;
  }

  const rows = (primary.data.result.rows as Row[] | undefined) ?? [];
  const previous = new Map<string, number>();
  for (const { group, values } of (comparison.data?.result.rows as Row[] | undefined) ?? []) {
    for (const [name, value] of Object.entries(values ?? {})) {
      if (value !== null && Number.isFinite(value)) {
        previous.set(outputKey(group, name), value);
      }
    }
  }
  const values = rows.flatMap(({ group, values }) =>
    Object.entries(values ?? {}).flatMap(([name, value]) =>
      value !== null && Number.isFinite(value) ? [{ group, name, value }] : []
    )
  );
  const threshold = panel.threshold;
  const points = (trend.data?.result.points as SeriesPoint[] | undefined) ?? [];
  const trendRange = requests.trend?.document.range as TrendRange | undefined;
  // The trend's buckets as read: a step Struct widened the saved one to joins them.
  const step = trend.data?.stepWidened?.step ?? requests.trend?.document.step;
  let trendView: ReactNode = null;
  if (trendRange && typeof step === 'string') {
    if (trend.isError) {
      trendView = (
        <div className="mt-3">
          <DashboardQueryError title="Trend failed" error={trend.error} onRetry={retryTrend} />
        </div>
      );
    } else if (!trend.data) {
      trendView = (
        <p role="status" className="mt-3">
          Loading trend…
        </p>
      );
    } else {
      trendView = (
        <StatTrend
          points={points}
          range={trendRange}
          step={step}
          evalTime={trend.data?.evalTime}
          palette={palette}
        />
      );
    }
  }
  return (
    <>
      {[primary.data, comparison.data, trend.data].some((read) => read?.namesUnchecked) ? (
        <p role="status">
          Some field or metric names couldn’t be verified. Results may be incomplete.
        </p>
      ) : null}
      {values.length ? (
        <dl className="grid grid-cols-2 gap-3">
          {values.map(({ group, name, value }) => {
            const key = outputKey(group, name);
            const prior = previous.get(key);
            const breach = threshold && value > threshold.value;
            const color = breach ? palette[roleTextColors[threshold.role ?? 'error']] : undefined;
            return (
              <div key={key} className="min-w-0">
                <dt className="text-muted-foreground truncate text-xs">
                  {outputLabel(group, name)}
                </dt>
                <dd className="text-foreground text-2xl font-medium tabular-nums" style={{ color }}>
                  {value.toLocaleString()}
                </dd>
                {breach ? (
                  <dd className="text-xs">Above threshold {threshold.value.toLocaleString()}</dd>
                ) : null}
                {panel.compare ? (
                  <dd className="text-xs tabular-nums">
                    {prior === undefined
                      ? 'No earlier value'
                      : `${deltaFormat.format(value - prior)}${panel.unit === '%' || panel.unit === 'percent' ? ' pts' : ''} vs ${panel.compare.shift} earlier`}
                  </dd>
                ) : null}
              </div>
            );
          })}
        </dl>
      ) : (
        <DashboardQueryEmpty text={panel.empty_text} />
      )}
      {trendView}
    </>
  );
}
