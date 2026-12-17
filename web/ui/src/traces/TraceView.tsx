import {
  type KeyboardEvent,
  memo,
  type ReactNode,
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from 'react';
import { defaultRangeExtractor, type Range, useVirtualizer } from '@tanstack/react-virtual';
import { useTheme } from 'next-themes';
import { chartLook } from '../charts/chartTheme';
import { Button } from '../redesign/button';
import { cn } from '../cn';
import {
  criticalPath,
  flameRows,
  formatMicros,
  type LaidOutSpan,
  type TraceLayout,
  type TraceTruncation,
} from './trace-layout';

const shownSpans = 200;
/** Whether a trace view opens with its critical path marked. */
export const CRITICAL_PATH_SHOWN = true;

/**
 * What a reader chose in a trace view: whether its critical path is marked, **Show all**, and the
 * selected span.
 */
export type TraceViewChoices = { critical?: boolean; all?: boolean; selected?: string };

/**
 * Choices a caller keeps for a view it may draw again (Explore's trace panel moving
 * between a column and a sheet, or its tab showing again), and where a change to them goes.
 */
export type KeptChoices<T> = { choices: T; onChoose: (change: T) => void };
const ticks = [
  [0, 0, ''],
  [0.25, 0.5, '-translate-x-1/2'],
  [0.5, 0.5, '-translate-x-1/2'],
  [0.75, 0.5, '-translate-x-1/2'],
  [1, 1, '-translate-x-full'],
] as const;
const tickSets = [[0, 1, 2, 3, 4], [0, 2, 4], [0, 4], [4], []];
const tickGap = 8;

function Axis({ total }: { total: number }) {
  const ref = useRef<HTMLDivElement>(null);
  const [shown, setShown] = useState(tickSets[0]);
  useLayoutEffect(() => {
    const axis = ref.current;
    if (!axis) {
      return;
    }
    const measure = () => {
      const width = axis.clientWidth;
      const labels = [...axis.children].map((label) => (label as HTMLElement).offsetWidth);
      const edges = (index: number) => {
        const [tick, shift] = ticks[index];
        const left = tick * width - shift * labels[index];
        return [left, left + labels[index]];
      };
      const next =
        tickSets.find((set) =>
          set.every((index, position) => {
            const [left, right] = edges(index);
            const following = set[position + 1];
            return (
              left >= 0 &&
              right <= width &&
              (following === undefined || right + tickGap <= edges(following)[0])
            );
          })
        ) ?? [];
      setShown((current) => (current === next ? current : next));
    };
    measure();
    if (typeof ResizeObserver === 'undefined') {
      return;
    }
    const observer = new ResizeObserver(measure);
    observer.observe(axis);
    for (const label of axis.children) {
      observer.observe(label);
    }
    return () => observer.disconnect();
  }, [total]);
  return (
    <div ref={ref} aria-hidden="true" className="relative h-4 text-[10px] tabular-nums">
      {ticks.map(([tick, , align], index) => (
        <span
          key={tick}
          className={cn('absolute top-0 whitespace-nowrap', align)}
          style={{
            left: `${tick * 100}%`,
            visibility: shown.includes(index) ? undefined : 'hidden',
          }}
        >
          {formatMicros(total * tick)}
        </span>
      ))}
    </div>
  );
}

function spanLabel(span: LaidOutSpan, critical?: boolean) {
  return [
    span.name,
    span.service,
    `starts at +${formatMicros(span.offset)}`,
    `duration ${formatMicros(span.length)}`,
    `status ${span.status}`,
    ...(critical ? ['on the critical path'] : []),
  ].join(', ');
}

function SpanDetail({ span, spans }: { span: LaidOutSpan; spans: LaidOutSpan[] }) {
  const parent = span.parent ? spans.find(({ id }) => id === span.parent) : undefined;
  let parentLabel = 'None (root span)';
  if (parent) {
    parentLabel = `${parent.name} (${span.parent})`;
  } else if (span.parent) {
    parentLabel = `${span.parent} (not in this trace)`;
  }
  const rows: Array<[string, string]> = [
    ['Name', span.name],
    ['Service', span.service],
    ['Start', `${span.start} (+${formatMicros(span.offset)})`],
    ['Duration', `${span.duration} ms`],
    ['Status', span.status],
    ['Span ID', span.id],
    ['Parent', parentLabel],
  ];
  return (
    <section aria-label="Selected span" className="border-border border-t pt-2">
      <dl className="grid grid-cols-[max-content_minmax(0,1fr)] gap-x-3 gap-y-0.5 text-xs">
        {rows.map(([term, value]) => (
          <div key={term} className="contents">
            <dt className="text-muted-foreground">{term}</dt>
            <dd className="text-foreground tabular-nums [overflow-wrap:anywhere]">{value}</dd>
          </div>
        ))}
      </dl>
    </section>
  );
}

type SpanProps = {
  span: LaidOutSpan;
  total: number;
  color: string;
  selected: boolean;
  active: boolean;
  highlighted?: boolean;
  /** True for a span on the currently visible critical path. */
  critical?: boolean;
  onSelect: (id: string) => void;
};

function CriticalMark() {
  return (
    <span
      aria-hidden="true"
      data-slot="critical-mark"
      className="inline-block size-[5px] shrink-0 rotate-45 rounded-[1px] bg-current"
    />
  );
}

// Inset the marker without changing the offset or duration of even the shortest span.
function SpanMark() {
  return (
    <span className="pointer-events-none absolute inset-y-0 left-[min(5px,10%)] flex items-center">
      <CriticalMark />
    </span>
  );
}

// Cap the radius on short spans so their ends still follow the time axis.
const flameShape =
  'absolute top-0 h-full min-w-px overflow-hidden rounded-[min(4px,25%)] text-on-ink';

const place = (span: LaidOutSpan, total: number, color: string) => ({
  left: `${(span.offset / total) * 100}%`,
  width: `${(span.length / total) * 100}%`,
  backgroundColor: color,
});

const FlameBlock = memo(function FlameBlock({
  separator,
  span,
  total,
  color,
  selected,
  active,
  highlighted,
  critical,
  onSelect,
}: SpanProps & { separator: boolean }) {
  const label = spanLabel(span, critical);
  return (
    <button
      type="button"
      data-span={span.id}
      data-critical={critical ? 'true' : undefined}
      aria-label={label}
      aria-pressed={selected}
      aria-current={highlighted ? 'true' : undefined}
      tabIndex={active ? 0 : -1}
      onClick={() => onSelect(span.id)}
      title={label}
      className={cn(
        flameShape,
        // A transparent border would consume the entire fill of a one-pixel span.
        separator && 'border-r border-transparent bg-clip-padding',
        'focus-visible:ring-ring text-left text-sm leading-[14px] focus-visible:outline-none focus-visible:ring-2',
        highlighted && 'ring-primary font-semibold ring-2',
        selected && 'ring-foreground ring-2'
      )}
      style={place(span, total, color)}
    >
      {critical ? <SpanMark /> : null}
      <span className={cn('block truncate px-1.5 font-medium', critical && 'pl-4')}>
        {span.name}
      </span>
    </button>
  );
});

const minBlockPx = 2;

type Merged = { offset: number; end: number; count: number; errors: number; critical: number };

const FlameLane = memo(function FlameLane({
  depth,
  spans,
  total,
  width,
  merge = false,
  colors,
  selectedId,
  activeId,
  highlightId,
  critical,
  onSelect,
}: {
  depth: number;
  spans: LaidOutSpan[];
  total: number;
  width: number;
  merge?: boolean;
  colors: { ok: string; error: string };
  /** The critical path's span ids, when shown. */
  critical?: Set<string>;
  selectedId?: string;
  activeId?: string;
  highlightId?: string;
  onSelect: (id: string) => void;
}) {
  const parts = useMemo(() => {
    if (!merge || width === 0) {
      return spans;
    }
    const scale = width / total;
    const out: Array<LaidOutSpan | Merged> = [];
    let run: Merged | undefined;
    for (const span of [...spans].sort((a, b) => a.offset - b.offset)) {
      const end = span.offset + span.length;
      if (span.length * scale >= minBlockPx) {
        run = undefined;
        out.push(span);
      } else if (run && (span.offset - run.end) * scale < minBlockPx) {
        run.end = Math.max(run.end, end);
        run.count += 1;
        run.errors += Number(span.status === 'error');
        run.critical += Number(Boolean(critical?.has(span.id)));
      } else {
        run = {
          offset: span.offset,
          end,
          count: 1,
          errors: Number(span.status === 'error'),
          critical: Number(Boolean(critical?.has(span.id))),
        };
        out.push(run);
      }
    }
    return out;
  }, [spans, total, width, merge, critical]);
  const shown = new Set(parts.flatMap((part) => ('id' in part ? [part.id] : [])));
  const extra = [selectedId, activeId, highlightId].flatMap((id) =>
    id && !shown.has(id) ? spans.filter((span) => span.id === id) : []
  );
  const block = (span: LaidOutSpan) => (
    <FlameBlock
      key={span.id}
      separator={span.length * (width / total) >= minBlockPx}
      span={span}
      total={total}
      color={span.status === 'error' ? colors.error : colors.ok}
      selected={span.id === selectedId}
      active={span.id === activeId}
      highlighted={span.id === highlightId}
      critical={critical?.has(span.id)}
      onSelect={onSelect}
    />
  );
  return (
    <div data-depth={depth} className="relative h-[18px]">
      {parts.map((part) =>
        'id' in part ? (
          block(part)
        ) : (
          <div
            key={`merged-${part.offset}`}
            aria-hidden="true"
            data-merged={part.count}
            data-critical={part.critical > 0 ? part.critical : undefined}
            title={`${part.count} ${part.count === 1 ? 'span' : 'spans'} too narrow to show${part.errors ? `, ${part.errors} with errors` : ''}${part.critical > 0 ? `, ${part.critical} on the critical path` : ''}`}
            className={cn(flameShape, 'text-sm leading-[15px]')}
            style={{
              left: `${(part.offset / total) * 100}%`,
              width: `${((part.end - part.offset) / total) * 100}%`,
              backgroundColor: colors.ok,
              borderBottom: part.errors ? `3px solid ${colors.error}` : undefined,
            }}
          >
            {part.critical > 0 ? <SpanMark /> : null}
            <span className={cn('block truncate px-1', part.critical > 0 && 'pl-3.5')}>
              {part.count}
              {part.errors ? ` (${part.errors} error${part.errors === 1 ? '' : 's'})` : ''}
            </span>
          </div>
        )
      )}
      {[...new Set(extra)].map(block)}
    </div>
  );
});

/** The waterfall's label and bar columns. Explore's panels (`legend`) give the labels half. */
const waterfallColumns = (legend: boolean) =>
  legend ? 'grid-cols-[minmax(0,1fr)_minmax(0,1fr)]' : 'grid-cols-[minmax(0,2fr)_minmax(0,3fr)]';

const WaterfallRow = memo(function WaterfallRow({
  span,
  total,
  color,
  selected,
  active,
  highlighted,
  critical,
  onSelect,
  legend = false,
}: SpanProps & {
  /** Explore's panels: the labels take half the width, and the service gives way before the name. */
  legend?: boolean;
}) {
  return (
    <button
      type="button"
      data-span={span.id}
      data-critical={critical ? 'true' : undefined}
      aria-label={spanLabel(span, critical)}
      aria-pressed={selected}
      aria-current={highlighted ? 'true' : undefined}
      tabIndex={active ? 0 : -1}
      onClick={() => onSelect(span.id)}
      className={cn(
        'hover:bg-muted focus-visible:ring-ring grid w-full items-center gap-2 rounded-sm text-left focus-visible:outline-none focus-visible:ring-2',
        waterfallColumns(legend),
        selected && 'bg-muted',
        highlighted && 'bg-accent ring-primary font-medium ring-1 ring-inset'
      )}
    >
      <span
        className="flex min-w-0 items-baseline gap-1"
        style={{
          paddingLeft: `min(${Math.min(span.depth, 16) * 0.75}rem, max(0px, 100% - 7rem))`,
        }}
      >
        <span className="min-w-0 truncate">{span.name}</span>
        <span className={cn('text-muted-foreground min-w-0 truncate', legend && 'flex-[1_1_0%]')}>
          {span.service}
        </span>
        {span.status === 'error' ? (
          <span className="text-foreground shrink-0 font-medium">error</span>
        ) : null}
        <span className="text-muted-foreground ml-auto shrink-0 tabular-nums">
          {formatMicros(span.length)}
        </span>
      </span>
      <span className="relative block h-2">
        <span
          aria-hidden="true"
          className="text-on-ink absolute top-0 block h-full min-w-px overflow-hidden rounded-[2px]"
          style={place(span, total, color)}
        >
          {critical ? <SpanMark /> : null}
        </span>
      </span>
    </button>
  );
});

// Include each row's bottom padding in the virtual scroll distance.
const rowHeights = { waterfall: 17, flame: 21 };

/**
 * One trace's spans as a waterfall or flame graph on a shared time axis. A highlighted span stays
 * marked and scrolled into view; while it is past the first spans drawn, it shows above the graph.
 * `legend` (Explore's trace panels): the caller shows the span count above the graph, so
 * no summary line or how-to sentence stands over it, and the critical path is switched from its
 * entry in the legend. The waterfall's labels take half its width, and a span's service gives way
 * before its name. `kept`: the caller keeps the reader's choices, so that a view drawn again (in
 * another place) keeps them.
 */
export function TraceView({
  flame,
  title,
  layout,
  highlightId,
  highlightLabel = 'Opened span',
  selectedDetail,
  truncated,
  legend = false,
  kept,
}: {
  flame: boolean;
  title: string;
  layout: TraceLayout;
  highlightId?: string;
  /** The heading over a highlighted span that is not drawn yet. */
  highlightLabel?: string;
  /** More about the selected span, shown under its summary. */
  selectedDetail?: (span: LaidOutSpan) => ReactNode;
  /** Set when the trace read returned only part of the trace. */
  truncated?: TraceTruncation;
  /** The critical path's switch sits in the legend, and the summary line is the caller's. */
  legend?: boolean;
  /** The reader's choices, when the caller keeps them; otherwise the view keeps its own. */
  kept?: KeptChoices<TraceViewChoices>;
}) {
  const { resolvedTheme } = useTheme();
  const { trace: colors } = chartLook(resolvedTheme === 'dark' ? 'dark' : 'light');
  const { ok, error } = colors;
  const [own, setOwn] = useState<TraceViewChoices>({});
  const chosen = kept?.choices ?? own;
  const showCritical = chosen.critical ?? CRITICAL_PATH_SHOWN;
  const selectedId = chosen.selected;
  const showAll = chosen.all ?? false;
  // The latest choices and keeper, so that `onSelect` stays one function for the memoized rows.
  const latest = useRef({ chosen, kept });
  useLayoutEffect(() => {
    latest.current = { chosen, kept };
  });
  const choose = useCallback((change: TraceViewChoices) => {
    const keeper = latest.current.kept;
    if (keeper) {
      keeper.onChoose(change);
    } else {
      setOwn((prior) => ({ ...prior, ...change }));
    }
  }, []);
  const path = useMemo(() => criticalPath(layout.spans), [layout]);
  const critical = showCritical ? path : undefined;
  const helpId = useId();
  const scrollRef = useRef<HTMLDivElement>(null);
  const [activeId, setActiveId] = useState<string>();
  const [width, setWidth] = useState(0);
  const [gutter, setGutter] = useState(0);
  const onSelect = useCallback(
    (id: string) => choose({ selected: latest.current.chosen.selected === id ? undefined : id }),
    [choose]
  );
  const spans = useMemo(
    () => (showAll ? layout.spans : layout.spans.slice(0, shownSpans)),
    [layout, showAll]
  );
  const selected = selectedId ? layout.spans.find(({ id }) => id === selectedId) : undefined;
  const total = Math.max(layout.total, 1);
  const lanes = useMemo(() => (flame ? flameRows(spans) : []), [flame, spans]);
  const order = useMemo(
    () =>
      flame
        ? lanes.flatMap((lane, row) => lane.spans.map(({ id }) => ({ id, row })))
        : spans.map(({ id }, row) => ({ id, row })),
    [flame, lanes, spans]
  );
  const position = useMemo(() => new Map(order.map(({ id }, index) => [id, index])), [order]);
  const laneOf = (id?: string) =>
    id === undefined ? undefined : order[position.get(id) ?? -1]?.row;
  const known = (id?: string) => (id !== undefined && position.has(id) ? id : undefined);
  const active = known(activeId) ?? known(selectedId) ?? known(highlightId) ?? order[0]?.id;
  const selectedLane = laneOf(selectedId);
  const highlightLane = laneOf(highlightId);
  const highlightAt = highlightId ? layout.spans.findIndex(({ id }) => id === highlightId) : -1;
  const pinned = highlightAt >= spans.length ? layout.spans[highlightAt] : undefined;
  const activeLane = laneOf(active);
  const virtual = spans.length > shownSpans;
  useLayoutEffect(() => {
    const element = scrollRef.current;
    if (!element) {
      return;
    }
    const measure = () => {
      setWidth(element.clientWidth || element.offsetWidth);
      setGutter(element.clientWidth ? element.offsetWidth - element.clientWidth : 0);
    };
    measure();
    if (typeof ResizeObserver === 'undefined') {
      return;
    }
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    return () => observer.disconnect();
  }, []);
  const rows = flame ? lanes.length : spans.length;
  const rowHeight = flame ? rowHeights.flame : rowHeights.waterfall;
  const virtualizer = useVirtualizer({
    count: rows,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => rowHeight,
    overscan: 12,
    enabled: virtual,
    rangeExtractor: useCallback(
      (range: Range) => {
        const indexes = defaultRangeExtractor(range);
        const kept = [activeLane, highlightLane].filter(
          (lane): lane is number => lane !== undefined && !indexes.includes(lane)
        );
        return kept.length ? [...new Set([...indexes, ...kept])].sort((a, b) => a - b) : indexes;
      },
      [activeLane, highlightLane]
    ),
  });
  const visible = virtual
    ? virtualizer.getVirtualItems().map(({ index, start }) => ({ index, start }))
    : Array.from({ length: rows }, (_, index) => ({ index, start: 0 }));
  useLayoutEffect(() => {
    virtualizer.measure();
  }, [flame, virtualizer]);
  useEffect(() => {
    const box = scrollRef.current;
    if (highlightLane === undefined || !box) {
      return;
    }
    if (virtual) {
      virtualizer.scrollToIndex(highlightLane, { align: 'center' });
      return;
    }
    const button = [...box.querySelectorAll<HTMLElement>('button[data-span]')].find(
      (element) => element.dataset.span === highlightId
    );
    if (!button) {
      return;
    }
    const top = button.getBoundingClientRect().top - box.getBoundingClientRect().top;
    box.scrollTop += top - (box.clientHeight - button.offsetHeight) / 2;
  }, [flame, highlightId, highlightLane, virtual, virtualizer]);
  const focusSpan = (index: number) => {
    const target = order[index];
    if (!target) {
      return false;
    }
    setActiveId(target.id);
    if (virtual) {
      virtualizer.scrollToIndex(target.row, { align: 'auto' });
    }
    const focus = (attempt: number) => {
      const button = scrollRef.current?.querySelector<HTMLButtonElement>(
        `button[data-span="${CSS.escape(target.id)}"]`
      );
      if (button) {
        button.focus({ preventScroll: virtual });
      } else if (attempt < 5) {
        requestAnimationFrame(() => focus(attempt + 1));
      }
    };
    focus(0);
    return true;
  };
  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    const current = (event.target as HTMLElement).closest<HTMLElement>('button[data-span]');
    const index = current ? position.get(current.dataset.span ?? '') : undefined;
    if (index === undefined) {
      return;
    }
    const step = {
      ArrowDown: 1,
      ArrowRight: 1,
      ArrowUp: -1,
      ArrowLeft: -1,
      Home: -index,
      End: order.length - 1 - index,
    }[event.key];
    if (step !== undefined) {
      focusSpan(index + step);
      event.preventDefault();
    }
  };
  const place = (start: number) =>
    virtual
      ? ({
          position: 'absolute',
          top: 0,
          left: 0,
          width: '100%',
          transform: `translateY(${start}px)`,
        } as const)
      : undefined;
  const list = (row: (index: number) => ReactNode) => (
    <div
      className={virtual ? 'relative' : undefined}
      style={virtual ? { height: virtualizer.getTotalSize() } : undefined}
    >
      {visible.map(({ index, start }) => (
        <div key={index} style={place(start)} className={flame ? 'pb-[3px]' : 'pb-px'}>
          {row(index)}
        </div>
      ))}
    </div>
  );
  return (
    <div className="text-foreground space-y-2 text-xs">
      {truncated ? (
        <p role="status" className="font-medium">
          Trace incomplete.{' '}
          {truncated.totalSpans === undefined
            ? ''
            : `Showing ${layout.spans.length.toLocaleString()} of ${truncated.totalSpans.toLocaleString()} spans. `}
          One read returns at most the first 100,000 spans from each source.
        </p>
      ) : null}
      {legend ? (
        <p id={helpId} className="sr-only">
          Select a span for details; arrow keys move between spans.
        </p>
      ) : (
        <div className="flex flex-wrap items-center justify-between gap-2">
          <p id={helpId} className="text-muted-foreground">
            {layout.spans.length} {layout.spans.length === 1 ? 'span' : 'spans'} over{' '}
            {formatMicros(layout.total)}
            <span className="sr-only">
              . Select a span for details. Use the arrow keys to move between spans.
            </span>
          </p>
          <Button
            type="button"
            size="sm"
            variant={showCritical ? 'secondary' : 'ghost'}
            className="h-6 px-2 text-xs"
            aria-pressed={showCritical}
            onClick={() => choose({ critical: !showCritical })}
          >
            Critical Path
          </Button>
        </div>
      )}
      {pinned ? (
        <section
          aria-label={highlightLabel}
          style={{ paddingRight: gutter || undefined }}
          onKeyDown={(event) => {
            const target = { ArrowDown: 0, ArrowRight: 0, Home: 0, End: order.length - 1 }[
              event.key
            ];
            if (target !== undefined) {
              focusSpan(target);
              event.preventDefault();
            }
          }}
        >
          <p className="text-muted-foreground mb-1 text-[11px] font-medium uppercase">
            {highlightLabel} (span {(highlightAt + 1).toLocaleString()})
          </p>
          {flame ? (
            <FlameLane
              depth={pinned.depth}
              spans={[pinned]}
              width={width}
              total={total}
              colors={colors}
              selectedId={selectedId}
              activeId={pinned.id}
              highlightId={pinned.id}
              critical={critical}
              onSelect={onSelect}
            />
          ) : (
            <WaterfallRow
              span={pinned}
              total={total}
              color={pinned.status === 'error' ? error : ok}
              selected={pinned.id === selectedId}
              active
              highlighted
              critical={critical?.has(pinned.id)}
              onSelect={onSelect}
              legend={legend}
            />
          )}
        </section>
      ) : null}
      <div className="space-y-px">
        <div style={{ paddingRight: gutter || undefined }}>
          {flame ? (
            <Axis total={layout.total} />
          ) : (
            <div className={cn('grid gap-2', waterfallColumns(legend))}>
              <span className="text-muted-foreground text-[10px]">Span</span>
              <Axis total={layout.total} />
            </div>
          )}
        </div>
        <div
          ref={scrollRef}
          role="group"
          aria-label={`${title} ${flame ? 'flame graph' : 'waterfall'}`}
          aria-describedby={helpId}
          className="max-h-96 overflow-auto"
          onKeyDown={onKeyDown}
          onFocus={(event) => {
            const id = (event.target as HTMLElement).closest<HTMLElement>('button[data-span]')
              ?.dataset.span;
            if (id !== undefined) {
              setActiveId(id);
            }
          }}
        >
          {flame
            ? list((index) => (
                <FlameLane
                  key={lanes[index].spans[0].id}
                  depth={lanes[index].depth}
                  spans={lanes[index].spans}
                  total={total}
                  width={width}
                  merge={virtual}
                  colors={colors}
                  selectedId={index === selectedLane ? selectedId : undefined}
                  activeId={index === activeLane ? active : undefined}
                  highlightId={index === highlightLane ? highlightId : undefined}
                  critical={critical}
                  onSelect={onSelect}
                />
              ))
            : list((index) => (
                <WaterfallRow
                  key={spans[index].id}
                  span={spans[index]}
                  total={total}
                  color={spans[index].status === 'error' ? error : ok}
                  selected={spans[index].id === selectedId}
                  active={spans[index].id === active}
                  highlighted={spans[index].id === highlightId}
                  critical={critical?.has(spans[index].id)}
                  onSelect={onSelect}
                  legend={legend}
                />
              ))}
        </div>
      </div>
      {spans.length < layout.spans.length ? (
        <div className="flex flex-wrap items-center gap-2">
          <p role="status">
            Showing the first {spans.length} of {layout.spans.length} spans in trace order.
          </p>
          <Button size="sm" variant="outline" onClick={() => choose({ all: true })}>
            Show all {layout.spans.length} spans
          </Button>
        </div>
      ) : null}
      <div className="flex flex-wrap gap-x-3 gap-y-1">
        <span className="flex items-center gap-1.5">
          <span
            aria-hidden="true"
            className="size-2.5 rounded-[1px]"
            style={{ backgroundColor: ok }}
          />
          OK or unset
        </span>
        <span className="flex items-center gap-1.5">
          <span
            aria-hidden="true"
            className="size-2.5 rounded-[1px]"
            style={{ backgroundColor: error }}
          />
          Error
        </span>
        {legend ? (
          <button
            type="button"
            aria-pressed={showCritical}
            onClick={() => choose({ critical: !showCritical })}
            className={cn(
              'focus-visible:ring-ring -mx-1 flex cursor-pointer items-center gap-1.5 rounded-[4px] border-0 bg-transparent px-1 text-xs focus-visible:outline-none focus-visible:ring-2',
              showCritical ? 'text-foreground' : 'text-muted-foreground'
            )}
          >
            <CriticalMark />
            Critical path
          </button>
        ) : null}
        {!legend && critical ? (
          <span className="flex items-center gap-1.5">
            <CriticalMark />
            Critical path
          </span>
        ) : null}
      </div>
      {selected ? <SpanDetail span={selected} spans={layout.spans} /> : null}
      {selected && selectedDetail ? selectedDetail(selected) : null}
    </div>
  );
}
