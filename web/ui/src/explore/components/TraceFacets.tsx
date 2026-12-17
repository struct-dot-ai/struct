import { useEffect, useId, useRef, useState } from 'react';
import { Minus, Plus, X } from 'lucide-react';
import { Button } from '../../redesign/button';
import { Input } from '../../redesign/input';
import {
  FACET_VALUES,
  MAX_FACET_FIELDS,
  facetClause,
  traceFacetFields,
} from '../../telemetry/explore-document';
import type {
  DurationBucket,
  ExploreFacets,
  ExploreFailure,
} from '../../telemetry/explore-results';
import { cn } from '../../cn';
import { ExploreFailureNotice } from './ExploreFailureNotice';

/** One facet read's state, as the workspace holds it; these components send no requests. */
export type FacetRead<T> = {
  loading: boolean;
  failure: ExploreFailure | null;
  failedAt: number;
  data: T | null;
  onRetry: () => void;
  /** Explore's page-wide hold: seconds until this due read starts. */
  waitIn?: number;
  /** Seconds left on that hold; Try Again waits for them too. */
  holdIn?: number;
};

const percent = new Intl.NumberFormat(undefined, { style: 'percent', maximumFractionDigits: 1 });

/** What the companions count: spans, or traces in Traces mode. */
export type CountUnit = 'spans' | 'traces';
const singular = { spans: 'span', traces: 'trace' } as const;

/**
 * The facet fields' top values for the last run. Clicking a value adds `<field> = '<value>'`;
 * Alt-click or the minus button adds `!=`. Without `onPick` (the draft isn't the Traces tab's)
 * the values only read, as do a field the server says a filter can test only with EXISTS.
 */

