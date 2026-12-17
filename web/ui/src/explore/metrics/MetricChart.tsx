import { useMemo, useState } from 'react';
import { seriesDashPatterns } from '../../charts/telemetry-chart-colors';
import { TelemetryChartFigure } from '../../charts/TelemetryChartFigure';
import { outlinedButton } from '../../redesign/classes';
import { RangeBrush } from '../../redesign/RangeChart';
import type { TimeWindow } from '../../redesign/timeWords';
import type { ExploreRange } from '../../telemetry/explore-document';
import {
  formatValue,
  metricChartSpec,
  seriesStats,
  type MetricSeries,
} from '../../telemetry/metric-series';
import {
  LEGEND_NAMED,
  MAX_CHART_POINTS,
  MAX_CHART_SERIES,
  pastChartLimit,
  type MetricShowAs,
} from './metrics-ui';

const TABLE_PAGE = 50;

const utc = (at: number) => new Date(at).toISOString().replace('.000Z', 'Z');

function SeriesTable({ series }: { series: MetricSeries[] }) {
  const [page, setPage] = useState(0);
  const lastPage = Math.max(0, Math.ceil(series.length / TABLE_PAGE) - 1);
  const shown = Math.min(page, lastPage);
  const start = shown * TABLE_PAGE;
  const end = Math.min(start + TABLE_PAGE, series.length);
  const cell = 'px-2 py-1.5 text-right font-mono tabular-nums';
  return (
    <div className="flex min-w-0 flex-col gap-2">
      <div className="min-w-0 overflow-x-auto">
        <table className="w-full min-w-[520px] border-collapse text-[12px]">
          <caption className="sr-only">Series statistics</caption>
          <thead>
            <tr className="text-ink-mid border-hair border-b text-[11px]">
              <th scope="col" className="px-2 py-1.5 text-left font-medium">
                Series
              </th>
              {['Min', 'Max', 'Avg', 'Last'].map((heading) => (
                <th key={heading} scope="col" className="px-2 py-1.5 text-right font-medium">
                  {heading}
                </th>
              ))}
            </tr>
          </thead>
          <tbody>
            {series.slice(start, end).map((entry) => {
              const stats = seriesStats(entry);
              return (
                <tr key={entry.key} className="border-hair border-b">
                  <th
                    scope="row"
                    className="text-ink min-w-40 px-2 py-1.5 text-left font-normal [overflow-wrap:anywhere]"
                  >
                    {entry.label}
                  </th>
                  {(['min', 'max', 'avg', 'last'] as const).map((stat) => (
                    <td key={stat} className={cell}>
                      {stats ? formatValue(stats[stat], entry.unit) : ''}
                    </td>
                  ))}
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
      {lastPage > 0 ? (
        <nav aria-label="Series pages" className="flex flex-wrap items-center gap-2">
          <button
            type="button"
            className={outlinedButton}
            disabled={shown === 0}
            onClick={() => setPage(shown - 1)}
          >
            Previous page
          </button>
          <span role="status" className="text-ink-mid text-[12px] tabular-nums">
            {start + 1}–{end} of {series.length.toLocaleString()} series
          </span>
          <button
            type="button"
            className={outlinedButton}
            disabled={shown === lastPage}
            onClick={() => setPage(shown + 1)}
          >
            Next page
          </button>
        </nav>
      ) : null}
    </div>
  );
}

function SingleValues({ series }: { series: MetricSeries[] }) {
  return (
    <ul
      aria-label="Last values"
      className="m-0 grid list-none gap-2 p-0 sm:grid-cols-2 lg:grid-cols-3"
    >
      {series.map((entry) => {
        const stats = seriesStats(entry);
        return stats ? (
          <li key={entry.key} className="border-hair min-w-0 rounded-[8px] border px-3 py-2.5">
            <p className="text-ink m-0 text-[24px] font-medium tabular-nums leading-tight">
              {formatValue(stats.last, entry.unit)}
            </p>
            <p className="text-ink-mid m-0 truncate pt-1 text-[12px]" title={entry.label}>
              {entry.label}
            </p>
            <p className="text-ink-mid m-0 text-[11px]">at {utc(stats.lastAt)}</p>
          </li>
        ) : null;
      })}
    </ul>
  );
}

/**
 * A metrics run's result in the shown form: Struct's line, area or stacked-bar chart
 * (`metricChartSpec`), with a drag across the plot that zooms the range, a comparison drawn dashed,
 * a legend whose entries show a series alone, and the series past the eighth drawn lighter; or
 * Struct's table of each series' min, max, mean and last value, or each series' last value.
 * Changing the form reads nothing.
 */
export function MetricChart({
  series,
  range,
  step,
  evalTime,
  view,
  title,
  topAvailable,
  onZoom,
}: {
  /** The run's series (`chartSeries`), labelled in the tab's words. */
  series: MetricSeries[];
  range: ExploreRange;
  step: string;
  evalTime?: string | null;
  view: MetricShowAs;
  title: string;
  /** Whether Top can make the result smaller: a grouped query that is the single output. */
  topAvailable: boolean;
  onZoom?: (window: TimeWindow) => void;
}) {
  const [only, setOnly] = useState<string | null>(null);
  const alone = only !== null && series.some((entry) => entry.key === only) ? only : null;
  const { over: overLimit, points: pointCount } = pastChartLimit(series);
  const plotted = view === 'line' || view === 'area' || view === 'bar';
  const chart = useMemo(
    () =>
      plotted && !overLimit
        ? metricChartSpec({
            series: alone ? series.filter((entry) => entry.key === alone) : series,
            view,
            range,
            step,
            evalTime,
            title,
          })
        : null,
    [plotted, overLimit, series, alone, view, range, step, evalTime, title]
  );
  const legend = useMemo(
    () =>
      series.slice(0, LEGEND_NAMED).map((entry) => {
        const stats = seriesStats(entry);
        return {
          id: entry.key,
          title: stats ? `${entry.label} · ${formatValue(stats.last, entry.unit)}` : entry.label,
          color: entry.color,
          ...(entry.dashed ? { dash: seriesDashPatterns[1] } : {}),
          ...(entry.faint ? { opacity: 0.35 } : {}),
        };
      }),
    [series]
  );
  if (!series.length) {
    return (
      <p role="status" className="text-ink-mid m-0 text-[12px]">
        No series match in this range.
      </p>
    );
  }
  const domain = chart?.domain;
  return (
    <div className="flex min-w-0 flex-col gap-2">
      {plotted && overLimit ? (
        <p role="status" className="text-ink m-0 text-[12px]">
          This result has {series.length.toLocaleString()} series and {pointCount.toLocaleString()}{' '}
          points. A chart draws up to {MAX_CHART_SERIES} series and{' '}
          {MAX_CHART_POINTS.toLocaleString()} points, so the table shows them. To chart a smaller
          result, use fewer groups{topAvailable ? ', use Top,' : ''} or set a larger step in
          StructQL and run again.
        </p>
      ) : null}
      {chart?.mixedUnits ? (
        <p role="status" className="text-ink-mid m-0 text-[12px]">
          These series have different units, so the axis shows no unit
          {view === 'bar' ? ' and the bars stand side by side instead of stacking' : ''}. The legend
          keeps each series’ unit.
        </p>
      ) : null}
      {chart ? (
        <TelemetryChartFigure
          spec={chart.spec}
          legend={legend}
          loading={
            <p role="status" className="text-ink-mid m-0 text-[12px]">
              Drawing chart…
            </p>
          }
          failed={
            <p className="text-ink m-0 text-[12px]">
              The chart couldn’t be drawn. Show it as a table.
            </p>
          }
          isolate={{
            selected: alone,
            ids: new Set(legend.map((entry) => entry.id)),
            toggle: (id) => setOnly(id === alone ? null : id),
          }}
          legendExtra={
            series.length > LEGEND_NAMED ? (
              <span className="text-ink-mid">
                and {(series.length - LEGEND_NAMED).toLocaleString()} more, lighter
              </span>
            ) : null
          }
          plotOverlay={
            onZoom && domain
              ? (bounds) => <RangeBrush bounds={bounds} window={domain} onSelect={onZoom} />
              : undefined
          }
        />
      ) : null}
      {view === 'table' || (plotted && overLimit) ? <SeriesTable series={series} /> : null}
      {view === 'value' ? <SingleValues series={series} /> : null}
    </div>
  );
}
