import { getListDashboardsQueryKey } from './keys';
import { useEffect, useId, useRef } from 'react';
import { matchQuery, type QueryFilters, useQuery, useQueryClient } from '@tanstack/react-query';
import { type DashboardScope, failedAnswer, useDashboards } from './source';
import { useNavigate, useSearchParams } from 'react-router-dom';
import { LoadingState } from '../redesign/states';
import { RouteBuilder } from './routes';
import { useDashboardHistory } from './actions/useDashboardHistory';
import { parseDashboard } from './dashboard-view-state';
import { RedesignedDashboard, RedesignedDashboardFailure } from './redesign/ViewerPage';
import type { DashboardDetail } from './models';
import type { DashboardErrorEnvelope } from './models';
import type { DashboardSummary } from './models';

const loadingDashboard = <LoadingState label="Loading dashboard" />;

function dashboardCacheFilters(
  scope: DashboardScope,
  userId: string | null | undefined,
  related: readonly (readonly unknown[])[]
): QueryFilters {
  const [dashboardList] = getListDashboardsQueryKey();
  return {
    predicate: (query) => {
      const [resource, , catalog, org, viewer] = query.queryKey;
      if (resource === dashboardList) {
        return catalog === 'catalog' && org === scope.orgId && viewer === userId;
      }
      return related.some((queryKey) => matchQuery({ queryKey }, query));
    },
  };
}

/** One dashboard, read and shown; at `/`, the workspace's home dashboard (`home`: no back link). */
export function DashboardViewer({ id, home = false }: { id: string; home?: boolean }) {
  const source = useDashboards();
  const { scope, userId, read, isWorkspaceAdmin } = source;
  const related = source.relatedKeys ?? [];
  const [search, setSearch] = useSearchParams();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const openId = useId();
  const recorded = useRef(false);
  const queryKey = ['dashboard-open', scope, id, openId] as const;
  const { data, error, isError, isPending, refetch } = useQuery({
    queryKey,
    queryFn: async ({ signal }) => {
      const detail = await read(signal, (options, api) =>
        api.getDashboard(encodeURIComponent(id), undefined, options)
      );
      return { summary: detail.dashboard, document: parseDashboard(detail.documentText) };
    },
    gcTime: 0,
    retry: false,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
  });
  useEffect(() => {
    if (data && !recorded.current) {
      recorded.current = true;
      source.recordOpened?.(data.summary.id);
    }
  }, [data, source]);

  const history = useDashboardHistory({
    scope,
    openId,
    summary: data?.summary,
    request: read,
    refreshLatest: async () => (await refetch()).isSuccess,
    onRestore: () => {
      void queryClient.invalidateQueries(dashboardCacheFilters(scope, userId, related));
    },
    canRestore:
      Boolean(userId) &&
      (data?.summary.visibility === 'team' || data?.summary.owner?.actor.userId === userId),
  });

  if (isPending) {
    return loadingDashboard;
  }
  if (isError) {
    const response = failedAnswer(error) as
      | { status?: number; data?: DashboardErrorEnvelope }
      | undefined;
    const unavailable = response?.status === 404 || response?.status === 403;
    return (
      <RedesignedDashboardFailure
        unavailable={unavailable}
        reloading={Boolean(data)}
        retry={() => void refetch()}
      />
    );
  }
  const onVisibilityChange = ({ dashboard: summary }: DashboardDetail) => {
    queryClient.setQueryData<typeof data>(queryKey, (current) =>
      current?.summary.id === summary.id ? { ...current, summary } : current
    );
    void queryClient.invalidateQueries(dashboardCacheFilters(scope, userId, related));
  };
  const onDelete = (summary: DashboardSummary) => {
    if (summary.id === data.summary.id) {
      void queryClient.resetQueries(dashboardCacheFilters(scope, userId, related));
      void navigate(RouteBuilder.DASHBOARDS(), { replace: true });
    }
  };
  return (
    <RedesignedDashboard
      scope={scope}
      summary={data.summary}
      document={data.document}
      history={history}
      search={search}
      setSearch={setSearch}
      read={read}
      userId={userId}
      isWorkspaceAdmin={isWorkspaceAdmin}
      home={home}
      onVisibilityChange={onVisibilityChange}
      onDelete={onDelete}
    />
  );
}
