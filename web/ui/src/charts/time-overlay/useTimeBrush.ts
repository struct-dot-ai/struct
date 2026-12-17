import { type RefObject, useLayoutEffect, useRef, useState } from 'react';

/** Two instants, in epoch milliseconds. */
export type TimeSpan = { from: number; to: number };
/** A part of the plot's width, each end between 0 and 1. */
export type PlotSelection = { from: number; to: number };

/** A press that moves less than this is a click (a point's own click still opens Explore). */
export const MIN_DRAG_PX = 4;
/** The narrowest window a drag zooms to: a shorter drag widens around its middle. */
export const MIN_ZOOM_MS = 60_000;

/** The window a selection of the plot covers, at least {@link MIN_ZOOM_MS} wide. */
export function selectionSpan(domain: readonly [number, number], selection: PlotSelection) {
  const [start, end] = domain;
  const width = end - start;
  let from = start + width * Math.min(selection.from, selection.to);
  let to = start + width * Math.max(selection.from, selection.to);
  if (to - from < MIN_ZOOM_MS) {
    const middle = (from + to) / 2;
    from = middle - MIN_ZOOM_MS / 2;
    to = middle + MIN_ZOOM_MS / 2;
  }
  return { from: Math.floor(from / 1000) * 1000, to: Math.ceil(to / 1000) * 1000 };
}

type Handlers = {
  onHover?: (at: number) => void;
  onLeave?: () => void;
  onSelect?: (span: TimeSpan) => void;
};

/**
 * The pointer over a time chart's plot. `surface` is an element laid exactly over the
 * plot; the listeners sit on its parent, the chart, so the chart's own marks keep their pointer.
 * Moving reports the instant under the pointer; dragging across, more than {@link MIN_DRAG_PX},
 * selects a window that is reported once on release. Escape, a cancelled pointer or a lost window
 * drops the drag. A press that does not move stays a click.
 *
 * Returns the part of the plot being dragged over, to draw.
 */
export function useTimeBrush(
  surface: RefObject<HTMLElement | null>,
  domain: readonly [number, number],
  handlers: Handlers
): PlotSelection | null {
  const latest = useRef(handlers);
  const [preview, setPreview] = useState<PlotSelection | null>(null);
  useLayoutEffect(() => {
    latest.current = handlers;
  });
  const [start, end] = domain;

  useLayoutEffect(() => {
    const element = surface.current;
    const parent = element?.parentElement;
    if (!element || !parent || !(end > start)) {
      return;
    }
    const plot = element;
    const host = parent;
    let drag: { id: number; from: number; startX: number; moved: boolean } | null = null;
    let swallowClick = false;

    const box = () => plot.getBoundingClientRect();
    const fraction = (clientX: number) => {
      const { left, width } = box();
      return width > 0 ? Math.max(0, Math.min(1, (clientX - left) / width)) : null;
    };
    const inside = (event: PointerEvent) => {
      const { left, right, top, bottom, width } = box();
      return (
        width > 0 &&
        event.clientX >= left &&
        event.clientX <= right &&
        event.clientY >= top &&
        event.clientY <= bottom
      );
    };

    function release() {
      const id = drag?.id;
      drag = null;
      if (id !== undefined && host.hasPointerCapture?.(id)) {
        host.releasePointerCapture(id);
      }
    }
    function cancel() {
      release();
      setPreview(null);
    }

    function down(event: PointerEvent) {
      // The surface lets the pointer through; what takes it inside the surface (a mark's handle)
      // keeps its own press.
      const own =
        event.target instanceof Node && event.target !== plot && plot.contains(event.target);
      if (drag || own || !event.isPrimary || event.button !== 0 || !inside(event)) {
        return;
      }
      const at = fraction(event.clientX);
      if (at === null || !latest.current.onSelect) {
        return;
      }
      // No text selection while dragging. The click that follows a press that did not move still
      // reaches the chart: a point's click opens Explore.
      event.preventDefault();
      drag = { id: event.pointerId, from: at, startX: event.clientX, moved: false };
    }

    function move(event: PointerEvent) {
      const at = fraction(event.clientX);
      if (drag?.id === event.pointerId && at !== null) {
        if (!drag.moved && Math.abs(event.clientX - drag.startX) >= MIN_DRAG_PX) {
          drag.moved = true;
          // Held only once it is a drag, so a click keeps its own target.
          host.setPointerCapture?.(event.pointerId);
        }
        if (drag.moved) {
          setPreview({ from: Math.min(drag.from, at), to: Math.max(drag.from, at) });
        }
      }
      if (at !== null && (drag?.moved || inside(event))) {
        latest.current.onHover?.(start + (end - start) * at);
      } else if (!drag) {
        latest.current.onLeave?.();
      }
    }

    function up(event: PointerEvent) {
      if (drag?.id !== event.pointerId) {
        return;
      }
      const { from, moved } = drag;
      const at = fraction(event.clientX);
      cancel();
      if (moved && at !== null) {
        swallowClick = true;
        latest.current.onSelect?.(selectionSpan([start, end], { from, to: at }));
      }
    }

    function abort(event: PointerEvent) {
      if (drag?.id === event.pointerId) {
        cancel();
      }
    }

    // A press that never became a drag is not captured, so its release outside the chart reaches
    // only the window: it ends the press there.
    function upOutside(event: PointerEvent) {
      if (
        drag?.id === event.pointerId &&
        !(event.target instanceof Node && host.contains(event.target))
      ) {
        cancel();
      }
    }

    function leave() {
      if (!drag?.moved) {
        latest.current.onLeave?.();
      }
    }

    function escape(event: KeyboardEvent) {
      if (drag && event.key === 'Escape') {
        event.preventDefault();
        event.stopPropagation();
        cancel();
      }
    }

    // The click a finished drag ends with is not a click on a point.
    function click(event: MouseEvent) {
      if (swallowClick) {
        swallowClick = false;
        event.stopPropagation();
        event.preventDefault();
      }
    }

    host.addEventListener('pointerdown', down);
    host.addEventListener('pointermove', move);
    host.addEventListener('pointerup', up);
    host.addEventListener('pointercancel', abort);
    host.addEventListener('lostpointercapture', abort);
    host.addEventListener('pointerleave', leave);
    host.addEventListener('click', click, true);
    window.addEventListener('keydown', escape, true);
    window.addEventListener('pointerup', upOutside);
    window.addEventListener('blur', cancel);
    return () => {
      host.removeEventListener('pointerdown', down);
      host.removeEventListener('pointermove', move);
      host.removeEventListener('pointerup', up);
      host.removeEventListener('pointercancel', abort);
      host.removeEventListener('lostpointercapture', abort);
      host.removeEventListener('pointerleave', leave);
      host.removeEventListener('click', click, true);
      window.removeEventListener('keydown', escape, true);
      window.removeEventListener('pointerup', upOutside);
      window.removeEventListener('blur', cancel);
      release();
    };
  }, [surface, start, end]);

  return preview;
}
