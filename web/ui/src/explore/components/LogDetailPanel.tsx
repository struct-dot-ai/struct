import { type ReactNode, useMemo, useState } from 'react';
import { Skeleton } from '../../redesign/skeleton';
import {
  formatMicros,
  traceLayout,
  type LaidOutSpan,
  type TraceTruncation,
} from '../../traces/trace-layout';
import { TraceView, type KeptChoices, type TraceViewChoices } from '../../traces/TraceView';
import {
  fullRowEntries,
  readValue,
  type ExploreFailure,
  type ExploreTrace,
  type RawRow,
  type TraceSpan,
} from '../../telemetry/explore-results';
import { cn } from '../../cn';
import { CutNote } from './CutNote';
import { ExploreFailureNotice } from './ExploreFailureNotice';

/** The state of a read the parent owns; the panel only shows it. */
export type DetailRead<T> = {
  loading: boolean;
  failure: ExploreFailure | null;
  /** When the failure came; a new failure restarts its countdown. */
  failedAt: number;
  data: T | null;
  /** Explore's page-wide hold: seconds until this due read starts. */
  waitIn?: number;
  /** Seconds left on that hold; Try Again waits for them too. */
  holdIn?: number;
};

/** Stored column names first in this order, the rest after them by name. */
const FIRST = ['Timestamp', 'SeverityText', 'SeverityNumber', 'ServiceName', 'TraceId', 'SpanId'];

function sortedEntries(fields: Record<string, unknown>): Array<[string, unknown]> {
  const rank = (key: string) => {
    const at = FIRST.indexOf(key);
    return at === -1 ? FIRST.length : at;
  };
  return fullRowEntries(fields)
    .filter(([key]) => key !== 'Body')
    .sort(([a], [b]) => rank(a) - rank(b) || a.localeCompare(b));
}

export function LogFields({
  row,
  full,
  onRetry,
}: {
  row: RawRow;
  full: DetailRead<Record<string, unknown>>;
  onRetry: () => void;
}) {
  if (full.loading) {
    return (
      <div className="flex flex-col gap-2" aria-label="Loading the log">
        <Skeleton className="h-16 w-full" />
        <Skeleton className="h-40 w-full" />
      </div>
    );
  }
  if (full.failure) {
    return (
      <ExploreFailureNotice
        key={full.failedAt}
        failure={full.failure}
        failedAt={full.failedAt}
        onRetry={onRetry}
      />
    );
  }
  if (full.data === null) {
    return (
      <p className="text-muted-foreground text-xs">
        This log is no longer in the range it was read from.
      </p>
    );
  }
  const body = readValue(full.data.Body ?? row.fields.body);
  return (
    <div className="flex flex-col gap-3">
      <div>
        <p className="text-muted-foreground mb-1 text-[11px] font-medium uppercase">Body</p>
        <pre className="bg-muted max-h-80 overflow-auto whitespace-pre-wrap break-words rounded-md p-2 font-mono text-xs">
          {body.text || '(empty)'}
        </pre>
        <CutNote originalLength={body.originalLength} shown={Array.from(body.text).length} />
      </div>
      <dl className="grid grid-cols-[minmax(0,9rem)_minmax(0,1fr)] gap-x-3 gap-y-1.5 text-xs sm:grid-cols-[minmax(0,13rem)_minmax(0,1fr)]">
        {sortedEntries(full.data).map(([key, value]) => {
          const text = readValue(value);
          return (
            <div key={key} className="contents">
              <dt className="text-muted-foreground break-all font-mono">{key}</dt>
              <dd className="min-w-0 break-all font-mono">
                {text.text === '' ? <span className="text-muted-foreground">—</span> : text.text}
                <CutNote
                  originalLength={text.originalLength}
                  shown={Array.from(text.text).length}
                />
              </dd>
            </div>
          );
        })}
      </dl>
    </div>
  );
}

/** What a reader chose in a trace section: the flame graph or the waterfall, and the view's choices. */
export type TraceSectionChoices = TraceViewChoices & { flame?: boolean };

