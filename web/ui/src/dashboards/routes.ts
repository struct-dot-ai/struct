function buildUrl(path: string, params?: Record<string, string> | URLSearchParams): string {
  if (!params) {
    return path;
  }
  const query = new URLSearchParams(params).toString();
  return query ? `${path}?${query}` : path;
}

/** The app's pages a dashboard links to. Both apps serve them at these paths. */
export const RouteBuilder = {
  INDEX: () => '/',
  DASHBOARDS: () => '/dashboards',
  DASHBOARD_DETAIL: (id: string) => `/dashboards/${encodeURIComponent(id)}`,
  MONITOR_DETAIL: (monitorId: string) => `/monitors/${monitorId}`,
  SLO_NEW: () => '/monitors/slos/new',
  SLO: (sloId: string) => `/monitors/slos/${sloId}`,
  QUERY_EXPLORE: (params?: Record<string, string> | URLSearchParams) =>
    buildUrl('/explore', params),
};
