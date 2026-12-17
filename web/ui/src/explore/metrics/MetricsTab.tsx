import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useQueryClient } from '@tanstack/react-query';
import { MetricBreakdowns } from '../components/MetricBreakdowns';
import { menuItem, outlinedButton } from '../../redesign/classes';
import { InfoMark } from '../../redesign/InfoMark';
import { TimeBar } from '../../redesign/TimeBar';
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuTrigger,
} from '../../redesign/dropdown-menu';
import { TimeSeriesView } from '../views/TimeSeriesView';
import { isExploreRange } from '../../telemetry/explore-document';
import {
  addFormula,
  addQuery,
  allOutputs,
  canAddQuery,
  canCompare,
  canTop,
  COMPARE_SHIFTS,
  compareDependents,
  compareNames,
  MAX_FORMULAS,
  outputNames,
  pickMetric,
  readMetrics,
  refusedForLoad,
  setCompare,
  setGroupBy,
  setResult,
  shownOutputsUseComparison,
  toggleOutput,
  writeMetrics,
  type CatalogMetric,
  type MetricsModel,
} from '../../telemetry/explore-metrics';
import { readsMetrics } from '../../telemetry/explore-results';
import { metricOutputs } from '../../telemetry/metric-series';
import { cn } from '../../cn';
import { QueryField } from '../QueryField';
import { RefusalNotice } from '../RefusalNotice';
import { useDocumentTime } from '../useDocumentTime';
import { ChartMenu } from './ChartMenu';
import { FormulaRow } from './FormulaRow';
import { MetricCatalog } from './MetricCatalog';
import { MetricChart } from './MetricChart';
import { MetricDistributionView } from './MetricDistribution';
import { MetricQueryRow } from './MetricQueryRow';
import { runOutcome, trackChartOutcome } from './metrics-telemetry';
import {
  chartSeries,
  menuContent,
  menuTrigger,
  pastChartLimit,
  segmentButton,
  SHOW_AS,
  type MetricShowAs,
} from './metrics-ui';
import { chartName, formulaWords, outputWord, shownLabels } from './metrics-words';
import { CATALOG_FAMILIES, type CatalogReads } from './useCatalogRead';
import type { ExploreTabProps } from '../tab-types';

const quietLine = 'text-ink-mid m-0 text-[12px]';

