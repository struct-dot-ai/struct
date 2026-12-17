import { useMemo, useState } from 'react';
import { skipToken, useQueries, useQuery, useQueryClient } from '@tanstack/react-query';
import { TelemetryChartFigure } from '../../charts/TelemetryChartFigure';
import { Button } from '../../redesign/button';
import { useRetryCountdown } from '../useRetryCountdown';
import type { ExploreRead } from '../source';
import { effectiveWindow, type ExploreWindow } from '../../telemetry/explore-document';
import {
  BREAKDOWN_PAGE,
  BREAKDOWN_READS,
  breakdownDocument,
  breakdownLabels,
  breakdownQuery,
  breakdownsNote,
  readWindowLabels,
  refusedForLoad,
  type CatalogMetric,
  type MetricQuery,
  type MetricsModel,
} from '../../telemetry/explore-metrics';
import {
  describeExploreFailure,
  runExploreDocument,
  type ExploreResult,
} from '../../telemetry/explore-results';
import { metricChartSpec, metricSeries, metricUnit } from '../../telemetry/metric-series';
import { ExploreFailureNotice } from './ExploreFailureNotice';
import { oneShot } from './useExploreTraceDetail';

type Props = {
  /** The shown run's model, its id and its evaluation time. */
  model: MetricsModel;
  runId: number;
  evalTime?: string | null;
  catalog: Record<string, CatalogMetric | undefined>;
  readWorkspace: ExploreRead;
  instanceId: string;
  /** Group the run's query by this label and run it. */
  onGroup: (label: string) => void;
  busy: boolean;
  /** The tab is the open one (`ExploreDraft.active`): a hidden tab starts no breakdown read. */
  active: boolean;
  /**
   * Seconds left on Explore's hold (`ExploreDraft.retryIn`): no breakdown read starts before. A
   * refused one holds the page by itself, through `readWorkspace` (the page's one read).
   */
  holdIn: number;
};

/** Of the panels' refused reads, the one whose delay ends last ({0, 0} for none). */
function panelRefusal(
  states: ReadonlyArray<{ status: string; error: unknown; errorUpdatedAt: number } | undefined>
): { failedAt: number; retryIn: number } {
  let latest = { failedAt: 0, retryIn: 0 };
  for (const state of states) {
    if (state?.status === 'error') {
      const { retryIn } = describeExploreFailure(state.error);
      if (state.errorUpdatedAt + retryIn * 1000 > latest.failedAt + latest.retryIn * 1000) {
        latest = { failedAt: state.errorUpdatedAt, retryIn };
      }
    }
  }
  return latest;
}

/**
 * A metrics run's breakdowns: one small chart per label of its metric, each the run's query
 * grouped by that label alone with its top groups. Shown only after the run's own read returned.
 */
export function MetricBreakdowns(props: Props) {
  const query = breakdownQuery(props.model);
  if (query) {
    return <Breakdowns {...props} query={query} />;
  }
  const note = breakdownsNote(props.model);
  return note ? <p className="text-muted-foreground text-xs">{note}</p> : null;
}

/**
 * The breakdown labels: one read of the metric's labels over the run's window and filter
 * (`POST /api/telemetry/metric-labels`), from the hourly rollup and a keys-only sample of the rest,
 * ordered by their distinct values (`breakdownLabels`).
 */
function useBreakdownLabels({
  metric,
  filter,
  runWindow,
  runId,
  readWorkspace,
  instanceId,
  ready,
  held,
}: {
  metric: string;
  filter?: string;
  runWindow: ExploreWindow | null;
  runId: number;
  readWorkspace: ExploreRead;
  instanceId: string;
  /** The tab shows: the read may start. */
  ready: boolean;
  held: boolean;
}) {
  const read = useQuery({
    queryKey: ['explore-metric-labels', instanceId, runId, metric, filter, runWindow?.start],
    queryFn: runWindow
      ? ({ signal }) =>
          readWorkspace(signal, (options, api) =>
            api.readMetricLabels(
              {
                metric,
                ...(filter ? { filter } : {}),
                start: runWindow.start,
                end: runWindow.end,
              },
              options
            )
          )
      : skipToken,
    select: readWindowLabels,
    ...oneShot,
    // No read starts while the tab is hidden or a refusal holds the page; a refused
    // read waits for Try again.
    enabled: (query) => ready && !held && query.state.status !== 'error',
  });
  const labels = useMemo(
    () => (read.data ? breakdownLabels(read.data.labels) : undefined),
    [read.data]
  );
  return {
    labels,
    partial: read.data?.partial ?? false,
    problem: read.data?.error,
    failure: read.error ? describeExploreFailure(read.error) : null,
    failedAt: read.errorUpdatedAt,
    retry: () => void read.refetch(),
    waiting: ready && held && read.isPending && !read.isFetching,
  };
}

