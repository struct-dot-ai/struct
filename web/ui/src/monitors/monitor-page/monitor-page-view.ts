import type { Monitor, MonitorFiring } from '../models';
import {
  DELIVERY_CATEGORY_TEXT,
  DELIVERY_RECEIVER_TEXT,
  deliveryProblems,
} from '../shared/deliveryProblems';
import { DAY, formatUtcTime, type TimeWindow } from '../../redesign/timeWords';
import { groupWords } from '../firing-panel/firing-link';
import { isOpenFiring, type FiringLike } from '../firing-panel/firing-view';
import { groupKey } from '../shared/monitor-series';
import { firingStateWord, type StateLookKey } from '../shared/monitor-state';
import { durationWords, utcClock } from '../shared/time';

/** The span the Firings section covers. */
export const HISTORY_SPAN = 30 * DAY;

/** A firing as the page's reads return it. */
export type HistoryFiring = FiringLike & {
  monitorId: string;
  groupDimensions?: Record<string, unknown> | null;
};

export function checkedText(
  monitor: Pick<Monitor, 'lastEvaluatedAt' | 'cadenceSeconds' | 'enabled'>,
  now: number
): string {
  const every = `every ${durationWords(monitor.cadenceSeconds * 1000)}`;
  const last = monitor.lastEvaluatedAt ? utcClock(Date.parse(monitor.lastEvaluatedAt), now) : null;
  if (!monitor.enabled) {
    return last ? `${last}, now off` : 'Off';
  }
  return last ? `${last}, ${every}` : `Not yet, ${every}`;
}

/** The note after the State word: "2 groups, 38 min" while firing; the silence's end. */
export function openNote(openFirings: readonly HistoryFiring[], now: number): string | undefined {
  const alerts = openFirings.filter((firing) => firing.state !== 'pending');
  if (alerts.length === 0) {
    return undefined;
  }
  const oldest = Math.min(...alerts.map((firing) => Date.parse(firing.startedAt)));
  const groups = new Set(alerts.map((firing) => groupKey(firing.groupDimensions)));
  const lasted = durationWords(now - oldest);
  return groups.size > 1 ? `${groups.size} groups, ${lasted}` : lasted;
}

export type MonitorBanner = {
  kind: 'cant-run' | 'band' | 'no-data' | 'delivery';
  strong: string;
  text: string;
};

/**
 * The page's banners (T:R3), most pressing first: the monitor cannot run; its anomaly band is
 * not ready; data stopped; alerts that did not reach a destination in the last 7 days.
 */
export function monitorBanners(
  monitor: Pick<Monitor, 'health' | 'enabled' | 'anomalyBandState'>,
  alerts: readonly HistoryFiring[] | undefined,
  now: number
): MonitorBanner[] {
  const banners: MonitorBanner[] = [];
  const health = monitor.health;
  if (monitor.enabled && health?.state === 'unhealthy') {
    const since = health.unhealthySince
      ? ` since ${utcClock(Date.parse(health.unhealthySince), now)}`
      : '';
    let fix = '';
    if (health.fixer === 'struct') {
      fix = ' Struct is fixing this. You don’t need to do anything.';
    } else if (health.fix) {
      fix = ` To fix it: ${health.fix}.`;
    }
    banners.push({
      kind: 'cant-run',
      strong: 'Can’t run.',
      text: `${health.lastError ?? 'Its checks fail'}${since}.${fix}`,
    });
  }

  if (monitor.anomalyBandState === 'learning') {
    banners.push({
      kind: 'band',
      strong: 'Learning.',
      text: 'At least one group has no normal band yet. A group without a band doesn’t fire until it has one.',
    });
  } else if (monitor.anomalyBandState === 'stale') {
    banners.push({
      kind: 'band',
      strong: 'Stale band.',
      text: 'At least one group’s band is more than 48 hours old. A group with a stale band doesn’t fire until its band is retrained.',
    });
  }
  const missing = (alerts ?? []).flatMap((firing) =>
    isOpenFiring(firing) && firing.missingSince ? [Date.parse(firing.missingSince)] : []
  );
  if (missing.length > 0) {
    banners.push({
      kind: 'no-data',
      strong: 'No data.',
      text: `Nothing received since ${utcClock(Math.min(...missing), now)}.`,
    });
  }
  const problems = deliveryProblems((alerts ?? []) as MonitorFiring[], now);
  if (problems.length > 0) {
    const newest = problems[0];
    const where = DELIVERY_RECEIVER_TEXT[newest.receiverType] ?? newest.receiverType;
    banners.push({
      kind: 'delivery',
      // `count` is failed sends, which can repeat for one firing: they are problems, not alerts.
      strong: `${newest.count} delivery ${newest.count === 1 ? 'problem' : 'problems'} with ${where}.`,
      text: newest.reason || DELIVERY_CATEGORY_TEXT[newest.category],
    });
  }
  return banners;
}

