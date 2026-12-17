import type { GetSloPanelParams, ListDashboardsParams, ListSlosParams } from './models';

/** Query keys in the shape each route's reads have always used, so a refresh reaches all of them. */
export const getListDashboardsQueryKey = (params?: ListDashboardsParams) =>
  ['/dashboards', ...(params ? [params] : [])] as const;
export const getGetDashboardHomeQueryKey = () => ['/dashboard-home'] as const;
export const getListDashboardFoldersQueryKey = () => ['/dashboard-folders'] as const;
export const getListSlosQueryKey = (params?: ListSlosParams) =>
  ['/slos', ...(params ? [params] : [])] as const;
export const getGetSloPanelQueryKey = (params?: GetSloPanelParams) =>
  ['/slos/panel', ...(params ? [params] : [])] as const;