function Breakdowns({
  model,
  query,
  runId,
  evalTime,
  catalog,
  readWorkspace,
  instanceId,
  onGroup,
  busy,
  active,
  holdIn,
}: Props & { query: MetricQuery }) {
  const client = useQueryClient();
  const [shown, setShown] = useState(BREAKDOWN_PAGE);
  const metric = query.metric?.metric ?? '';
  const runWindow = useMemo(() => effectiveWindow(model.range, evalTime), [model.range, evalTime]);
  const source = useBreakdownLabels({
    metric,
    filter: query.filter,
    runWindow,
    runId,
    readWorkspace,
    instanceId,
    ready: active,
    held: holdIn > 0,
  });
  const panels = useMemo(
    () =>
      runWindow
        ? (source.labels ?? []).slice(0, shown).map((label) => ({
            label,
            document: breakdownDocument(model, query, label, runWindow),
          }))
        : [],
    [model, query, source.labels, shown, runWindow]
  );
  const keys = panels.map(({ document }) => ['explore-breakdown', instanceId, runId, document]);
  const states = keys.map((key) => client.getQueryState(key));
  const started = (state: (typeof states)[number]) =>
    Boolean(state && state.fetchStatus !== 'idle');
  // A refused panel holds the queue from the render that shows it, before the page's hold reaches
  // this render; queued reads start, 3 at a time, only while the tab shows and nothing is held
  //, so they wait out a delay and then read by themselves.
  const refusal = panelRefusal(states);
  const refusedIn = useRetryCountdown(refusal.failedAt, refusal.retryIn);
  const waitIn = Math.max(holdIn, refusedIn);
  const held = waitIn > 0;
  let free = BREAKDOWN_READS - states.filter(started).length;
  const dispatched = states.map(
    (state) =>
      started(state) ||
      (active &&
        !held &&
        (!state || (state.status === 'pending' && state.fetchStatus === 'idle')) &&
        free-- > 0)
  );
  const reads = useQueries({
    queries: panels.map(({ document }, index) => ({
      queryKey: keys[index],
      queryFn: dispatched[index]
        ? ({ signal }: { signal: AbortSignal }) =>
            runExploreDocument(document, signal, readWorkspace, false)
        : skipToken,
      ...oneShot,
    })),
  });
  const unit = metricUnit(catalog[metric]?.unit ?? '', query.metric);

  if (source.failure) {
    return (
      <ExploreFailureNotice
        key={source.failedAt}
        subject="Breakdowns couldn't load the metric's labels."
        failure={source.failure}
        failedAt={source.failedAt}
        onRetry={source.retry}
        holdIn={holdIn}
      />
    );
  }
  if (source.problem) {
    return <p className="text-muted-foreground text-xs">Breakdowns: {source.problem}</p>;
  }
  if (!runWindow) {
    return null;
  }
  if (!source.labels) {
    return (
      <p role="status" className="text-muted-foreground text-xs">
        {source.waiting ? `Loading breakdowns in ${holdIn} s…` : 'Loading breakdowns…'}
      </p>
    );
  }
  const partial = source.partial ? (
    <p className="text-muted-foreground text-xs">
      Part of the label read stopped at a read limit, so some labels may be missing.
    </p>
  ) : null;
  if (!source.labels.length) {
    return (
      <div className="flex flex-col gap-1">
        <p className="text-muted-foreground text-xs">
          {source.partial
            ? `No breakdown labels could be confirmed for ${metric} in this window.`
            : `No label of ${metric} has more than one value in this window to break it down by.`}
        </p>
        {partial}
      </div>
    );
  }
  return (
    <section aria-label="Breakdowns" className="flex flex-col gap-2">
      <h2 className="text-sm font-medium">Breakdowns</h2>
      {partial}
      <ul className="grid gap-3 md:grid-cols-2 xl:grid-cols-3">
        {panels.map(({ label }, index) => (
          <BreakdownPanel
            key={label}
            label={label}
            read={reads[index]}
            unit={unit}
            model={model}
            evalTime={evalTime}
            onGroup={() => onGroup(label)}
            onRetry={() => void client.resetQueries({ queryKey: keys[index], exact: true })}
            busy={busy}
            holdIn={holdIn}
            waitIn={held && !dispatched[index] ? waitIn : 0}
          />
        ))}
      </ul>
      {source.labels.length > shown ? (
        <Button
          type="button"
          variant="outline"
          size="sm"
          className="self-start"
          onClick={() => setShown(shown + BREAKDOWN_PAGE)}
        >
          More breakdowns
        </Button>
      ) : null}
    </section>
  );
}

