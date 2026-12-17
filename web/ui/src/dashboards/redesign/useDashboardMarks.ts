import { useMemo } from 'react';
import { useQuery } from '@tanstack/react-query';
import { durationSeconds } from '../../charts/telemetry-chart-time';
import { type TimeMark, utcLabel, utcSpanLabel } from '../../charts/time-overlay/time-marks';
import type { TimeRange } from '../dashboard-v1';
import { deployReadWindow, deploysIn } from '../deploys';
import { RouteBuilder } from '../routes';
import type { MarkKinds } from './DashboardInteractionContext';
import type { DashboardActionRequest } from '../actions/dashboard-actions';
import type { DeploymentHistory } from '../models';
import type { MonitorFiring } from '../../monitors/models';
import type { MonitorFiringPage } from '../../monitors/models';

/** How many deployment records, and how many firings, the page reads for its window. */
export const MARK_LIMIT = 50;

/**
 * What the info mark beside **Marks** says when a read held more than it returned; nothing when
 * none did. Deploys are read as records, several to a deploy, so their cut has no count.
 */
export function marksCapNote(more: { deploys: boolean; firings: boolean }) {
  const capped = [more.deploys ? 'deploys' : '', more.firings ? `${MARK_LIMIT} firings` : '']
    .filter(Boolean)
    .join(' and ');
  return capped ? `Only the newest ${capped} in this range are marked.` : '';
}

/** The states of a firing record that mean its monitor fired. */

/**
 * How long before the window a firing may have started and still be marked, while it fired into
 * the window: the route bounds when a firing started, so a zoom into an incident keeps its firing.
 */
export const FIRING_LOOKBACK_MS = 86_400_000;

/** The window's two ends, a relative one ending now. */
export function markWindow(time: TimeRange, now: number) {
  if (time.range !== undefined) {
    return {
      since: new Date(now - durationSeconds(time.range) * 1000).toISOString(),
      until: new Date(now).toISOString(),
    };
  }
  return { since: time.from, until: time.to };
}

/**
 * One mark for each deploy that started in the window `from` to `to`, at its first record, however
 * many records it arrived as; its time runs to its last record when they are a minute
 * or more apart. `history` is the read `deployReadWindow` asks for.
 */
export function deployMarks(
  history: DeploymentHistory | undefined,
  from: number,
  to: number
): TimeMark[] {
  return deploysIn(history?.deployments ?? [], history?.hasMore === true, from, to).map(
    (deploy) => ({
      key: `deploy:${deploy.id}`,
      kind: 'deploy' as const,
      at: deploy.at,
      name: `${deploy.repository} ${deploy.sha.slice(0, 7)} to ${deploy.environment}`,
      when: `${deploy.failed ? 'Deploy failed' : 'Deployed'} ${
        deploy.last - deploy.at >= 60_000
          ? utcSpanLabel(deploy.at, deploy.last)
          : utcLabel(deploy.at)
      }`,
    })
  );
}

/** Why a record was closed: `checks_succeeded` closes an unhealthy episode once checks pass again. */
const HEALED = 'checks_succeeded';

function healedEpisode(firing: MonitorFiring) {
  const details = (firing.evaluationDetails ?? {}) as Record<string, unknown>;
  // `unhealthy` stays on an episode however it closes (checks passing, by hand, the monitor off).
  return (
    Boolean(details.unhealthy) ||
    details.resolved_reason === HEALED ||
    details.resolvedReason === HEALED
  );
}

/**
 * Whether a record shows that its monitor fired. Firing or recovering now does; a closed record
 * (resolved, expired) does only if it went through recovering, because a pending group that never
 * fired also closes as resolved or expired, and the API does not say whether one reached firing.
 */
function fired(firing: MonitorFiring) {
  if (firing.state === 'firing' || firing.state === 'recovering') {
    return true;
  }
  return (
    (firing.state === 'resolved' || firing.state === 'expired') && Boolean(firing.recoveringSince)
  );
}

