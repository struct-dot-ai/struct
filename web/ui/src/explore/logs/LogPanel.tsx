import { useState, type ReactNode } from 'react';
import { skipToken, useQuery } from '@tanstack/react-query';
import { LogFields, TraceSection, type DetailRead } from '../components/LogDetailPanel';
import { oneShot, type Refusal } from '../components/useExploreTraceDetail';
import { focusRing, outlinedButton } from '../../redesign/classes';
import { MoreMenu, MoreMenuItem } from '../../redesign/MoreMenu';
import { PageTabs } from '../../redesign/PageTabs';
import { SidePanel } from '../../redesign/SidePanel';
import type { LaidOutSpan } from '../../traces/trace-layout';
import type { ExploreRead } from '../source';
import type { ExploreTrace, RawRow } from '../../telemetry/explore-results';
import { readValue, runExploreDocument } from '../../telemetry/explore-results';
import { describeExploreFailure } from '../../telemetry/explore-results';
import { cn } from '../../cn';
import { RefusalNotice } from '../RefusalNotice';
import { clockTime, levelOf } from './log-rows';
import {
  logTime,
  NEAR_SCOPES,
  NEARBY_MOST,
  nearbyDocuments,
  nearbyFilter,
  nearbyLimit,
  type NearScope,
} from './logs-documents';

export type LogTab = 'log' | 'trace' | 'nearby';

/** The value a log shares with its neighbours in a scope, from the row or its full read. */
function scopeValue(scope: NearScope, row: RawRow, full: Record<string, unknown> | null) {
  if (scope === 'service') {
    return readValue(row.fields['service.name']).text || readValue(full?.ServiceName).text;
  }
  if (scope === 'trace') {
    return readValue(row.fields.trace_id).text || readValue(full?.TraceId).text;
  }
  const resource = full?.ResourceAttributes;
  return resource && typeof resource === 'object'
    ? readValue((resource as Record<string, unknown>)['k8s.pod.name']).text
    : '';
}

/**
 * Earlier and Later keep the shown logs while they read more; any other change (another log, or
 * another scope) shows only what its own reads return.
 */
function sameScope(shown: readonly unknown[] | undefined, next: readonly unknown[]): boolean {
  return (
    Boolean(shown) && JSON.stringify(shown?.slice(0, -1)) === JSON.stringify(next.slice(0, -1))
  );
}

/** Of the sides' refusals, the one whose delay ends last. */
function longest(refusals: Refusal[]): Refusal | null {
  return refusals.reduce<Refusal | null>(
    (most, next) =>
      !most ||
      next.failedAt + next.failure.retryIn * 1000 > most.failedAt + most.failure.retryIn * 1000
        ? next
        : most,
    null
  );
}

/**
 * Whether a side can show more logs, and if not, why: it answered with fewer than it asked for
 * (none left in its hour), or it reached `NEARBY_MOST`. A side that hasn't answered may have more.
 */
function sideRoom(
  answer: Awaited<ReturnType<typeof runExploreDocument>> | undefined,
  limit: number
): 'more' | 'none' | 'most' {
  if (answer?.result.kind !== 'raw') {
    return 'more';
  }
  if (!answer.result.truncated) {
    return 'none';
  }
  return limit < NEARBY_MOST ? 'more' : 'most';
}

