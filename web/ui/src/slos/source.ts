import { createContext, useContext } from 'react';
import type { ApiRequest } from '../dashboards/source';
import type {
  ListMonitorsMonitorsGetParams,
  ListSlosParams,
  MonitorListResponse,
  Slo,
  SloCreate,
  SloDetail,
  SloList,
  SloPreview,
  SloPreviewRequest,
  SloUpdate,
} from '../dashboards/models';
import type { GroupList } from '../monitors/form/source';
import type { MonitorSilence } from '../monitors/source';

export { errorStatus, failedAnswer } from '../dashboards/source';

type Answer<T> = Promise<{ data: T }>;

/** The routes the SLO pages call, one per operation, each answering `{ data }`. */
export type SloApi = {
  listSlos: (params: ListSlosParams | undefined, request: ApiRequest) => Answer<SloList>;
  getSlo: (sloId: string, request: ApiRequest) => Answer<SloDetail>;
  createSlo: (body: SloCreate, request: ApiRequest) => Answer<Slo>;
  updateSlo: (sloId: string, body: SloUpdate, request: ApiRequest) => Answer<Slo>;
  deleteSlo: (sloId: string, request: ApiRequest) => Answer<unknown>;
  previewSlo: (body: SloPreviewRequest, request: ApiRequest) => Answer<SloPreview>;
  listMonitors: (
    params: ListMonitorsMonitorsGetParams | undefined,
    request: ApiRequest
  ) => Answer<MonitorListResponse>;
  listTelemetryServices: (
    params: { since_seconds?: number },
    request: ApiRequest
  ) => Answer<{ services: { serviceName: string; traces?: unknown }[] }>;
};

/** Runs one call with the app's credentials and answers its data. */
export type SloRead = <T>(
  signal: AbortSignal | undefined,
  load: (request: ApiRequest, api: SloApi) => Answer<T>
) => Promise<T>;

/**
 * What an app gives the SLO pages: its reads, whether this person may change SLOs, the silence
 * writes for an SLO's two burn alerts, the notification groups, and the refresh of the monitor
 * reads an SLO write also changes (its alerts are monitors).
 */
export type SloSource = {
  read: SloRead;
  useAccess: () => { allowed: boolean; answered: boolean };
  useSilence: () => MonitorSilence | null;
  useNotificationGroups: () => GroupList;
  useRefreshMonitors: () => (monitorIds?: readonly string[]) => Promise<void>;
};

export const SloContext = createContext<SloSource | null>(null);

export function useSlos(): SloSource {
  const source = useContext(SloContext);
  if (!source) throw new Error('Missing SloContext');
  return source;
}

/** Whether this person may make, change or delete SLOs, as the app's `useAccess` says. */
export function useCanConfigureMonitors(): boolean {
  return useSlos().useAccess().allowed;
}
