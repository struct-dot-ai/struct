import { useEffect, useState } from 'react';
import { skipToken, useQuery, useQueryClient } from '@tanstack/react-query';
import { toast } from 'sonner';
import { ExploreBuilder } from '../components/ExploreBuilder';
import { ExploreSpanDetail, SPAN_DETAIL_QUERY } from '../components/ExploreSpanDetail';
import {
  oneShot,
  useExploreTraceDetail,
  type Refusal,
  type TraceReads,
} from '../components/useExploreTraceDetail';
import { focusRing } from '../../redesign/classes';
import { Pager } from '../../redesign/Pager';
import { ExploreRangeChart as RangeChart } from '../ExploreRangeChart';
import { SidePanelLayout } from '../../redesign/SidePanel';
import { TimeBar } from '../../redesign/TimeBar';
import { RawRowsView } from '../views/RawRowsView';
import { TimeSeriesView } from '../views/TimeSeriesView';
import type { LaidOutSpan } from '../../traces/trace-layout';
import {
  builderSignal,
  canUseBuilder,
  canZoomLogsDraft,
  changeResult,
  declaresTemplate,
  isExploreRange,
  isExploreRecord,
  rowDocument,
  starterLogs,
  traceLogsFilter,
  volumeDocument,
  type ExploreDocument,
} from '../../telemetry/explore-document';
import {
  describeExploreFailure,
  readValue,
  runExploreDocument,
  type RawRow,
} from '../../telemetry/explore-results';
import { cn } from '../../cn';
import { builderDocument } from '../query-input';
import { FilterField, QueryField } from '../QueryField';
import { RefusalNotice } from '../RefusalNotice';
import { useDocumentTime } from '../useDocumentTime';
import { facetedRun } from './log-facets';
import { clockTime, levelOf } from './log-rows';
import { LogFacetsLayout } from './LogFacets';
import { LogPanel, type LogTab } from './LogPanel';
import {
  detailKey,
  fitsLogList,
  keepListed,
  LIVE_KEEP,
  logTime,
  nearbyLogsDocument,
  volumePoints,
} from './logs-documents';
import { KeptPatternLine, LogViewSwitch, PatternsTable, type LogView } from './PatternsTable';
import { useLiveTail, type LiveTail } from './useLiveTail';
import { usePatternsCache } from './usePatternsCache';
import type { ExploreTabProps } from '../tab-types';

type Selection = { read: string; row: RawRow; tab: LogTab };
type LogReads = TraceReads & { fullRefused?: Refusal; fullSeen: number };
const noReads: LogReads = { traceSeen: 0, fullSeen: 0 };

/** The query the volume reads: the run's own, when the Logs builder can edit it as a list. */
function volumeQuery(document: ExploreDocument | undefined) {
  return document &&
    canUseBuilder(document) &&
    document.result === 'raw' &&
    builderSignal(document) === 'logs'
    ? document.queries[0]
    : null;
}

/** Live's switch, or Live paused with Resume Live once the refusal's delay has passed. */
function LiveSwitch({ live }: { live: LiveTail }) {
  const left = live.resumeIn;
  if (live.paused) {
    return (
      <span className="inline-flex items-baseline gap-2.5">
        <span className="text-ink">Live paused</span>
        <button
          type="button"
          disabled={left > 0}
          onClick={live.resume}
          className={cn(
            'text-ink cursor-pointer border-0 bg-transparent p-0 text-[12px] underline underline-offset-[3px] disabled:cursor-default disabled:no-underline',
            focusRing
          )}
        >
          {left > 0 ? `Resume Live in ${left} s` : 'Resume Live'}
        </button>
      </span>
    );
  }
  if (!live.available && !live.on) {
    return null;
  }
  return (
    <button
      type="button"
      aria-pressed={live.on}
      onClick={live.toggle}
      className={cn(
        'inline-flex cursor-pointer items-baseline gap-1.5 border-0 bg-transparent p-0 text-[12px]',
        live.on ? 'text-ink font-medium' : 'text-ink-mid hover:text-ink',
        focusRing
      )}
    >
      <span
        aria-hidden
        className={cn(
          'size-[7px] flex-none self-center rounded-full border-[1.5px] border-current',
          live.on ? 'bg-current' : 'bg-transparent'
        )}
      />
      Live
    </button>
  );
}

