import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useSearchParams } from 'react-router-dom';
import {
  HOUR,
  MAX_LOOKBACK,
  MIN_SPAN,
  rangeDuration,
  rangeFromDuration,
  type TimeWindow,
} from './timeWords';

/**
 * What a link holds for a page's time: a relative range that ends now (`?range=4h`) or
 * two fixed ends (`?from=…&to=…`, ISO 8601 in UTC). These are Explore's link parameters, so a link
 * carries its time from one page to another.
 */
export type TimeRangeState = { range: string } | { from: string; to: string };

export const DEFAULT_RANGE = '1h';

/** An ISO 8601 time as an instant, in UTC when it names no zone (`2026-12-08T09:00`). */
function parseLinkTime(text: string): number {
  const zoneFree = /T\d{2}:\d{2}(:\d{2}(\.\d+)?)?$/.test(text);
  return Date.parse(zoneFree ? `${text}Z` : text);
}

/**
 * The time a link asks for at `now`. Anything missing or broken is the default range, and so is a
 * fixed window that lies wholly before the last 30 days or wholly after `now`. A fixed window
 * that only overlaps them is cut to them, as a chosen one is (`stateForWindow`).
 */
export function readTimeRange(
  params: URLSearchParams,
  defaultRange = DEFAULT_RANGE,
  now = Date.now()
): TimeRangeState {
  const range = params.get('range');
  const from = params.get('from');
  const to = params.get('to');
  if (range !== null && from === null && to === null && rangeDuration(range) !== null) {
    return { range };
  }
  if (range === null && from !== null && to !== null) {
    const start = parseLinkTime(from);
    const end = parseLinkTime(to);
    if (
      !Number.isNaN(start) &&
      !Number.isNaN(end) &&
      end - start >= MIN_SPAN &&
      end > now - MAX_LOOKBACK &&
      start < now
    ) {
      return stateForWindow({ from: start, to: end }, now);
    }
  }
  return { range: defaultRange };
}

/** The link's parameters with `state` written in; the default range leaves the link without one. */
export function writeTimeRange(
  params: URLSearchParams,
  state: TimeRangeState,
  defaultRange = DEFAULT_RANGE
): URLSearchParams {
  const next = new URLSearchParams(params);
  next.delete('range');
  next.delete('from');
  next.delete('to');
  if ('range' in state) {
    if (state.range !== defaultRange) {
      next.set('range', state.range);
    }
  } else {
    next.set('from', state.from);
    next.set('to', state.to);
  }
  return next;
}

/** The window a state covers at `now`. */
export function resolveTimeRange(state: TimeRangeState, now: number): TimeWindow {
  if ('range' in state) {
    const duration = rangeDuration(state.range) ?? rangeDuration(DEFAULT_RANGE) ?? HOUR;
    return { from: now - duration, to: now };
  }
  return { from: Date.parse(state.from), to: Date.parse(state.to) };
}

/**
 * Two ends as a state at `now`: a window that ends now stays relative; anything else is fixed.
 * Both ends are kept within the last 30 days, so the window is never reversed or shorter than a
 * second.
 */
export function stateForWindow(window: TimeWindow, now: number): TimeRangeState {
  const to = Math.min(Math.max(window.to, now - MAX_LOOKBACK + MIN_SPAN), now);
  const from = Math.max(Math.min(window.from, to - MIN_SPAN), now - MAX_LOOKBACK);
  if (to >= now) {
    return { range: rangeFromDuration(to - from) };
  }
  return { from: new Date(from).toISOString(), to: new Date(to).toISOString() };
}

/** Earlier: the same length, just before. */
export function earlierWindow(window: TimeWindow, now: number): TimeRangeState {
  const span = window.to - window.from;
  const from = Math.max(window.from - span, now - MAX_LOOKBACK);
  return stateForWindow({ from, to: from + span }, now);
}

/** Later: the same length, just after, stopping at now. */
export function laterWindow(window: TimeWindow, now: number): TimeRangeState {
  const span = window.to - window.from;
  const by = Math.min(span, now - window.to);
  return stateForWindow({ from: window.from + by, to: window.to + by }, now);
}

/** Zoom out: twice as long, centred on the same moment, stopping at now and at 30 days. */
export function zoomedOutWindow(window: TimeWindow, now: number): TimeRangeState {
  const span = Math.min((window.to - window.from) * 2, MAX_LOOKBACK);
  const to = Math.min(now, window.to + (window.to - window.from) / 2);
  return stateForWindow({ from: to - span, to }, now);
}

/** Now: the same length, ending now. */
export function nowWindow(window: TimeWindow): TimeRangeState {
  return { range: rangeFromDuration(window.to - window.from) };
}

export type TimeRangeControl = {
  /** What the link holds. */
  state: TimeRangeState;
  /** The window the page reads: a relative range resolved at `now`. */
  window: TimeWindow;
  /** The moment a relative range was last resolved; Refresh moves it. */
  now: number;
  /** True while the window ends now. */
  relative: boolean;
  set: (state: TimeRangeState) => void;
  /** Two ends picked on a chart or typed in; a window that ends now becomes relative. */
  /**
   * Choose a window, read at `at` (by default now): a window that ends at `at` stays relative, so
   * words read against the bar's `now` keep meaning "the last 3 days".
   */
  setWindow: (window: TimeWindow, at?: number) => void;
  earlier: () => void;
  later: () => void;
  zoomOut: () => void;
  toNow: () => void;
  /** Resolve a relative range again at the current time, without changing the link. */
  refresh: () => void;
};

function stateKey(state: TimeRangeState) {
  return 'range' in state ? state.range : `${state.from}/${state.to}`;
}

/**
 * The page's time, kept in the link so pages share it and a link reopens it (`?range=` or
 * `?from=&to=`). Each change is a new history entry. `clear` names parameters that a new time
 * makes stale (a selected row, a page number).
 */
export function useTimeRange(
  options: { defaultRange?: string; clear?: readonly string[] } = {}
): TimeRangeControl {
  const { defaultRange = DEFAULT_RANGE, clear } = options;
  const [params, setParams] = useSearchParams();
  const state = useMemo(
    () => readTimeRange(params, defaultRange, Date.now()),
    [params, defaultRange]
  );
  const key = stateKey(state);
  const [now, setNow] = useState(() => Date.now());
  const written = useRef(key);

  // A time chosen here resolves at the moment it was chosen; one that arrives from outside (Back,
  // a link) resolves when it arrives.
  useEffect(() => {
    if (written.current !== key) {
      written.current = key;
      setNow(Date.now());
    }
  }, [key]);

  const window = useMemo(() => resolveTimeRange(state, now), [state, now]);

  const set = useCallback(
    (next: TimeRangeState) => {
      written.current = stateKey(next);
      setNow(Date.now());
      setParams((current) => {
        const updated = writeTimeRange(current, next, defaultRange);
        for (const name of clear ?? []) {
          updated.delete(name);
        }
        return updated;
      });
    },
    [clear, defaultRange, setParams]
  );

  return {
    state,
    window,
    now,
    relative: 'range' in state,
    set,
    setWindow: (next, at) => set(stateForWindow(next, at ?? Date.now())),
    earlier: () => set(earlierWindow(window, Date.now())),
    later: () => set(laterWindow(window, Date.now())),
    zoomOut: () => set(zoomedOutWindow(window, Date.now())),
    toNow: () => set(nowWindow(window)),
    refresh: () => setNow(Date.now()),
  };
}
