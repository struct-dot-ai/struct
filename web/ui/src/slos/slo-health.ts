import { useCallback, useMemo } from 'react';
import { useQuery } from '@tanstack/react-query';
import type { MonitorHealth } from '../dashboards/models';
import { useDashboards } from '../dashboards/source';
import { MINUTE } from '../redesign/timeWords';
import type { AlertHealth } from './slo-view';

/**
 * Each burn monitor's health: the SLO read doesn't carry it, and a monitor whose checks keep failing
 * can't run whatever its last state. It comes from the monitors list the Monitors tab reads
 * (`useMonitorList` in `shared/monitor-data.ts`: the same request, so one read, refreshed every
 * minute), asked for here so a dashboard's SLO panel needs nothing else of the Monitors page. Until
 * the list is read, or when it can't be, nothing is known of health and an alert reads as the SLO
 * read says.
 */
export function useAlertHealthOf(
  monitors: readonly { id: string; health?: MonitorHealth | null }[] | undefined
): AlertHealth {
  const byId = useMemo(
    () => new Map((monitors ?? []).map((monitor) => [monitor.id, monitor.health])),
    [monitors]
  );
  return useCallback((monitorId: string) => byId.get(monitorId) ?? undefined, [byId]);
}

/** The same, read through the dashboard's own reads. */
export function useAlertHealth(): AlertHealth {
  const { read, scope } = useDashboards();
  const monitors = useQuery({
    queryKey: ['dashboard-alert-health', scope],
    queryFn: ({ signal }) =>
      read(signal, (request, api) => api.listMonitors({ include_review_reasons: true }, request)),
    select: (response) => response.monitors,
    refetchInterval: MINUTE,
  });
  return useAlertHealthOf(monitors.data);
}
