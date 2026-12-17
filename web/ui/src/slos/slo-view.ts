import { HOUR, MINUTE } from '../redesign/timeWords';
import {
  isSilenced,
  MONITOR_STATE_RANK,
  monitorStateOf,
  type MonitorStateKey,
} from '../monitors/shared/monitor-state';
import { silenceNote } from '../monitors/shared/silence';
import type { Monitor } from '../monitors/models';
import type { MonitorHealth } from '../dashboards/models';
import type { SloAlert } from '../dashboards/models';
import type { SloBudget } from '../dashboards/models';
import type { SloSummary } from '../dashboards/models';

/** Fast burn fires at this many times the rate the budget allows, slow burn at the other. */
export const FAST_BURN = 14.4;
export const SLOW_BURN = 6;

/** A percentage as the design writes it: up to three decimals, no trailing zeros (99.95, 99.9, 99). */
export function percentText(value: number): string {
  return String(Number(value.toFixed(3)));
}

/** "99.9%" and "over 30 days". */
export function objectiveParts(slo: Pick<SloSummary, 'targetPercent' | 'windowDays'>) {
  return {
    target: `${percentText(slo.targetPercent)}%`,
    window: `over ${slo.windowDays} days`,
  };
}

/**
 * What the SLO counts as good, in words: "It succeeds" or "At most 300 ms". A request of exactly
 * the threshold is good: the server counts `duration > threshold` as bad.
 */
export function goodWhenText(slo: Pick<SloSummary, 'indicator' | 'latencyThresholdMs'>): string {
  return slo.indicator === 'latency' && slo.latencyThresholdMs
    ? `At most ${slo.latencyThresholdMs.toLocaleString('en-US')} ms`
    : 'It succeeds';
}

/** "99.9% of requests to checkout-api where http.route = '/pay' succeed, over 30 days". */
export function objectiveSentence(
  slo: Pick<
    SloSummary,
    'targetPercent' | 'windowDays' | 'service' | 'filter' | 'indicator' | 'latencyThresholdMs'
  >
): string {
  const where = slo.filter ? ` where ${slo.filter}` : '';
  const good =
    slo.indicator === 'latency' && slo.latencyThresholdMs
      ? `answer in at most ${slo.latencyThresholdMs.toLocaleString('en-US')} ms`
      : 'succeed';
  return `${percentText(slo.targetPercent)}% of requests to ${slo.service}${where} ${good}, over ${slo.windowDays} days`;
}

/** A burn rate: "40.0×"; very large ones in whole numbers ("1,250×"). */
export function burnText(burn: number | null | undefined): string {
  if (burn === null || burn === undefined || !Number.isFinite(burn)) {
    return '–';
  }
  return burn >= 1000 ? `${Math.round(burn).toLocaleString('en-US')}×` : `${burn.toFixed(1)}×`;
}

/** A count in full: 86,400. */
export function countText(value: number): string {
  return Math.round(value).toLocaleString('en-US');
}

/** A duration in the design's words: "38 min", "11 h 25 min", "3 days". */
export function spanText(ms: number): string {
  const hours = ms / HOUR;
  if (hours >= 48) {
    return `${Math.round(hours / 24)} days`;
  }
  if (hours >= 1) {
    const whole = Math.floor(hours);
    const minutes = Math.round((ms - whole * HOUR) / MINUTE);
    return minutes ? `${whole} h ${minutes} min` : `${whole} h`;
  }
  return `${Math.max(1, Math.round(ms / MINUTE))} min`;
}

/**
 * What can be said of an SLO's budget. `known` is false while nothing was counted, while the read
 * failed, or before it loaded: the tab then says so, never 100% or 0%.
 */
export type BudgetView = {
  known: boolean;
  /** The read failed: the numbers are null and `error` says why. */
  failed: boolean;
  /** Budget left, from 0 to 100 (0 when over), for the bar. */
  bar: number;
  /** "62%", "<1%", "0%", or the words that stand in for a number. */
  left: string;
  /** "20% over" when the budget is spent, else null. */
  over: string | null;
  out: boolean;
  attained: string;
  burn: string;
};

export function budgetView(budget: SloBudget | undefined): BudgetView {
  const unknown = (left: string, failed = false): BudgetView => ({
    known: false,
    failed,
    bar: 0,
    left,
    over: null,
    out: false,
    attained: '–',
    burn: '–',
  });
  if (!budget) {
    return unknown('–');
  }
  if (budget.error) {
    return unknown('Could not read', true);
  }
  const left = budget.budgetLeftPercent;
  if (!budget.total || left === null || left === undefined) {
    return { ...unknown('Nothing counted yet'), burn: burnText(budget.burn1h) };
  }
  const out = left <= 0;
  let leftText = `${Math.round(left)}%`;
  if (out) {
    leftText = '0%';
  } else if (left < 1) {
    leftText = '<1%';
  }
  return {
    known: true,
    failed: false,
    bar: Math.max(0, Math.min(100, left)),
    left: leftText,
    over: out ? `${Math.max(0, Math.round(-left)).toLocaleString('en-US')}% over` : null,
    out,
    attained:
      budget.attainedPercent === null || budget.attainedPercent === undefined
        ? '–'
        : `${percentText(budget.attainedPercent)}%`,
    burn: burnText(budget.burn1h),
  };
}

/**
 * Each burn monitor's health, by monitor id, from the monitors list (the SLO read doesn't carry
 * it). `undefined` for a monitor the list doesn't hold, or before it is read.
 */