export function FacetsPanel({
  read,
  onPick,
  unit = 'spans',
  addedFields,
  fieldsPending,
  onAddField,
  onRemoveField,
}: {
  read: FacetRead<ExploreFacets>;
  /** Adds a facet's filter clause and runs; a value with no clause (an unreadable time) only reads. */
  onPick?: (clause: string) => void;
  unit?: CountUnit;
  addedFields: string[];
  /** The field selection differs from the one the last run read. */
  fieldsPending: boolean;
  onAddField: (field: string) => void;
  onRemoveField: (field: string) => void;
}) {
  const [field, setField] = useState('');
  const fieldId = useId();
  const full = traceFacetFields.length + addedFields.length >= MAX_FACET_FIELDS;
  const data = read.data;
  return (
    <div className="flex flex-col gap-3 text-xs">
      {read.loading || read.waitIn ? (
        <p role="status" className="text-muted-foreground">
          {read.waitIn ? `Counting ${unit} in ${read.waitIn} s…` : `Counting ${unit}…`}
        </p>
      ) : null}
      {read.failure ? (
        <ExploreFailureNotice
          key={read.failedAt}
          subject="Facets couldn't load."
          failure={read.failure}
          failedAt={read.failedAt}
          onRetry={read.onRetry}
          holdIn={read.holdIn}
        />
      ) : null}
      {data ? (
        <p className="text-muted-foreground">
          <span className="text-foreground font-medium">{data.matched.toLocaleString()}</span>{' '}
          {data.matched === 1 ? singular[unit] : unit} matched
        </p>
      ) : null}
      {data?.truncated ? (
        <p role="status" className="text-muted-foreground">
          {data.truncatedFields.length
            ? `${data.truncatedFields.join(', ')} ${data.truncatedFields.length === 1 ? 'has' : 'have'} more than ${FACET_VALUES} values; showing the top ${FACET_VALUES}.`
            : `Some fields have more than ${FACET_VALUES} values. Each shows its top ${FACET_VALUES}.`}
        </p>
      ) : null}
      {data?.fields.map(({ name, values, existsOnly }) => (
        <section key={name} aria-label={`Facet ${name}`} className="flex flex-col gap-1">
          <h4 className="flex items-center justify-between font-mono font-medium">
            <span className="truncate" title={name}>
              {name}
            </span>
          </h4>
          {values.length === 0 ? (
            <p className="text-muted-foreground">No values</p>
          ) : (
            <ul className="flex flex-col">
              {values.map(({ value, count, share }) => {
                const pickable = onPick && !existsOnly && facetClause(name, value) !== null;
                return (
                  <li key={value} className="group flex items-center gap-1">
                    <button
                      type="button"
                      disabled={!pickable}
                      title={pickable ? `Filter to ${value}; Alt-click to leave it out` : value}
                      aria-label={`${name} ${value}: ${count.toLocaleString()}`}
                      className="hover:bg-muted relative flex min-w-0 flex-1 items-center gap-2 rounded px-1.5 py-1 text-left disabled:cursor-default disabled:hover:bg-transparent"
                      onClick={(event) => {
                        const clause = facetClause(name, value, event.altKey);
                        if (clause) {
                          onPick?.(clause);
                        }
                      }}
                    >
                      <span
                        aria-hidden
                        className="bg-series-0/10 absolute inset-y-0 left-0 rounded"
                        style={{ width: `${Math.min(1, Math.max(0, share)) * 100}%` }}
                      />
                      <span className="relative min-w-0 flex-1 truncate">{value}</span>
                      <span className="text-muted-foreground relative tabular-nums">
                        {percent.format(share)}
                      </span>
                    </button>
                    {pickable ? (
                      <button
                        type="button"
                        aria-label={`Exclude ${name} ${value}`}
                        className="text-muted-foreground hover:text-foreground rounded p-1 opacity-60 group-hover:opacity-100"
                        onClick={() => {
                          const clause = facetClause(name, value, true);
                          if (clause) {
                            onPick(clause);
                          }
                        }}
                      >
                        <Minus aria-hidden className="h-3 w-3" />
                      </button>
                    ) : null}
                  </li>
                );
              })}
            </ul>
          )}
        </section>
      ))}
      <form
        className="flex flex-wrap items-center gap-1"
        onSubmit={(event) => {
          event.preventDefault();
          const name = field.trim();
          if (name && !full) {
            onAddField(name);
            setField('');
          }
        }}
      >
        <label htmlFor={fieldId} className="text-muted-foreground basis-full">
          Add a field
        </label>
        <Input
          id={fieldId}
          title="A field name, such as db.system"
          value={field}
          onChange={(event) => setField(event.target.value)}
          className="h-7 min-w-0 flex-1 font-mono text-xs"
        />
        <Button
          type="submit"
          variant="outline"
          size="sm"
          className="h-7"
          aria-label="Add facet"
          disabled={full}
        >
          <Plus aria-hidden />
        </Button>
      </form>
      {full ? (
        <p className="text-muted-foreground">
          Facets read at most {MAX_FACET_FIELDS} fields. Remove one to add another.
        </p>
      ) : null}
      {addedFields.length > 0 ? (
        <ul aria-label="Added facet fields" className="flex flex-wrap gap-1">
          {addedFields.map((name) => (
            <li
              key={name}
              className="bg-muted flex items-center gap-1 rounded px-1.5 py-0.5 font-mono"
            >
              {name}
              <button
                type="button"
                aria-label={`Remove facet ${name}`}
                className="text-muted-foreground hover:text-foreground"
                onClick={() => onRemoveField(name)}
              >
                <X aria-hidden className="h-3 w-3" />
              </button>
            </li>
          ))}
        </ul>
      ) : null}
      {fieldsPending ? (
        <p role="status" className="text-muted-foreground">
          Added and removed fields apply on the next run.
        </p>
      ) : null}
    </div>
  );
}

function formatMs(ms: number): string {
  if (ms >= 3_600_000) {
    return `${Number((ms / 3_600_000).toPrecision(3))} h`;
  }
  if (ms >= 60_000) {
    return `${Number((ms / 60_000).toPrecision(3))} min`;
  }
  if (ms >= 1000) {
    return `${Number((ms / 1000).toPrecision(3))} s`;
  }
  if (ms < 0.001) {
    return `${Number((ms * 1_000_000).toPrecision(3))} ns`;
  }
  if (ms < 1) {
    return `${Number((ms * 1000).toPrecision(3))} µs`;
  }
  return `${Number(ms.toPrecision(3))} ms`;
}

/**
 * The span-duration histogram of the last run. Dragging across bars, or choosing one bar from the
 * keyboard, adds that duration range to the filter through `onBrush`; without it the bars only read.
 */
