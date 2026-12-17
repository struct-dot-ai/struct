import { useQuery } from '@tanstack/react-query';
import {
  TraceSection,
  type DetailRead,
  type TraceSectionChoices,
} from '../components/LogDetailPanel';
import { kept as keptRead } from '../components/useExploreTraceDetail';
import { focusRing, outlinedButton, quietIconButton } from '../../redesign/classes';
import { SidePanel } from '../../redesign/SidePanel';
import { Drawer, DrawerClose, DrawerContent, DrawerTitle } from '../../redesign/drawer';
import type { KeptChoices } from '../../traces/TraceView';
import type { ExploreRead } from '../source';
import {
  isExploreRange,
  traceMatchesDocument,
  type BuilderDocument,
  type ExploreDocument,
  type ExploreWindow,
} from '../../telemetry/explore-document';
import {
  describeExploreFailure,
  readValue,
  runExploreDocument,
  type ExploreTrace,
  type RawRow,
  type TraceSummary,
} from '../../telemetry/explore-results';
import { cn } from '../../cn';
import { RefusalNotice } from '../RefusalNotice';
import { spanDetailOf } from './span-detail';
import { durationText, isErrorStatus, MATCHES_SHOWN, rowText, startText } from './traces-documents';

/** The query-cache prefix of an opened trace's matching spans; a new page or run removes them. */
export const TRACE_MATCHES_QUERY = 'explore-trace-matches';

/**
 * A trace opened beside the list: from a Traces-mode row (`kind: 'trace'`, with its summary) or
 * from a span row (`kind: 'span'`, its span marked). `read` is the shown page it was opened on.
 */
export type OpenedTrace = {
  read: string;
  key: string;
  kind: 'span' | 'trace';
  traceId: string;
  spanId: string;
  /** The start the trace read centres on: the span's or the trace's, or a matching span's. */
  at: string;
  /** The listed row it was opened from. */
  rowKey: string;
  summary?: TraceSummary;
  spanName?: string;
};

/** A matching span: its id and start. */
export type MatchingSpan = { spanId: string; at: string };

/**
 * What the reader chose in an opened trace: the matching span picked, the graph, the critical
 * path, **Show all**, the selected span and its details' tab. The tab keeps them for the open
 * trace, so that the panel drawn again (moving between a column and a sheet as the results resize,
 * or its tab showing again) keeps them too.
 */
export type TraceChoices = TraceSectionChoices & { picked?: MatchingSpan; tab?: string };

/** A fixed read window's ends, when `at` falls outside it. */
function windowMissing(at: string, window: unknown): { start: string; end: string } | null {
  if (!isExploreRange(window) || !('start' in window)) {
    return null;
  }
  const time = Date.parse(at);
  return Number.isFinite(time) && (time < Date.parse(window.start) || time > Date.parse(window.end))
    ? window
    : null;
}

/**
 * The spans of the opened trace that match the run's filter, read once while the run stands. Under
 * the page's hold the read waits; through the page's one read its own refusal holds the
 * page.
 */
