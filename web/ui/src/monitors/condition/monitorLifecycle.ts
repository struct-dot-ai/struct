import type { Monitor } from '../models';

export function isRecoveringMonitor(monitor: Monitor): boolean {
  return monitor.currentState === 'recovering';
}

/**
 * How often a live view of an open firing refreshes (the chart, and a recovering monitor's
 * state and hold progress): the monitor's cadence, but at most every 15 s.
 */
export function liveRefreshMs(monitor: Monitor): number {
  return Math.max(15_000, (monitor.cadenceSeconds ?? 60) * 1000);
}
