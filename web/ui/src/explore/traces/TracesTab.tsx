import { useCallback, useEffect, useRef, useState, type ReactNode } from 'react';
import { skipToken, useQuery, useQueryClient } from '@tanstack/react-query';
import { listBox, SpanList } from '../SpanList';
import { ExploreBuilder } from '../components/ExploreBuilder';
import { SPAN_DETAIL_QUERY } from '../components/ExploreSpanDetail';
import { TraceSection } from '../components/LogDetailPanel';
import { DurationHistogram, FacetsPanel } from '../components/TraceFacets';
import {
  oneShot,
  useExploreTraceDetail,
  type TraceReads,
} from '../components/useExploreTraceDetail';
import { outlinedButton } from '../../redesign/classes';
import { Pager } from '../../redesign/Pager';
import { ExploreRangeChart as RangeChart } from '../ExploreRangeChart';
import { SidePanelLayout } from '../../redesign/SidePanel';
import { TimeBar } from '../../redesign/TimeBar';
import { useWideElement } from '../../redesign/useWideLayout';
import { Drawer, DrawerContent, DrawerTitle } from '../../redesign/drawer';
import { RawRowsView } from '../views/RawRowsView';
import { TimeSeriesView } from '../views/TimeSeriesView';
import type { KeptChoices } from '../../traces/TraceView';
import {
  addFilterClause,
  combineFilter,
  durationClause,
  durationDocument,
  facetsDocument,
  isExploreRecord,
  MAX_FACET_FIELDS,
  splitFilter,
  switchTracesMode,
  traceFacetFields,
  tracesMode,
  type BuilderDocument,
  type TracesMode,
} from '../../telemetry/explore-document';
import {
  describeExploreFailure,
  readExploreDistribution,
  readExploreFacets,
  runExploreDocument,
  type RawRow,
  type TraceSummary,
} from '../../telemetry/explore-results';
import { cn } from '../../cn';
import { volumePoints } from '../logs/logs-documents';
import { builderDocument } from '../query-input';
import { FilterField, QueryField } from '../QueryField';
import { RefusalNotice } from '../RefusalNotice';
import { useDocumentTime } from '../useDocumentTime';
import { spanDetailOf } from './span-detail';
import { TraceList } from './TraceLists';
import {
  TRACE_MATCHES_QUERY,
  TracePanel,
  type MatchingSpan,
  type OpenedTrace,
  type TraceChoices,
} from './TracePanel';
import {
  companionQuery,
  fitsSpanList,
  returnedQuery,
  rowText,
  traceCountDocument,
} from './traces-documents';
import { observeTracesTabRead } from './traces-read-telemetry';
import type { ExploreTabProps } from '../tab-types';

const noReads: TraceReads = { traceSeen: 0 };

/** Traces or Spans, left of the filter: a pick, which applies to the whole draft and runs. */
function ModeSwitch({ mode, onPick }: { mode: TracesMode; onPick: (mode: TracesMode) => void }) {
  return (
    <div
      role="group"
      aria-label="List traces or spans"
      className="border-edge flex h-8 flex-none items-center gap-0.5 rounded-[6px] border p-0.5"
    >
      {(
        [
          ['traces', 'Traces'],
          ['spans', 'Spans'],
        ] as const
      ).map(([value, label]) => (
        <button
          key={value}
          type="button"
          aria-pressed={mode === value}
          onClick={() => onPick(value)}
          className={cn(
            'focus-visible:outline-ring h-6 cursor-pointer rounded-[4px] border-0 px-2.5 text-[11px] focus-visible:outline-2 focus-visible:outline-offset-2',
            mode === value ? 'bg-fill-selected text-ink font-medium' : 'text-ink-mid bg-transparent'
          )}
        >
          {label}
        </button>
      ))}
    </div>
  );
}