/** The firings in `page` that fired at some time at or after `since`, as marks. */
export function firingMarks(page: MonitorFiringPage | undefined, since: number): TimeMark[] {
  return (page?.firings ?? []).flatMap((firing) => {
    const at = Date.parse(firing.startedAt);
    const ended = firing.endedAt ? Date.parse(firing.endedAt) : null;
    const end = ended !== null && Number.isFinite(ended) ? ended : null;
    if (!fired(firing) || !Number.isFinite(at) || (end !== null && end < since)) {
      return [];
    }
    // A healed unhealthy episode is closed as resolved too, but it never fired.
    if (healedEpisode(firing)) {
      return [];
    }
    const group = Object.values(firing.groupDimensions ?? {})
      .map((value) => String(value))
      .join(', ');
    return [
      {
        key: `firing:${firing.id}`,
        kind: 'firing' as const,
        at,
        end,
        name: group ? `${firing.monitorName} · ${group}` : firing.monitorName,
        when:
          end === null
            ? `Firing since ${utcLabel(at)}`
            : `Fired ${utcSpanLabel(at, Math.max(at, end))}`,
        href: RouteBuilder.MONITOR_DETAIL(firing.monitorId),
      },
    ];
  });
}

const quiet = {
  retry: false,
  staleTime: Infinity,
  refetchOnWindowFocus: false,
  refetchOnReconnect: false,
} as const;

/**
 * The workspace's deploys and monitor firings in the page's window: one read of each
 * per page and window (and per Refresh or auto refresh tick), never one per panel. Nothing ties a
 * dashboard to a service, so they are the workspace's. Only the kinds in `kinds` are read (the
 * page leaves out one that is switched off, and firings without Observability); a read that fails
 * marks nothing and says nothing.
 */
export function useDashboardMarks({
  read,
  openId,
  time,
  generation,
  tick,
  kinds,
}: {
  read: DashboardActionRequest;
  /** This open of the dashboard: its reads are its own. */
  openId: string;
  time: TimeRange;
  generation: number;
  tick: number;
  /** The kinds to read and mark. */
  kinds: MarkKinds;
}) {
  const windowKey = time.range ?? `${time.from}/${time.to}`;
  const deploys = useQuery({
    ...quiet,
    queryKey: ['dashboard-marks', 'deploys', openId, windowKey, generation, tick],
    enabled: kinds.deploys,
    queryFn: async ({ signal }) => {
      const { since, until } = markWindow(time, Date.now());
      const [from, to] = [Date.parse(since), Date.parse(until)];
      // Past both ends, so a deploy is marked whole or not at all.
      const history = await read(signal, (options, api) =>
        api.listDeployments({ ...deployReadWindow(from, to), limit: MARK_LIMIT }, options)
      );
      return { marks: deployMarks(history, from, to), hasMore: history.hasMore };
    },
  });
  const firings = useQuery({
    ...quiet,
    queryKey: ['dashboard-marks', 'firings', openId, windowKey, generation, tick],
    enabled: kinds.firings,
    queryFn: async ({ signal }) => {
      const { since, until } = markWindow(time, Date.now());
      const start = Date.parse(since);
      const page = await read(signal, (options, api) =>
        api.listMonitorFirings(
          {
            open_only: false,
            since: new Date(start - FIRING_LOOKBACK_MS).toISOString(),
            until,
            limit: MARK_LIMIT,
          },
          options
        )
      );
      return { marks: firingMarks(page, start), hasMore: page.hasMore };
    },
  });
  const showDeploys = kinds.deploys && !deploys.isError;
  const showFirings = kinds.firings && !firings.isError;
  const shown = useMemo(
    () => [
      ...(showDeploys ? (deploys.data?.marks ?? []) : []),
      ...(showFirings ? (firings.data?.marks ?? []) : []),
    ],
    [showDeploys, showFirings, deploys.data, firings.data]
  );
  return {
    shown,
    more: {
      deploys: showDeploys && deploys.data?.hasMore === true,
      firings: showFirings && firings.data?.hasMore === true,
    },
  };
}
