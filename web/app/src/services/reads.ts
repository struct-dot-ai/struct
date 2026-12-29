import { useEffect, useMemo, useRef } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import {
  monitorsByService,
  type OpenFiringSource,
  type QueryDocument,
  type ServiceMonitorSource,
} from 'struct-web-ui';
import { readCatalog } from 'struct-web-ui/services/catalog';
import { refusedAsAbsent } from 'struct-web-ui/services/documents';
import {
  ExploreRejected,
  INVENTORY_LOOKBACK_SECONDS,
  readServiceArrivals,
  signalsWindowFor,
  type ServiceSignalsRead,
} from 'struct-web-ui/services';
import { readOpenFirings } from 'struct-web-ui/monitors';
import type { TimeRangeControl } from 'struct-web-ui/redesign/useTimeRange';
import { apiRequest, withParams } from '../api';
import { useSession } from '../session';

/** The fields of `POST /api/telemetry/query`'s answer that a page reads. */
type TelemetryQueryResponse = {
  ok: boolean;
  errors?: string[];
  error?: string | null;
  result?: unknown;
  evalTime?: string | null;
};

export type ServiceAnswer = { result: unknown; evalTime: number };

function serviceAnswer(data: TelemetryQueryResponse, optional: readonly string[]): ServiceAnswer {
  if (data.error) {
    throw new ExploreRejected([data.error]);
  }
  if (!data.ok) {
    const errors = data.errors ?? [];
    if (refusedAsAbsent(errors, optional)) return { result: null, evalTime: Date.now() };
    throw new ExploreRejected(errors.length ? errors : ['The query is not valid.'], true);
  }
  const evalTime = data.evalTime ? Date.parse(data.evalTime) : NaN;
  return { result: data.result, evalTime: Number.isFinite(evalTime) ? evalTime : Date.now() };
}

/** One telemetry read: the document through `POST /api/telemetry/query`; none while it is null. */
export function useServiceRead(
  document: QueryDocument | null,
  enabled = true,
  optional: readonly string[] = []
) {
  const { csrf } = useSession();
  return useQuery({
    queryKey: ['services-read', document],
    enabled: enabled && document !== null,
    queryFn: async ({ signal }) =>
      serviceAnswer(
        await apiRequest<TelemetryQueryResponse>(csrf, '/telemetry/query', {
          method: 'POST',
          body: { document },
          signal,
        }),
        optional
      ),
  });
}

/** Query key for `GET /api/telemetry/services` reads, shared by inventory, signals and search. */
export function servicesInventoryQueryKey(sinceSeconds = INVENTORY_LOOKBACK_SECONDS) {
  return ['services-inventory', sinceSeconds] as const;
}

function useTelemetryServices(sinceSeconds: number, enabled = true) {
  const { csrf } = useSession();
  const read = useQuery({
    queryKey: servicesInventoryQueryKey(sinceSeconds),
    enabled,
    queryFn: ({ signal }) =>
      apiRequest<unknown>(
        csrf,
        withParams('/telemetry/services', { since_seconds: sinceSeconds }),
        {
          signal,
        }
      ),
  });
  const parsed = useMemo(() => readServiceArrivals(read.data), [read.data]);
  return { read, ...parsed };
}

/**
 * Up to the first 1,000 service names alphabetically that sent traces, logs or metrics over the
 * last 7 days. `truncated` when more exist beyond the server's cap.
 */
export function useInventory(enabled = true) {
  const { read, names, truncated } = useTelemetryServices(INVENTORY_LOOKBACK_SECONDS, enabled);
  return { read, names, truncated };
}

/**
 * Per-service signal record counts for the selected relative range (1 minute to 30 days), or
 * for the 7-day inventory window when the range is fixed or shorter than 1 minute.
 */
export function useServiceSignals(time: TimeRangeControl): ServiceSignalsRead {
  const client = useQueryClient();
  const window = useMemo(() => signalsWindowFor(time.state), [time.state]);
  const previous = useRef({ now: time.now, sinceSeconds: window.sinceSeconds });
  useEffect(() => {
    const prev = previous.current;
    previous.current = { now: time.now, sinceSeconds: window.sinceSeconds };
    const key = servicesInventoryQueryKey(window.sinceSeconds);
    if (
      prev.now !== time.now &&
      prev.sinceSeconds === window.sinceSeconds &&
      client.getQueryState(key)?.fetchStatus !== 'fetching'
    ) {
      void client.refetchQueries({ queryKey: key, stale: true, type: 'active' });
    }
  }, [client, time.now, window.sinceSeconds]);
  const { read, byService, truncated } = useTelemetryServices(window.sinceSeconds, true);
  return { read, byService, window, truncated };
}

type OpenFiring = OpenFiringSource & { id: string };

function fetchOpenFirings(csrf: string, signal: AbortSignal) {
  return readOpenFirings<OpenFiring>((params) =>
    apiRequest(csrf, withParams('/monitors/firings', params), { signal })
  );
}

/**
 * Each service's monitors, worst first, with how long each has been in its state. Pending, failed
 * and Try again cover both the monitors and their open firings.
 */
export function useServiceMonitors() {
  const { csrf } = useSession();
  const monitors = useQuery({
    queryKey: ['services-monitors'],
    staleTime: 30_000,
    queryFn: ({ signal }) =>
      apiRequest<{ monitors: ServiceMonitorSource[] }>(csrf, '/monitors/', { signal }),
  });
  const firings = useQuery({
    queryKey: ['services-open-firings'],
    staleTime: 30_000,
    queryFn: ({ signal }) => fetchOpenFirings(csrf, signal),
  });
  const byService = useMemo(
    () =>
      monitorsByService(
        monitors.data?.monitors ?? [],
        firings.data?.firings ?? [],
        Date.now(),
        firings.data?.complete ?? true
      ),
    [monitors.data, firings.data]
  );
  return {
    byService,
    isPending: monitors.isPending || firings.isPending,
    error: monitors.error ?? firings.error,
    refetch: () => Promise.all([monitors.refetch(), firings.refetch()]),
  };
}

export function useSentMetrics(service: string) {
  const { csrf } = useSession();
  return useQuery({
    queryKey: ['services-describe', service],
    queryFn: ({ signal }) =>
      readCatalog(
        (page, pageSize) => {
          signal.throwIfAborted();
          const params = new URLSearchParams({
            signal: 'metrics',
            service,
            page: String(page),
            pageSize: String(pageSize),
          });
          return apiRequest(csrf, `/telemetry/describe?${params}`, { signal });
        },
        (message) => new ExploreRejected([message])
      ),
  });
}
