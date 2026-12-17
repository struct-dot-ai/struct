import { type RefObject, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { hashKey } from '@tanstack/react-query';
import { Popover, PopoverContent, PopoverTrigger } from '../redesign/popover';
import {
  type CardRead,
  type CardReads,
  failedAfterMs,
  overBudget,
  planEntries,
  readSource,
  rerunsOnTick,
  useCardReads,
} from './dashboard-read';
import type { TelemetryQueryRequest } from './models';
import type { TelemetryQueryStepWidened } from './models';

const marks = { rollup: 'Rollups', raw: 'Raw rows', failed: 'Failed' } as const;

type Answer = {
  plan?: unknown;
  requestMs?: number;
  stepWidened?: TelemetryQueryStepWidened | null;
};

/** How long a request took, in seconds: to the hundredth under one second, else to the tenth. */
function requestTime(ms: number) {
  const digits = ms < 1000 ? 2 : 1;
  const seconds = (ms / 1000).toLocaleString(undefined, {
    minimumFractionDigits: digits,
    maximumFractionDigits: digits,
  });
  return `${seconds} s`;
}

/** A read no panel names: its queries, or its result for a document without any. */
function unnamed(request: TelemetryQueryRequest) {
  const { queries, result } = request.document;
  const names = Array.isArray(queries)
    ? queries.flatMap((query: { name?: unknown } | null) =>
        typeof query?.name === 'string' ? [query.name] : []
      )
    : [];
  if (names.length) {
    return names.join(', ');
  }
  return typeof result === 'string' ? result : 'read';
}

/** What the mark's details say of one read: where each query read from, the rows and the time. */
function readLines({ state }: CardRead, auto: boolean) {
  const skipped = auto && !rerunsOnTick(state);
  if (state.status === 'error') {
    const ms = failedAfterMs(state.error);
    const time = ms === undefined ? undefined : requestTime(ms);
    // A read the dashboard read budget stopped says which limit, and what to narrow.
    const stop = overBudget(state.error);
    const why = stop
      ? `stopped at the dashboard ${stop.limit === 'rows' ? 'row' : 'time'} limit`
      : `failed after ${time}`;
    return [
      time === undefined ? 'Failed.' : `Failed after ${time}.`,
      ...(stop ? [stop.message] : []),
      ...(skipped ? [`Auto refresh skips this read: it ${why}. Use Refresh.`] : []),
    ];
  }
  const { plan, requestMs = 0, stepWidened } = state.data as Answer;
  const time = requestTime(requestMs);
  const rows = (plan as { readRows?: unknown } | null | undefined)?.readRows;
  const raw = readSource(plan) === 'raw';
  return [
    ...planEntries(plan).map(({ query, source, reason }) =>
      source === 'raw'
        ? `${query}: raw rows${reason ? ` (${reason})` : ''}`
        : `${query}: rollup ${source}`
    ),
    typeof rows === 'number'
      ? `${rows.toLocaleString()} ${rows === 1 ? 'row' : 'rows'} read in ${time}.`
      : `Took ${time}.`,
    // A series past the buckets a dashboard draws, read at a wider step.
    ...(stepWidened
      ? [
          `Shown at ${stepWidened.step} steps: ${stepWidened.requestedStep} would be ${stepWidened.requestedBuckets.toLocaleString()} points per series over this window.`,
        ]
      : []),
    ...(skipped
      ? [
          `Auto refresh skips this read: it ${raw ? 'read raw rows and ' : ''}took ${time}. Use Refresh.`,
        ]
      : []),
  ];
}

/**
 * Where a card's reads came from: **Rollups** when every read that answered came
 * from rollups, **Raw rows** when one read raw rows, **Failed** when none answered. The details list
 * each read: its queries' sources, the planner's reason for raw rows, the rows read and the time the
 * request took, the wider step a series is shown at and why, and whether auto refresh
 * leaves it alone. Nothing shows while a read is still pending; the mark's place is kept, so the
 * title never moves.
 *
 * The details open as `ArtifactMenu`'s do: a peek on hover or keyboard focus, which keeps focus on
 * the mark and closes when the pointer leaves both; a click or Enter pins them and moves focus into
 * them, where the arrow keys scroll them; Escape closes them and gives focus back to the mark. They
 * are never taller than the room the viewport leaves. When a read runs again, the mark and its
 * details go until it answers; focus either held moves to `cardTitle`, so Tab goes on from the card,
 * and the details stay closed when the new mark comes.
 */
export function DashboardReadMark({
  card,
  labels,
  auto,
  cardTitle,
}: {
  card: CardReads;
  labels: ReadonlyMap<string, string>;
  auto: boolean;
  cardTitle: RefObject<HTMLElement | null>;
}) {
  const reads = useCardReads(card);
  const [mode, setMode] = useState<'closed' | 'peek' | 'pinned'>('closed');
  // Whether the mark or its details hold focus.
  const [focused, setFocused] = useState(false);
  const closeTimer = useRef<number | undefined>(undefined);
  const content = useRef<HTMLDivElement>(null);
  const trigger = useRef<HTMLButtonElement>(null);
  // Whether closing gives focus back to the mark, and whether it is doing so now (that focus must
  // not open the details again).
  const returnFocus = useRef(false);
  const returning = useRef(false);
  useEffect(() => () => window.clearTimeout(closeTimer.current), []);
  const cancelClose = () => window.clearTimeout(closeTimer.current);
  const leave = () => {
    cancelClose();
    if (mode === 'peek') {
      closeTimer.current = window.setTimeout(() => setMode('closed'), 150);
    }
  };
  const peek = () => {
    cancelClose();
    if (mode === 'closed') {
      returnFocus.current = false;
      setMode('peek');
    }
  };
  let kind: keyof typeof marks | undefined;
  if (reads.length && reads.every(({ state }) => state.status !== 'pending')) {
    const sources = reads.map(({ state }) =>
      state.status === 'success' ? readSource((state.data as Answer).plan) : 'failed'
    );
    if (sources.includes('raw')) {
      kind = 'raw';
    } else if (sources.includes('rollup')) {
      kind = 'rollup';
    } else if (sources.includes('failed')) {
      kind = 'failed';
    }
  }
  if (!kind && mode !== 'closed') {
    // A read is running again: the mark hides, and its details close with it.
    setMode('closed');
  }
  useLayoutEffect(() => {
    if (kind) {
      return;
    }
    // The mark has gone. Its details' own close comes after they have gone, and must not move
    // focus to the mark that comes next.
    returnFocus.current = false;
    if (focused) {
      // Focus the mark or its details held moves to the card's title rather than to the page.
      setFocused(false);
      const active = document.activeElement;
      if (!active || active === document.body || !active.isConnected) {
        cardTitle.current?.focus();
      }
    }
  }, [cardTitle, focused, kind]);
  return (
    <span
      className="grid shrink-0 justify-items-end whitespace-nowrap text-xs"
      onFocus={() => setFocused(true)}
      onBlur={() => setFocused(false)}
    >
      {Object.values(marks).map((text) => (
        <span key={text} aria-hidden className="invisible col-start-1 row-start-1">
          {text}
        </span>
      ))}
      {kind ? (
        <Popover
          open={mode !== 'closed'}
          onOpenChange={(open) => {
            cancelClose();
            if (open) {
              returnFocus.current = true;
            }
            setMode(open ? 'pinned' : 'closed');
          }}
        >
          <PopoverTrigger asChild>
            <button
              ref={trigger}
              type="button"
              className="text-muted-foreground focus-visible:outline-ring col-start-1 row-start-1 cursor-help underline decoration-dotted underline-offset-2"
              onPointerEnter={(event) => {
                if (event.pointerType !== 'touch') {
                  peek();
                }
              }}
              onPointerLeave={leave}
              onFocus={() => {
                if (!returning.current) {
                  peek();
                }
              }}
              onClick={(event) => {
                if (mode === 'peek') {
                  // Clicking or pressing Enter on a peek pins it instead of toggling it shut.
                  event.preventDefault();
                  cancelClose();
                  returnFocus.current = true;
                  setMode('pinned');
                  content.current?.focus();
                }
              }}
            >
              {marks[kind]}
            </button>
          </PopoverTrigger>
          <PopoverContent
            ref={content}
            side="bottom"
            align="end"
            collisionPadding={8}
            aria-label="Where this panel read from"
            className="max-h-[min(24rem,var(--radix-popover-content-available-height))] w-fit max-w-80 space-y-2 overflow-y-auto px-3 py-1.5 text-left text-xs shadow-none"
            onPointerEnter={cancelClose}
            onPointerLeave={leave}
            onFocusCapture={() => {
              cancelClose();
              returnFocus.current = true;
              setMode('pinned');
            }}
            onInteractOutside={() => {
              returnFocus.current = false;
            }}
            onOpenAutoFocus={(event) => {
              if (mode === 'peek') {
                event.preventDefault();
              }
            }}
            onCloseAutoFocus={(event) => {
              event.preventDefault();
              if (returnFocus.current) {
                returning.current = true;
                trigger.current?.focus();
                returning.current = false;
              }
            }}
          >
            {reads.map((read) => (
              <div key={read.hash} className="space-y-0.5">
                {reads.length > 1 ? (
                  <p className="font-medium">
                    {labels.get(hashKey([read.request])) ?? unnamed(read.request)}
                  </p>
                ) : null}
                {[...new Set(readLines(read, auto))].map((line) => (
                  <p key={line}>{line}</p>
                ))}
              </div>
            ))}
          </PopoverContent>
        </Popover>
      ) : null}
    </span>
  );
}
