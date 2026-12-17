/**
 * Follows the width of the column a chart sits in, for layout.
 *
 * A chart is laid out at its column's width, and its
 * height follows from that width. So the page can react to the chart: a
 * scrollbar, or a rail shown while the page overflows, narrows the column,
 * which makes the chart shorter, which takes the scrollbar away, and so on.
 * This follows real resizes and stops those loops.
 */

/** How long a column must hold still before the chart is laid out again. */
export const COLUMN_SETTLE_MS = 150;

/**
 * A column that grows back to a width the chart had, this soon after the
 * chart was laid out narrower, by no more than a scrollbar's width, is a
 * flip, not a resize: a scrollbar that the chart's own height brings and
 * takes away. Following it would lay the chart out again and again, so the
 * chart keeps the narrower width.
 */
export const FLIP_WINDOW_MS = 1000;

/**
 * The widest jump that counts as a flip. Scrollbars are 8 to 17 px wide in
 * current browsers; 40 leaves room for wide custom ones. A sidebar, a panel
 * or browser zoom moves the column further than that, so it is followed.
 */
export const MAX_FLIP_PX = 40;

/** How many earlier widths are remembered to spot a flip. */
const FLIP_MEMORY = 3;

/**
 * The backstop against any other loop: when the column goes back to the
 * same wider width from the same narrower one `LOOP_RETURNS` times within
 * `LOOP_WINDOW_MS`, the chart keeps the narrower width, whatever the jump
 * and whatever window resizes came between. That catches a flip wider than
 * a scrollbar (a side rail shown while the page overflows) and flips that
 * arrive as window resizes (a chart in an iframe sized to its content).
 *
 * A person toggling a panel or zooming back and forth quickly looks the
 * same, so the lock never lasts: after a wait, with the column at the wider
 * width, the chart tries that width. If the same pair comes back within
 * `LOOP_WINDOW_MS` of the try, it is still looping, and the chart keeps the
 * narrower width for twice the wait (see `LOOP_RETRY_MAX_MS`). If the wider
 * width holds, the chart stays at full width.
 */
export const LOOP_RETURNS = 3;
export const LOOP_WINDOW_MS = 3000;

/**
 * The longest wait between tries of the wider width: 3, 6, 12 and 24 s,
 * then every 30 s. A real loop redraws twice per try; a person's charts
 * come back within one wait of their last toggle.
 */
export const LOOP_RETRY_MAX_MS = 30_000;

/** After this long with no column going back and forth, the wait starts again at 3 s. */
export const LOOP_QUIET_MS = 60_000;

/**
 * Keeps the chart at `width` while the column is up to `span` px wider.
 * - `flip`: a scrollbar flip; a window resize ends it;
 * - `loop`: the loop backstop; it tries the wider width after the wait.
 *   Only that, or the column moving outside the span, ends it.
 */
type ColumnLock = { width: number; span: number; kind: 'flip' | 'loop'; at: number };

/** A pair of widths the column went back and forth between. */
type WidthPair = { narrow: number; wide: number };

function samePair(a: WidthPair, b: WidthPair): boolean {
  return Math.abs(a.narrow - b.narrow) <= 1 && Math.abs(a.wide - b.wide) <= 1;
}

function inPair(width: number, pair: WidthPair): boolean {
  return width >= pair.narrow - 1 && width <= pair.wide + 1;
}

/**
 * Follows a column's width for layout: the first width at once, later ones
 * once the column has held still for `COLUMN_SETTLE_MS`.
 * - A flip (A → B → A, see `FLIP_WINDOW_MS` and `MAX_FLIP_PX`) locks the
 *   chart at the narrower width until a real resize: a change beyond the
 *   flip, or a window resize. A window resize (which fires before the
 *   column reports its new width) also means the next width is never taken
 *   for a flip, and the latest width is applied again.
 * - A loop (see `LOOP_RETURNS`) locks the chart at the narrower width. A
 *   window resize doesn't end it; the column moving outside the loop's two
 *   widths does, and so does a try of the wider width (`LOOP_RETRY_MAX_MS`).
 *
 * Returns a function that stops following.
 */
