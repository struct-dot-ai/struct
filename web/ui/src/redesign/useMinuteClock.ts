/**
 * One ticking clock for a screen whose copy is derived from "now".
 *
 * Reading `new Date()` during render looks like a clock but is not one: it
 * only advances when something else causes a render. Anywhere that stops
 * happening — a paused poll, a collapsed section, a refetch whose response is
 * structurally shared and so re-renders nothing — the derived text silently
 * freezes.
 *
 * Returned as an ISO string so it can be threaded through pure formatters and
 * asserted in tests without faking timers everywhere.
 *
 * Ticks are aligned to the wall-clock minute rather than set to a fixed 60s
 * interval, so a displayed "3m ago" turns over when the minute does instead of
 * up to 59 seconds late, and every consumer mounted at a different moment
 * agrees. One timer per hook call, so callers should read it high in the tree
 * and pass it down rather than calling it per card.
 */

import { useEffect, useState } from 'react';

const MINUTE_MS = 60_000;

export function useMinuteClock(): string {
  const [now, setNow] = useState(() => Date.now());

  useEffect(() => {
    let timeout: ReturnType<typeof setTimeout>;

    const scheduleNextTick = () => {
      const current = Date.now();
      // Time remaining in the current minute; a value landing exactly on the
      // boundary waits a full minute rather than firing in a tight loop.
      const untilNextMinute = MINUTE_MS - (current % MINUTE_MS) || MINUTE_MS;
      timeout = setTimeout(() => {
        setNow(Date.now());
        // Re-derive the delay each tick instead of using setInterval: a
        // backgrounded tab or a system sleep drifts an interval away from the
        // minute boundary permanently, where this realigns on the next tick.
        scheduleNextTick();
      }, untilNextMinute);
    };

    scheduleNextTick();
    return () => {
      clearTimeout(timeout);
    };
  }, []);

  return new Date(now).toISOString();
}
