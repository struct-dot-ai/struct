import { useQuery } from '@tanstack/react-query';
import { useMemo, useState, type ReactNode } from 'react';
import { Navigate, useParams } from 'react-router-dom';
import { useTheme } from 'next-themes';
import type { ChartPlotProps } from 'struct-web-ui/charts/PlotContext';
import { resolveChartNames } from 'struct-web-ui/explore';
import {
  CanceledError,
  DashboardProvider,
  DashboardsList,
  DashboardViewer,
  type ApiRequest,
  type DashboardApi,
  type DashboardRead,
  type DashboardSource,
  getGetDashboardHomeQueryKey,
  useDashboards,
} from 'struct-web-ui/dashboards';
import { LoadingState } from 'struct-web-ui/redesign/states';
import { apiRequest, withParams } from '../api';
import { Plot } from '../services/RangeChart';
import { useSession } from '../session';

const encode = encodeURIComponent;

/**
 * Each operation the dashboard pages call, sent to `/api` on this page's origin as the signed-in
 * person.
 */
export function dashboardApi(csrf: string): DashboardApi {
  async function send<T>(
    path: string,
    request: ApiRequest,
    init: { method?: string; body?: unknown } = {}
  ): Promise<{ data: T }> {
    return { data: await apiRequest<T>(csrf, path, { ...init, signal: request.signal }) };
  }
  return {
    listDashboards: (params, request) => send(withParams('/dashboards', params ?? {}), request),
    getDashboard: (id, params, request) =>
      send(withParams(`/dashboards/${id}`, params ?? {}), request),
    updateDashboard: (id, body, request) =>
      send(`/dashboards/${id}`, request, { method: 'PUT', body }),
    deleteDashboard: (id, params, request) =>
      send(withParams(`/dashboards/${id}`, params), request, { method: 'DELETE' }),
    updateDashboardVisibility: (id, body, request) =>
      send(`/dashboards/${id}/visibility`, request, { method: 'PUT', body }),
    listDashboardVersions: (id, params, request) =>
      send(withParams(`/dashboards/${id}/versions`, params ?? {}), request),
    restoreDashboardVersion: (id, version, body, request) =>
      send(`/dashboards/${id}/versions/${encode(String(version))}/restore`, request, {
        method: 'POST',
        body,
      }),
    getDashboardHome: (request) => send('/dashboard-home', request),
    setDashboardHome: (body, request) => send('/dashboard-home', request, { method: 'PUT', body }),
    listDashboardFolders: (request) => send('/dashboard-folders', request),
    queryTelemetry: (body, request) => send('/telemetry/query', request, { method: 'POST', body }),
    readMetricLabels: (body, request) =>
      send('/telemetry/metric-labels', request, { method: 'POST', body }),
    listSlos: (params, request) => send(withParams('/slos', params ?? {}), request),
    getSloPanel: (params, request) => send(withParams('/slos/panel', params ?? {}), request),
    listDeployments: (params, request) => send(withParams('/deployments/', params ?? {}), request),
    listMonitorFirings: (params, request) =>
      send(withParams('/monitors/firings', params ?? {}), request),
    listMonitors: (params, request) => send(withParams('/monitors/', params ?? {}), request),
    queryLatestMonitorEvaluations: (body, request) =>
      send('/monitors/evaluations/latest/query', request, { method: 'POST', body }),
  };
}

/** The app's renderer, with the charts' palette names in the page's colours. */
function DashboardPlot(props: ChartPlotProps) {
  const { resolvedTheme } = useTheme();
  const mode = resolvedTheme === 'dark' ? 'dark' : 'light';
  const spec = useMemo(() => resolveChartNames(props.spec, mode), [props.spec, mode]);
  return <Plot {...props} spec={spec} emptyFallback={props.emptyFallback ?? null} />;
}

/**
 * The dashboard pages' reads for the signed-in person. A read stops when its own signal aborts or
 * the person signs out, and a late answer after sign-out is dropped.
 */
export function ServerDashboards({ children }: { children: ReactNode }) {
  const { csrf, me, signal } = useSession();
  const [sessionId] = useState(() => crypto.randomUUID());
  const source = useMemo<DashboardSource>(() => {
    const api = dashboardApi(csrf);
    const read: DashboardRead = async (readSignal, load) => {
      const both = AbortSignal.any([readSignal, signal]);
      const { data } = await load({ signal: both }, api);
      if (signal.aborted) throw new CanceledError('Signed out');
      readSignal.throwIfAborted();
      return data;
    };
    return {
      scope: { orgId: 'server', sessionId },
      read,
      userId: me.user.id,
      isWorkspaceAdmin: me.permission === 'admin',
      sloPages: false,
      Plot: DashboardPlot,
      marks: { deploys: false, firings: true },
    };
  }, [csrf, me, signal, sessionId]);
  return <DashboardProvider source={source}>{children}</DashboardProvider>;
}

function List() {
  const { scope, userId } = useDashboards();
  return <DashboardsList scope={scope} userId={userId ?? ''} />;
}

/** `/dashboards`: the dashboards the signed-in person can open. */
export function DashboardsPage() {
  return (
    <ServerDashboards>
      <List />
    </ServerDashboards>
  );
}

function Home() {
  const { read, scope } = useDashboards();
  const home = useQuery({
    queryKey: [...getGetDashboardHomeQueryKey(), scope.orgId, scope.sessionId, 'landing'],
    queryFn: ({ signal }) => read(signal, (request, api) => api.getDashboardHome(request)),
    gcTime: 0,
    staleTime: Infinity,
  });
  if (home.isPending) {
    return <LoadingState label="Loading" />;
  }
  const id = home.data?.dashboard?.id;
  if (!id) {
    return <Navigate to="/services" replace />;
  }
  return <DashboardViewer id={id} home />;
}

/**
 * `/`: the workspace's home dashboard when one is set and this person may read it, else Services.
 * It reads the home each time `/` opens, and only once.
 */
export function HomePage() {
  return (
    <ServerDashboards>
      <Home />
    </ServerDashboards>
  );
}

/** `/dashboards/:dashboardId`: one dashboard. */
export function DashboardPage() {
  const { dashboardId } = useParams<{ dashboardId: string }>();
  if (!dashboardId) return <Navigate to="/dashboards" replace />;
  return (
    <ServerDashboards>
      <DashboardViewer key={dashboardId} id={dashboardId} />
    </ServerDashboards>
  );
}
