import type { Monitor } from '../models';

export type MonitorStateKey =
  | 'firing'
  | 'recovering'
  | 'pending'
  | 'cantrun'
  | 'nodata'
  | 'evalerror'
  | 'stale'
  | 'ok'
  | 'silenced'
  | 'off';

export const MONITOR_STATE_WORDS: Record<MonitorStateKey, string> = {
  firing: 'Firing',
  recovering: 'Recovering',
  pending: 'Pending',
  cantrun: 'Can’t run',
  nodata: 'No data',
  evalerror: 'Check failed',
  stale: 'Stale',
  ok: 'OK',
  silenced: 'Silenced',
  off: 'Off',
};

/** Where a monitor sits on the Monitors tab: a tile, the Not checking card, or the table. */
export type MonitorStateGroup = 'hot' | 'broken' | 'quiet';

export const MONITOR_STATE_GROUP: Record<MonitorStateKey, MonitorStateGroup> = {
  firing: 'hot',
  recovering: 'hot',
  cantrun: 'broken',
  nodata: 'broken',
  pending: 'quiet',
  evalerror: 'quiet',
  stale: 'quiet',
  ok: 'quiet',
  silenced: 'quiet',
  off: 'quiet',
};

export const MONITOR_STATE_RANK: Record<MonitorStateKey, number> = {
  firing: 0,
  recovering: 1,
  cantrun: 2,
  nodata: 3,
  pending: 4,
  evalerror: 4,
  stale: 4,
  ok: 4,
  silenced: 5,
  off: 6,
};

/** True while a silence set on the monitor has not run out. */
export function isSilenced(
  monitor: Pick<Monitor, 'silencedUntil'>,
  now: number = Date.now()
): boolean {
  const until = monitor.silencedUntil ? Date.parse(monitor.silencedUntil) : Number.NaN;
  return Number.isFinite(until) && until > now;
}

type StateFields = Pick<
  Monitor,
  'enabled' | 'silencedUntil' | 'currentState' | 'health' | 'anomalyBandState'
>;

export function monitorStateOf(monitor: StateFields, now: number = Date.now()): MonitorStateKey {
  if (!monitor.enabled) {
    return 'off';
  }
  if (isSilenced(monitor, now)) {
    return 'silenced';
  }
  if (monitor.health?.state === 'unhealthy' || monitor.currentState === 'unhealthy') {
    return 'cantrun';
  }
  switch (monitor.currentState) {
    case 'firing':
      return 'firing';
    case 'recovering':
      return 'recovering';
    case 'no_data':
      return 'nodata';
    case 'pending':
      return 'pending';
    case 'evaluation_error':
      return 'evalerror';
    case 'inactive':
    case 'resolved':
    case 'expired':
    case 'stale_pending':
      return monitor.anomalyBandState === 'stale' ? 'stale' : 'ok';
  }
}

/** The look of a state word's dot, for monitors and for firings. */
export type StateLookKey = MonitorStateKey | 'resolved' | 'expired';

/** The word each look reads as when no other word is given. */
export const STATE_LOOK_WORDS: Record<StateLookKey, string> = {
  ...MONITOR_STATE_WORDS,
  resolved: 'Resolved',
  expired: 'Stopped reporting',
};

export function firingStateWord(firing: {
  state: string;
  endedAt?: string | null;
  recoveringSince?: string | null;
}): {
  look: StateLookKey;
  word: string;
} {
  const open = !firing.endedAt;
  switch (firing.state) {
    case 'firing':
      // A firing waiting out its recovery hold stays `firing` and carries `recoveringSince`.
      if (open && firing.recoveringSince) {
        return { look: 'recovering', word: 'Recovering' };
      }
      return open ? { look: 'firing', word: 'Firing' } : { look: 'resolved', word: 'Resolved' };
    case 'recovering':
      return { look: 'recovering', word: 'Recovering' };
    case 'pending':
      return open ? { look: 'pending', word: 'Pending' } : { look: 'resolved', word: 'Resolved' };
    case 'no_data':
      return open ? { look: 'nodata', word: 'No data' } : { look: 'resolved', word: 'Resolved' };
    case 'expired':
      return { look: 'expired', word: 'Stopped reporting' };
    case 'evaluation_error':
      return { look: 'evalerror', word: 'Check failed' };
    default:
      return { look: 'resolved', word: 'Resolved' };
  }
}