export function DurationHistogram({
  read,
  onBrush,
  unit = 'spans',
}: {
  read: FacetRead<DurationBucket[]>;
  onBrush?: (low: number, high: number, inclusive: boolean) => void;
  unit?: CountUnit;
}) {
  const one = singular[unit];
  const title = unit === 'traces' ? 'Trace duration' : 'Span duration';
  // Only the pointer that pressed moves or ends the drag. Its cancel, a lost capture, Escape or the
  // window losing focus cancels it; only while a drag is on does Escape belong to it. The handlers
  // read the drag from `drag`, not from the render: a cancel and the same pointer's next move or
  // release can arrive in one browser task, before React draws again.
  const [brush, setBrush] = useState<{ id: number; from: number; to: number } | null>(null);
  const drag = useRef<{ id: number; from: number } | null>(null);
  const [focused, setFocused] = useState<number | null>(null);
  const dragging = brush !== null;
  useEffect(() => {
    if (!dragging) {
      return undefined;
    }
    const cancel = () => {
      drag.current = null;
      setBrush(null);
    };
    function escape(event: KeyboardEvent) {
      if (event.key === 'Escape') {
        event.preventDefault();
        event.stopPropagation();
        cancel();
      }
    }
    globalThis.addEventListener('keydown', escape, true);
    globalThis.addEventListener('blur', cancel);
    return () => {
      globalThis.removeEventListener('keydown', escape, true);
      globalThis.removeEventListener('blur', cancel);
    };
  }, [dragging]);
  const buckets = read.data ?? [];
  const zero = buckets[0]?.upper === 0 ? buckets[0] : undefined;
  const positive = zero ? buckets.slice(1) : buckets;
  const max = Math.max(1, ...positive.map(({ count }) => count));
  const total = buckets.reduce((sum, { count }) => sum + count, 0);
  const middle = Math.floor(positive.length / 2);
  const focusedBucket = focused === null ? undefined : positive[focused];

  function indexAt(event: React.PointerEvent<HTMLDivElement>): number {
    const rect = event.currentTarget.getBoundingClientRect();
    const at = rect.width > 0 ? (event.clientX - rect.left) / rect.width : 0;
    return Math.min(positive.length - 1, Math.max(0, Math.floor(at * positive.length)));
  }
  function commit(from: number, to: number) {
    onBrush?.(positive[Math.min(from, to)].lower, positive[Math.max(from, to)].upper, false);
  }
  const shown = brush
    ? { low: Math.min(brush.from, brush.to), high: Math.max(brush.from, brush.to) }
    : null;

  return (
    <div role="group" aria-label={title} className="rounded-md border px-3 py-2">
      {read.loading || read.waitIn ? (
        <p role="status" className="text-muted-foreground text-xs">
          {read.waitIn
            ? `Measuring ${one} durations in ${read.waitIn} s…`
            : `Measuring ${one} durations…`}
        </p>
      ) : null}
      {read.failure ? (
        <ExploreFailureNotice
          key={read.failedAt}
          subject={`${title}s couldn't load.`}
          failure={read.failure}
          failedAt={read.failedAt}
          onRetry={read.onRetry}
          holdIn={read.holdIn}
        />
      ) : null}
      {read.data && buckets.length === 0 ? (
        <p className="text-muted-foreground text-xs">No {one} durations in this range.</p>
      ) : null}
      {buckets.length > 0 ? (
        <>
          <div className="text-muted-foreground flex flex-wrap items-baseline justify-between gap-x-2 text-xs">
            <p>
              <span className="text-foreground font-medium">{title}</span> ·{' '}
              {total.toLocaleString()} {total === 1 ? one : unit}
            </p>
            {positive.length > 0 ? (
              <p>
                Log scale
                {onBrush ? (
                  <span className="hidden sm:inline"> · Drag across bars to filter</span>
                ) : null}
              </p>
            ) : null}
          </div>
        </>
      ) : null}
      {positive.length > 0 ? (
        <>
          <div
            role="group"
            aria-label="Positive duration buckets (log scale)"
            data-testid="duration-bars"
            className={cn(
              'border-border mt-2 flex h-20 items-end border-b',
              onBrush && 'cursor-crosshair touch-none'
            )}
            onPointerDown={(event) => {
              if (!onBrush || event.button !== 0 || drag.current) {
                return;
              }
              event.preventDefault();
              event.currentTarget.setPointerCapture?.(event.pointerId);
              const at = indexAt(event);
              drag.current = { id: event.pointerId, from: at };
              setBrush({ id: event.pointerId, from: at, to: at });
            }}
            onPointerMove={(event) => {
              const owner = drag.current;
              if (owner?.id === event.pointerId) {
                setBrush({ ...owner, to: indexAt(event) });
              }
            }}
            onPointerUp={(event) => {
              const owner = drag.current;
              if (owner?.id === event.pointerId) {
                drag.current = null;
                setBrush(null);
                commit(owner.from, indexAt(event));
              }
            }}
            onPointerCancel={(event) => {
              if (drag.current?.id === event.pointerId) {
                drag.current = null;
                setBrush(null);
              }
            }}
            onLostPointerCapture={(event) => {
              if (drag.current?.id === event.pointerId) {
                drag.current = null;
                setBrush(null);
              }
            }}
            onBlur={(event) => {
              if (!event.currentTarget.contains(event.relatedTarget)) {
                setFocused(null);
              }
            }}
          >
            {positive.map(({ lower, upper, count }, index) => (
              <button
                key={lower}
                type="button"
                aria-disabled={!onBrush}
                aria-label={`${formatMs(lower)} to under ${formatMs(upper)}: ${count.toLocaleString()} ${count === 1 ? one : unit}`}
                title={`${lower} ≤ duration < ${upper} ms: ${count.toLocaleString()}`}
                className="focus-visible:bg-muted focus-visible:ring-ring relative flex h-full min-w-0 flex-1 items-end pr-px focus-visible:z-10 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset"
                tabIndex={index === (focusedBucket ? focused : 0) ? 0 : -1}
                onFocus={() => setFocused(index)}
                onKeyDown={(event) => {
                  const last = positive.length - 1;
                  let target: number;
                  switch (event.key) {
                    case 'ArrowLeft':
                      target = Math.max(0, index - 1);
                      break;
                    case 'ArrowRight':
                      target = Math.min(last, index + 1);
                      break;
                    case 'Home':
                      target = 0;
                      break;
                    case 'End':
                      target = last;
                      break;
                    default:
                      return;
                  }
                  const bar = event.currentTarget.parentElement?.children.item(target);
                  if (bar instanceof HTMLButtonElement) {
                    event.preventDefault();
                    bar.focus();
                  }
                }}
                onClick={(event) => {
                  if (event.detail === 0) {
                    commit(index, index);
                  }
                }}
              >
                <span
                  aria-hidden
                  className={cn(
                    'w-full rounded-t-sm',
                    shown && index >= shown.low && index <= shown.high
                      ? 'bg-series-0'
                      : 'bg-series-0/50'
                  )}
                  style={{ height: count ? `${Math.max(4, (count / max) * 100)}%` : '1px' }}
                />
              </button>
            ))}
          </div>
          <div
            aria-hidden
            className="text-muted-foreground relative mt-1 flex justify-between text-[11px] tabular-nums"
          >
            <span>{formatMs(positive[0].lower)}</span>
            {middle > 0 ? (
              <span
                className="absolute -translate-x-1/2"
                style={{ left: `${(middle / positive.length) * 100}%` }}
              >
                {formatMs(positive[middle].lower)}
              </span>
            ) : null}
            <span>{formatMs(positive[positive.length - 1].upper)}</span>
          </div>
        </>
      ) : null}
      {buckets.length > 0 ? (
        <div className="text-muted-foreground mt-1 flex min-h-4 items-center gap-x-2 text-xs tabular-nums">
          {zero && onBrush ? (
            <Button
              type="button"
              variant="outline"
              size="sm"
              className="h-6 px-2 text-xs"
              aria-label={`0 ms: ${zero.count.toLocaleString()} ${zero.count === 1 ? one : unit}`}
              onClick={() => onBrush(0, 0, true)}
            >
              0 ms · {zero.count.toLocaleString()}
            </Button>
          ) : null}
          {zero && !onBrush ? (
            <span className="shrink-0">0 ms · {zero.count.toLocaleString()}</span>
          ) : null}
          {focusedBucket ? (
            <span aria-hidden className="truncate">
              {formatMs(focusedBucket.lower)} to under {formatMs(focusedBucket.upper)} ·{' '}
              {focusedBucket.count.toLocaleString()}
            </span>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}