/**
 * How wide the tab's results must be, measured as they resize (the window, the sidebar), for the
 * facets and an opened trace to sit beside the list: a trace or span list keeps its start, a
 * readable name and its duration in 400 px. The facets take a column left of it from 664 px (their
 * 15rem column and the 24 px gap beside such a list); an opened trace sits beside it from 804 px
 * (the list, the gap and the panel's 380 px; the panel never takes the list's 400). Narrower (a
 * phone, a 1024 px window with the sidebar open), the facets open in a bottom sheet and the trace
 * over the page.
 */
const LIST_MIN = 400;
const GAP = 24;
const FACETS_COLUMN = 240;
const PANEL_MIN = 380;
const FACETS_BESIDE_FROM = FACETS_COLUMN + GAP + LIST_MIN;
const TRACE_BESIDE_FROM = LIST_MIN + GAP + PANEL_MIN;

/**
 * The Traces tab: Traces or Spans beside the filter, the count of traces (or spans)
 * over time (drag across it to zoom) over the time bar, then the facets beside the duration
 * histogram and the list, 100 a page by default. A row opens its trace in a panel beside the list
 * where the results have room for both (`TRACE_BESIDE_FROM`), over the page otherwise. A query the
 * lists can't show reads as the raw table or a chart; one only StructQL can show reads alone.
 */
