import type { ListMonitorFiringsParams, MonitorFiringListItem } from '../models';
import { DAY, MINUTE, type TimeWindow } from '../../redesign/timeWords';
import { howItEnded, readFiringFacts, type FiringLike } from '../firing-panel/firing-view';
import { firingStateWord, type StateLookKey } from '../shared/monitor-state';

export const FIRING_STATE_FILTERS = ['all', 'firing', 'nodata', 'resolved', 'expired'] as const;
export type FiringStateFilter = (typeof FIRING_STATE_FILTERS)[number];

export const FIRING_STATE_LABELS: Record<FiringStateFilter, string> = {
  all: 'All',
  firing: 'Firing',
  nodata: 'No data',
  resolved: 'Resolved',
  expired: 'Stopped reporting',
};

export const FIRING_SEVERITY_FILTERS = ['all', 'critical', 'warning', 'info'] as const;
export type FiringSeverityFilter = (typeof FIRING_SEVERITY_FILTERS)[number];

export const FIRING_SEVERITY_LABELS: Record<FiringSeverityFilter, string> = {
  all: 'All',
  critical: 'Critical',
  warning: 'Warning',
  info: 'Info',
};

export type FiringsFilters = {
  q: string;
  state: FiringStateFilter;
  severity: FiringSeverityFilter;
};

export const NO_FIRINGS_FILTERS: FiringsFilters = { q: '', state: 'all', severity: 'all' };

/** Rows on one page of the table. */
export const FIRINGS_PAGE_SIZE = 50;

export const FIRINGS_SLICES = 84;

export const MIN_FIRINGS_RANGE = 30 * MINUTE;

/** The page parameter, and the panel's: `?firing=<monitorId>:<firingId>`. */
export const FIRINGS_PAGE_PARAM = 'page';
export const FIRINGS_PANEL_PARAM = 'firing';

function pick<T extends string>(value: string | null, allowed: readonly T[], fallback: T): T {
  return value && (allowed as readonly string[]).includes(value) ? (value as T) : fallback;
}

/** The tab's filters from the link (`q`, `state`, `severity`); an unknown value reads as All. */
export function readFiringsFilters(params: URLSearchParams): FiringsFilters {
  return {
    q: params.get('q') ?? '',
    state: pick(params.get('state'), FIRING_STATE_FILTERS, 'all'),
    severity: pick(params.get('severity'), FIRING_SEVERITY_FILTERS, 'all'),
  };
}

/** The link with the filters changed; a change of filter goes back to the first page. */
export function writeFiringsFilters(
  params: URLSearchParams,
  changes: Partial<FiringsFilters>
): URLSearchParams {
  const next = new URLSearchParams(params);
  const merged = { ...readFiringsFilters(params), ...changes };
  const set = (name: string, value: string, empty: string) => {
    if (value === empty) {
      next.delete(name);
    } else {
      next.set(name, value);
    }
  };
  set('q', merged.q, '');
  set('state', merged.state, 'all');
  set('severity', merged.severity, 'all');
  next.delete(FIRINGS_PAGE_PARAM);
  return next;
}

export function hasFiringsFilters(filters: FiringsFilters): boolean {
  return filters.q.trim() !== '' || filters.state !== 'all' || filters.severity !== 'all';
}

/** The page number in the link, from 1. */
export function readFiringsPage(params: URLSearchParams): number {
  const page = Number(params.get(FIRINGS_PAGE_PARAM));
  return Number.isInteger(page) && page > 1 ? page : 1;
}

/** The read's filters (the list and the counts take the same ones, with the same defaults). */
export type FiringsQuery = Omit<ListMonitorFiringsParams, 'limit' | 'offset' | 'monitor_id'>;

export function firingsQuery(filters: FiringsFilters, window: TimeWindow): FiringsQuery {
  const query: FiringsQuery = {
    since: new Date(window.from).toISOString(),
    until: new Date(window.to).toISOString(),
    open_only: false,
    alerts_only: true,
    include_deleted: true,
  };
  switch (filters.state) {
    case 'all':
      query.state = ['firing', 'resolved', 'expired'];
      break;
    case 'firing':
    case 'nodata':
      query.state = ['firing'];
      query.open_only = true;
      query.no_data_alert = filters.state === 'nodata';
      break;
    case 'resolved':
      query.state = ['resolved'];
      break;
    case 'expired':
      query.state = ['expired'];
      break;
  }
  if (filters.severity !== 'all') {
    query.severity = [filters.severity];
  }
  const q = filters.q.trim();
  if (q) {
    query.q = q.slice(0, 200);
  }
  return query;
}

/** Seconds per slice: about 84 slices over the window, whole minutes, within the read's bounds. */
export function sliceSeconds(window: TimeWindow): number {
  const seconds = Math.ceil((window.to - window.from) / FIRINGS_SLICES / 1000 / 60) * 60;
  return Math.min(86_400, Math.max(60, seconds));
}

/** A dragged range, at least 30 minutes wide (widened about its middle) and inside the window. */
export function brushedWindow(picked: TimeWindow, within: TimeWindow): TimeWindow {
  let { from, to } = picked;
  if (to - from < MIN_FIRINGS_RANGE) {
    const middle = (from + to) / 2;
    from = middle - MIN_FIRINGS_RANGE / 2;
    to = middle + MIN_FIRINGS_RANGE / 2;
  }
  if (from < within.from) {
    to += within.from - from;
    from = within.from;
  }
  if (to > within.to) {
    from = Math.max(within.from, from - (to - within.to));
    to = within.to;
  }
  return { from: Math.round(from), to: Math.round(to) };
}