function MatchingSpans({
  queryKey,
  document,
  readWorkspace,
  picked,
  onPick,
  holdIn,
}: {
  queryKey: readonly unknown[];
  document: ExploreDocument;
  readWorkspace: ExploreRead;
  picked: string | undefined;
  onPick: (span: MatchingSpan) => void;
  holdIn: number;
}) {
  const read = useQuery({
    queryKey,
    queryFn: ({ signal }) =>
      runExploreDocument(document, signal, readWorkspace, false, 'expansion'),
    ...keptRead,
    enabled: (query) => holdIn === 0 && query.state.status !== 'error',
  });
  if (read.error) {
    return (
      <RefusalNotice
        key={read.errorUpdatedAt}
        subject="This trace's matching spans couldn't load."
        failure={describeExploreFailure(read.error)}
        failedAt={read.errorUpdatedAt}
        onRetry={() => void read.refetch()}
        holdIn={holdIn}
      />
    );
  }
  if (read.data?.result.kind !== 'raw') {
    let status = 'Reading the matching spans…';
    if (read.data?.result.kind === 'unsupported') {
      status = read.data.result.message;
    } else if (holdIn > 0 && !read.isFetching) {
      status = `Reading the matching spans in ${holdIn} s…`;
    }
    return (
      <p role="status" className="text-ink-mid m-0 text-[12px]">
        {status}
      </p>
    );
  }
  const { rows, truncated } = read.data.result;
  const shown = rows.slice(0, MATCHES_SHOWN);
  const more = rows.length - shown.length;
  return (
    <section aria-label="Matching spans" className="flex flex-col gap-1">
      <p className="text-ink-mid m-0 text-[12px]">
        {rows.length.toLocaleString('en-US')}
        {truncated ? '+' : ''} {rows.length === 1 && !truncated ? 'span matches' : 'spans match'}
      </p>
      <ul className="m-0 flex list-none flex-col p-0">
        {shown.map((row: RawRow) => {
          const spanId = rowText(row, 'span_id', 'SpanId');
          const name = rowText(row, 'span.name', 'SpanName');
          const service = rowText(row, 'service.name', 'ServiceName');
          const status = rowText(row, 'status', 'StatusCode');
          const duration = Number(readValue(row.fields.duration).text);
          const took = Number.isFinite(duration) ? durationText(duration) : '';
          return (
            <li key={row.id}>
              <button
                type="button"
                disabled={!spanId}
                aria-pressed={spanId !== '' && spanId === picked}
                aria-label={[name, service, took, status].filter(Boolean).join(', ')}
                onClick={() => onPick({ spanId, at: rowText(row, 'timestamp', 'Timestamp') })}
                className={cn(
                  'hover:bg-fill-hover grid w-full min-w-0 cursor-pointer grid-cols-[minmax(0,1fr)_auto_auto] items-baseline gap-x-3 rounded-[4px] border-0 bg-transparent px-1.5 py-1 text-left text-[12px] disabled:cursor-default',
                  spanId !== '' && spanId === picked && 'bg-fill-selected hover:bg-fill-selected',
                  focusRing
                )}
              >
                <span className="min-w-0 truncate">
                  <span className="text-ink">{name}</span>{' '}
                  <span className="text-ink-mid">{service}</span>
                </span>
                <span className="text-ink-mid tabular-nums">{took}</span>
                <span
                  className={isErrorStatus(status) ? 'text-status font-semibold' : 'text-ink-mid'}
                >
                  {status}
                </span>
              </button>
            </li>
          );
        })}
      </ul>
      {more > 0 ? (
        <p className="text-ink-mid m-0 px-1.5 text-[12px]">
          and {more.toLocaleString('en-US')}
          {truncated ? '+' : ''} more
        </p>
      ) : null}
    </section>
  );
}

type TracePanelProps = {
  opened: OpenedTrace;
  /** The trace read, which the tab owns so that its refusal outlives closing the panel. */
  trace: DetailRead<ExploreTrace>;
  /** The window the trace was read over, which a selected span's logs read too. */
  traceWindow: unknown;
  unavailable?: string;
  onRetry: () => void;
  /** The run's filter and window when its matching spans are worth reading (Traces mode). */
  matches: { filter: string; window: ExploreWindow; derived: unknown } | null;
  instanceId: string;
  readWorkspace: ExploreRead;
  onShowSpanLogs: (next: BuilderDocument) => void;
  /** Reads the trace again over the hour either side of a matching span the first read missed. */
  onReadAround: (span: MatchingSpan) => void;
  onClose: () => void;
  /** Seconds left on the page's hold: no read here starts before it has passed. */
  holdIn: number;
  /** What the reader chose in this trace, which the tab keeps. */
  kept: KeptChoices<TraceChoices>;
  /** The listed row's button that opened the trace, found when its sheet closes. */
  opener: () => HTMLElement | null;
};

/** The panel's contents for one opened trace, drawn from the choices the tab keeps for it. */
function TraceBody({
  opened,
  trace,
  traceWindow,
  unavailable,
  onRetry,
  matches,
  instanceId,
  readWorkspace,
  onShowSpanLogs,
  onReadAround,
  holdIn,
  kept,
}: Omit<TracePanelProps, 'onClose' | 'opener'>) {
  const { choices, onChoose } = kept;
  const { picked } = choices;
  const highlight = picked?.spanId ?? (opened.spanId || undefined);
  // A matching span the trace read didn't return can't be marked in it: say so, and when it
  // started outside the read window, offer one read of the hour either side of it instead.
  const missing =
    picked && trace.data && !trace.data.spans.some(({ id }) => id === picked.spanId)
      ? picked
      : undefined;
  const outside = missing ? windowMissing(missing.at, traceWindow) : null;
  return (
    <div className="flex flex-col gap-3">
      <div className="flex flex-col gap-0.5">
        <p className="text-ink-mid m-0 truncate font-mono text-[11px]" title={opened.traceId}>
          {opened.traceId}
        </p>
        <p className="text-ink-mid m-0 text-[11px] tabular-nums">
          {startText(opened.summary?.start ?? opened.at)}
          {opened.summary
            ? ` · ${opened.summary.rootService}${opened.summary.hasRoot ? '' : ' · root not in range'}`
            : ''}
        </p>
      </div>
      {matches ? (
        <MatchingSpans
          queryKey={[TRACE_MATCHES_QUERY, instanceId, opened.read, opened.traceId]}
          document={traceMatchesDocument(
            opened.traceId,
            matches.filter,
            matches.window,
            matches.derived
          )}
          readWorkspace={readWorkspace}
          picked={highlight}
          // Picking a matching span marks it in the trace and drops a selected span, as a new mark
          // always has.
          onPick={(span) => onChoose({ picked: span, selected: undefined })}
          holdIn={holdIn}
        />
      ) : null}
      {missing ? (
        <div role="status" className="flex flex-col items-start gap-2">
          <p className="text-ink-mid m-0 text-[12px]">
            {outside
              ? `This span started at ${startText(missing.at)}, outside the window this trace was read over (${startText(outside.start)} to ${startText(outside.end)}), so it isn't drawn.`
              : "This span isn't among the spans read for this trace, so it isn't drawn."}
          </p>
          {outside ? (
            <button type="button" className={outlinedButton} onClick={() => onReadAround(missing)}>
              Read the trace around this span
            </button>
          ) : null}
        </div>
      ) : null}
      <TraceSection
        subject={opened.kind}
        spanId={highlight}
        trace={trace}
        unavailable={unavailable}
        onRetry={onRetry}
        kept={kept}
        selectedDetail={spanDetailOf({
          scope: [instanceId, opened.read, opened.key],
          traceId: opened.traceId,
          traceWindow,
          readWorkspace,
          holdIn,
          tab: choices.tab ?? 'attributes',
          onTab: (tab) => onChoose({ tab }),
          onShowSpanLogs,
        })}
      />
    </div>
  );
}

