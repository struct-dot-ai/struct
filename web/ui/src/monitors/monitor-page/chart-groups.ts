import type { MonitorTimeseriesResult } from '../models';
import type { RangePoint } from '../../redesign/rangeChartSpec';
import { DAY, MINUTE, type TimeWindow } from '../../redesign/timeWords';
import { groupWords } from '../firing-panel/firing-link';
import { bucketPoints, groupKey, lastValue } from '../shared/monitor-series';
import { firingStateWord, type StateLookKey } from '../shared/monitor-state';
import { durationWords } from '../shared/time';
import type { HistoryFiring } from './monitor-page-view';
import type { FiringLike } from '../firing-panel/firing-view';
import type { ValueSpan } from '../shared/value-chart-spec';

/** The timeseries read refuses a window shorter or longer than these. */
const SHORTEST_READ = 5 * MINUTE;
const LONGEST_READ = 30 * DAY;

/**
 * The window the timeseries is read over: the time bar's, widened to 5 minutes if shorter, or its
 * last 30 days if longer.
 */
export function readWindow(window: TimeWindow, now: number): TimeWindow {
  const span = window.to - window.from;
  if (span > LONGEST_READ) {
    return { from: window.to - LONGEST_READ, to: window.to };
  }
  if (span >= SHORTEST_READ) {
    return window;
  }
  const to = Math.min(now, window.to + (SHORTEST_READ - (window.to - window.from)) / 2);
  return { from: to - SHORTEST_READ, to };
}

export type ChartGroup = {
  key: string;
  name: string;
  points: RangePoint[];
  look: StateLookKey;
  word: string;
  note?: string;
  spans: ValueSpan[];
};

/**
 * The value a chart shows as its latest: the last one inside the window on the axis. A read widened
 * to five minutes can hold points after a short historical window, which the chart does not show.
 */
export function visibleLast(points: readonly RangePoint[], window: TimeWindow): number | null {
  return lastValue(points.filter(({ at }) => at >= window.from && at <= window.to));
}

export function chartGroups(
  result: MonitorTimeseriesResult,
  now: number,
  alerts: readonly HistoryFiring[] = []
): ChartGroup[] {
  const grouped = Boolean(result.groups?.length);
  const known = new Map(alerts.map((firing) => [firing.id, firing]));
  const series =
    grouped && result.groups
      ? result.groups.map((group) => ({
          key: groupKey(group.groupDimensions),
          name: groupWords(group.groupDimensions),
          points: bucketPoints(group.buckets),
        }))
      : [{ key: '', name: '', points: bucketPoints(result.buckets) }];
  return series
    .map((item) => {
      const ours = (firing: { groupDimensions?: Record<string, unknown> | null }) =>
        !grouped || groupKey(firing.groupDimensions) === item.key;
      const firings = result.firings
        .filter(ours)
        .map((firing): FiringLike => known.get(firing.id) ?? firing);
      const open =
        firings.find((firing) => !firing.endedAt) ??
        alerts.find((firing) => !firing.endedAt && ours(firing));
      const state = open ? firingStateWord(open) : { look: 'ok' as const, word: 'OK' };
      return {
        ...item,
        look: state.look,
        word: state.word,
        note: open ? durationWords(now - Date.parse(open.startedAt)) : undefined,
        spans: firings.map((firing) => ({
          from: Date.parse(firing.startedAt),
          to: firing.endedAt ? Date.parse(firing.endedAt) : now,
          kind: 'firing' as const,
        })),
      };
    })
    .sort(
      (a, b) => Number(b.look !== 'ok') - Number(a.look !== 'ok') || a.name.localeCompare(b.name)
    );
}
