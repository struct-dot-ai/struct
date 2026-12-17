import { createContext, useContext } from 'react';
import type { ChartPlot } from '../charts/PlotContext';
import type { ListMonitorFiringsParams, MonitorFiringPage } from '../monitors/models';
import type {
  DashboardDetail,
  DashboardFolderList,
  DashboardHome,
  DashboardList,
  DashboardSaveResult,
  DashboardSummary,
  DashboardVersionList,
  DeleteDashboardParams,
  DeploymentHistory,
  GetDashboardParams,
  GetSloPanelParams,
  ListDashboardVersionsParams,
  ListDashboardsParams,
  ListDeploymentsParams,
  ListMonitorsMonitorsGetParams,
  ListSlosParams,
  MonitorEvaluationQuery,
  MonitorEvaluationQueryResult,
  MonitorListResponse,
  RestoreDashboardVersionRequest,
  SetDashboardHomeRequest,
  SloList,
  SloPanel,
  TelemetryMetricLabelsRequest,
  TelemetryMetricLabelsResponse,
  TelemetryQueryRequest,
  TelemetryQueryResponse,
  UpdateDashboardRequest,
  UpdateDashboardVisibilityRequest,
} from './models';

/** What each request carries: the signal that cancels it. An app adds its own credentials. */
export type ApiRequest = { signal?: AbortSignal };
type Answer<T> = Promise<{ data: T }>;

/**
 * The operations the dashboard pages call, one per API route, each answering `{ data }`. An app
 * passes its own client's functions; the open app sends each to `/api` on its own origin.
 */
export type DashboardApi = {
  listDashboards: (
    params: ListDashboardsParams | undefined,
    request: ApiRequest
  ) => Answer<DashboardList>;
  getDashboard: (
    dashboardId: string,
    params: GetDashboardParams | undefined,
    request: ApiRequest
  ) => Answer<DashboardDetail>;
  updateDashboard: (
    dashboardId: string,
    body: UpdateDashboardRequest,
    request: ApiRequest
  ) => Answer<DashboardSaveResult>;
  deleteDashboard: (
    dashboardId: string,
    params: DeleteDashboardParams,
    request: ApiRequest
  ) => Answer<DashboardSummary>;
  updateDashboardVisibility: (
    dashboardId: string,
    body: UpdateDashboardVisibilityRequest,
    request: ApiRequest
  ) => Answer<DashboardDetail>;
  listDashboardVersions: (
    dashboardId: string,
    params: ListDashboardVersionsParams | undefined,
    request: ApiRequest
  ) => Answer<DashboardVersionList>;
  restoreDashboardVersion: (
    dashboardId: string,
    version: number,
    body: RestoreDashboardVersionRequest,
    request: ApiRequest
  ) => Answer<DashboardSaveResult>;
  getDashboardHome: (request: ApiRequest) => Answer<DashboardHome>;
  setDashboardHome: (body: SetDashboardHomeRequest, request: ApiRequest) => Answer<DashboardHome>;
  listDashboardFolders: (request: ApiRequest) => Answer<DashboardFolderList>;
  queryTelemetry: (
    body: TelemetryQueryRequest,
    request: ApiRequest
  ) => Answer<TelemetryQueryResponse>;
  readMetricLabels: (
    body: TelemetryMetricLabelsRequest,
    request: ApiRequest
  ) => Answer<TelemetryMetricLabelsResponse>;
  listSlos: (params: ListSlosParams | undefined, request: ApiRequest) => Answer<SloList>;
  getSloPanel: (params: GetSloPanelParams | undefined, request: ApiRequest) => Answer<SloPanel>;
  listDeployments: (
    params: ListDeploymentsParams | undefined,
    request: ApiRequest
  ) => Answer<DeploymentHistory>;
  listMonitorFirings: (
    params: ListMonitorFiringsParams | undefined,
    request: ApiRequest
  ) => Answer<MonitorFiringPage>;
  listMonitors: (
    params: ListMonitorsMonitorsGetParams | undefined,
    request: ApiRequest
  ) => Answer<MonitorListResponse>;
  queryLatestMonitorEvaluations: (
    body: MonitorEvaluationQuery,
    request: ApiRequest
  ) => Answer<MonitorEvaluationQueryResult>;
};

/**
 * One call for the signed-in person: `load` gets the request to send and the API, and the read
 * answers its data. It rejects once `signal` aborts or the session that started it has ended.
 */
export type DashboardRead = <T>(
  signal: AbortSignal,
  load: (request: ApiRequest, api: DashboardApi) => Answer<T>
) => Promise<T>;

/** Whose reads these are: query keys carry it, so nobody sees answers read for someone else. */
export type DashboardScope = { orgId: string; sessionId: string };

/** What an app gives the dashboard pages: who is signed in, how to read, and where links go. */
export type DashboardSource = {
  scope: DashboardScope;
  read: DashboardRead;
  userId: string | null | undefined;
  isWorkspaceAdmin: boolean;
  /** Whether the app has SLO pages to link an SLO panel to. */
  sloPages: boolean;
  /** The app's chart renderer, which draws each chart panel. */
  Plot: ChartPlot;
  /** Records that the person opened a dashboard, for an app that keeps recent items. */
  recordOpened?: (id: string) => void;
  /** Query keys an app refreshes when a dashboard changes, beyond the dashboard pages' own. */
  relatedKeys?: readonly (readonly unknown[])[];
  /** The workspace marks the time charts offer; both when left out. */
  marks?: { deploys: boolean; firings: boolean };
};

export const DashboardContext = createContext<DashboardSource | null>(null);

export function useDashboards(): DashboardSource {
  const source = useContext(DashboardContext);
  if (!source) throw new Error('Missing DashboardContext');
  return source;
}

/** A failed call's status and body: an HTTP client error's `response`, or the error itself. */
export function failedAnswer(error: unknown): { status?: number; data?: unknown } | undefined {
  if (typeof error !== 'object' || error === null) return undefined;
  const response = (error as { response?: { status?: unknown; data?: unknown } }).response;
  if (response && typeof response === 'object') {
    return {
      status: typeof response.status === 'number' ? response.status : undefined,
      data: response.data,
    };
  }
  const own = error as { status?: unknown; body?: unknown };
  if (typeof own.status === 'number') return { status: own.status, data: own.body };
  return undefined;
}

/** HTTP status of a failed call; undefined when no answer arrived. */
export function errorStatus(error: unknown): number | undefined {
  return failedAnswer(error)?.status;
}

/** A typed refusal `{ detail: { code, message } }`, or undefined for any other failure. */
export function refusal(error: unknown): { code: string; message: string } | undefined {
  const data = failedAnswer(error)?.data as { detail?: unknown } | undefined;
  const detail = data?.detail as { code?: unknown; message?: unknown } | undefined;
  if (typeof detail?.code === 'string' && typeof detail.message === 'string') {
    return { code: detail.code, message: detail.message };
  }
  return undefined;
}

/** Whether a call failed because it was cancelled: aborted, or its session ended. */
export function isCanceled(error: unknown): boolean {
  if (typeof error !== 'object' || error === null) return false;
  const value = error as { __CANCEL__?: unknown; name?: unknown };
  return value.__CANCEL__ === true || value.name === 'CanceledError' || value.name === 'AbortError';
}

/** The error a read rejects with when its session ended before it answered. */
export class CanceledError extends Error {
  readonly __CANCEL__ = true;
  constructor(message = 'canceled') {
    super(message);
    this.name = 'CanceledError';
  }
}
