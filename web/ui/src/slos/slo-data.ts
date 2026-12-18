import { useCallback } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { getGetSloPanelQueryKey, getListSlosQueryKey } from '../dashboards/keys';
import { MINUTE } from '../redesign/timeWords';
import { useAlertHealthOf } from './slo-health';
import { getGetSloQueryKey } from './routes';
import { errorStatus, failedAnswer, useSlos } from './source';
import type { AlertHealth } from './slo-view';

/** Every SLO of the workspace with its budget, by name, refreshed every minute. */
export function useSloList() {
  const { read } = useSlos();
  return useQuery({
    queryKey: getListSlosQueryKey(),
    queryFn: ({ signal }) => read(signal, (request, api) => api.listSlos(undefined, request)),
    select: (response) => response.slos,
    refetchInterval: MINUTE,
  });
}

/** One SLO with its budget and burn series, what used its budget, and both alerts' firings. */
export function useSloDetail(sloId: string) {
  const { read } = useSlos();
  return useQuery({
    queryKey: getGetSloQueryKey(sloId),
    queryFn: ({ signal }) => read(signal, (request, api) => api.getSlo(sloId, request)),
    enabled: Boolean(sloId),
    refetchInterval: MINUTE,
    // A missing SLO stays missing: asking again only delays "not found".
    retry: (count, error) => !isNotFound(error) && count < 2,
  });
}

/**
 * Each burn monitor's health, from the monitors list, refreshed every minute. Its key starts as the
 * list's does, so a refresh of the monitors reaches it, and ends with its own name, so an app's own
 * read of the list keeps its own answer. Until it is read, an alert reads as the SLO read says.
 */
export function useSloAlertHealth(): AlertHealth {
  const { read } = useSlos();
  const monitors = useQuery({
    queryKey: ['/monitors/', { include_review_reasons: true }, 'slo-alert-health'],
    queryFn: ({ signal }) =>
      read(signal, (request, api) => api.listMonitors({ include_review_reasons: true }, request)),
    select: (response) => response.monitors,
    refetchInterval: MINUTE,
  });
  return useAlertHealthOf(monitors.data);
}

/** True when the server answered 404: the SLO is not there (deleted, or never in this workspace). */
export function isNotFound(error: unknown): boolean {
  return errorStatus(error) === 404;
}

/**
 * After any SLO write, whether it worked or not: the SLO list, the one SLO, every SLO panel, and,
 * since an SLO's two burn alerts are monitors, the monitor list, the firings and those monitors.
 */
export function useRefreshSlos() {
  const queryClient = useQueryClient();
  const refreshMonitors = useSlos().useRefreshMonitors();
  return useCallback(
    async (sloId?: string, monitorIds: readonly string[] = []) => {
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: getListSlosQueryKey() }),
        queryClient.invalidateQueries({ queryKey: getGetSloPanelQueryKey() }),
        sloId
          ? queryClient.invalidateQueries({ queryKey: getGetSloQueryKey(sloId) })
          : Promise.resolve(),
        refreshMonitors(monitorIds),
      ]);
    },
    [queryClient, refreshMonitors]
  );
}

/**
 * What the server said when it refused a write, in its own words: `{ detail: { message } }` for an
 * SLO's refusals, a plain `detail` string for a monitor's. Null when there is nothing to show.
 */
export function refusalText(error: unknown): string | null {
  const answer = failedAnswer(error);
  if (!answer) {
    return null;
  }
  const detail: unknown = (answer.data as { detail?: unknown } | undefined)?.detail;
  if (typeof detail === 'string' && detail.trim()) {
    return detail;
  }
  if (detail && typeof detail === 'object' && 'message' in detail) {
    const { message } = detail as { message?: unknown };
    if (typeof message === 'string' && message.trim()) {
      return message;
    }
  }
  return null;
}

/** The refusal's code (`invalid_slo`, `slo_name_taken`, …), when the server sent one. */
export function refusalCode(error: unknown): string | null {
  const answer = failedAnswer(error);
  if (!answer) {
    return null;
  }
  const detail: unknown = (answer.data as { detail?: unknown } | undefined)?.detail;
  if (detail && typeof detail === 'object' && 'code' in detail) {
    const { code } = detail as { code?: unknown };
    return typeof code === 'string' ? code : null;
  }
  return null;
}