function BreakdownPanel({
  label,
  read,
  unit,
  model,
  evalTime,
  onGroup,
  onRetry,
  busy,
  holdIn,
  waitIn,
}: {
  label: string;
  read: {
    data?: { result: ExploreResult };
    error: Error | null;
    errorUpdatedAt: number;
  };
  unit: string;
  model: MetricsModel;
  evalTime?: string | null;
  onGroup: () => void;
  /** Queue the panel's read again behind the reads in flight. */
  onRetry: () => void;
  busy: boolean;
  holdIn: number;
  /** Seconds before this queued read may start, while the page is held. */
  waitIn: number;
}) {
  const result = read.data?.result;
  const series = useMemo(
    () =>
      result?.kind === 'time_series'
        ? metricSeries(
            result.points,
            [{ name: model.queries[0].name, label: '', unit }],
            result.otherGroups
          ).map((entry) =>
            entry.label.startsWith(`${label}=`)
              ? { ...entry, label: entry.label.slice(label.length + 1) || '(empty)' }
              : entry
          )
        : [],
    [result, model, unit, label]
  );
  const chart = useMemo(
    () =>
      series.length
        ? metricChartSpec({
            series,
            view: 'line',
            range: model.range,
            step: model.step,
            evalTime,
            title: `Breakdown by ${label}`,
            height: 120,
          })
        : null,
    [series, model, evalTime, label]
  );
  const failure = read.error ? describeExploreFailure(read.error) : null;
  return (
    <li className="flex min-w-0 flex-col gap-2 rounded-md border px-3 py-2">
      <div className="flex min-w-0 items-center gap-2">
        <h3 className="min-w-0 flex-1 truncate text-xs" title={label}>
          by <span className="font-mono">{label}</span>
        </h3>
        <Button
          type="button"
          variant="ghost"
          size="sm"
          className="h-7 shrink-0"
          aria-label={`Group by ${label}`}
          disabled={busy}
          onClick={onGroup}
        >
          Group by
        </Button>
      </div>
      {failure ? (
        <ExploreFailureNotice
          key={read.errorUpdatedAt}
          subject={`by ${label} couldn't load.`}
          failure={
            failure.invalid || refusedForLoad(failure.status)
              ? failure
              : { ...failure, messages: [...failure.messages, 'Try a shorter range or a filter.'] }
          }
          failedAt={read.errorUpdatedAt}
          onRetry={onRetry}
          holdIn={holdIn}
        />
      ) : null}
      {!result && !failure ? (
        <p role="status" className="text-muted-foreground text-xs">
          {waitIn > 0 ? `Loading in ${waitIn} s…` : 'Loading…'}
        </p>
      ) : null}
      {result?.kind === 'unsupported' ? (
        <p className="text-muted-foreground text-xs">{result.message}</p>
      ) : null}
      {result?.kind === 'time_series' && !series.length ? (
        <p className="text-muted-foreground text-xs">No points in this window.</p>
      ) : null}
      {chart ? (
        <TelemetryChartFigure
          spec={chart.spec}
          legend={chart.legend}
          loading={<p role="status">Drawing chart…</p>}
          failed={<p className="text-muted-foreground text-xs">Chart unavailable.</p>}
        />
      ) : null}
    </li>
  );
}
