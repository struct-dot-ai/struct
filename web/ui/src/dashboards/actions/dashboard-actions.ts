import type { DashboardRead } from '../source';
import type { DashboardV1 } from '../dashboard-v1';
import { readChoice, readWindow, writeChoice, writeWindow } from '../dashboard-view-state';
import type { DashboardSummary } from '../models';

export type DashboardActionRequest = DashboardRead;

export function dashboardShareUrl(
  link: string,
  document: Pick<DashboardV1, 'time' | 'variables'>,
  search: URLSearchParams,
  /** More of the view the link carries: the open tab. */
  extra?: Record<string, string>
) {
  const url = new URL(link);
  let params = writeWindow(new URLSearchParams(), readWindow(search, document.time), document.time);
  for (const variable of document.variables ?? []) {
    params = writeChoice(params, variable, readChoice(search, variable));
  }
  for (const [key, value] of Object.entries(extra ?? {})) {
    params.set(key, value);
  }
  url.search = params.toString();
  return url.href;
}

export function changeDashboardVisibility(
  request: DashboardActionRequest,
  signal: AbortSignal,
  dashboard: DashboardSummary,
  visibility: DashboardSummary['visibility']
) {
  return request(signal, (options, api) =>
    api.updateDashboardVisibility(
      encodeURIComponent(dashboard.id),
      {
        visibility,
        expectedVersion: dashboard.latestVersion,
        expectedUpdatedAt: dashboard.updatedAt,
      },
      options
    )
  );
}

export function removeDashboard(
  request: DashboardActionRequest,
  signal: AbortSignal,
  dashboard: DashboardSummary
) {
  return request(signal, (options, api) =>
    api.deleteDashboard(
      encodeURIComponent(dashboard.id),
      { expectedVersion: dashboard.latestVersion },
      options
    )
  );
}