/** Nearby: the logs just before and after this one that share its pod, service or trace. */
function Nearby({
  row,
  full,
  scopeKey,
  readWorkspace,
  onOpen,
  holdIn,
}: {
  row: RawRow;
  full: Record<string, unknown> | null;
  scopeKey: readonly unknown[];
  /** The page's read: a refused side holds every read on the page, and none starts while held. */
  readWorkspace: ExploreRead;
  onOpen: (filter: string, first: string, last: string) => void;
  /** Seconds every read waits for a refusal's delay: Earlier, Later, the scope and Try again too. */
  holdIn: number;
}) {
  const scopes = NEAR_SCOPES.filter(({ scope }) => scopeValue(scope, row, full));
  const [picked, setPicked] = useState<NearScope | null>(null);
  const [more, setMore] = useState({ before: 0, after: 0 });
  const scope = scopes.find((entry) => entry.scope === picked) ?? scopes[0];
  const at = logTime(row);
  const value = scope ? scopeValue(scope.scope, row, full) : '';
  const filter = scope ? nearbyFilter(scope.scope, value) : '';
  const limits = { before: nearbyLimit(more.before), after: nearbyLimit(more.after) };
  const documents =
    scope && at ? nearbyDocuments(filter, row.id, at, limits.before, limits.after) : null;
  const beforeKey = ['explore-nearby', ...scopeKey, filter, 'before', documents?.before.queries];
  const afterKey = ['explore-nearby', ...scopeKey, filter, 'after', documents?.after.queries];
  const before = useQuery({
    queryKey: beforeKey,
    queryFn: documents
      ? ({ signal }) => runExploreDocument(documents.before, signal, readWorkspace, false)
      : skipToken,
    placeholderData: (previous, query) =>
      sameScope(query?.queryKey, beforeKey) ? previous : undefined,
    ...oneShot,
  });
  const after = useQuery({
    queryKey: afterKey,
    queryFn: documents
      ? ({ signal }) => runExploreDocument(documents.after, signal, readWorkspace, false)
      : skipToken,
    placeholderData: (previous, query) =>
      sameScope(query?.queryKey, afterKey) ? previous : undefined,
    ...oneShot,
  });
  if (!scope || !at) {
    return (
      <p className="text-ink-mid m-0 text-[12px]">
        This log has no pod, service or trace to look around.
      </p>
    );
  }
  const rowsOf = (read: typeof before) =>
    read.data?.result.kind === 'raw' ? read.data.result.rows : [];
  const earlier = [...rowsOf(before)].reverse();
  const later = rowsOf(after);
  const shown = [...earlier, row, ...later];
  const failed = longest(
    [before, after].flatMap((read) =>
      read.error
        ? [{ failure: describeExploreFailure(read.error), failedAt: read.errorUpdatedAt }]
        : []
    )
  );
  const loading = before.isFetching || after.isFetching;
  // What shows is this scope's own answer, not the last scope's kept while it reads.
  const settled = !loading && !before.isPlaceholderData && !after.isPlaceholderData;
  /** Earlier or Later, or why that side has no more to show. */
  const grow = (side: 'before' | 'after') => {
    const read = side === 'before' ? before : after;
    const room = sideRoom(read.isPlaceholderData ? undefined : read.data, limits[side]);
    const word = side === 'before' ? 'earlier' : 'later';
    return (
      <div className="flex flex-wrap items-center gap-2">
        <button
          type="button"
          className={outlinedButton}
          disabled={loading || holdIn > 0 || room !== 'more'}
          onClick={() => setMore((prior) => ({ ...prior, [side]: prior[side] + 1 }))}
        >
          {side === 'before' ? 'Earlier' : 'Later'}
        </button>
        {room === 'none' ? (
          <span className="text-ink-mid text-[11px]">
            No {word} logs within the hour {side === 'before' ? 'before' : 'after'}.
          </span>
        ) : null}
        {room === 'most' ? (
          <span className="text-ink-mid text-[11px]">
            Nearby shows at most {NEARBY_MOST.toLocaleString('en-US')} {word} logs.
          </span>
        ) : null}
      </div>
    );
  };
  const line = (entry: RawRow, current: boolean) => {
    const level = levelOf(entry);
    return (
      <div
        key={current ? 'current' : entry.id}
        aria-current={current || undefined}
        className={cn(
          'grid grid-cols-[84px_44px_minmax(0,1fr)] gap-2 rounded-[4px] px-1.5 py-1 font-mono text-[11px] leading-[1.45]',
          current && 'bg-fill-selected'
        )}
      >
        <span className="text-ink-mid">{clockTime(entry)}</span>
        <span className={level.error ? 'text-status' : 'text-ink'}>{level.word}</span>
        <span className="text-ink truncate">{readValue(entry.fields.body).text}</span>
      </div>
    );
  };
  return (
    <div className="flex flex-col gap-2">
      <div className="flex items-center gap-2 text-[12px]">
        <MoreMenu
          label={`From ${scope.label}`}
          align="start"
          className="w-auto px-2.5 text-[11px]"
          contentClassName="min-w-[160px]"
          disabled={holdIn > 0}
        >
          {scopes.map((entry) => (
            <MoreMenuItem
              key={entry.scope}
              onSelect={() => {
                setPicked(entry.scope);
                setMore({ before: 0, after: 0 });
              }}
            >
              From {entry.label}
            </MoreMenuItem>
          ))}
        </MoreMenu>
        <span className="text-ink-mid truncate font-mono text-[11px]">
          From {scope.label} · {value}
        </span>
      </div>
      {failed ? (
        <RefusalNotice
          key={String(before.errorUpdatedAt + after.errorUpdatedAt)}
          subject="Nearby logs couldn't load."
          failure={failed.failure}
          failedAt={failed.failedAt}
          holdIn={holdIn}
          onRetry={() => {
            // Only the sides that failed read again; a side that answered keeps its logs.
            if (before.error) {
              void before.refetch();
            }
            if (after.error) {
              void after.refetch();
            }
          }}
        />
      ) : null}
      {grow('before')}
      <div
        role="list"
        aria-label="Nearby logs"
        aria-busy={loading || undefined}
        className="flex flex-col"
      >
        {shown.map((entry) => line(entry, entry === row))}
      </div>
      {grow('after')}
      <div className="flex items-center justify-between gap-2 pt-1 text-[12px]">
        <span className="text-ink-mid">
          {shown.length} {shown.length === 1 ? 'log' : 'logs'}
        </span>
        <button
          type="button"
          className={outlinedButton}
          disabled={!settled || holdIn > 0}
          onClick={() => {
            const first = logTime(shown[0]);
            const last = logTime(shown[shown.length - 1]);
            if (first && last) {
              onOpen(filter, first, last);
            }
          }}
        >
          Open these in Logs
        </button>
      </div>
    </div>
  );
}