export function TracesTab({ draft }: ExploreTabProps) {
  const queryClient = useQueryClient();
  const { instanceId, readWorkspace, current } = draft;
  const [measureFacets, facetsRoom] = useWideElement(FACETS_BESIDE_FROM);
  const [measureTrace, traceRoom] = useWideElement(TRACE_BESIDE_FROM);
  const results = useRef<HTMLElement | null>(null);
  const measure = useCallback(
    (node: HTMLElement | null) => {
      results.current = node;
      measureFacets(node);
      measureTrace(node);
    },
    [measureFacets, measureTrace]
  );
  const time = useDocumentTime(draft);
  const builder = builderDocument(draft);
  const [addedFields, setAddedFields] = useState<string[]>([]);
  const facetFields = [...new Set([...traceFacetFields, ...addedFields])];
  const [runFields, setRunFields] = useState<{ run: number; fields: string[] } | null>(null);
  if (current && runFields?.run !== current.id) {
    setRunFields({ run: current.id, fields: facetFields });
  }
  const [facetsSheet, setFacetsSheet] = useState(false);
  const [opened, setOpened] = useState<OpenedTrace | null>(null);
  // What the reader chose in the opened trace, kept here so that the panel keeps it when it is drawn
  // again: as a column or a sheet as the results resize, or when the tab shows again. Opening,
  // closing or reading around a trace starts from nothing.
  const [choices, setChoices] = useState<{ key: string; value: TraceChoices } | null>(null);
  function setOpenedTrace(next: OpenedTrace | null) {
    setOpened(next);
    setChoices(null);
  }
  const [detailReads, setDetailReads] = useState<{
    read: string;
    items: Record<string, TraceReads>;
  }>({ read: '', items: {} });

  const shownRead = current ? `${current.id}:${current.shown}` : '';
  useEffect(
    () => () => {
      for (const prefix of [TRACE_MATCHES_QUERY, SPAN_DETAIL_QUERY]) {
        queryClient.removeQueries({ queryKey: [prefix, instanceId, shownRead] });
      }
    },
    [queryClient, instanceId, shownRead]
  );

  // The run's companions: the count over time, the facets and the duration histogram.
  const companion = companionQuery(current?.document);
  const countTraces = current?.document.result === 'trace_summary';
  const companionFilter = typeof companion?.filter === 'string' ? companion.filter : undefined;
  const fields = runFields?.run === current?.id ? (runFields?.fields ?? []) : [];
  const documents =
    companion && current?.window
      ? {
          count: traceCountDocument(companionFilter, current.window, countTraces),
          facets: facetsDocument(companionFilter, current.window, fields, countTraces),
          duration: durationDocument(companionFilter, current.window, countTraces),
        }
      : null;
  // No read starts while a refusal holds the page; a refused read waits for Try again
  // and holds the page itself.
  const held = draft.retryIn > 0;
  // A read starts only on the open tab (a hidden one stays mounted) and when no refusal holds the
  // page; a refused one reads again only from its Try again.
  const companionOptions = {
    ...oneShot,
    enabled: (query: { state: { status: string } }) =>
      draft.active && !held && query.state.status !== 'error',
  };
  const countRead = useQuery({
    queryKey: ['explore-trace-count', instanceId, current?.id, documents?.count],
    queryFn: documents
      ? ({ signal }) =>
          observeTracesTabRead('count', signal, () =>
            runExploreDocument(documents.count, signal, readWorkspace, false)
          )
      : skipToken,
    ...companionOptions,
  });
  const facetsRead = useQuery({
    queryKey: ['explore-facets', instanceId, current?.id, documents?.facets],
    queryFn: documents
      ? ({ signal }) =>
          observeTracesTabRead('facets', signal, () =>
            readExploreFacets(documents.facets, signal, readWorkspace, {
              optional: traceFacetFields,
            })
          )
      : skipToken,
    ...companionOptions,
  });
  const durationRead = useQuery({
    queryKey: ['explore-duration', instanceId, current?.id, documents?.duration],
    queryFn: documents
      ? ({ signal }) =>
          observeTracesTabRead('duration', signal, () =>
            readExploreDistribution(documents.duration, signal, readWorkspace)
          )
      : skipToken,
    ...companionOptions,
  });
  /** Seconds until a companion that is due but held starts. */
  const waitIn = (read: { isFetching: boolean; error: unknown; data: unknown }) =>
    documents && held && !read.isFetching && !read.error && read.data === undefined
      ? draft.retryIn
      : undefined;
  const countSeries =
    countRead.data?.result.kind === 'time_series'
      ? volumePoints(countRead.data.result.points)
      : null;

  const result = draft.result;
  const rows = result?.kind === 'raw' ? result.rows : null;
  const traceRows = result?.kind === 'trace_summary' ? result.traces : null;
  const returned = returnedQuery(current?.document);
  const readsTraces = isExploreRecord(returned) && returned.signal === 'traces';
  const spanList = rows !== null && readsTraces && fitsSpanList(current?.document, rows);
  const select = isExploreRecord(returned) ? returned.select : null;
  /** The run's filter, which an opened trace's matching spans read with (Traces mode). */
  const returnedFilter =
    isExploreRecord(returned) && typeof returned.filter === 'string' && returned.filter.trim()
      ? returned.filter
      : undefined;
  const projection =
    Array.isArray(select) &&
    select.length &&
    select.every((field: unknown) => typeof field === 'string' && field !== '*')
      ? (select as string[])
      : null;

  // The opened trace, kept for the shown page only, and its reads, whose refusals outlive closing it.
  const shown = opened?.read === shownRead ? opened : null;
  const shownReads = detailReads.read === shownRead ? detailReads.items : {};
  const openedReads = (shown && shownReads[shown.key]) || noReads;
  /** A trace opened in the panel: a trace row's, or a span list row's (a raw row's shows in it). */
  const traceOpen = shown !== null && (shown.kind === 'trace' || spanList);
  function record(key: string, next: Partial<TraceReads>) {
    setDetailReads((prior) => {
      const items = prior.read === shownRead ? prior.items : {};
      return {
        read: shownRead,
        items: { ...items, [key]: { ...(items[key] ?? noReads), ...next } },
      };
    });
  }

  function openTrace(trace: TraceSummary) {
    if (!Number.isFinite(Date.parse(trace.start))) {
      return;
    }
    setOpenedTrace(
      shown?.kind === 'trace' && shown.traceId === trace.traceId
        ? null
        : {
            read: shownRead,
            key: JSON.stringify(['trace', trace.traceId, trace.start]),
            kind: 'trace',
            traceId: trace.traceId,
            spanId: '',
            at: trace.start,
            rowKey: trace.traceId,
            summary: trace,
          }
    );
  }
  /** A span row with a trace and a valid start opens its trace with the span marked. */
  function spanOpening(row: RawRow): OpenedTrace | null {
    const traceId = rowText(row, 'trace_id', 'TraceId');
    const at = rowText(row, 'timestamp', 'Timestamp');
    return row.id && traceId && Number.isFinite(Date.parse(at))
      ? {
          read: shownRead,
          key: JSON.stringify(['span', row.id, at, traceId]),
          kind: 'span',
          traceId,
          spanId: rowText(row, 'span_id', 'SpanId'),
          at,
          rowKey: row.id,
          spanName: rowText(row, 'span.name', 'SpanName'),
        }
      : null;
  }
  function openSpan(row: RawRow) {
    const next = spanOpening(row);
    setOpenedTrace(next && shown?.key === next.key ? null : next);
  }
  /** One read of the hour either side of a matching span the trace's first read missed. */
  function readAround(span: MatchingSpan) {
    if (shown?.kind === 'trace' && Number.isFinite(Date.parse(span.at))) {
      setOpenedTrace({
        ...shown,
        key: JSON.stringify(['trace', shown.traceId, span.at, span.spanId]),
        at: span.at,
        spanId: span.spanId,
      });
    }
  }

  /** The Traces/Spans switch is a pick: it applies to the whole current draft and runs. */
  function switchMode(mode: TracesMode) {
    if (builder && tracesMode(builder) !== mode) {
      draft.pick(switchTracesMode(builder, mode));
    }
  }
  const filterParts = splitFilter(
    typeof builder?.queries[0].filter === 'string' ? builder.queries[0].filter : ''
  );
  const withFilter = (filter: string): BuilderDocument | null =>
    builder
      ? { ...builder, queries: [{ ...builder.queries[0], filter: filter || undefined }] }
      : null;
  /** A facet or brush edit: AND the clause onto the reader's filter text and run. */
  const addClause = builder
    ? (clause: string) => {
        const next = withFilter(
          combineFilter(filterParts.service, addFilterClause(filterParts.filter, clause))
        );
        if (next) {
          setFacetsSheet(false);
          draft.pick(next);
        }
      }
    : undefined;

  const facetsWaiting = !documents && draft.fetching;
  const fieldsPending =
    runFields !== null &&
    (runFields.fields.length !== facetFields.length ||
      runFields.fields.some((field, i) => field !== facetFields[i]));
  const facetsPanel = companion ? (
    <FacetsPanel
      read={{
        loading: facetsWaiting || facetsRead.isLoading,
        failure: facetsRead.error ? describeExploreFailure(facetsRead.error) : null,
        failedAt: facetsRead.errorUpdatedAt,
        data: facetsRead.data ?? null,
        onRetry: () => void facetsRead.refetch(),
        waitIn: waitIn(facetsRead),
        holdIn: draft.retryIn,
      }}
      onPick={addClause}
      unit={countTraces ? 'traces' : 'spans'}
      addedFields={addedFields}
      fieldsPending={fieldsPending}
      onAddField={(field) =>
        setAddedFields((prior) =>
          prior.includes(field) || traceFacetFields.some((listed) => listed === field)
            ? prior
            : [...prior, field].slice(0, MAX_FACET_FIELDS - traceFacetFields.length)
        )
      }
      onRemoveField={(field) => setAddedFields((prior) => prior.filter((f) => f !== field))}
    />
  ) : null;
  // Beside an open trace the list keeps its width: the facets move to their sheet.
  const facetsColumn = facetsPanel !== null && facetsRoom && !traceOpen;

  const pageResult = current?.pages[current.shown]?.result;
  const pagesBefore = current
    ? current.pages.slice(0, current.shown).reduce((sum, page) => {
        const { result: listed } = page;
        return sum + (listed.kind === 'raw' ? listed.rows.length : listed.traces.length);
      }, 0)
    : 0;
  let pageLength = 0;
  if (pageResult?.kind === 'raw') {
    pageLength = pageResult.rows.length;
  } else if (pageResult?.kind === 'trace_summary') {
    pageLength = pageResult.traces.length;
  }
  // Any paged result keeps its footer: the rows shown, and Previous and Next when there is a page
  // to go to (none on a lone page, or while a hold disables them).
  const pager = draft.paging.page ? (
    <Pager
      from={pagesBefore + 1}
      to={pagesBefore + pageLength}
      hasPrevious={draft.paging.canPrevious}
      hasNext={draft.paging.canNext}
      loading={draft.paging.loadingNext}
      onPrevious={draft.paging.previous}
      onNext={draft.paging.next}
    />
  ) : null;
  const zoomable =
    builder !== null &&
    tracesMode(builder) !== null &&
    !draft.fetching &&
    draft.retryIn === 0 &&
    countRead.isSuccess;
  const unit = countTraces ? 'Traces' : 'Spans';
  const singular = countTraces ? 'trace' : 'span';
  const matched = facetsRead.data?.matched;

  // One opened trace at a time, read here so its refusal and delay outlive closing it.
  const trace = useExploreTraceDetail({
    queryKey: ['explore-span-trace', instanceId, shownRead, shown?.key],
    open: shown !== null,
    traceId: shown?.traceId ?? '',
    at: shown?.at ?? null,
    reads: openedReads,
    record: (next) => (shown ? record(shown.key, next) : undefined),
    readWorkspace,
    held: held || !draft.active,
    observe: (signal, run) => observeTracesTabRead('trace', signal, run),
  });
  const traceRead = {
    loading: trace.isFetching && !trace.data,
    failure: openedReads.traceRefused?.failure ?? null,
    failedAt: openedReads.traceRefused?.failedAt ?? 0,
    data: trace.data ?? null,
    waitIn:
      shown &&
      openedReads.trace &&
      !openedReads.traceRefused &&
      held &&
      !trace.isFetching &&
      !trace.data
        ? draft.retryIn
        : undefined,
    holdIn: draft.retryIn,
  };
  const unavailable =
    shown && openedReads.trace === null
      ? `This ${shown.kind} is at least an hour after now, so its trace window hasn't started yet. Explore didn't read it.`
      : undefined;
  const retryTrace = () => (shown ? record(shown.key, { traceRefused: undefined }) : undefined);
  const showSpanLogs = (next: BuilderDocument) => draft.place('logs', next);

  /**
   * In the raw table (a projection the span list can't show) a span's trace shows in its row's
   * detail, with a selected span's attributes, events and logs as in the panel.
   */
  const rawDetail: ReactNode =
    shown?.kind === 'span' && !spanList ? (
      <section aria-label="Span trace" className="mt-2 flex flex-col gap-2 border-t pt-2">
        <h4 className="text-[12px] font-semibold">Trace</h4>
        <TraceSection
          subject="span"
          trace={traceRead}
          spanId={shown.spanId || undefined}
          unavailable={unavailable}
          onRetry={retryTrace}
          selectedDetail={spanDetailOf({
            scope: [instanceId, shownRead, shown.key],
            traceId: shown.traceId,
            traceWindow: openedReads.trace?.range,
            readWorkspace,
            holdIn: draft.retryIn,
            active: draft.active,
            onShowSpanLogs: showSpanLogs,
          })}
        />
      </section>
    ) : null;

  const kept: KeptChoices<TraceChoices> | null = shown
    ? {
        choices: choices?.key === shown.key ? choices.value : {},
        onChoose: (change) =>
          setChoices((prior) => ({
            key: shown.key,
            value: { ...(prior?.key === shown.key ? prior.value : {}), ...change },
          })),
      }
    : null;
  /** The listed row's button that opened the trace, to which its sheet gives focus back. */
  const opener = () =>
    [...(results.current?.querySelectorAll<HTMLElement>('button[data-row]') ?? [])].find(
      (button) => button.dataset.row === shown?.rowKey
    ) ?? null;

  // With room for both the trace sits beside the list; otherwise it opens over the page. It is
  // drawn only while the tab is open: neither its sheet nor its Escape may act on another tab.
  const tracePanel =
    shown && traceOpen && kept && draft.active ? (
      <TracePanel
        over={!traceRoom}
        opened={shown}
        trace={traceRead}
        traceWindow={openedReads.trace?.range}
        unavailable={unavailable}
        onRetry={retryTrace}
        matches={
          shown.kind === 'trace' && current?.window && returnedFilter
            ? {
                filter: returnedFilter,
                window: current.window,
                derived: current.document.derived,
              }
            : null
        }
        instanceId={instanceId}
        readWorkspace={readWorkspace}
        onShowSpanLogs={showSpanLogs}
        onReadAround={readAround}
        onClose={() => setOpenedTrace(null)}
        holdIn={draft.retryIn}
        kept={kept}
        opener={opener}
      />
    ) : null;
  const panel = traceRoom ? tracePanel : null;

  const mode = builder ? tracesMode(builder) : null;
  return (
    <>
      <QueryField draft={draft} lead={mode ? <ModeSwitch mode={mode} onPick={switchMode} /> : null}>
        <FilterField draft={draft} signal="traces" />
      </QueryField>
      {builder ? (
        <details className="border-edge rounded-[8px] border px-3 py-2">
          <summary className="text-ink-mid hover:text-ink cursor-pointer select-none text-[12px] font-medium">
            Result options
          </summary>
          <div className="pt-3">
            <ExploreBuilder document={builder} onChange={draft.change} />
          </div>
        </details>
      ) : null}
      {draft.refusal ? (
        <RefusalNotice
          key={draft.refusal.failedAt}
          failure={draft.refusal.failure}
          failedAt={draft.refusal.failedAt}
          onRetry={draft.retry}
          holdIn={draft.retryIn}
        />
      ) : null}
      {current && current.text !== draft.text ? (
        <p className="text-ink-mid m-0 text-[12px]">
          Showing the last run. Run again to apply edits.
        </p>
      ) : null}
      {draft.namesUnchecked ? (
        <p role="status" className="text-ink-mid m-0 text-[12px]">
          {draft.namesUnchecked}
        </p>
      ) : null}
      {documents ? (
        <div role="group" aria-label={`${unit} over time`} className="flex flex-col gap-2">
          {countRead.isLoading || waitIn(countRead) ? (
            <p role="status" className="text-ink-mid m-0 text-[12px]">
              Counting {unit.toLowerCase()}
              {waitIn(countRead) ? ` in ${draft.retryIn} s` : ''}…
            </p>
          ) : null}
          {countRead.error ? (
            <RefusalNotice
              key={countRead.errorUpdatedAt}
              subject={`The ${countTraces ? 'trace' : 'span'} count couldn't load.`}
              failure={describeExploreFailure(countRead.error)}
              failedAt={countRead.errorUpdatedAt}
              onRetry={() => void countRead.refetch()}
              holdIn={draft.retryIn}
            />
          ) : null}
          {countSeries && current?.window ? (
            <RangeChart
              key={current.id}
              label={`${unit} per ${String(documents.count.step)}`}
              kind="bar"
              height={80}
              window={{
                from: Date.parse(current.window.start),
                to: Date.parse(current.window.end),
              }}
              series={[{ name: unit, points: countSeries }]}
              onSelect={
                zoomable && builder
                  ? (picked) =>
                      draft.pick({
                        ...builder,
                        range: {
                          start: new Date(picked.from).toISOString(),
                          end: new Date(picked.to).toISOString(),
                        },
                      })
                  : undefined
              }
            />
          ) : null}
        </div>
      ) : null}
      {time ? <TimeBar time={time} /> : null}
      {traceRoom ? null : tracePanel}
      <div ref={measure} data-slot="traces-results" className="min-w-0">
        <SidePanelLayout panel={panel}>
          <div
            className={cn(
              'min-w-0',
              facetsColumn && 'grid grid-cols-[15rem_minmax(0,1fr)] items-start gap-6'
            )}
          >
            {facetsColumn ? (
              <aside
                aria-label="Facets"
                className="sticky top-2 max-h-[calc(100vh-4rem)] overflow-y-auto pr-1"
              >
                {facetsPanel}
              </aside>
            ) : null}
            <div aria-label="Query results" role="region" className="flex min-w-0 flex-col gap-3">
              {draft.fetching ? (
                <p className="text-ink-mid m-0 text-[12px]" role="status">
                  {draft.paging.loadingNext
                    ? `Loading page ${draft.paging.page + 1}…`
                    : 'Running query…'}
                </p>
              ) : null}
              {facetsPanel && !facetsColumn ? (
                <div className="flex flex-wrap items-center gap-3">
                  <button
                    type="button"
                    className={outlinedButton}
                    onClick={() => setFacetsSheet(true)}
                  >
                    Facets
                  </button>
                  {matched !== undefined ? (
                    <span className="text-ink-mid text-[12px] tabular-nums">
                      {matched.toLocaleString('en-US')}{' '}
                      {matched === 1 ? singular : unit.toLowerCase()} matched
                    </span>
                  ) : null}
                </div>
              ) : null}
              {companion ? (
                <DurationHistogram
                  read={{
                    loading: facetsWaiting || durationRead.isLoading,
                    failure: durationRead.error ? describeExploreFailure(durationRead.error) : null,
                    failedAt: durationRead.errorUpdatedAt,
                    data: durationRead.data ?? null,
                    onRetry: () => void durationRead.refetch(),
                    waitIn: waitIn(durationRead),
                    holdIn: draft.retryIn,
                  }}
                  unit={countTraces ? 'traces' : 'spans'}
                  onBrush={
                    addClause && !countTraces
                      ? (low, high, inclusive) => addClause(durationClause(low, high, inclusive))
                      : undefined
                  }
                />
              ) : null}
              {current && traceRows ? (
                <div className={listBox}>
                  <TraceList
                    key={shownRead}
                    traces={traceRows}
                    openId={shown?.kind === 'trace' ? shown.traceId : null}
                    onOpen={openTrace}
                  />
                  {pager}
                </div>
              ) : null}
              {current && rows && spanList ? (
                <div className={listBox}>
                  <SpanList
                    key={shownRead}
                    rows={rows}
                    openKey={shown?.kind === 'span' ? shown.rowKey : null}
                    onOpen={openSpan}
                  />
                  {pager}
                </div>
              ) : null}
              {current && rows && !spanList ? (
                <>
                  <RawRowsView
                    key={shownRead}
                    rows={rows}
                    projection={projection}
                    isLogs={false}
                    onRowSelect={(row) => {
                      if (readsTraces) {
                        setOpenedTrace(row ? spanOpening(row) : null);
                      }
                    }}
                    rowDetail={rawDetail}
                  />
                  {pager}
                </>
              ) : null}
              {result && 'truncated' in result && result.truncated && !result.cursor ? (
                <p className="text-ink-mid m-0 text-[12px]">
                  The query returned a partial set of rows. This result can’t be paged in Explore.
                </p>
              ) : null}
              {current && result?.kind === 'time_series' ? (
                <TimeSeriesView
                  key={current.id}
                  document={current.document}
                  points={result.points}
                  evalTime={current.evalTime ?? undefined}
                />
              ) : null}
              {result?.kind === 'unsupported' ? (
                <p role="status" className="text-ink-mid m-0 text-[12px]">
                  {result.message}
                </p>
              ) : null}
            </div>
          </div>
        </SidePanelLayout>
      </div>
      {facetsPanel && !facetsColumn ? (
        <Drawer open={facetsSheet} onOpenChange={setFacetsSheet}>
          <DrawerContent aria-describedby={undefined} className="px-4 pb-6">
            <DrawerTitle className="py-3 text-sm font-semibold">Facets</DrawerTitle>
            <div className="min-h-0 overflow-y-auto">{facetsPanel}</div>
          </DrawerContent>
        </Drawer>
      ) : null}
    </>
  );
}
