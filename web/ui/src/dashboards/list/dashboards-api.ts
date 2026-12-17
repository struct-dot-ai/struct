import {
  getGetDashboardHomeQueryKey,
  getListDashboardFoldersQueryKey,
  getListDashboardsQueryKey,
} from '../keys';
import type { ApiRequest, DashboardApi, DashboardScope } from '../source';
import type { DashboardSummary } from '../models';
import type { ListDashboardsParams } from '../models';

/** What the list is filtered by: the search words, a folder or no folder, and who can open it. */
export type DashboardListFilters = {
  q: string;
  /** A folder's name, or `null` for dashboards in no folder. Left out for every folder. */
  folder?: string | null;
  access?: DashboardSummary['visibility'];
};

export const DASHBOARD_PAGE_SIZE = 25;

function listParams(filters: DashboardListFilters) {
  return {
    q: filters.q || undefined,
    folder: filters.folder || undefined,
    noFolder: filters.folder === null ? true : undefined,
    visibility: filters.access,
    limit: DASHBOARD_PAGE_SIZE,
  } satisfies ListDashboardsParams;
}

export function listDashboardsPage(
  filters: DashboardListFilters,
  cursor: string | null,
  options: ApiRequest,
  api: DashboardApi
) {
  return api.listDashboards({ ...listParams(filters), cursor }, options);
}

/**
 * The list's query key. It keeps main's shape (`[resource, params, 'catalog', org, user]`), so the
 * dashboard page's refresh after a share or a delete refreshes this list too.
 */
export function dashboardListQueryKey(
  filters: DashboardListFilters,
  orgId: string,
  userId: string
) {
  return [...getListDashboardsQueryKey(listParams(filters)), 'catalog', orgId, userId] as const;
}

/**
 * Every read of the workspace home starts with the generated key, so invalidating
 * `getGetDashboardHomeQueryKey()` after a change refreshes the list's mark and `/` alike.
 */
export function dashboardHomeQueryKey(scope: DashboardScope) {
  return [...getGetDashboardHomeQueryKey(), scope.orgId, scope.sessionId] as const;
}

export function dashboardFoldersQueryKey(scope: DashboardScope, userId: string) {
  return [...getListDashboardFoldersQueryKey(), scope.orgId, userId] as const;
}
