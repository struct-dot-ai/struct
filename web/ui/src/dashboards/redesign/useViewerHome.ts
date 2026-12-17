import { getGetDashboardHomeQueryKey, getListDashboardsQueryKey } from '../keys';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { errorStatus, isCanceled as isCancel } from '../source';
import { toast } from 'sonner';
import type { DashboardScope } from '../source';
import type { ViewerHome } from './ViewerMenu';
import type { DashboardActionRequest } from '../actions/dashboard-actions';
import type { DashboardSummary } from '../models';

/**
 * The workspace home's query key. It starts with the generated key, as the Dashboards list's does,
 * so a change from either page refreshes the other's mark and `/`.
 */
export function viewerHomeQueryKey(scope: DashboardScope) {
  return [...getGetDashboardHomeQueryKey(), scope.orgId, scope.sessionId] as const;
}

/**
 * Whether this dashboard is the workspace's home (`GET /api/dashboard-home`), and, for an admin
 * on a team dashboard that isn't home yet, how to make it so (`PUT /api/dashboard-home`). A home
 * that can't be read leaves the menu as if this dashboard weren't home.
 */
export function useViewerHome({
  scope,
  read,
  summary,
  isWorkspaceAdmin,
}: {
  scope: DashboardScope;
  read: DashboardActionRequest;
  summary: Pick<DashboardSummary, 'id' | 'title' | 'visibility'>;
  isWorkspaceAdmin: boolean;
}): ViewerHome {
  const client = useQueryClient();
  const key = viewerHomeQueryKey(scope);
  const home = useQuery({
    queryKey: key,
    queryFn: ({ signal }) => read(signal, (options, api) => api.getDashboardHome(options)),
    retry: false,
  });
  const choose = useMutation({
    mutationFn: () =>
      read(new AbortController().signal, (options, api) =>
        api.setDashboardHome({ dashboardId: summary.id }, options)
      ),
    onSuccess: (result) => {
      client.setQueryData(key, result);
      void client.invalidateQueries({ queryKey: getGetDashboardHomeQueryKey() });
      void client.invalidateQueries({ queryKey: getListDashboardsQueryKey() });
      toast.success(`${summary.title} is the workspace home.`);
    },
    onError: (error) => {
      if (isCancel(error)) {
        return;
      }
      const status = errorStatus(error);
      let message = 'Could not set the workspace home. Try again.';
      if (status === 403) {
        message = 'Only workspace admins can set the workspace home.';
      } else if (status === 404 || status === 422) {
        message = 'This dashboard cannot be the workspace home.';
      }
      toast.error(message);
      void client.invalidateQueries({ queryKey: getGetDashboardHomeQueryKey() });
    },
  });
  // Unknown until the home has been read: neither Set as home nor Private is offered meanwhile.
  const known = home.isSuccess;
  const isHome = known && home.data?.dashboard?.id === summary.id;
  return {
    isHome,
    known,
    setHome:
      known && isWorkspaceAdmin && !isHome && summary.visibility === 'team'
        ? () => choose.mutate()
        : undefined,
    settingHome: choose.isPending,
  };
}
