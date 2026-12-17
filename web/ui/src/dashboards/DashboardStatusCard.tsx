import { useQuery } from '@tanstack/react-query';
import { errorStatus } from './source';
import type { StatusPanel } from './dashboard-v1';
import { DashboardStatusPanel } from './DashboardStatusPanel';
import type { DashboardReads } from './dashboard-read';
import type { MonitorEvaluationQuery } from './models';

function statusRequest(panel: StatusPanel): MonitorEvaluationQuery | undefined {
  const { services }: { services?: unknown } = panel;
  if (panel.from !== 'monitors') {
    return undefined;
  }
  if (services === undefined) {
    return {};
  }
  if (
    !Array.isArray(services) ||
    services.length < 1 ||
    services.length > 100 ||
    services.some((service) => typeof service !== 'string' || service.length === 0)
  ) {
    return undefined;
  }
  return { services: [...new Set<string>(services)].sort() };
}

export function DashboardStatusCard({
  panel,
  scope,
  refresh,
}: {
  panel: StatusPanel;
  scope: DashboardReads;
  refresh: number;
}) {
  const request = statusRequest(panel);
  if (!request) {
    return <p role="alert">This status panel has an invalid monitor selection.</p>;
  }
  return <MonitorEvidence request={request} scope={scope} refresh={refresh} />;
}

function MonitorEvidence({
  request,
  scope,
  refresh,
}: {
  request: MonitorEvaluationQuery;
  scope: DashboardReads;
  refresh: number;
}) {
  const query = useQuery({
    queryKey: ['dashboard-monitor-evidence', scope.openId, refresh, request],
    queryFn: ({ signal }) =>
      scope.enqueue(signal, () =>
        scope.read(signal, async (options, api) => {
          const requestStartedAt = performance.now();
          const response = await api.queryLatestMonitorEvaluations(request, options);
          return { ...response, data: { evidence: response.data, requestStartedAt } };
        })
      ),
    staleTime: 'static',
    gcTime: 0,
    retry: false,
    // A failure another status card still shows stays as it is when this one first asks for it.
    retryOnMount: false,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
  });
  if (query.isPending) {
    return <p role="status">Loading monitor evaluations…</p>;
  }
  if (query.isError) {
    const status = errorStatus(query.error);
    if (status === 401 || status === 403 || status === 404) {
      return <p role="alert">Monitor evaluations aren’t available in this workspace.</p>;
    }
    if (status === 400 || status === 413) {
      return <p role="alert">This status panel has an invalid monitor selection.</p>;
    }
    return <p role="alert">Could not load monitor evaluations. Use Refresh to retry.</p>;
  }
  return (
    <DashboardStatusPanel
      evidence={query.data.evidence}
      services={request.services}
      requestStartedAt={query.data.requestStartedAt}
    />
  );
}