export function followColumn(element: HTMLElement, apply: (width: number) => void): () => void {
  let applied: number | null = null;
  let appliedAt = 0;
  let earlier: number[] = [];
  let lock: ColumnLock | null = null;
  // When the column went back to a wider width it had, and from what.
  let returns: Array<WidthPair & { at: number }> = [];
  let lastReturnAt = Number.NEGATIVE_INFINITY;
  // The pair of the loop being backed off from, the wait before its next
  // try of the wider width, and that try (the pair, and when).
  let loopPair: WidthPair | null = null;
  let retryWait = LOOP_WINDOW_MS;
  let tried: (WidthPair & { at: number }) | null = null;
  // The last width the column reported, applied or not.
  let latest: number | null = null;
  let windowResizedAt = Number.NEGATIVE_INFINITY;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let retryTimer: ReturnType<typeof setTimeout> | undefined;

  const set = (width: number) => {
    if (applied !== null) {
      earlier = [...earlier, applied].slice(-FLIP_MEMORY);
    }
    applied = width;
    appliedAt = Date.now();
    apply(width);
  };
  const resetBackoff = () => {
    loopPair = null;
    retryWait = LOOP_WINDOW_MS;
    tried = null;
  };
  // A loop lock's try of the wider width, when the column is there.
  const tryWider = () => {
    if (lock?.kind !== 'loop' || latest === null) {
      return;
    }
    const wide = lock.width + lock.span;
    if (Math.abs(latest - wide) > 1) {
      return;
    }
    tried = { narrow: lock.width, wide: latest, at: Date.now() };
    lock = null;
    returns = [];
    set(latest);
  };
  const lockLoop = (pair: WidthPair) => {
    loopPair = pair;
    lock = { width: pair.narrow, span: pair.wide - pair.narrow, kind: 'loop', at: Date.now() };
    clearTimeout(retryTimer);
    retryTimer = setTimeout(tryWider, retryWait);
  };
  const settle = (width: number) => {
    if (applied === null) {
      set(width);
      return;
    }
    if (width === applied) {
      return;
    }
    const now = Date.now();
    if (loopPair !== null && !inPair(width, loopPair)) {
      // A width outside the loop: whatever it was, it is over.
      resetBackoff();
    }
    if (tried !== null && now - tried.at >= LOOP_WINDOW_MS) {
      // The last try held: the loop was a person, and they stopped.
      resetBackoff();
    }
    if (lock !== null) {
      if (width >= lock.width && width <= lock.width + lock.span) {
        if (lock.kind === 'loop' && now - lock.at >= retryWait) {
          tryWider();
        }
        return;
      }
      lock = null;
      clearTimeout(retryTimer);
    }
    const goesBack = width > applied && earlier.some((seen) => Math.abs(seen - width) <= 1);
    if (goesBack) {
      const pair = { narrow: applied, wide: width };
      if (now - lastReturnAt > LOOP_QUIET_MS) {
        retryWait = LOOP_WINDOW_MS;
      }
      lastReturnAt = now;
      // A scrollbar flip gets the flip lock, even when it comes back from a
      // try: the page settles with that, so it isn't loop evidence. It
      // doesn't count toward `LOOP_RETURNS`, and a try it comes back from
      // ends the backoff.
      const flipsBack =
        windowResizedAt < appliedAt &&
        width - applied <= MAX_FLIP_PX &&
        now - appliedAt < FLIP_WINDOW_MS;
      if (flipsBack) {
        if (tried !== null && samePair(tried, pair)) {
          resetBackoff();
        }
        lock = { width: applied, span: width - applied, kind: 'flip', at: now };
        return;
      }
      if (tried !== null && samePair(tried, pair)) {
        // Back from the try: still looping, so wait twice as long this time.
        tried = null;
        retryWait = Math.min(retryWait * 2, LOOP_RETRY_MAX_MS);
        lockLoop(pair);
        return;
      }
      returns = [...returns.filter(({ at }) => now - at < LOOP_WINDOW_MS), { ...pair, at: now }];
      if (returns.filter((seen) => samePair(seen, pair)).length >= LOOP_RETURNS) {
        lockLoop(pair);
        return;
      }
    }
    set(width);
  };
  const settleLater = () => {
    clearTimeout(timer);
    timer = setTimeout(() => {
      if (latest !== null) {
        settle(latest);
      }
    }, COLUMN_SETTLE_MS);
  };

  // The layout width, which ignores CSS transforms (a dialog's zoom-in).
  const measured = element.clientWidth;
  if (measured > 0) {
    latest = measured;
    set(measured);
  }
  if (typeof ResizeObserver === 'undefined') {
    return () => undefined;
  }
  const onWindowResize = () => {
    if (lock?.kind === 'flip') {
      lock = null;
    }
    windowResizedAt = Date.now();
    settleLater();
  };
  window.addEventListener('resize', onWindowResize);
  const observer = new ResizeObserver((entries) => {
    const width = Math.floor(entries[entries.length - 1]?.contentRect.width ?? 0);
    if (width <= 0) {
      return;
    }
    latest = width;
    if (applied === null) {
      set(width);
      return;
    }
    settleLater();
  });
  observer.observe(element);
  return () => {
    clearTimeout(timer);
    clearTimeout(retryTimer);
    observer.disconnect();
    window.removeEventListener('resize', onWindowResize);
  };
}