const MONTH_DAY = new Intl.DateTimeFormat('en-US', {
  month: 'short',
  day: 'numeric',
  timeZone: 'UTC',
});
const MONTH_DAY_YEAR = new Intl.DateTimeFormat('en-US', {
  month: 'short',
  day: 'numeric',
  year: 'numeric',
  timeZone: 'UTC',
});

/** A day's heading in the table, in UTC: "Today, Dec 8", "Yesterday, Dec 7", "Dec 6". */
export function firingDayLabel(at: number, now: number): string {
  const day = Math.floor(at / DAY);
  const today = Math.floor(now / DAY);
  const sameYear = new Date(at).getUTCFullYear() === new Date(now).getUTCFullYear();
  const date = (sameYear ? MONTH_DAY : MONTH_DAY_YEAR).format(new Date(at));
  if (day === today) {
    return `Today, ${date}`;
  }
  if (day === today - 1) {
    return `Yesterday, ${date}`;
  }
  return date;
}

/** The rows of one page under their days, newest first as the read returns them. */
export function firingsByDay<T extends Pick<MonitorFiringListItem, 'startedAt'>>(
  firings: readonly T[],
  now: number
): Array<{ day: string; firings: T[] }> {
  const days: Array<{ day: string; firings: T[] }> = [];
  for (const firing of firings) {
    const day = firingDayLabel(Date.parse(firing.startedAt), now);
    const last = days[days.length - 1];
    if (last?.day === day) {
      last.firings.push(firing);
    } else {
      days.push({ day, firings: [firing] });
    }
  }
  return days;
}

function details(
  firing: Pick<MonitorFiringListItem, 'evaluationDetails'>
): Record<string, unknown> {
  return firing.evaluationDetails ?? {};
}

/** Whether the firing opened because data stopped (`no_data_alert`, or a floor's silence). */
export function isNoDataAlert(firing: Pick<MonitorFiringListItem, 'evaluationDetails'>): boolean {
  const facts = details(firing);
  return facts.no_data_alert === true || facts.floor_silence === true;
}

/**
 * Whether an open row is an alert firing now: a `firing` row, its No data and its recovery hold
 * (`recoveringSince`) included, as the server's alert rows count it. Not a pending row waiting out
 * its hold, a data gap, a failed check or an unhealthy episode, which an open read also returns.
 */
export function isFiringNow(
  firing: Pick<MonitorFiringListItem, 'state' | 'endedAt' | 'evaluationDetails'>
): boolean {
  return !firing.endedAt && firing.state === 'firing' && !('unhealthy' in details(firing));
}

/** A row's state word: an open firing that opened because data stopped reads "No data". */
export function firingRowState(
  firing: Pick<MonitorFiringListItem, 'state' | 'endedAt' | 'evaluationDetails'>
): { look: StateLookKey; word: string } {
  if (!firing.endedAt && firing.state === 'firing' && isNoDataAlert(firing)) {
    return { look: 'nodata', word: 'No data' };
  }
  return firingStateWord(firing);
}

const NUMBER = new Intl.NumberFormat('en-US', { maximumFractionDigits: 2 });

/**
 * The worst value it reached (`facts.peak`), "No data" for a firing about missing data. `format`
 * is the monitor's own (`monitorValueFormatter`), so the table and the firing panel write it alike
 * ("9.6%"); without the monitor, a plain number.
 */
export function firingPeak(
  firing: Pick<MonitorFiringListItem, 'evaluationDetails'>,
  format: (value: number) => string = (value) => NUMBER.format(value)
): string {
  if (isNoDataAlert(firing)) {
    return 'No data';
  }
  const { peak } = readFiringFacts({
    id: '',
    state: '',
    startedAt: '',
    evaluationDetails: firing.evaluationDetails,
  });
  return peak === null ? '' : format(peak);
}

/**
 * How a closed firing ended, in the firing panel's words (the same reading of the reason the
 * server stored); empty while it is open.
 */
export function firingEnding(firing: FiringLike): string {
  return howItEnded(firing) ?? '';
}

/** The group a firing is about (its `group by` values), or empty for the whole monitor. */
export function firingGroup(firing: Pick<MonitorFiringListItem, 'groupDimensions'>): string {
  return Object.values(firing.groupDimensions ?? {})
    .map((value) => (typeof value === 'string' ? value : JSON.stringify(value)))
    .filter(Boolean)
    .join(' · ');
}

/** The panel's link value for one firing, and back. */
export function firingPanelValue(monitorId: string, firingId: string): string {
  return `${monitorId}:${firingId}`;
}

export function readFiringPanelValue(
  value: string | null
): { monitorId: string; firingId: string } | null {
  if (!value) {
    return null;
  }
  const at = value.indexOf(':');
  if (at <= 0 || at === value.length - 1) {
    return null;
  }
  return { monitorId: value.slice(0, at), firingId: value.slice(at + 1) };
}

/** The foot's words: "12 firings, 3 still open". */
export function firingsCountText(total: number, open: number): string {
  const count = total.toLocaleString('en-US');
  return `${count} ${total === 1 ? 'firing' : 'firings'}, ${open.toLocaleString('en-US')} still open`;
}
