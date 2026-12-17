import { createContext, useContext, type ComponentType } from 'react';
import type { PlotProps } from '../redesign/RangeChart';
import type { RangeMark } from '../redesign/rangeChartSpec';
import type { TimeWindow } from '../redesign/timeWords';
import type {
  ListMonitorFiringsParams,
  Monitor,
  MonitorFiringDetail,
  MonitorFiringListItem,
  MonitorFiringPage,
  MonitorFiringSummary,
  MonitorTimeseriesResult,
  SeriesParams,
  SummaryParams,
} from './models';
import type { SilenceChoice } from './shared/silence';
import type { FiringWrites } from './firing-panel/useFiringWrites';

export {
  useFiringWrites,
  undeliveredResolve,
  type FiringRequest,
} from './firing-panel/useFiringWrites';
export {
  sendForEach,
  undeliveredAllClear,
  useMonitorChanges,
  useMonitorSilence,
} from './shared/monitor-writes';

type Read<T> = {
  data: T | undefined;
  error: unknown;
  isPending: boolean;
  isFetching: boolean;
  isError: boolean;
  isRefetchError: boolean;
  refetch: () => unknown;
};
export type MonitorTarget = Pick<Monitor, 'id' | 'name'>;
type Change = (monitors: readonly MonitorTarget[]) => Promise<MonitorTarget[]>;
export type MonitorChanges = {
  pending: boolean;
  turnOn: Change;
  turnOff: Change;
  remove?: Change;
};
export type MonitorSilence = {
  pending: boolean;
  silence: (
    monitors: readonly MonitorTarget[],
    choice: SilenceChoice,
    reason?: string
  ) => Promise<MonitorTarget[]>;
  endSilence: Change;
};

export type MonitorSource = {
  useMonitorList: () => Read<Monitor[]>;
  useOpenFirings: () => Read<{ firings: MonitorFiringListItem[]; complete: boolean }>;
  useGroups: () => ReadonlyMap<string, { name: string }>;
  useMonitor: (id: string, enabled: boolean, live: boolean) => Read<Monitor>;
  useSeries: (
    id: string,
    params: SeriesParams,
    enabled?: boolean
  ) => Read<MonitorTimeseriesResult> & { dataUpdatedAt: number; isPlaceholderData: boolean };
  useFiring: (monitorId: string, firingId: string, live?: boolean) => Read<MonitorFiringDetail>;
  useFiringsForResolve: (params: ListMonitorFiringsParams) => Read<MonitorFiringPage>;
  listFirings: (
    params: ListMonitorFiringsParams,
    signal: AbortSignal
  ) => Promise<MonitorFiringPage>;
  countFirings: (params: SummaryParams, signal: AbortSignal) => Promise<MonitorFiringSummary>;
  firingsKey: (params?: ListMonitorFiringsParams) => readonly unknown[];
  useDeploys: (window: TimeWindow) => {
    marks: RangeMark[];
    isError?: boolean;
    hasData?: boolean;
    refetch?: () => unknown;
  };
  useChanges: () => MonitorChanges | null;
  useSilence: () => MonitorSilence | null;
  useRefreshMonitor: () => ((id: string) => Promise<void>) | null;
  useFiringWrites: () => FiringWrites | null;
  useEditLinks: (
    monitor: Monitor,
    editable: boolean,
    managed: boolean
  ) => {
    edit?: string;
    duplicate?: string;
    proposal?: string;
  };
  isManaged?: (monitor: Pick<Monitor, 'labels'>) => boolean;
  monitorOpenHref: (monitor: Monitor) => string;
  newMonitorHref?: string;
  issueHref?: (id: string) => string;
  groupsHref?: (id?: string) => string;
  exploreHref?: (monitor: Monitor, window: TimeWindow) => string | null;
  errorStatus: (error: unknown) => number | undefined;
  errorDetail?: (error: unknown) => string | undefined;
  reportRead?: (page: 'list' | 'detail', outcome: string) => void;
  toast: { success: (message: string) => void; error: (message: string) => void };
  Plot: ComponentType<PlotProps>;
  useChartMode: () => 'light' | 'dark';
};

export const MonitorContext = createContext<MonitorSource | null>(null);

export function useMonitors() {
  const source = useContext(MonitorContext);
  if (!source) throw new Error('Missing MonitorContext');
  return source;
}
