import { keepPreviousData, useQuery } from '@tanstack/react-query';
import { useMemo } from 'react';
import {
  isRecoveringMonitor,
  liveRefreshMs,
  monitorHref,
  readOpenFirings,
  type Monitor,
  type MonitorFiringDetail,
  type MonitorFiringPage,
  type MonitorFiringSummary,
  type MonitorSource,
  type MonitorTimeseriesResult,
} from 'struct-web-ui/monitors';
import { MINUTE } from 'struct-web-ui/redesign/timeWords';
import { ApiError, apiRequest, describeApiError, withParams } from '../api';
import { useChartMode } from 'struct-web-ui/redesign/plot';
import { Plot } from '../services/RangeChart';
import { useNotificationGroups } from './groups';

function checkId(id: string) {
  if (typeof id !== 'string' || !id || id === '.' || id === '..' || /[/\\]/.test(id)) {
    throw new ApiError(404, undefined, 'Invalid reference');
  }
}

export function monitorPath(id: string) {
  checkId(id);
  if (['firings', 'templates', 'presets', 'preview', 'new'].includes(id)) {
    throw new ApiError(404, undefined, 'Invalid monitor');
  }
  return monitorHref(id);
}

export function firingPath(monitorId: string, firingId: string) {
  checkId(firingId);
  return `${monitorPath(monitorId)}/firings/${encodeURIComponent(firingId)}`;
}

function monitorRecord(data: Monitor, id = data.id) {
  if (
    !data.id ||
    data.id !== id ||
    typeof data.name !== 'string' ||
    typeof data.enabled !== 'boolean' ||
    typeof data.currentState !== 'string' ||
    typeof data.cadenceSeconds !== 'number'
  ) {
    throw new Error('Invalid monitor');
  }
  monitorPath(id);
  return data;
}

const firingsKey: MonitorSource['firingsKey'] = (params) =>
  params ? ['monitors', 'firings', params] : ['monitors', 'firings'];

export function monitorReads(csrf: string) {
  const listFirings: MonitorSource['listFirings'] = async (params, signal) => {
    const page = await apiRequest<MonitorFiringPage>(
      csrf,
      withParams('/monitors/firings', params),
      {
        signal,
      }
    );
    if (
      !Array.isArray(page.firings) ||
      typeof page.hasMore !== 'boolean' ||
      !page.firings.every(
        (row) =>
          row.id &&
          row.monitorId &&
          (!params.monitor_id || row.monitorId === params.monitor_id) &&
          Number.isFinite(Date.parse(row.startedAt))
      )
    ) {
      throw new Error('Invalid firings');
    }
    return page;
  };
  return {
    useMonitorList() {
      return useQuery({
        queryKey: ['monitors', 'list'],
        queryFn: async ({ signal }) => {
          const data = await apiRequest<{ monitors: Monitor[] }>(
            csrf,
            '/monitors/?include_review_reasons=true',
            { signal }
          );
          return data.monitors.map((monitor) => monitorRecord(monitor));
        },
        staleTime: 0,
        refetchInterval: MINUTE,
      });
    },
    useOpenFirings() {
      return useQuery({
        queryKey: [...firingsKey(), 'open'],
        queryFn: ({ signal }) => readOpenFirings((params) => listFirings(params, signal)),
        staleTime: 0,
        refetchInterval: MINUTE,
      });
    },
    useMonitor(id, enabled, live) {
      return useQuery({
        queryKey: ['monitors', 'detail', id],
        queryFn: async ({ signal }) =>
          monitorRecord(await apiRequest<Monitor>(csrf, monitorPath(id), { signal }), id),
        enabled,
        staleTime: 0,
        refetchInterval: (query) => {
          const monitor = query.state.data;
          return live && monitor && (monitor.enabled || isRecoveringMonitor(monitor))
            ? liveRefreshMs(monitor)
            : false;
        },
      });
    },
    useSeries(id, params, enabled) {
      const tile = 'window_seconds' in params;
      return useQuery({
        queryKey: ['monitors', 'detail', id, 'series', params],
        queryFn: async ({ signal }) => {
          const data = await apiRequest<MonitorTimeseriesResult>(
            csrf,
            withParams(`${monitorPath(id)}/timeseries`, params),
            { signal }
          );
          if (!Array.isArray(data.buckets) || !Array.isArray(data.firings)) {
            throw new Error('Invalid chart');
          }
          return data;
        },
        enabled,
        staleTime: 0,
        placeholderData: tile ? undefined : keepPreviousData,
        refetchInterval: tile ? MINUTE : false,
      });
    },
    useFiring(monitorId, firingId, live = true) {
      return useQuery({
        queryKey: ['monitors', 'detail', monitorId, 'firing', firingId],
        queryFn: async ({ signal }) => {
          const detail = await apiRequest<MonitorFiringDetail>(
            csrf,
            firingPath(monitorId, firingId),
            { signal }
          );
          if (detail.firing.id !== firingId || detail.firing.monitorId !== monitorId) {
            throw new Error('Invalid firing');
          }
          return detail;
        },
        staleTime: 0,
        refetchInterval: (query) =>
          live && query.state.data && !query.state.data.firing.endedAt ? MINUTE : false,
      });
    },
    useFiringsForResolve(params) {
      return useQuery({
        queryKey: firingsKey(params),
        queryFn: ({ signal }) => listFirings(params, signal),
        staleTime: 0,
      });
    },
    listFirings,
    firingsKey,
    countFirings: async (params, signal) => {
      const summary = await apiRequest<MonitorFiringSummary>(
        csrf,
        withParams('/monitors/firings/summary', params),
        { signal }
      );
      if (
        !Array.isArray(summary.buckets) ||
        !Number.isFinite(summary.total) ||
        !Number.isFinite(summary.open)
      ) {
        throw new Error('Invalid firing summary');
      }
      return summary;
    },
    useGroups() {
      const { data } = useNotificationGroups();
      return useMemo(() => new Map(data?.map((group) => [group.id, group])), [data]);
    },
    useDeploys: () => ({ marks: [] }),
    monitorOpenHref: (monitor) => monitorHref(monitor.id),
    errorStatus: (error) => (error instanceof ApiError ? error.status : undefined),
    errorDetail: describeApiError,
    Plot,
    useChartMode,
  } satisfies Partial<MonitorSource>;
}
