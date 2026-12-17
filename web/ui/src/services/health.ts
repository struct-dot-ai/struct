/** A service's state, from the monitors that target it. */
export type ServiceState = 'firing' | 'recovering' | 'cantrun' | 'nodata' | 'ok';

export const STATE_WORDS: Record<ServiceState, string> = {
  firing: 'Firing',
  recovering: 'Recovering',
  cantrun: 'Can’t run',
  nodata: 'No data',
  ok: 'OK',
};

/** Worst first: the order of the tiles, and of a service's monitors. */
export const STATE_ORDER: ServiceState[] = ['firing', 'recovering', 'cantrun', 'nodata', 'ok'];

const MINUTE = 60 * 1000;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;

/** The fields of a monitor its services' states read, as the monitors list answers them. */
export type ServiceMonitorSource = {
  id: string;
  name: string;
  enabled: boolean;
  currentState: string;
  health?: { state?: string; failedChecksInARow?: number } | null;
  services?: readonly string[] | null;
};

/** The fields of an open firing a monitor's note reads, as the firings list answers them. */
export type OpenFiringSource = {
  monitorId: string;
  state: string;
  startedAt: string;
  recoveringSince?: string | null;
  missingSince?: string | null;
};

/** A turned-off monitor says nothing about its services; every other state maps to one word. */
export function monitorState(monitor: ServiceMonitorSource): ServiceState | null {
  if (!monitor.enabled) {
    return null;
  }
  if (monitor.health?.state === 'unhealthy') {
    return 'cantrun';
  }
  switch (monitor.currentState) {
    case 'firing':
      return 'firing';
    case 'recovering':
      return 'recovering';
    case 'no_data':
      return 'nodata';
    case 'evaluation_error':
    case 'unhealthy':
      return 'cantrun';
    case 'inactive':
    case 'pending':
    case 'resolved':
    case 'stale_pending':
    case 'expired':
      return 'ok';
    default:
      return 'ok';
  }
}

/** "4 min", "3 h", "2 d": how long, rounded down, never under a minute. */
export function sinceText(since: number, now: number): string {
  const elapsed = Math.max(MINUTE, now - since);
  if (elapsed < HOUR) {
    return `${Math.floor(elapsed / MINUTE)} min`;
  }
  if (elapsed < DAY) {
    return `${Math.floor(elapsed / HOUR)} h`;
  }
  return `${Math.floor(elapsed / DAY)} d`;
}

export type ServiceMonitor = {
  id: string;
  name: string;
  state: ServiceState;
  /** How long it has been in its state, or how many checks failed in a row. */
  note: string;
};

function earliest(times: Array<string | null | undefined>): number | null {
  const parsed = times.flatMap((time) => {
    const at = time ? Date.parse(time) : NaN;
    return Number.isFinite(at) ? [at] : [];
  });
  return parsed.length ? Math.min(...parsed) : null;
}

/** A monitor's note when its open firing was not among those read (more than the pages hold). */
export const TIME_UNKNOWN = 'time unknown';

function monitorNote(
  monitor: ServiceMonitorSource,
  state: ServiceState,
  open: readonly OpenFiringSource[],
  now: number,
  complete: boolean
): string {
  if (state === 'cantrun') {
    const failed = monitor.health?.failedChecksInARow ?? 0;
    return failed > 0 ? `${failed} failed ${failed === 1 ? 'check' : 'checks'}` : '';
  }
  let since: number | null = null;
  if (state === 'recovering') {
    since = earliest(open.map((firing) => firing.recoveringSince));
  } else if (state === 'nodata') {
    since = earliest(open.map((firing) => firing.missingSince ?? firing.startedAt));
  } else if (state === 'firing') {
    since = earliest(open.filter((f) => f.state === 'firing').map((firing) => firing.startedAt));
  }
  if (since !== null) {
    return sinceText(since, now);
  }
  return !complete && state !== 'ok' ? TIME_UNKNOWN : '';
}

function byState(a: ServiceMonitor, b: ServiceMonitor) {
  return (
    STATE_ORDER.indexOf(a.state) - STATE_ORDER.indexOf(b.state) || a.name.localeCompare(b.name)
  );
}

/**
 * Each service's monitors, worst first: a monitor targets the services its condition requires
 * (`services`). One that names none, or can't be read, targets no service. `complete` is false
 * when the open firings read stopped at its last page: a monitor whose firing was not read says
 * "time unknown" rather than nothing.
 */
export function monitorsByService(
  monitors: readonly ServiceMonitorSource[],
  openFirings: readonly OpenFiringSource[],
  now: number,
  complete = true
): Map<string, ServiceMonitor[]> {
  const byService = new Map<string, ServiceMonitor[]>();
  for (const monitor of monitors) {
    const state = monitorState(monitor);
    if (state === null || !monitor.services?.length) {
      continue;
    }
    const open = openFirings.filter((firing) => firing.monitorId === monitor.id);
    const entry = {
      id: monitor.id,
      name: monitor.name,
      state,
      note: monitorNote(monitor, state, open, now, complete),
    };
    for (const service of monitor.services) {
      byService.set(service, [...(byService.get(service) ?? []), entry]);
    }
  }
  for (const list of byService.values()) {
    list.sort(byState);
  }
  return byService;
}

/** A service's state is its worst monitor's; with no monitor it is OK. */
export function serviceState(monitors: readonly ServiceMonitor[] | undefined): ServiceState {
  return monitors?.[0]?.state ?? 'ok';
}