/**
 * The log list: time (UTC), level, service and message; a row opens the log beside the list. The
 * columns follow the list's own width, which a log open beside it or the facets take from: the
 * service shows from 576 px, and below 300 px the message takes its own line.
 */
function LogList({
  rows,
  selectedId,
  onSelect,
}: {
  rows: readonly RawRow[];
  selectedId: string | null;
  onSelect: (row: RawRow) => void;
}) {
  if (!rows.length) {
    return <p className="text-ink-mid m-0 px-4 py-3 text-[12px]">No logs match in this range.</p>;
  }
  const seen = new Map<string, number>();
  return (
    <ul aria-label="Logs" className="@container m-0 list-none p-0">
      {rows.map((row) => {
        const count = seen.get(row.id) ?? 0;
        seen.set(row.id, count + 1);
        const level = levelOf(row);
        const selected = row.id === selectedId;
        return (
          <li
            key={count ? `${row.id}:${count}` : row.id}
            className="border-hair border-b last:border-b-0"
          >
            <button
              type="button"
              aria-pressed={selected}
              onClick={() => onSelect(row)}
              className={cn(
                'hover:bg-fill-hover @min-[300px]:grid-cols-[88px_48px_minmax(0,1fr)] @min-[576px]:grid-cols-[88px_48px_140px_minmax(0,1fr)] grid w-full min-w-0 cursor-pointer grid-cols-[88px_minmax(0,1fr)] items-baseline gap-x-3 border-0 bg-transparent px-4 py-1.5 text-left font-mono text-[11px] leading-[1.5]',
                selected && 'bg-fill-selected hover:bg-fill-selected',
                focusRing
              )}
            >
              <span className="text-ink-mid tabular-nums">{clockTime(row)}</span>
              <span className={level.error ? 'text-status font-medium' : 'text-ink'}>
                {level.word}
              </span>
              <span className="text-ink-mid @min-[576px]:inline hidden truncate">
                {readValue(row.fields['service.name']).text}
              </span>
              <span className="text-ink @min-[300px]:col-span-1 col-span-2 truncate">
                {readValue(row.fields.body).text}
              </span>
            </button>
          </li>
        );
      })}
    </ul>
  );
}

/**
 * The Logs tab: the filter with its service picker, the count with Live, the log
 * volume (drag across it to zoom) over the time bar, then the logs at 100 a page. A log opens
 * beside the list with its fields, its trace and the logs near it. Result options turn the list
 * into a count over time; a query the list can't show reads as the raw table.
 */