/** Compare with: nothing, or each query's copy 1 day or 1 week earlier, dashed. */
function CompareMenu({
  model,
  onPick,
}: {
  model: MetricsModel;
  onPick: (model: MetricsModel) => void;
}) {
  const comparedBy = compareDependents(model);
  const current = COMPARE_SHIFTS.find(([shift]) => shift === model.compare)?.[1] ?? 'Nothing';
  return (
    <DropdownMenu modal={false}>
      <DropdownMenuTrigger asChild>
        <button type="button" aria-label={`Compare with: ${current}`} className={menuTrigger}>
          <span className="text-ink-mid">Compare with</span>
          <span>{current}</span>
        </button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" className={cn(menuContent, 'max-w-[280px]')}>
        <DropdownMenuRadioGroup
          value={model.compare ?? ''}
          onValueChange={(value) =>
            onPick(setCompare(model, COMPARE_SHIFTS.find(([shift]) => shift === value)?.[0]))
          }
        >
          <DropdownMenuRadioItem
            value=""
            disabled={comparedBy.length > 0}
            className={cn(menuItem, 'pl-7')}
          >
            Nothing
          </DropdownMenuRadioItem>
          {COMPARE_SHIFTS.map(([shift, label]) => (
            <DropdownMenuRadioItem
              key={shift}
              value={shift}
              disabled={comparedBy.length > 0 || (model.compare !== shift && !canCompare(model))}
              className={cn(menuItem, 'pl-7')}
            >
              {label}
            </DropdownMenuRadioItem>
          ))}
        </DropdownMenuRadioGroup>
        {comparedBy.length ? (
          <p className="text-ink-mid m-0 px-2 pb-1 pt-1.5 text-[11px]">
            A formula reads the comparison, so it stays until the formula changes.
          </p>
        ) : null}
        {!model.compare && !canCompare(model) ? (
          <p className="text-ink-mid m-0 px-2 pb-1 pt-1.5 text-[11px]">
            A comparison copies every query, and a query holds six, so compare at most three.
          </p>
        ) : null}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

/**
 * The Metrics tab inside Explore's frame: Struct's Metrics builder and
 * results re-laid out. It opens on the catalog; each query is a row with no letter, then the
 * formulas and the line to add a query or formula and choose what is drawn. The result has its
 * header (Time series or Distribution, Show as, the chart's menu), the chart with the time bar and
 * Compare with under it, and the breakdowns.
 */
export function MetricsTab({ draft, dashboards }: ExploreTabProps) {
  const queryClient = useQueryClient();
  const { instanceId, readWorkspace, current, metricCatalog } = draft;
  const time = useDocumentTime(draft);
  const [picked, setPicked] = useState<string[]>([]);
  const [view, setView] = useState<MetricShowAs>('line');
  const [catalogReads, setCatalogReads] = useState<CatalogReads>({});
  const recordCatalogRead = useCallback(
    (key: string, next: CatalogReads[string]) =>
      setCatalogReads((prior) => ({ ...prior, [key]: next })),
    []
  );
  useEffect(
    () => () => {
      for (const family of CATALOG_FAMILIES) {
        queryClient.removeQueries({ queryKey: [family, instanceId] });
      }
    },
    [queryClient, instanceId]
  );
  // Catalog reads start only while this tab shows and nothing holds the page; a
  // refused one holds the page through `readWorkspace`, the page's one read.
  const reads = {
    readWorkspace,
    instanceId,
    catalogReads,
    recordCatalogRead,
    shown: draft.active,
    holdIn: draft.retryIn,
  };
  const metrics = useMemo(
    () => (draft.shows && draft.document ? readMetrics(draft.document) : null),
    [draft.shows, draft.document]
  );
  const shownMetrics = useMemo(() => (current ? readMetrics(current.document) : null), [current]);
  const shownOutputs = useMemo(
    () =>
      shownMetrics ? shownLabels(shownMetrics, metricOutputs(shownMetrics, metricCatalog)) : [],
    [shownMetrics, metricCatalog]
  );
  const result = draft.result;
  const shownSeries = useMemo(
    () =>
      result?.kind === 'time_series' && shownMetrics
        ? chartSeries(result.points, shownOutputs, result.otherGroups)
        : [],
    [result, shownMetrics, shownOutputs]
  );
  const pastLimit = pastChartLimit(shownSeries).over;
  // What the chart shows: past its limits a chosen Line, Area or Stacked bar draws as the table,
  // and comes back for a smaller result.
  const drawnView =
    pastLimit && (view === 'line' || view === 'area' || view === 'bar') ? 'table' : view;
  // Each run's outcome once, for production monitoring (`explore.metrics_chart_outcome`).
  const reported = useRef<number | null>(null);
  const refusal = draft.refusal;
  useEffect(() => {
    if (!current || draft.fetching || reported.current === current.id) {
      return;
    }
    const settled = runOutcome(refusal, result);
    if (settled === null) {
      return;
    }
    reported.current = current.id;
    if (settled !== 'held') {
      const { outcome, ...counts } = settled;
      trackChartOutcome(outcome, counts);
    }
  }, [current, draft.fetching, refusal, result]);

  const recordPick = (metric: CatalogMetric) => {
    draft.recordMetric(metric);
    setPicked((prior) => (prior.includes(metric.name) ? prior : [...prior, metric.name]));
  };
  const edit = (next: MetricsModel) => draft.change(writeMetrics(next));
  const pick = (next: MetricsModel) => draft.pick(writeMetrics(next));
  const builder = metrics !== null && !draft.structql;
  const series = metrics?.result === 'time_series';
  const [first] = metrics?.queries ?? [];
  const firstMetric = first?.metric ? metricCatalog[first.metric.metric] : undefined;
  const histogram =
    metrics !== null &&
    metrics.queries.length === 1 &&
    (firstMetric?.type === 'histogram' || metrics.result === 'distribution');
  const words = metrics ? formulaWords(metrics) : new Map<string, string>();
  const outputs = metrics
    ? allOutputs(metrics).filter((name) => !Object.values(compareNames(metrics)).includes(name))
    : [];
  const shown = metrics ? outputNames(metrics) : [];
  const onCatalog = builder && first !== undefined && !first.metric && !current;

  function groupShownBy(label: string) {
    if (shownMetrics) {
      draft.pick(writeMetrics(setGroupBy(shownMetrics, shownMetrics.queries[0].name, [label])));
    }
  }

  const rowProps = {
    catalog: metricCatalog,
    picked,
    reads,
    onPickMetric: recordPick,
    edit,
    pick,
    run: draft.run,
  };

  return (
    <>
      <QueryField draft={draft}>
        {builder && metrics && first ? (
          <div className="min-w-0 flex-1">
            <MetricQueryRow key={first.name} model={metrics} query={first} {...rowProps} />
          </div>
        ) : null}
      </QueryField>
      {builder && metrics ? (
        <div className="flex min-w-0 flex-col gap-2.5">
          {metrics.queries.slice(1).map((query) => (
            <MetricQueryRow key={query.name} model={metrics} query={query} {...rowProps} />
          ))}
          {series
            ? metrics.formulas.map((formula) => (
                <FormulaRow
                  key={formula.name}
                  model={metrics}
                  formula={formula}
                  edit={edit}
                  run={draft.run}
                />
              ))
            : null}
          {series && first?.metric ? (
            <div className="flex min-w-0 flex-wrap items-center gap-2">
              {canAddQuery(metrics) ? (
                <button
                  type="button"
                  className={outlinedButton}
                  onClick={() => edit(addQuery(metrics))}
                >
                  Add query
                </button>
              ) : null}
              {metrics.formulas.length < MAX_FORMULAS ? (
                <button
                  type="button"
                  className={outlinedButton}
                  onClick={() => edit(addFormula(metrics))}
                >
                  Add formula
                </button>
              ) : null}
              {outputs.length > 1 ? (
                <span
                  role="group"
                  aria-label="Outputs drawn"
                  className="flex min-w-0 flex-wrap items-center gap-1"
                >
                  <span className="text-ink-mid pr-1 text-[12px]">Show</span>
                  {outputs.map((name) => {
                    const on = shown.includes(name);
                    const last =
                      on && shown.filter((output) => outputs.includes(output)).length === 1;
                    return (
                      <button
                        key={name}
                        type="button"
                        aria-pressed={on}
                        disabled={last}
                        title={last ? 'At least one output is drawn' : undefined}
                        onClick={() => pick(toggleOutput(metrics, name, !on))}
                        className={cn(
                          segmentButton(on),
                          'border-edge max-w-full border disabled:cursor-default',
                          words.has(name) && 'font-mono'
                        )}
                      >
                        <span className="min-w-0 truncate">{outputWord(metrics, words, name)}</span>
                      </button>
                    );
                  })}
                </span>
              ) : null}
            </div>
          ) : null}
          {metrics.compare && !shownOutputsUseComparison(metrics) ? (
            <p className={quietLine}>
              None of the shown outputs uses the comparison, so it adds nothing to the result.
            </p>
          ) : null}
        </div>
      ) : null}
      {onCatalog && metrics && first ? (
        <MetricCatalog
          reads={reads}
          onPick={(metric) => {
            recordPick(metric);
            pick(pickMetric(metrics, first.name, metric.name, metric.type));
          }}
        />
      ) : null}
      <div aria-label="Query results" role="region" className="flex min-w-0 flex-col gap-2.5">
        {current ? (
          <div className="flex min-w-0 flex-wrap items-center gap-2">
            {histogram && metrics ? (
              <span
                role="group"
                aria-label="Read the histogram as"
                className="border-edge inline-flex items-center gap-0.5 rounded-[6px] border p-0.5"
              >
                {(
                  [
                    ['time_series', 'Time series'],
                    ['distribution', 'Distribution'],
                  ] as const
                ).map(([value, label]) => {
                  const on = metrics.result === value;
                  const refused = value === 'distribution' && firstMetric?.exponential === true;
                  return (
                    <button
                      key={value}
                      type="button"
                      aria-pressed={on}
                      disabled={!!refused && !on}
                      title={
                        refused
                          ? 'This metric uses exponential buckets, so it has no distribution.'
                          : undefined
                      }
                      onClick={() => pick(setResult(metrics, value))}
                      className={cn(
                        segmentButton(on),
                        'disabled:cursor-default disabled:opacity-50'
                      )}
                    >
                      {label}
                    </button>
                  );
                })}
                <InfoMark label="About Distribution">
                  A distribution sums the histogram’s own buckets across every series, with no
                  groups, top or comparison.
                </InfoMark>
              </span>
            ) : null}
            {shownMetrics && result?.kind === 'time_series' ? (
              <span
                role="group"
                aria-label="Show as"
                className="border-edge inline-flex flex-wrap items-center gap-0.5 rounded-[6px] border p-0.5"
              >
                {SHOW_AS.map(([value, label]) => {
                  const blocked =
                    pastLimit && (value === 'line' || value === 'area' || value === 'bar');
                  return (
                    <button
                      key={value}
                      type="button"
                      aria-pressed={drawnView === value}
                      disabled={blocked}
                      title={blocked ? 'Too many series or points to chart' : undefined}
                      onClick={() => setView(value)}
                      className={cn(
                        segmentButton(drawnView === value),
                        'disabled:cursor-default disabled:opacity-50'
                      )}
                    >
                      {label}
                    </button>
                  );
                })}
              </span>
            ) : null}
            <span className="ml-auto inline-flex items-center gap-2">
              <ChartMenu
                ran={current.document}
                model={shownMetrics}
                series={shownSeries}
                dashboards={dashboards}
              />
            </span>
          </div>
        ) : null}
        {histogram && metrics?.result === 'time_series' && firstMetric?.exponential === true ? (
          <p className={quietLine}>
            Distribution needs explicit bucket bounds. This metric uses exponential buckets.
          </p>
        ) : null}
        {current && current.text !== draft.text ? (
          <p className={quietLine}>Showing the last run. Run again to apply edits.</p>
        ) : null}
        {draft.fetching ? (
          <p className={quietLine} role="status">
            Running query…
          </p>
        ) : null}
        {draft.refusal ? (
          <div className="flex flex-col gap-1.5">
            <RefusalNotice
              key={draft.refusal.failedAt}
              failure={draft.refusal.failure}
              failedAt={draft.refusal.failedAt}
              onRetry={draft.retry}
              holdIn={draft.retryIn}
            />
            {!draft.refusal.failure.invalid &&
            !refusedForLoad(draft.refusal.failure.status) &&
            current &&
            readsMetrics(current.document) ? (
              <p className={quietLine}>
                Metric reads scan raw points, so a wide range can pass the 30 s or 10 GB read limit.
                Try a shorter range or a filter.
              </p>
            ) : null}
          </div>
        ) : null}
        {draft.namesUnchecked ? (
          <p role="status" className={quietLine}>
            {draft.namesUnchecked}
          </p>
        ) : null}
        {current && result?.kind === 'time_series' && shownMetrics ? (
          <MetricChart
            key={`chart ${current.id}`}
            series={shownSeries}
            range={shownMetrics.range}
            step={shownMetrics.step}
            evalTime={current.evalTime ?? undefined}
            view={view}
            title={chartName(shownMetrics)}
            topAvailable={shownMetrics.queries.some(
              (query) => (query.groupBy?.length ?? 0) > 0 && canTop(shownMetrics, query.name)
            )}
            onZoom={time?.setWindow}
          />
        ) : null}
        {current && result?.kind === 'distribution' && isExploreRange(current.document.range) ? (
          <MetricDistributionView
            payload={result.payload}
            range={current.document.range}
            evalTime={current.evalTime ?? undefined}
            unit={shownOutputs[0]?.unit ?? ''}
            title={shownMetrics?.queries[0].metric?.metric ?? 'Distribution'}
          />
        ) : null}
        {current && result?.kind === 'time_series' && !shownMetrics ? (
          <TimeSeriesView
            key={`series ${current.id}`}
            document={current.document}
            points={result.points}
            evalTime={current.evalTime ?? undefined}
          />
        ) : null}
        {result?.kind === 'unsupported' ? (
          <p role="status" className={quietLine}>
            {result.message}
          </p>
        ) : null}
        {time && !onCatalog ? (
          <div className="flex min-w-0 flex-wrap items-center gap-2">
            <TimeBar time={time} className="min-w-0 flex-1" />
            {metrics && series ? <CompareMenu model={metrics} onPick={pick} /> : null}
          </div>
        ) : null}
        {current && result?.kind === 'time_series' && shownMetrics ? (
          <MetricBreakdowns
            key={`breakdowns ${current.id}`}
            model={shownMetrics}
            runId={current.id}
            evalTime={current.evalTime ?? undefined}
            catalog={metricCatalog}
            readWorkspace={readWorkspace}
            instanceId={instanceId}
            onGroup={groupShownBy}
            busy={draft.fetching || draft.retryIn > 0}
            active={draft.active}
            holdIn={draft.retryIn}
          />
        ) : null}
      </div>
    </>
  );
}
