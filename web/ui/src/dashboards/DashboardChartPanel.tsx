import type { ComponentProps, ReactNode } from 'react';
import { chartSpec, type ChartData } from '../charts/telemetry-chart';
import { TelemetryChartFigure } from '../charts/TelemetryChartFigure';
import type { ChartPanel, TimeRange } from './dashboard-v1';
import { type DashboardPanelScope, useDashboardPanelReads } from './dashboard-read';
import { DashboardQueryEmpty, DashboardQueryError } from './DashboardQueryState';
import type { ChartSources } from './dashboard-chart';

const loading = <p role="status">Loading panel…</p>;

export type ChartFigure = ComponentProps<typeof TelemetryChartFigure>;
export type ReadyChart = Extract<ReturnType<typeof chartSpec>, { state: 'ready' }>;

export function DashboardChartPanel({
  panel,
  title,
  time,
  sources,
  scope,
  onPointClick,
  renderFigure,
}: {
  panel: ChartPanel;
  title: string;
  time: TimeRange;
  sources: ChartSources;
  scope: DashboardPanelScope;
  onPointClick?: (datum: Record<string, unknown>) => void;
  /** Draws the ready chart in place of the plain figure: the dashboard's hover line, legend
   * isolation, drag to zoom and marks attach here. */
  renderFigure?: (figure: ChartFigure, chart: ReadyChart) => ReactNode;
}) {
  const entries = sources.invalid ? [] : [...sources.requests];
  const { reads, retry } = useDashboardPanelReads(
    scope,
    'layers',
    entries.map(([, request]) => request)
  );
  if (sources.invalid) {
    return <p role="alert">Could not load this panel.</p>;
  }
  const failure = reads.find((read) => read.isError);
  if (failure) {
    return <DashboardQueryError error={failure.error} onRetry={retry} />;
  }
  if (reads.some((read) => !read.data)) {
    return loading;
  }
  const data = new Map<string, ChartData>();
  entries.forEach(([key], index) => {
    const read = reads[index].data;
    if (read) {
      data.set(key, {
        result: read.result,
        evalTime: read.evalTime,
        step: read.stepWidened?.step,
      });
    }
  });
  const chart = chartSpec(panel, title, time, sources.layers, data);
  if (chart.state === 'error') {
    return <DashboardQueryError onRetry={entries.length > 0 ? retry : undefined} />;
  }
  if (chart.state === 'overflow') {
    return <p role="alert">This chart has more series than can be shown or safely combined.</p>;
  }
  const empty = <DashboardQueryEmpty text={panel.empty_text} />;
  const unchecked = reads.some(({ data }) => data?.namesUnchecked) ? (
    <p role="status">Some field or metric names couldn’t be verified. Results may be incomplete.</p>
  ) : null;
  const limited = chart.eventsTruncated ? (
    <p role="status">Some event markers aren’t shown. Narrow the time range or query.</p>
  ) : null;
  if (chart.state === 'empty') {
    return (
      <>
        {unchecked}
        {limited}
        {empty}
      </>
    );
  }
  const figure: ChartFigure = {
    spec: chart.spec,
    legend: chart.legend,
    loading,
    failed: <p role="alert">Could not load this panel.</p>,
    onPointClick,
    children: (
      <>
        {unchecked}
        {limited}
        {chart.emptySeries ? empty : null}
      </>
    ),
  };
  return renderFigure ? renderFigure(figure, chart) : <TelemetryChartFigure {...figure} />;
}