/**
 * One log beside the list: Log (its message and every stored field), Trace (its trace
 * as a waterfall or flame graph) and Nearby (its neighbours by pod, service or trace).
 */
export function LogPanel({
  row,
  tab,
  onTab,
  full,
  trace,
  traceUnavailable,
  onRetry,
  onShowTraceLogs,
  onOpenNearby,
  onClose,
  scopeKey,
  readWorkspace,
  selectedDetail,
  holdIn,
}: {
  row: RawRow;
  tab: LogTab;
  onTab: (tab: LogTab) => void;
  full: DetailRead<Record<string, unknown>>;
  trace: DetailRead<ExploreTrace>;
  traceUnavailable?: string;
  onRetry: (which: 'log' | 'trace') => void;
  onShowTraceLogs: (traceId: string) => void;
  onOpenNearby: (filter: string, first: string, last: string) => void;
  onClose: () => void;
  scopeKey: readonly unknown[];
  readWorkspace: ExploreRead;
  /** A selected span's attributes, events and logs under the trace. */
  selectedDetail?: (span: LaidOutSpan) => ReactNode;
  /** Seconds before any read may start (`ExploreDraft.retryIn`): Nearby's controls wait. */
  holdIn: number;
}) {
  const traceId = readValue(row.fields.trace_id).text;
  const spanId = readValue(row.fields.span_id).text;
  const level = levelOf(row);
  const tabs = [
    { id: 'log' as const, label: 'Log' },
    ...(traceId ? [{ id: 'trace' as const, label: 'Trace' }] : []),
    { id: 'nearby' as const, label: 'Nearby' },
  ];
  return (
    <SidePanel
      title={<PageTabs tabs={tabs} value={tab} onChange={onTab} label="Log detail" />}
      label="Log detail"
      onClose={onClose}
    >
      {tab === 'log' ? (
        <div className="flex flex-col gap-3">
          <p className="text-ink-mid m-0 font-mono text-[11px]">
            {clockTime(row)} UTC ·{' '}
            <span className={level.error ? 'text-status' : 'text-ink'}>{level.word}</span>
          </p>
          <LogFields row={row} full={full} onRetry={() => onRetry('log')} />
          {traceId ? (
            <div className="flex flex-wrap gap-2">
              <button type="button" className={outlinedButton} onClick={() => onTab('trace')}>
                Open trace
              </button>
              <button
                type="button"
                className={outlinedButton}
                onClick={() => onShowTraceLogs(traceId)}
              >
                Logs in this trace
              </button>
            </div>
          ) : null}
        </div>
      ) : null}
      {tab === 'trace' ? (
        <div className="flex flex-col gap-2">
          <p className={cn('text-ink-mid m-0 truncate font-mono text-[11px]', focusRing)}>
            {traceId}
          </p>
          <TraceSection
            trace={trace}
            spanId={spanId || undefined}
            unavailable={traceUnavailable}
            onRetry={() => onRetry('trace')}
            selectedDetail={selectedDetail}
          />
        </div>
      ) : null}
      {tab === 'nearby' ? (
        <Nearby
          row={row}
          full={full.data}
          scopeKey={scopeKey}
          readWorkspace={readWorkspace}
          onOpen={onOpenNearby}
          holdIn={holdIn}
        />
      ) : null}
    </SidePanel>
  );
}
