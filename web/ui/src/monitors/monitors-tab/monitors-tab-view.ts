import type { Monitor, MonitorFiringListItem, MonitorKind } from '../models';
import { KIND_WORDS } from '../shared/monitor-facts';
import {
  MONITOR_STATE_GROUP,
  MONITOR_STATE_RANK,
  monitorStateOf,
  type MonitorStateKey,
} from '../shared/monitor-state';
import { silenceNote } from '../shared/silence';
import { durationWords, utcClock } from '../shared/time';

export const STATE_FILTERS = [
  'all',
  'firing',
  'recovering',
  'pending',
  'evalerror',
  'stale',
  'notchecking',
  'ok',
  'silenced',
  'off',
] as const;
export type StateFilter = (typeof STATE_FILTERS)[number];

export const STATE_FILTER_LABELS: Record<StateFilter, string> = {
  all: 'All',
  firing: 'Firing',
  recovering: 'Recovering',
  pending: 'Pending',
  evalerror: 'Check failed',
  stale: 'Stale',
  notchecking: 'Not checking',
  ok: 'OK',
  silenced: 'Silenced',
  off: 'Off',
};

export const KIND_FILTERS = ['all', 'metrics', 'logs', 'traces', 'slo', 'synthetic'] as const;
export type KindFilter = (typeof KIND_FILTERS)[number];

/** The kinds' own words, the ones every monitor surface uses, and All. */
export const KIND_FILTER_LABELS: Record<KindFilter, string> = { all: 'All', ...KIND_WORDS };

const ALWAYS_OFFERED: readonly KindFilter[] = ['all', 'metrics', 'logs', 'traces'];

export type MonitorsFilters = { q: string; state: StateFilter; kind: KindFilter; review: boolean };

export const NO_FILTERS: MonitorsFilters = { q: '', state: 'all', kind: 'all', review: false };

/** The filters live in the link: `?q=`, `?state=`, `?kind=`, `?review=1`. */
export function readFilters(params: URLSearchParams): MonitorsFilters {
  const state = params.get('state');
  const kind = params.get('kind');
  return {
    q: params.get('q') ?? '',
    state: STATE_FILTERS.find((value) => value === state) ?? 'all',
    kind: KIND_FILTERS.find((value) => value === kind) ?? 'all',
    review: params.get('review') === '1',
  };
}

export function writeFilters(
  params: URLSearchParams,
  changes: Partial<MonitorsFilters>
): URLSearchParams {
  const next = new URLSearchParams(params);
  const set = (name: string, value: string | null) => {
    if (value) {
      next.set(name, value);
    } else {
      next.delete(name);
    }
  };
  if (changes.q !== undefined) {
    set('q', changes.q);
  }
  if (changes.state !== undefined) {
    set('state', changes.state === 'all' ? null : changes.state);
  }
  if (changes.kind !== undefined) {
    set('kind', changes.kind === 'all' ? null : changes.kind);
  }
  if (changes.review !== undefined) {
    set('review', changes.review ? '1' : null);
  }
  return next;
}

export function hasFilters(filters: MonitorsFilters): boolean {
  return (
    filters.q.trim() !== '' || filters.state !== 'all' || filters.kind !== 'all' || filters.review
  );
}

export type MonitorView = { monitor: Monitor; state: MonitorStateKey };

/** Search reads the name, the description and the services a monitor watches. */
export function matchesSearch(monitor: Monitor, q: string): boolean {
  const needle = q.trim().toLowerCase();
  if (!needle) {
    return true;
  }
  return [monitor.name, monitor.description ?? '', ...(monitor.services ?? [])].some((text) =>
    text.toLowerCase().includes(needle)
  );
}

export function matchesState(state: MonitorStateKey, filter: StateFilter): boolean {
  if (filter === 'all') {
    return true;
  }
  if (filter === 'notchecking') {
    return state === 'cantrun' || state === 'nodata';
  }
  return state === filter;
}

function matchesKind(kind: MonitorKind | null | undefined, filter: KindFilter): boolean {
  return filter === 'all' || kind === filter;
}

function needsReview(monitor: Monitor): boolean {
  return (monitor.reviewReasons ?? []).length > 0;
}

export function compareViews(a: MonitorView, b: MonitorView): number {
  return (
    MONITOR_STATE_RANK[a.state] - MONITOR_STATE_RANK[b.state] ||
    a.monitor.name.localeCompare(b.monitor.name, 'en', { sensitivity: 'base' })
  );
}

export type MonitorsView = {
  /** Firing and recovering: a tile each. */
  hot: MonitorView[];
  /** Can’t run and No data: the Not checking card. */
  broken: MonitorView[];
  /** Everything else: the table. */
  quiet: MonitorView[];
  /** How many monitors need review, whatever the filters. */
  reviewCount: number;
  /** For the State menu: how many match each choice with the other filters applied. */
  stateCounts: Record<StateFilter, number>;
  /** For the Kind menu, likewise, and which kinds to offer. */
  kindCounts: Record<KindFilter, number>;
  kinds: KindFilter[];
};