/** Where a span sits on the 30-day line, in percent. */
function place(from: number, to: number, window: TimeWindow) {
  const span = window.to - window.from;
  const start = Math.max(from, window.from);
  const end = Math.min(to, window.to);
  return { left: ((start - window.from) / span) * 100, width: ((end - start) / span) * 100 };
}

export type RibbonBlock = {
  id: string;
  left: number;
  width: number;
  look: StateLookKey;
  label: string;
};
export type RibbonGap = { id: string; left: number; width: number; label: string };
export type RibbonRow = {
  key: string;
  name: string;
  blocks: RibbonBlock[];
  gaps: RibbonGap[];
  open: boolean;
  latest: number;
};

export function ribbonRows(
  alerts: readonly HistoryFiring[],
  gaps: readonly HistoryFiring[],
  window: TimeWindow,
  now: number
): RibbonRow[] {
  const rows = new Map<string, RibbonRow>();
  const rowFor = (dimensions: HistoryFiring['groupDimensions']) => {
    const key = groupKey(dimensions);
    let row = rows.get(key);
    if (!row) {
      row = {
        key,
        name: groupWords(dimensions) || 'All',
        blocks: [],
        gaps: [],
        open: false,
        latest: 0,
      };
      rows.set(key, row);
    }
    return row;
  };
  for (const firing of alerts) {
    const started = Date.parse(firing.startedAt);
    const ended = firing.endedAt ? Date.parse(firing.endedAt) : now;
    if (ended < window.from || started > window.to) {
      continue;
    }
    const row = rowFor(firing.groupDimensions);
    const state = firingStateWord(firing);
    row.blocks.push({
      id: firing.id,
      ...place(started, ended, window),
      look: state.look,
      label: `${state.word}, ${formatUtcTime(started)} UTC, ${durationWords(ended - started)}`,
    });
    row.open ||= isOpenFiring(firing);
    row.latest = Math.max(row.latest, started);
  }
  const wholeMonitor: RibbonGap[] = [];
  for (const gap of gaps) {
    const started = Date.parse(gap.startedAt);
    const ended = gap.endedAt ? Date.parse(gap.endedAt) : now;
    if (ended < window.from || started > window.to) {
      continue;
    }
    const mark = {
      id: gap.id,
      ...place(started, ended, window),
      label: `Not checked, ${formatUtcTime(started)} UTC, ${durationWords(ended - started)}`,
    };
    if (groupKey(gap.groupDimensions) === '') {
      wholeMonitor.push(mark);
    } else {
      rowFor(gap.groupDimensions).gaps.push(mark);
    }
  }
  if (rows.size === 0 && wholeMonitor.length > 0) {
    rowFor(null);
  }
  for (const row of rows.values()) {
    row.gaps.push(...wholeMonitor);
  }
  return [...rows.values()].sort(
    (a, b) => Number(b.open) - Number(a.open) || b.latest - a.latest || a.name.localeCompare(b.name)
  );
}

/** Day marks under the ribbon: its start, two between, its end ("Nov 9"). */
export function ribbonTicks(
  window: TimeWindow
): Array<{ at: number; label: string; left: number }> {
  return [0, 1 / 3, 2 / 3, 1].map((share) => {
    const at = window.from + share * (window.to - window.from);
    return { at, label: formatUtcTime(at).replace(/ \d\d:\d\d$/, ''), left: share * 100 };
  });
}

/** A string that says something, trimmed; null otherwise. */
function words(value: unknown): string | null {
  return typeof value === 'string' && value.trim() ? value.trim() : null;
}

/** A Can't run episode's details (`evaluation_details.unhealthy`), open or closed; null otherwise. */
function cantRunDetails(firing: Pick<HistoryFiring, 'evaluationDetails'>) {
  const details: unknown = firing.evaluationDetails?.unhealthy;
  return typeof details === 'object' && details !== null
    ? (details as Record<string, unknown>)
    : null;
}

/**
 * A Can't run episode: open, it is stored `unhealthy`; once checks run again it is stored
 * `resolved` and keeps its `unhealthy` details, which no alert has.
 */
export function isCantRunEpisode(firing: Pick<HistoryFiring, 'evaluationDetails'>): boolean {
  return cantRunDetails(firing) !== null;
}

/** Why a check did not decide: what the marker row says. */
export function gapWhy(gap: HistoryFiring): string {
  const details = gap.evaluationDetails ?? {};
  const episode = cantRunDetails(gap);
  if (episode || gap.state === 'unhealthy') {
    const error = words(episode?.error) ?? words(details.error) ?? words(details.last_error);
    return error ? `It could not run: ${error}` : 'It could not run';
  }
  const error = words(details.error) ?? words(details.last_error);
  switch (gap.state) {
    case 'no_data':
      return 'No data arrived';
    case 'evaluation_error':
      return error ?? 'The check failed';
    default:
      return 'Not checked';
  }
}

/** The heading of the group column: the monitor's group keys, or "Group". */
export function groupHead(monitor: Pick<Monitor, 'groupByKeys'>): string {
  return monitor.groupByKeys?.length ? monitor.groupByKeys.join(', ') : 'Group';
}
