/** The SLO pages' addresses, the same in every app. */
export const sloRoutes = {
  list: () => '/monitors?tab=slos',
  slo: (sloId: string) => `/monitors/slos/${sloId}`,
  edit: (sloId: string) => `/monitors/slos/${sloId}/edit`,
  create: () => '/monitors/slos/new',
  monitor: (monitorId: string) => `/monitors/${monitorId}`,
  newMonitor: () => '/monitors/new',
  explore: (params: URLSearchParams) => `/explore?${params.toString()}`,
};

/** Query keys in the routes' own shapes, so a refresh reaches every read of the same route. */
export const getGetSloQueryKey = (sloId: string) => [`/slos/${sloId}`] as const;
export const getListMonitorsQueryKey = () => ['/monitors/'] as const;