export function buildMonitorsView(
  monitors: readonly Monitor[],
  filters: MonitorsFilters,
  now: number = Date.now()
): MonitorsView {
  const views = monitors.map((monitor) => ({ monitor, state: monitorStateOf(monitor, now) }));
  const stateCounts = Object.fromEntries(STATE_FILTERS.map((value) => [value, 0])) as Record<
    StateFilter,
    number
  >;
  const kindCounts = Object.fromEntries(KIND_FILTERS.map((value) => [value, 0])) as Record<
    KindFilter,
    number
  >;
  const hot: MonitorView[] = [];
  const broken: MonitorView[] = [];
  const quiet: MonitorView[] = [];
  const present = new Set<KindFilter>(ALWAYS_OFFERED);

  for (const view of views) {
    const { monitor, state } = view;
    if (monitor.kind) {
      present.add(monitor.kind);
    }
    const searched = matchesSearch(monitor, filters.q) && (!filters.review || needsReview(monitor));
    if (!searched) {
      continue;
    }
    if (matchesKind(monitor.kind, filters.kind)) {
      for (const value of STATE_FILTERS) {
        if (matchesState(state, value)) {
          stateCounts[value] += 1;
        }
      }
    }
    if (matchesState(state, filters.state)) {
      kindCounts.all += 1;
      if (monitor.kind) {
        kindCounts[monitor.kind] += 1;
      }
    }
    if (!matchesKind(monitor.kind, filters.kind) || !matchesState(state, filters.state)) {
      continue;
    }
    const group = MONITOR_STATE_GROUP[state];
    if (group === 'hot') {
      hot.push(view);
    } else if (group === 'broken') {
      broken.push(view);
    } else {
      quiet.push(view);
    }
  }

  return {
    hot: hot.sort(compareViews),
    broken: broken.sort(compareViews),
    quiet: quiet.sort(compareViews),
    reviewCount: monitors.filter(needsReview).length,
    stateCounts,
    kindCounts,
    kinds: KIND_FILTERS.filter((value) => present.has(value)),
  };
}

const OPEN_ALERT_STATES = new Set(['firing', 'recovering']);

export function stateNote(
  view: MonitorView,
  openFirings: readonly MonitorFiringListItem[] = [],
  now: number = Date.now(),
  complete = true
): string | null {
  const { monitor, state } = view;
  switch (state) {
    case 'firing': {
      const alerts = openFirings.filter((firing) => OPEN_ALERT_STATES.has(firing.state));
      if (alerts.length === 0) {
        return null;
      }
      const lasted = durationWords(now - Date.parse(alerts[0].startedAt));
      const groups = new Set(alerts.map((firing) => firing.fingerprint)).size;
      return groups > 1 ? `${groups} groups, ${lasted}` : lasted;
    }
    case 'recovering': {
      const clearing = openFirings.filter(
        (item) => item.state === 'recovering' || item.recoveringSince
      );
      const hold = monitor.recoveryForSeconds ?? 0;
      if (clearing.length === 0) {
        return null;
      }
      if (complete && clearing.length === 1) {
        if (hold <= 0) {
          return null;
        }
        const clear = Math.min(clearing[0].recoveryClearSeconds ?? 0, hold);
        return `clear ${durationWords(clear * 1000)} of ${durationWords(hold * 1000)}`;
      }
      const groups = `${complete ? '' : 'at least '}${clearing.length} ${clearing.length === 1 ? 'group' : 'groups'} clearing`;
      return hold > 0 ? `${groups}, hold ${durationWords(hold * 1000)}` : groups;
    }
    case 'cantrun': {
      const failed = monitor.health?.failedChecksInARow ?? 0;
      return failed > 0 ? `${failed} failed ${failed === 1 ? 'check' : 'checks'}` : null;
    }
    case 'nodata': {
      const missing = openFirings.find((firing) => firing.state === 'no_data');
      return missing ? durationWords(now - Date.parse(missing.startedAt)) : null;
    }
    case 'silenced':
      return monitor.silencedUntil ? silenceNote(monitor.silencedUntil, now) : null;
    case 'off': {
      // Turning off closes its firings; any still open were left by a close that failed after the

      const open = openFirings.length;
      return open > 0 ? `${open} ${open === 1 ? 'firing' : 'firings'} still open` : null;
    }
    case 'pending':
    case 'evalerror':
    case 'stale':
    case 'ok':
      return null;
  }
}

export function notCheckingWhy(
  view: MonitorView,
  openFirings: readonly MonitorFiringListItem[] = [],
  now: number = Date.now()
): string | null {
  if (view.state === 'cantrun') {
    return view.monitor.health?.lastError?.trim() || view.monitor.health?.fix?.trim() || null;
  }
  const missing = openFirings.find((firing) => firing.state === 'no_data');
  return missing ? `Nothing received since ${utcClock(Date.parse(missing.startedAt), now)}` : null;
}
