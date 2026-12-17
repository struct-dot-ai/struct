import { budgetView, countText, percentText, spanText } from './slo-view';
import { DAY } from '../redesign/timeWords';
import { starterTraces, writeExploreLink } from '../telemetry/explore-document';
import { sloRoutes } from './routes';
import { serviceClause } from '../services/documents';
import { isCantRunEpisode } from '../monitors/monitor-page/monitor-page-view';
import { durationWords, utcClock } from '../monitors/shared/time';
import type { MonitorFiringListItem } from '../monitors/models';
import type { SloAlert } from '../dashboards/models';
import type { SloDetail } from '../dashboards/models';

export type Stat = { label: string; value: string; unit?: string; note?: string; status?: boolean };

/**
 * Explore's spans of what the SLO counts, over the last day: its service's server spans (as the
 * server counts them), within its filter.
 */
export function sloExploreHref(slo: Pick<SloDetail, 'service' | 'filter'>): string {
  const document = starterTraces({ last: '24h' }, 'spans');
  const [query] = document.queries;
  // The service first and the rest in brackets: the shape Explore reads back, so its service
  // picker names the service and its filter box shows only the rest.
  const counted = "kind = 'server'";
  const rest = slo.filter ? `${counted} AND (${slo.filter})` : counted;
  const filter = `${serviceClause(slo.service)} AND (${rest})`;
  return sloRoutes.explore(writeExploreLink({ ...document, queries: [{ ...query, filter }] }));
}

type FiringRow = Pick<MonitorFiringListItem, 'state' | 'endedAt' | 'evaluationDetails'>;

const FIRED_STATES: ReadonlySet<string> = new Set(['firing', 'resolved', 'expired']);

/**
 * A Can't run episode: open, it is stored `unhealthy`; closed, `resolved` with its `unhealthy`
 * details (`isCantRunEpisode`), which no alert has.
 */
function isCantRun(firing: FiringRow): boolean {
  return firing.state === 'unhealthy' || isCantRunEpisode(firing);
}

/**
 * A row that is or was an alert, as a monitor's history keeps them (`alerts_only`,
 * `alert_row_clause`): firing, resolved and expired rows, and a pending one still open. The SLO
 * read returns its alerts' every row; the rest did not fire: data gaps, failed checks, a pending
 * that ended without firing, Can't run episodes.
 */
export function isAlertRow(firing: FiringRow): boolean {
  return (
    !isCantRun(firing) &&
    (FIRED_STATES.has(firing.state) || (firing.state === 'pending' && !firing.endedAt))
  );
}

/** A row that fired: an alert row past pending. */
export function isFiredRow(firing: FiringRow): boolean {
  return !isCantRun(firing) && FIRED_STATES.has(firing.state);
}

/** When a burn alert fired, for shading a chart: fired alert rows only. */
export function firedSpans(
  firings: readonly MonitorFiringListItem[],
  now: number
): Array<{ from: number; to: number }> {
  return firings
    .filter(isFiredRow)
    .map((firing) => ({
      from: Date.parse(firing.startedAt),
      to: firing.endedAt ? Date.parse(firing.endedAt) : now,
    }))
    .filter((span) => Number.isFinite(span.from) && Number.isFinite(span.to));
}

/** "Dec 8 14:30 UTC, for 38 min", "Dec 8 14:30 UTC, still open", or "Not in 30 days". */
export function lastFiredText(
  alert: Pick<SloAlert, 'monitorId'>,
  firings: readonly MonitorFiringListItem[],
  now: number
): string {
  const last = firings.find((firing) => firing.monitorId === alert.monitorId && isFiredRow(firing));
  if (!last) {
    return 'Not in 30 days';
  }
  const started = Date.parse(last.startedAt);
  const when = `${utcClock(started, now)} UTC`;
  if (!last.endedAt) {
    return `${when}, still open`;
  }
  return `${when}, for ${durationWords(Date.parse(last.endedAt) - started)}`;
}

/** The four numbers at the top of the page, for the budget as it reads now. */
export function sloStats(slo: SloDetail, now: number): Stat[] {
  const { budget } = slo;
  const view = budgetView(budget);
  const target = `target ${percentText(slo.targetPercent)}%`;
  const first = slo.firstCountedAt ? Date.parse(slo.firstCountedAt) : Number.NaN;
  const days = Number.isFinite(first) ? Math.floor((now - first) / DAY) : null;
  const partial =
    days !== null && days < slo.windowDays
      ? `from ${Math.max(1, days)} of ${slo.windowDays} days`
      : null;
  const burning: Stat = {
    label: 'Burning at',
    value: view.burn === '–' ? '–' : view.burn.replace('×', ''),
    unit: view.burn === '–' ? '' : '×',
    note:
      budget.burn1h === null || budget.burn1h === undefined
        ? 'nothing in the last hour'
        : 'last hour',
  };
  if (!view.known) {
    return [
      {
        label: 'Budget left',
        value: '–',
        note: view.failed ? 'could not read' : 'nothing counted yet',
      },
      { ...burning, note: view.failed ? '' : burning.note },
      { label: 'Attained', value: '–', note: target },
      { label: 'Runs out', value: '–' },
    ];
  }
  const allowed = budget.allowedBad ?? 0;
  const bad = budget.bad ?? 0;
  if (view.out) {
    return [
      { label: 'Budget left', value: '0', unit: '%', note: 'used up', status: true },
      {
        label: 'Over by',
        value: view.over?.replace('% over', '') ?? '0',
        unit: '%',
        note: `${countText(Math.max(0, bad - allowed))} failures past the budget`,
      },
      {
        label: 'Attained',
        value: view.attained.replace('%', ''),
        unit: '%',
        note: `${target}, missed`,
      },
      burning,
    ];
  }
  const exhausted = budget.exhaustedInSeconds;
  return [
    {
      label: 'Budget left',
      value: view.left.replace('%', ''),
      unit: '%',
      note: partial ?? `${countText(Math.max(0, allowed - bad))} of ${countText(allowed)} failures`,
    },
    burning,
    { label: 'Attained', value: view.attained.replace('%', ''), unit: '%', note: target },
    exhausted === null || exhausted === undefined
      ? { label: 'Runs out', value: 'Not this window' }
      : { label: 'Runs out', value: `In ${spanText(exhausted * 1000)}`, note: 'at this rate' },
  ];
}
