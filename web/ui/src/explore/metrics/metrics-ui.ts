import type { SeriesPoint } from '../../charts/telemetry-chart';
import { focusRing, raisedSurface } from '../../redesign/classes';
import type { CatalogMetric, MetricsModel } from '../../telemetry/explore-metrics';
import { metricSeries, type MetricOutput, type MetricSeries } from '../../telemetry/metric-series';
import { cn } from '../../cn';

/** A metric's type and unit, as the catalog names them: "histogram · ms". */
export function metricKind(metric: Pick<CatalogMetric, 'type' | 'unit'> | undefined): string {
  return [metric?.type?.replace('_', ' '), metric?.unit].filter(Boolean).join(' · ');
}

const ORDINALS = ['first', 'second', 'third', 'fourth', 'fifth', 'sixth'];

function ordinalOf(model: MetricsModel, name: string): string | null {
  if (model.queries.length < 2) {
    return null;
  }
  const index = model.queries.findIndex((query) => query.name === name);
  return ORDINALS[index] ?? `${index + 1}th`;
}

/** How a control names its query: nothing with one query, " of the second query" with several. */
export function queryOf(model: MetricsModel, name: string): string {
  const ordinal = ordinalOf(model, name);
  return ordinal ? ` of the ${ordinal} query` : '';
}

/** A query row's own name: "Query" alone, "Second query" among several. */
export function queryTitle(model: MetricsModel, name: string): string {
  const ordinal = ordinalOf(model, name);
  return ordinal ? `${ordinal[0].toUpperCase()}${ordinal.slice(1)} query` : 'Query';
}

/** A field in the Metrics builder: 16 px on narrow screens, so iOS does not zoom into it. */
export const builderInput = cn(
  'border-edge-control bg-sheet text-ink h-8 min-w-0 rounded-[6px] border px-2.5 font-mono text-[16px] md:text-[12px]',
  focusRing
);

export const menuTrigger = cn(
  'border-edge-control bg-sheet text-ink hover:bg-fill-hover data-[state=open]:bg-fill-selected inline-flex h-8 min-w-0 max-w-full shrink-0 cursor-pointer items-center gap-1.5 whitespace-nowrap rounded-[6px] border px-2.5 text-[12px]',
  focusRing
);
export const menuContent = cn(raisedSurface, 'min-w-[200px] rounded-[8px] p-1');

/** Show as: Line, Area, Stacked bar, Table, Single value. */
export type MetricShowAs = 'line' | 'area' | 'bar' | 'table' | 'value';
export const SHOW_AS: ReadonlyArray<[MetricShowAs, string]> = [
  ['line', 'Line'],
  ['area', 'Area'],
  ['bar', 'Stacked bar'],
  ['table', 'Table'],
  ['value', 'Single value'],
];

/** A pressed or plain choice in a segmented group (Show as, Time series or Distribution). */
export function segmentButton(on: boolean) {
  return cn(
    'inline-flex h-7 cursor-pointer items-center whitespace-nowrap rounded-[5px] border-0 px-2.5 text-[12px] transition-colors',
    on ? 'bg-fill-selected text-ink font-medium' : 'text-ink-mid hover:text-ink bg-transparent',
    focusRing
  );
}

/** What one chart draws (Struct's limits): past them, the table and single value still show. */
export const MAX_CHART_SERIES = 64;
export const MAX_CHART_POINTS = 20_000;
/** The legend names the first eight series; the rest are drawn lighter. */
export const LEGEND_NAMED = 8;

/** Whether a run is past what a chart draws: then the table shows instead. */
export function pastChartLimit(series: readonly MetricSeries[]): {
  over: boolean;
  points: number;
} {
  const points = series.reduce((count, entry) => count + entry.points.length, 0);
  return { over: series.length > MAX_CHART_SERIES || points > MAX_CHART_POINTS, points };
}

/** The series of a run, each past the legend's first eight marked faint. */
export function chartSeries(
  points: SeriesPoint[],
  outputs: MetricOutput[],
  otherGroups?: number
): MetricSeries[] {
  return metricSeries(points, outputs, otherGroups).map((entry, index) =>
    index < LEGEND_NAMED ? entry : { ...entry, faint: true }
  );
}