export type AlertHealth = (monitorId: string) => MonitorHealth | undefined;

const NO_HEALTH: AlertHealth = () => undefined;

/**
 * One alert's monitor state, as the Monitors tab reads a monitor: a monitor whose checks keep
 * failing can't run whatever its last state (`health`). A missing monitor can't run.
 */
export function alertStateOf(
  alert: SloAlert,
  now: number = Date.now(),
  healthOf: AlertHealth = NO_HEALTH
): MonitorStateKey {
  if (!alert.monitorId) {
    return 'cantrun';
  }
  return monitorStateOf(
    {
      enabled: alert.enabled ?? false,
      silencedUntil: alert.silencedUntil ?? null,
      currentState: (alert.state ?? 'inactive') as Monitor['currentState'],
      health: healthOf(alert.monitorId),
      anomalyBandState: undefined,
    },
    now
  );
}

const ALERT_WORDS = { fast: 'fast burn', slow: 'slow burn' } as const;

/**
 * An SLO's one state: Off when it is off, else the state of whichever burn alert needs attention
 * first (firing before recovering before no data … before OK). The note names the alert, or says
 * until when both are silenced.
 */
export function sloStateOf(
  slo: Pick<SloSummary, 'enabled' | 'alerts'>,
  now: number = Date.now(),
  healthOf: AlertHealth = NO_HEALTH
): { state: MonitorStateKey; note: string | null } {
  if (!slo.enabled) {
    return { state: 'off', note: null };
  }
  const states = slo.alerts.map((alert) => ({ alert, state: alertStateOf(alert, now, healthOf) }));
  if (states.length === 0) {
    return { state: 'cantrun', note: null };
  }
  const first = states.reduce((best, next) =>
    MONITOR_STATE_RANK[next.state] < MONITOR_STATE_RANK[best.state] ? next : best
  );
  if (first.state === 'silenced') {
    const until = states
      .map(({ alert }) => alert.silencedUntil)
      .filter((at): at is string => Boolean(at))
      .sort()[0];
    return { state: 'silenced', note: until ? silenceNote(until, now) : null };
  }
  if (first.state === 'firing' || first.state === 'recovering' || first.state === 'pending') {
    const same = states.filter(({ state }) => state === first.state).map(({ alert }) => alert.kind);
    const note = same.length > 1 ? 'fast and slow burn' : ALERT_WORDS[same[0]];
    return { state: first.state, note };
  }
  return { state: first.state, note: null };
}

/** True when the SLO's last hour burned at or past its fast alert's rate. */
export function burningFast(slo: Pick<SloSummary, 'budget' | 'alerts'>): boolean {
  const line = slo.alerts.find((alert) => alert.kind === 'fast')?.burnRate ?? FAST_BURN;
  const burn = slo.budget.error ? null : slo.budget.burn1h;
  return burn !== null && burn !== undefined && burn >= line;
}

export type SloRow = {
  slo: SloSummary;
  budget: BudgetView;
  state: MonitorStateKey;
  note: string | null;
};

/**
 * The SLOs tab's order: out of budget first, the furthest over first; then by budget
 * left, the least first; those that cannot say (nothing counted, or the read failed) last. Ties by
 * name.
 */
export function sloRank(row: Pick<SloRow, 'slo' | 'budget'>): number {
  const left = row.slo.budget.budgetLeftPercent;
  if (!row.budget.known || left === null || left === undefined) {
    return Number.POSITIVE_INFINITY;
  }
  return left;
}

export function sloRows(
  slos: readonly SloSummary[],
  query: string,
  now: number = Date.now(),
  healthOf: AlertHealth = NO_HEALTH
): SloRow[] {
  const words = query.trim().toLowerCase();
  return slos
    .filter((slo) => !words || `${slo.name} ${slo.service}`.toLowerCase().includes(words))
    .map((slo) => ({ slo, budget: budgetView(slo.budget), ...sloStateOf(slo, now, healthOf) }))
    .sort((a, b) => {
      const ra = sloRank(a);
      const rb = sloRank(b);
      if (ra !== rb) {
        return ra < rb ? -1 : 1;
      }
      return a.slo.name.localeCompare(b.slo.name);
    });
}

/** The line over the table: "2 out of budget, 1 burning fast", or null when neither. */
export function sloSummaryLine(rows: readonly SloRow[]): string | null {
  const out = rows.filter((row) => row.budget.out).length;
  const fast = rows.filter((row) => burningFast(row.slo)).length;
  const parts = [out ? `${out} out of budget` : '', fast ? `${fast} burning fast` : ''].filter(
    Boolean
  );
  return parts.length ? parts.join(', ') : null;
}

/**
 * The monitors of the SLO's alerts silenced now: what End silence ends. One alert can be silenced
 * alone (one of the two silence requests failed, or the silences end at different times).
 */
export function silencedAlertMonitors(
  slo: Pick<SloSummary, 'alerts' | 'name'>,
  now: number = Date.now()
) {
  return slo.alerts.flatMap((alert) =>
    alert.monitorId && isSilenced({ silencedUntil: alert.silencedUntil ?? null }, now)
      ? [{ id: alert.monitorId, name: alert.name ?? slo.name }]
      : []
  );
}

/** The monitor ids of an SLO's two alerts, for silences and refreshes. */
export function alertMonitors(slo: Pick<SloSummary, 'alerts' | 'name'>) {
  return slo.alerts.flatMap((alert) =>
    alert.monitorId ? [{ id: alert.monitorId, name: alert.name ?? slo.name }] : []
  );
}
