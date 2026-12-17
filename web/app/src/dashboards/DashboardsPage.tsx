import { useInfiniteQuery } from '@tanstack/react-query';
import {
  DASHBOARD_PAGE_SIZE,
  dashboardListOptions,
  DashboardsList,
  type DashboardRowSource,
} from 'struct-web-ui';
import { ApiError, apiRequest } from '../api';
import { useSession } from '../session';
import { PageState } from '../states';

/** A page of `GET /api/dashboards`. */
type DashboardList = { dashboards: DashboardRowSource[]; nextCursor?: string | null };

/**
 * `/dashboards`: the dashboards the signed-in person can open, a page at a time. A server that has not built
 * the list answers 501, and the page says so. Opening a dashboard is not part of this app yet.
 */
export function DashboardsPage() {
  const { csrf, me } = useSession();
  const list = useInfiniteQuery({
    ...dashboardListOptions,
    queryKey: ['dashboards'],
    queryFn: ({ pageParam, signal }) => {
      const params = new URLSearchParams({ limit: String(DASHBOARD_PAGE_SIZE) });
      if (pageParam) {
        params.set('cursor', pageParam);
      }
      return apiRequest<DashboardList>(csrf, `/dashboards?${params}`, { signal });
    },
  });

  return (
    <DashboardsList
      list={list}
      userId={me.user.id}
      pagination="more"
      errorDetail={list.error?.message}
      unavailable={
        list.error instanceof ApiError && list.error.status === 501 ? (
          <PageState title="This server does not list dashboards yet" detail={list.error.message} />
        ) : null
      }
    />
  );
}
