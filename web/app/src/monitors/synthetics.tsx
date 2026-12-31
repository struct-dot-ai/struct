import { useQuery, useQueryClient } from '@tanstack/react-query';
import { useMemo, type ReactNode } from 'react';
import { toast } from 'sonner';
import { useMonitors, type Monitor } from 'struct-web-ui/monitors';
import {
  runsDocument,
  runsOf,
  runsStart,
  SyntheticContext,
  type RequestFailure,
  type RunsAnswer,
  type SyntheticMonitor,
  type SyntheticMonitorList,
  type SyntheticMonitorRunResult,
  type SyntheticSource,
} from 'struct-web-ui/monitors/synthetics';
import { MINUTE } from 'struct-web-ui/redesign/timeWords';
import { ApiError, apiRequest, NOT_STRUCT, withParams } from '../api';
import { useSession } from '../session';
import { monitorPath } from './reads';

const CHECKS = '/synthetic-monitors';

/** A check's path under `/api`, for an id that can only name one check. */
export function checkPath(id: string) {
  if (!id || id === '.' || id === '..' || /[/\\]/.test(id) || id === 'test') {
    throw new ApiError(404, undefined, 'Invalid check');
  }
  return `${CHECKS}/${encodeURIComponent(id)}`;
}

function checkRecord(data: SyntheticMonitor, id = data.id): SyntheticMonitor {
  if (
    !data.id ||
    data.id !== id ||
    typeof data.name !== 'string' ||
    typeof data.url !== 'string' ||
    typeof data.enabled !== 'boolean' ||
    typeof data.intervalSeconds !== 'number' ||
    typeof data.consecutiveFailures !== 'number' ||
    !data.assertions ||
    typeof data.assertions !== 'object'
  ) {
    throw new Error('Invalid check');
  }
  return data;
}

function runResult(data: SyntheticMonitorRunResult): SyntheticMonitorRunResult {
  if (
    typeof data.passed !== 'boolean' ||
    typeof data.attempts !== 'number' ||
    typeof data.durationSeconds !== 'number'
  ) {
    throw new Error('Invalid run');
  }
  return data;
}

function failure(error: unknown): RequestFailure {
  if (!(error instanceof ApiError) || error.code === NOT_STRUCT) {
    return {};
  }
  return { status: error.status, code: error.code, message: error.message, issues: error.issues };
}

export const checkHrefs: SyntheticSource['hrefs'] = {
  list: withParams('/monitors', { tab: 'synthetics' }),
  new: '/monitors/synthetics/new',
  edit: (id) => `/monitors/synthetics/${encodeURIComponent(id)}/edit`,
};

/** Every check, read again each minute. */
export function useSyntheticChecks(csrf: string, enabled = true) {
  return useQuery({
    queryKey: ['synthetic-monitors', 'list'],
    enabled,
    queryFn: async ({ signal }) => {
      const data = await apiRequest<SyntheticMonitorList>(csrf, CHECKS, { signal });
      if (!Array.isArray(data.monitors) || typeof data.maxMonitors !== 'number') {
        throw new Error('Invalid checks');
      }
      return { ...data, monitors: data.monitors.map((check) => checkRecord(check)) };
    },
    refetchInterval: MINUTE,
  });
}

/**
 * The synthetic checks' reads and writes for the pages inside it, over the server's
 * `/api/synthetic-monitors`. Reading needs a signed-in person; changing, testing and running a
 * check need the admin role. Inside a `MonitorContext`.
 */
export function Synthetics({ children }: { children: ReactNode }) {
  const { csrf, me, signal } = useSession();
  const client = useQueryClient();
  const canConfigure = me.permission === 'admin';

  const source = useMemo<SyntheticSource>(() => {
    const send = <T,>(path: string, method: string, body?: unknown) =>
      apiRequest<T>(csrf, path, { method, body, signal });
    return {
      monitors: {
        useMonitorList: () => useMonitors().useMonitorList(),
        useOpenFirings: () => useMonitors().useOpenFirings(),
        useGroups: () => useMonitors().useGroups(),
      },
      useChecks: () => useSyntheticChecks(csrf),
      useCheck(id, enabled) {
        return useQuery({
          queryKey: ['synthetic-monitors', 'detail', id],
          enabled,
          refetchOnMount: 'always',
          queryFn: async ({ signal: read }) =>
            checkRecord(
              await apiRequest<SyntheticMonitor>(csrf, checkPath(id), { signal: read }),
              id
            ),
        });
      },
      useRule(id) {
        return useQuery({
          queryKey: ['monitors', 'detail', id],
          enabled: id !== undefined,
          staleTime: 0,
          retry: (failures, error) =>
            !(error instanceof ApiError && error.status === 404) && failures < 3,
          queryFn: async ({ signal: read }) => {
            const data = await apiRequest<Monitor>(csrf, monitorPath(id ?? ''), { signal: read });
            if (data.id !== id) throw new Error('Invalid monitor');
            return data;
          },
        });
      },
      useRuns(enabled) {
        return useQuery({
          queryKey: ['synthetic-monitors', 'runs'],
          enabled,
          refetchInterval: MINUTE,
          queryFn: async ({ signal: read }) => {
            const now = Date.now();
            const start = runsStart(now);
            const answer = await apiRequest<RunsAnswer>(csrf, '/telemetry/query', {
              method: 'POST',
              body: { document: runsDocument(start, now) },
              signal: read,
            });
            return runsOf(answer, start);
          },
        });
      },
      canConfigure,
      test: async (body) => runResult(await send(`${CHECKS}/test`, 'POST', body)),
      run: async (id) => runResult(await send(`${checkPath(id)}/run`, 'POST')),
      create: (body) => send(CHECKS, 'POST', body),
      update: (id, body) => send(checkPath(id), 'PATCH', body),
      remove: (id) => send(checkPath(id), 'DELETE'),
      async refresh(ruleIds) {
        if (signal.aborted) return;
        const keys = [
          ['synthetic-monitors'],
          ['monitors', 'list'],
          ['monitors', 'firings'],
          ['services-monitors'],
          ['services-open-firings'],
          ...ruleIds.map((id) => ['monitors', 'detail', id]),
        ];
        await Promise.all(keys.map((queryKey) => client.invalidateQueries({ queryKey })));
      },
      hrefs: checkHrefs,
      publicUrlsOnly: false,
      failure,
      toast,
    };
  }, [csrf, signal, client, canConfigure]);

  return <SyntheticContext value={source}>{children}</SyntheticContext>;
}
