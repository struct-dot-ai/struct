import { useQueryClient } from '@tanstack/react-query';
import { useMemo, type ReactNode } from 'react';
import { toast } from 'sonner';
import { CanceledError, type ApiRequest } from 'struct-web-ui/dashboards';
import { useMonitorSilence } from 'struct-web-ui/monitors';
import type { GroupList } from 'struct-web-ui/monitors/form';
import {
  SloContext,
  SloFormPage as Form,
  SloPage as Detail,
  type SloApi,
  type SloRead,
  type SloSource,
} from 'struct-web-ui/slos';
import { ApiError, apiRequest, describeApiError, withParams } from '../api';
import { useNotificationGroups } from '../monitors/groups';
import { monitorPath } from '../monitors/reads';
import { useSession } from '../session';

/** Each operation the SLO pages call, sent to `/api` on this page's origin as the signed-in person. */
export function sloApi(csrf: string): SloApi {
  async function send<T>(
    path: string,
    request: ApiRequest,
    init: { method?: string; body?: unknown } = {}
  ): Promise<{ data: T }> {
    return { data: await apiRequest<T>(csrf, path, { ...init, signal: request.signal }) };
  }
  const slo = (id: string) => `/slos/${encodeURIComponent(id)}`;
  return {
    listSlos: (params, request) => send(withParams('/slos', params ?? {}), request),
    getSlo: (id, request) => send(slo(id), request),
    createSlo: (body, request) => send('/slos', request, { method: 'POST', body }),
    updateSlo: (id, body, request) => send(slo(id), request, { method: 'PATCH', body }),
    deleteSlo: (id, request) => send(slo(id), request, { method: 'DELETE' }),
    previewSlo: (body, request) => send('/slos/preview', request, { method: 'POST', body }),
    listMonitors: (params, request) => send(withParams('/monitors/', params ?? {}), request),
    listTelemetryServices: (params, request) =>
      send(withParams('/telemetry/services', params), request),
  };
}

/** The monitor reads an SLO write also changes: its two burn alerts are monitors. */
const MONITOR_READS = [
  'monitors',
  '/monitors/',
  'services-monitors',
  'services-open-firings',
  'dashboard-alert-health',
];

/**
 * The SLO pages' reads and writes for the signed-in person. An admin may make, change, delete and
 * silence SLOs, as they may monitors; anyone else reads them. A read stops when its own signal
 * aborts or the person signs out, and a late answer after sign-out is dropped.
 */
export function ServerSlos({ children }: { children: ReactNode }) {
  const { csrf, me, signal } = useSession();
  const client = useQueryClient();
  const admin = me.permission === 'admin';
  const source = useMemo<SloSource>(() => {
    const api = sloApi(csrf);
    const read: SloRead = async (readSignal, load) => {
      const both = readSignal ? AbortSignal.any([readSignal, signal]) : signal;
      const { data } = await load({ signal: both }, api);
      if (signal.aborted) throw new CanceledError('Signed out');
      readSignal?.throwIfAborted();
      return data;
    };
    const refreshMonitors = async () => {
      if (signal.aborted) return;
      await Promise.all(
        MONITOR_READS.map((name) => client.invalidateQueries({ queryKey: [name] }))
      );
    };
    return {
      read,
      useAccess: () => ({ allowed: admin, answered: true }),
      useSilence() {
        const silence = useMonitorSilence({
          refresh: refreshMonitors,
          signal,
          toast,
          errorStatus: (error) => (error instanceof ApiError ? error.status : undefined),
          errorMessage: (error, fallback) => describeApiError(error) ?? fallback,
          silence: (id, body) =>
            apiRequest(csrf, `${monitorPath(id)}/silence`, { method: 'POST', body, signal }),
          endSilence: (id) =>
            apiRequest(csrf, `${monitorPath(id)}/silence`, { method: 'DELETE', signal }),
        });
        return admin ? silence : null;
      },
      useNotificationGroups(): GroupList {
        const groups = useNotificationGroups();
        if (!admin) {
          return {
            data: undefined,
            isPending: false,
            isError: false,
            isSuccess: false,
            isFetching: false,
            refetch: () => undefined,
          };
        }
        return groups;
      },
      useRefreshMonitors: () => refreshMonitors,
    };
  }, [csrf, admin, signal, client]);
  return <SloContext value={source}>{children}</SloContext>;
}

/** `/monitors/slos/:sloId`: one SLO. */
export function SloPage() {
  return (
    <ServerSlos>
      <Detail />
    </ServerSlos>
  );
}

/** `/monitors/slos/new` and `/monitors/slos/:sloId/edit`: the SLO form, for an admin. */
export function SloFormPage() {
  return (
    <ServerSlos>
      <Form />
    </ServerSlos>
  );
}