function CloseMark() {
  return (
    <svg viewBox="0 0 12 12" aria-hidden="true" className="block size-2.5">
      <path
        d="M2.5 2.5 L9.5 9.5 M9.5 2.5 L2.5 9.5"
        fill="none"
        stroke="currentColor"
        strokeWidth="1.4"
        strokeLinecap="round"
      />
    </svg>
  );
}

/**
 * One trace for the Traces tab's list: its id and start, the spans that match the
 * run's filter (Traces mode), then the trace as a waterfall or flame graph with the critical path
 * in the legend; a selected span shows its attributes, events and logs. The tab reads the trace
 * while it is open (an hour either side of its start, capped at now); closing it stops that read.
 * Where the tab's results have room for the list and the panel side by side, it sits beside the
 * list and takes half the width, up to 560 px, leaving the list 400 px; otherwise (`over`) it opens
 * over the page from the right, a modal sheet whose page underneath takes no focus, and closing it
 * gives focus back to the row that opened it. The tab draws it only while the tab is shown, and
 * keeps what the reader chose in it (`kept`), so that drawing it again in either place keeps that.
 */
export function TracePanel({
  over,
  onClose,
  opener,
  ...props
}: TracePanelProps & { over: boolean }) {
  const { opened } = props;
  const title = opened.summary?.rootName || opened.spanName || 'Trace';
  const body = <TraceBody key={opened.key} {...props} />;
  if (over) {
    return (
      <Drawer
        open
        direction="right"
        handleOnly
        autoFocus
        onOpenChange={(open) => {
          if (!open) {
            onClose();
          }
        }}
      >
        <DrawerContent
          aria-label="Trace"
          aria-labelledby={undefined}
          aria-describedby={undefined}
          className="bg-sheet border-edge data-[vaul-drawer-direction=right]:w-full data-[vaul-drawer-direction=right]:sm:max-w-[560px]"
          // The drawer has no trigger of its own: focus goes back to the trace's row, unless the row
          // is gone or its tab is hidden (the sheet closed because another tab opened).
          onCloseAutoFocus={(event) => {
            event.preventDefault();
            const row = opener();
            if (row?.isConnected && !row.closest('[hidden]')) {
              row.focus();
            }
          }}
        >
          <div className="flex items-center justify-between gap-3 px-5 pt-3.5">
            <DrawerTitle className="text-ink m-0 min-w-0 truncate text-[13px] font-semibold leading-[1.35]">
              {title}
            </DrawerTitle>
            <DrawerClose
              aria-label="Close"
              title="Close"
              className={cn(quietIconButton, 'text-ink-muted hover:text-ink')}
            >
              <CloseMark />
            </DrawerClose>
          </div>
          <div className="mt-3.5 min-h-0 flex-1 overflow-y-auto px-5 pb-8">{body}</div>
        </DrawerContent>
      </Drawer>
    );
  }
  return (
    <SidePanel
      title={title}
      label="Trace"
      onClose={onClose}
      // A waterfall needs room: half the width beside the list, up to 560 px, but never the list's
      // last 400 px and the 24 px gap (the tab opens the panel beside the list from 804 px).
      className="md:max-w-[min(560px,calc(100%_-_424px))] md:flex-[1_1_0%]"
    >
      {body}
    </SidePanel>
  );
}
