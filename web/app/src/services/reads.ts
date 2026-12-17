import { useMemo } from 'react';
import { useQuery } from '@tanstack/react-query';
import {
  inventoryDocument,
  isTruncated,
  monitorsByService,
  readTable,
  type OpenFiringSource,
  type QueryDocument,
  type ServiceMonitorSource,
} from 'struct-web-ui';
import { readCatalog } from 'struct-web-ui/services/catalog';
import { refusedAsAbsent } from 'struct-web-ui/services/documents';
import { ExploreRejected } from 'struct-web-ui/services';
import { readOpenFirings } from 'struct-web-ui/monitors';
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

/**
 * Every service that sent spans over the last 7 days, busiest first. `truncated` when there were
 * more than one read returns.
 */
export function useInventory(enabled = true) {
  const document = useMemo(() => inventoryDocument(), []);
  const read = useServiceRead(document, enabled);
  const names = useMemo(
    () =>
      readTable(read.data?.result).flatMap((row) =>
        row.group['service.name'] ? [row.group['service.name']] : []
      ),
    [read.data]
  );
  return { read, names, truncated: isTruncated(read.data?.result) };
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
