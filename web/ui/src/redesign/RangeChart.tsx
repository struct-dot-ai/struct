import { useLayoutEffect, useMemo, useRef, useState } from 'react';
import type { ComponentType, ReactNode } from 'react';
import { cn } from '../cn';
import { DESIGN_CHART_COLORS } from './chartColors';
import type { PlotBounds } from './plot';
import { rangeChartSpec, type RangeChartData } from './rangeChartSpec';
import type { TimeWindow } from './timeWords';

export type { PlotBounds } from './plot';
export type PlotProps = {
  spec: ReturnType<typeof rangeChartSpec>;
  emptyFallback: ReactNode;
  plotOverlay?: (bounds: PlotBounds) => ReactNode;
};

export type { RangeChartData, RangeMark, RangePoint, RangeSeries } from './rangeChartSpec';

export type RangeChartProps = RangeChartData & {
  /** What the chart shows, for screen readers. */
  label: string;
  /** Called with the two ends a drag across the chart selects. Without it, the chart does not select. */
  onSelect?: (window: TimeWindow) => void;
  className?: string;
};

const MIN_DRAG_PX = 4;

/**
 * The drag that selects a range on a chart: press inside the
 * plot, drag, release; Escape or leaving the window cancels. A finger drags sideways the same way.
 * While dragging, the band shows ink at 10% with an ink line at each end.
 */
export function RangeBrush({
  bounds,
  window,
  onSelect,
}: {
  bounds: PlotBounds;
  window: TimeWindow;
  onSelect: (window: TimeWindow) => void;
}) {
  const plot = useRef<HTMLDivElement>(null);
  const latest = useRef({ window, onSelect });
  const [preview, setPreview] = useState<{ from: number; to: number } | null>(null);

  useLayoutEffect(() => {
    latest.current = { window, onSelect };
  }, [window, onSelect]);

  useLayoutEffect(() => {
    const surface = plot.current;
    const host = surface?.parentElement;
    if (!surface || !host) {
      return;
    }
    const element = surface;
    const container = host;
    // A sideways touch drag selects instead of being taken by the browser; up and down still
    // scrolls the page.
    const touchAction = container.style.touchAction;
    container.style.touchAction = 'pan-y';
    let drag: { id: number; from: number } | null = null;

    function selection(clientX: number) {
      const { left, width } = element.getBoundingClientRect();
      if (!drag || width <= 0) {
        return null;
      }
      const at = Math.max(0, Math.min(1, (clientX - left) / width));
      const from = Math.min(drag.from, at);
      const to = Math.max(drag.from, at);
      return (to - from) * width >= MIN_DRAG_PX ? { from, to } : null;
    }
    function release() {
      const id = drag?.id;
      drag = null;
      if (id !== undefined && container.hasPointerCapture?.(id)) {
        container.releasePointerCapture(id);
      }
    }
    function cancel() {
      release();
      setPreview(null);
    }
    function down(event: PointerEvent) {
      const { left, right, top, bottom, width } = element.getBoundingClientRect();
      if (
        drag ||
        !event.isPrimary ||
        event.button !== 0 ||
        width <= 0 ||
        event.clientX < left ||
        event.clientX > right ||
        event.clientY < top ||
        event.clientY > bottom
      ) {
        return;
      }
      event.preventDefault();
      container.setPointerCapture?.(event.pointerId);
      drag = { id: event.pointerId, from: (event.clientX - left) / width };
    }
    function move(event: PointerEvent) {
      if (drag?.id === event.pointerId) {
        setPreview(selection(event.clientX));
      }
    }
    function up(event: PointerEvent) {
      if (drag?.id !== event.pointerId) {
        return;
      }
      const chosen = selection(event.clientX);
      cancel();
      if (chosen) {
        const { window: span, onSelect: select } = latest.current;
        const length = span.to - span.from;
        select({
          from: Math.round(span.from + chosen.from * length),
          to: Math.round(span.from + chosen.to * length),
        });
      }
    }
    function abort(event: PointerEvent) {
      if (drag?.id === event.pointerId) {
        cancel();
      }
    }
    function escape(event: KeyboardEvent) {
      if (drag && event.key === 'Escape') {
        event.preventDefault();
        event.stopPropagation();
        cancel();
      }
    }
    container.addEventListener('pointerdown', down);
    container.addEventListener('pointermove', move);
    container.addEventListener('pointerup', up);
    container.addEventListener('pointercancel', abort);
    container.addEventListener('lostpointercapture', abort);
    globalThis.addEventListener('keydown', escape, true);
    globalThis.addEventListener('blur', cancel);
    return () => {
      container.removeEventListener('pointerdown', down);
      container.removeEventListener('pointermove', move);
      container.removeEventListener('pointerup', up);
      container.removeEventListener('pointercancel', abort);
      container.removeEventListener('lostpointercapture', abort);
      globalThis.removeEventListener('keydown', escape, true);
      globalThis.removeEventListener('blur', cancel);
      release();
      container.style.touchAction = touchAction;
    };
  }, []);

  return (
    <div
      ref={plot}
      aria-hidden="true"
      data-testid="range-brush"
      className="pointer-events-none absolute cursor-crosshair"
      style={bounds}
    >
      {preview ? (
        <div
          data-testid="range-brush-band"
          className="bg-ink/10 absolute inset-y-0 shadow-[inset_1px_0_0_var(--ink),inset_-1px_0_0_var(--ink)]"
          style={{ left: `${preview.from * 100}%`, width: `${(preview.to - preview.from) * 100}%` }}
        />
      ) : null}
    </div>
  );
}

/**
 * A time chart: series over a window in UTC, an optional dashed series to compare
 * with, marks for deploys and firings, and a drag across it that selects a range (pass the range
 * to `useTimeRange().setWindow`). Drawn with the redesign's chart colours in Light and Dark.
 */
export function RangeChart({
  label,
  onSelect,
  className,
  Plot,
  mode,
  ...chart
}: RangeChartProps & { Plot: ComponentType<PlotProps>; mode: 'light' | 'dark' }) {
  const colors = DESIGN_CHART_COLORS[mode];
  const { window, series, comparison, marks, kind, status, height } = chart;
  const spec = useMemo(
    () => rangeChartSpec({ window, series, comparison, marks, kind, status, height, colors }),
    [window, series, comparison, marks, kind, status, height, colors]
  );
  return (
    <figure
      role="img"
      aria-label={onSelect ? `${label}. Drag across it to select a time range.` : label}
      className={cn('m-0 min-w-0', onSelect && 'select-none', className)}
    >
      <Plot
        spec={spec}
        // Nothing to plot in this window is an ordinary answer here, not a chart that failed:
        // an empty plot of the same height, so the page does not jump when points arrive.
        emptyFallback={
          <div
            data-testid="range-chart-empty"
            className="border-hair border-b"
            style={{ height: spec.height }}
          />
        }
        plotOverlay={
          onSelect
            ? (bounds) => <RangeBrush bounds={bounds} window={window} onSelect={onSelect} />
            : undefined
        }
      />
    </figure>
  );
}