export function LogsTab({ draft }: ExploreTabProps) {
  const queryClient = useQueryClient();
  const { instanceId, readWorkspace, current } = draft;
  const time = useDocumentTime(draft);
  const builder = builderDocument(draft);
  const result = draft.result;
  const rows = result?.kind === 'raw' ? result.rows : null;
  const shownRead = current ? `${current.id}:${current.shown}` : '';
  const listView = rows !== null && fitsLogList(current?.document, rows);

  const [selection, setSelection] = useState<Selection | null>(null);
  const [view, setView] = useState<LogView>('logs');
  usePatternsCache(draft);
  const [detailReads, setDetailReads] = useState<{ read: string; logs: Record<string, LogReads> }>({
    read: '',
    logs: {},
  });
  useEffect(
    () => () => {
      // Nearby and a span's detail keep their reads per shown page; a new page or run drops them.
      for (const prefix of ['explore-nearby', SPAN_DETAIL_QUERY]) {
        queryClient.removeQueries({ queryKey: [prefix, instanceId, shownRead] });
      }
    },
    [queryClient, instanceId, shownRead]
  );

  const firstPage = current?.pages[0]?.result;
  const firstRows = firstPage?.kind === 'raw' && listView ? firstPage.rows : null;
  const selected = selection?.read === shownRead && listView ? selection : null;
  const live = useLiveTail({
    draft,
    firstRows,
    holding: selected !== null || draft.paging.page > 1,
  });
  const pageRows = rows ?? [];
  const listRows = draft.paging.page === 1 && listView ? [...live.rows, ...pageRows] : pageRows;
  // A log that leaves the list (Live keeps the newest 240) takes its reads with it: its per-log
  // state goes at the next write, and its span details here. An open log holds Live, so it stays.
  const listed = listRows.flatMap((row) => detailKey(row) ?? []).join('\n');
  useEffect(() => {
    const keep = new Set(listed.split('\n'));
    queryClient.removeQueries({
      queryKey: [SPAN_DETAIL_QUERY, instanceId, shownRead],
      predicate: ({ queryKey }) => !keep.has(String(queryKey[3])),
    });
  }, [queryClient, instanceId, shownRead, listed]);

  const volumeOf = volumeQuery(current?.document);
  const volumeDoc =
    volumeOf && current?.window
      ? volumeDocument(
          typeof volumeOf.filter === 'string' ? volumeOf.filter : undefined,
          current.window,
          declaresTemplate(current.document.derived) ? current.document.derived : undefined
        )
      : null;
  // The run's volume starts once no refusal holds the page (a hold can begin while the run
  // reads), and a refused one reads again only from its Try again.
  const volumeHeld = draft.retryIn > 0;
  const volumeRead = useQuery({
    queryKey: ['explore-volume', instanceId, current?.id, volumeDoc],
    queryFn: volumeDoc
      ? ({ signal }) => runExploreDocument(volumeDoc, signal, readWorkspace, false)
      : skipToken,
    ...oneShot,
    enabled: (query) => !volumeHeld && query.state.status !== 'error',
  });
  const volumeSeries =
    volumeRead.data?.result.kind === 'time_series' ? volumeRead.data.result.points : null;
  const volume = volumeSeries ? volumePoints(volumeSeries) : null;
  const volumeTotal = (volume ?? []).reduce((sum, point) => sum + (point.value ?? 0), 0);

  const selectedAt = selected ? logTime(selected.row) : null;
  const logKey = selected ? detailKey(selected.row) : null;
  const shownReads = detailReads.read === shownRead ? detailReads.logs : {};
  const reads = (logKey && shownReads[logKey]) || noReads;
  function updateReads(next: Partial<LogReads>) {
    if (!logKey) {
      return;
    }
    const keep = new Set(listed.split('\n'));
    setDetailReads((prior) => {
      const logs = prior.read === shownRead ? prior.logs : {};
      return {
        read: shownRead,
        logs: { ...keepListed(logs, keep), [logKey]: { ...(logs[logKey] ?? noReads), ...next } },
      };
    });
  }
  const full = useQuery({
    queryKey: ['explore-row', instanceId, shownRead, logKey],
    queryFn:
      selected && selectedAt && !reads.fullRefused
        ? ({ signal }) =>
            runExploreDocument(
              rowDocument(selected.row.id, selectedAt),
              signal,
              readWorkspace,
              false
            )
        : skipToken,
    ...oneShot,
  });
  if (full.error && full.errorUpdatedAt > reads.fullSeen) {
    updateReads({
      fullRefused: { failure: describeExploreFailure(full.error), failedAt: full.errorUpdatedAt },
      fullSeen: full.errorUpdatedAt,
    });
  }
  const fullFields =
    full.data?.result.kind === 'raw' ? (full.data.result.rows[0]?.fields ?? null) : null;
  const traceId = selected
    ? readValue(selected.row.fields.trace_id).text || readValue(fullFields?.TraceId).text
    : '';
  const spanId = selected
    ? readValue(selected.row.fields.span_id).text || readValue(fullFields?.SpanId).text
    : '';
  const trace = useExploreTraceDetail({
    queryKey: ['explore-trace', instanceId, shownRead, logKey],
    open: selected?.tab === 'trace',
    traceId,
    at: selectedAt,
    reads,
    record: (next) => updateReads(next),
    readWorkspace,
  });

  /** A selected span's attributes, events and logs, in the open log's trace, over its read's window. */
  const traceWindow = reads.trace?.range;
  const spanDetail =
    traceId && isExploreRange(traceWindow)
      ? (span: LaidOutSpan) => (
          <ExploreSpanDetail
            scope={[instanceId, shownRead, logKey]}
            traceId={traceId}
            span={span}
            window={traceWindow}
            readWorkspace={readWorkspace}
            onShowSpanLogs={(next) => {
              draft.place('logs', next);
              setSelection(null);
              toast.success('Prepared a draft for the logs in this span. Run it to read them.');
            }}
          />
        )
      : undefined;

  /** A new Logs draft over the shown range with `filter`, placed on this tab for the reader to run. */
  function placeLogs(filter: string) {
    const starter = starterLogs(builder?.range ?? undefined);
    draft.place('logs', { ...starter, queries: [{ ...starter.queries[0], filter }] });
    setSelection(null);
  }

  const panel = selected ? (
    <LogPanel
      row={{
        ...selected.row,
        fields: { ...selected.row.fields, trace_id: traceId, span_id: spanId },
      }}
      tab={selected.tab}
      onTab={(tab) => setSelection({ ...selected, tab })}
      full={
        selectedAt
          ? {
              loading: full.isFetching && !full.data,
              failure: reads.fullRefused?.failure ?? null,
              failedAt: reads.fullRefused?.failedAt ?? 0,
              data: fullFields,
            }
          : { loading: false, failure: null, failedAt: 0, data: selected.row.fields }
      }
      trace={{
        loading: trace.isFetching && !trace.data,
        failure: reads.traceRefused?.failure ?? null,
        failedAt: reads.traceRefused?.failedAt ?? 0,
        data: trace.data ?? null,
      }}
      traceUnavailable={
        reads.trace === null
          ? "This log is at least an hour after now, so its trace window hasn't started yet. Explore didn't read it."
          : undefined
      }
      onRetry={(which) =>
        updateReads(which === 'log' ? { fullRefused: undefined } : { traceRefused: undefined })
      }
      onShowTraceLogs={(id) => placeLogs(traceLogsFilter(id))}
      onOpenNearby={(filter, first, last) => {
        draft.pick(nearbyLogsDocument(filter, first, last));
        setSelection(null);
      }}
      onClose={() => setSelection(null)}
      scopeKey={[instanceId, shownRead, logKey]}
      readWorkspace={readWorkspace}
      selectedDetail={spanDetail}
      holdIn={draft.retryIn}
    />
  ) : null;

  const pagesBefore = current
    ? current.pages
        .slice(0, current.shown)
        .reduce((sum, page) => sum + (page.result.kind === 'raw' ? page.result.rows.length : 0), 0)
    : 0;
  const pager =
    draft.paging.page && (draft.paging.canNext || draft.paging.page > 1) ? (
      <Pager
        from={pagesBefore + 1}
        to={pagesBefore + pageRows.length}
        hasPrevious={draft.paging.canPrevious}
        hasNext={draft.paging.canNext}
        loading={draft.paging.loadingNext}
        onPrevious={draft.paging.previous}
        onNext={draft.paging.next}
      />
    ) : null;
  const zoomable =
    builder !== null &&
    canZoomLogsDraft(builder) &&
    !draft.fetching &&
    draft.retryIn === 0 &&
    volumeRead.isSuccess;
  const returned =
    Array.isArray(current?.document.queries) && current.document.queries.length === 1
      ? (current.document.queries as unknown[])[0]
      : undefined;
  const select = isExploreRecord(returned) ? returned.select : null;
  const projection =
    Array.isArray(select) &&
    select.length &&
    select.every((field: unknown) => typeof field === 'string' && field !== '*')
      ? (select as string[])
      : null;

  // Patterns group a Logs list's logs; choosing them for a count over time lists the logs again.
  const patternsShown = view === 'patterns' && facetedRun(current?.document) !== null;
  function chooseView(next: LogView) {
    setView(next);
    if (next === 'patterns' && builder && builder.result !== 'raw') {
      draft.pick(changeResult(builder, 'raw'));
    }
  }

  return (
    <>
      <QueryField
        draft={draft}
        lead={builder ? <LogViewSwitch value={view} onChange={chooseView} /> : null}
      >
        <FilterField draft={draft} signal="logs" />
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
      {volumeDoc ? (
        <div role="group" aria-label="Log volume" className="flex flex-col gap-2">
          <div className="text-ink-mid flex flex-wrap items-baseline gap-x-3.5 gap-y-1 text-[12px] tabular-nums">
            {volume ? (
              <span>
                {(volumeTotal + live.rows.length).toLocaleString('en-US')}{' '}
                {volumeTotal + live.rows.length === 1 ? 'log' : 'logs'}, per{' '}
                {String(volumeDoc.step)}
              </span>
            ) : (
              <span role="status">
                {volumeRead.isLoading ? 'Reading the log volume…' : ''}
                {volumeRead.isPending && !volumeRead.isFetching && volumeHeld
                  ? `Reading the log volume in ${draft.retryIn} s`
                  : ''}
              </span>
            )}
            <LiveSwitch live={live} />
            {/* The chart menu (a lane's chart actions) mounts here, at the end of the count line. */}
          </div>
          {live.paused ? (
            <p className="text-ink-mid m-0 text-[12px]">
              {[...new Set(live.paused.failure.messages)].join(' ')}
            </p>
          ) : null}
          {live.incomplete ? (
            <p role="status" className="text-ink-mid m-0 text-[12px]">
              Some new logs aren’t shown: Live keeps the newest {LIVE_KEEP}. Run query to read them
              all.
            </p>
          ) : null}
          {volumeRead.error ? (
            <RefusalNotice
              key={volumeRead.errorUpdatedAt}
              subject="Log volume couldn't load."
              failure={describeExploreFailure(volumeRead.error)}
              failedAt={volumeRead.errorUpdatedAt}
              onRetry={() => void volumeRead.refetch()}
              holdIn={draft.retryIn}
            />
          ) : null}
          {volume && current?.window ? (
            <RangeChart
              key={current.id}
              label="Log volume"
              kind="bar"
              height={96}
              window={{
                from: Date.parse(current.window.start),
                to: Date.parse(current.window.end),
              }}
              series={[{ name: 'Logs', points: volume }]}
              onSelect={
                zoomable && builder
                  ? (window) =>
                      draft.pick({
                        ...builder,
                        range: {
                          start: new Date(window.from).toISOString(),
                          end: new Date(window.to).toISOString(),
                        },
                      })
                  : undefined
              }
            />
          ) : null}
        </div>
      ) : null}
      {time ? <TimeBar time={time} /> : null}
      <SidePanelLayout panel={panel}>
        <LogFacetsLayout draft={draft}>
          <div aria-label="Query results" role="region" className="flex min-w-0 flex-col gap-2">
            {draft.fetching ? (
              <p className="text-ink-mid m-0 text-[12px]" role="status">
                {draft.paging.loadingNext
                  ? `Loading page ${draft.paging.page + 1}…`
                  : 'Running query…'}
              </p>
            ) : null}
            {patternsShown ? (
              <PatternsTable
                draft={draft}
                total={volume ? volumeTotal : null}
                onPicked={() => setView('logs')}
              />
            ) : null}
            {current && rows && listView && !patternsShown ? (
              <div className="border-edge overflow-hidden rounded-[8px] border">
                <KeptPatternLine draft={draft} />
                {live.waiting > 0 ? (
                  <div className="border-hair flex justify-center border-b px-4 py-1.5">
                    <button
                      type="button"
                      onClick={live.showWaiting}
                      className={cn(
                        'border-edge bg-sheet text-ink inline-flex h-6 cursor-pointer items-center rounded-full border px-2.5 text-[12px] font-medium tabular-nums',
                        focusRing
                      )}
                    >
                      {live.waiting} {live.waiting === 1 ? 'new log' : 'new logs'}
                    </button>
                  </div>
                ) : null}
                <LogList
                  key={shownRead}
                  rows={listRows}
                  selectedId={selected?.row.id ?? null}
                  onSelect={(row) =>
                    setSelection(
                      selected?.row.id === row.id ? null : { read: shownRead, row, tab: 'log' }
                    )
                  }
                />
                {pager}
              </div>
            ) : null}
            {current && rows && !listView && !patternsShown ? (
              <>
                <RawRowsView key={shownRead} rows={rows} projection={projection} isLogs />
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
        </LogFacetsLayout>
      </SidePanelLayout>
    </>
  );
}