/** The spans already read, as a waterfall or a flame graph; switching between them reads nothing. */
function TraceSpans({
  spans,
  truncated,
  spanId,
  subject,
  selectedDetail,
  kept,
}: {
  spans: TraceSpan[];
  truncated?: TraceTruncation;
  spanId?: string;
  subject: 'log' | 'span';
  selectedDetail?: (span: LaidOutSpan) => ReactNode;
  kept?: KeptChoices<TraceSectionChoices>;
}) {
  const [ownFlame, setOwnFlame] = useState(false);
  const flame = kept ? (kept.choices.flame ?? false) : ownFlame;
  const setFlame = (value: boolean) =>
    kept ? kept.onChoose({ flame: value }) : setOwnFlame(value);
  const layout = useMemo(() => traceLayout({ spans }), [spans]);
  if (!layout) {
    return (
      <p role="alert" className="text-xs">
        This trace can’t be drawn because a span has no valid start time or duration.
      </p>
    );
  }
  return (
    <div className="flex flex-col gap-2">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <p className="text-muted-foreground m-0 text-xs tabular-nums">
          {layout.spans.length.toLocaleString()} {layout.spans.length === 1 ? 'span' : 'spans'} over{' '}
          {formatMicros(layout.total)}
        </p>
        <div
          role="group"
          aria-label="Draw the trace as"
          className="border-edge flex h-7 flex-none items-center gap-0.5 rounded-[6px] border p-0.5"
        >
          {(
            [
              [false, 'Waterfall'],
              [true, 'Flame graph'],
            ] as const
          ).map(([value, label]) => (
            <button
              key={label}
              type="button"
              aria-pressed={flame === value}
              onClick={() => setFlame(value)}
              className={cn(
                'focus-visible:ring-ring h-5 cursor-pointer rounded-[4px] border-0 px-2 text-[11px] focus-visible:outline-none focus-visible:ring-2',
                flame === value
                  ? 'bg-fill-selected text-ink font-medium'
                  : 'text-ink-mid hover:text-ink bg-transparent'
              )}
            >
              {label}
            </button>
          ))}
        </div>
      </div>
      <TraceView
        key={spanId}
        flame={flame}
        title="Trace"
        layout={layout}
        highlightId={spanId}
        highlightLabel={subject === 'span' ? 'This span' : 'This log’s span'}
        selectedDetail={selectedDetail}
        truncated={truncated}
        legend
        kept={kept}
      />
    </div>
  );
}

export function TraceSection({
  trace,
  spanId,
  unavailable,
  onRetry,
  subject = 'log',
  selectedDetail,
  kept,
}: {
  trace: DetailRead<ExploreTrace>;
  spanId?: string;
  unavailable?: string;
  onRetry: () => void;
  /** What the trace was opened from. */
  subject?: 'log' | 'span' | 'trace';
  /** More about a selected span: its attributes, events and logs. */
  selectedDetail?: (span: LaidOutSpan) => ReactNode;
  /** The reader's choices, when the caller keeps them to draw the section again with them. */
  kept?: KeptChoices<TraceSectionChoices>;
}) {
  if (unavailable) {
    return <p className="text-muted-foreground text-xs">{unavailable}</p>;
  }
  if (trace.waitIn) {
    return (
      <p role="status" className="text-muted-foreground text-xs">
        Reading the trace in {trace.waitIn} s…
      </p>
    );
  }
  if (trace.loading) {
    return <Skeleton className="h-48 w-full" aria-label="Loading the trace" />;
  }
  if (trace.failure) {
    return (
      <ExploreFailureNotice
        key={trace.failedAt}
        failure={trace.failure}
        failedAt={trace.failedAt}
        onRetry={onRetry}
        holdIn={trace.holdIn}
      />
    );
  }
  if (trace.data === null || trace.data.spans.length === 0) {
    return (
      <p className="text-muted-foreground text-xs">
        No spans of this trace were found in the hour either side of this {subject}.
      </p>
    );
  }
  return (
    <TraceSpans
      spans={trace.data.spans}
      truncated={trace.data.truncated}
      spanId={spanId}
      subject={subject === 'log' ? 'log' : 'span'}
      selectedDetail={selectedDetail}
      kept={kept}
    />
  );
}
