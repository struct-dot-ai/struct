import { createContext, useContext, useMemo, type ComponentType } from 'react';
import type { RangeChartProps } from '../redesign/RangeChart';
import { DAY } from '../redesign/timeWords';
import type { TimeRangeControl } from '../redesign/useTimeRange';
import type { readCatalog } from './catalog';
import {
  readVersionStarts,
  VERSION_FIELD,
  versionStartsDocument,
  type QueryDocument,
} from './documents';
import type { ServiceMonitor } from './health';
import type { ServiceSignals, SignalsWindow } from './signals';
import { describeExploreFailure } from '../telemetry/explore-results';
import { errorMessage } from '../telemetry/transport';

type Read = { isPending: boolean; error: unknown; refetch: () => unknown };
type Answer = Read & { data?: { result: unknown; evalTime: number } };

export type ServiceSignalsRead = {
  read: Read;
  byService: ReadonlyMap<string, ServiceSignals>;
  window: SignalsWindow;
  truncated: boolean;
  /** True when `read` shares the underlying query with `useInventory` so retries deduplicate. */
  sharesInventory?: boolean;
};

export type ServiceSource = {
  useRead: (
    document: QueryDocument | null,
    enabled?: boolean,
    optional?: readonly string[]
  ) => Answer;
  useInventory: (enabled?: boolean) => { read: Read; names: string[]; truncated: boolean };
  useSignals?: (time: TimeRangeControl) => ServiceSignalsRead;
  useMonitors: () => Read & { byService: Map<string, ServiceMonitor[]> };
  useSentMetrics: (service: string) => Read & { data?: Awaited<ReturnType<typeof readCatalog>> };
  RangeChart: ComponentType<RangeChartProps>;
  describeFailure: (error: unknown) => string;
  describeMonitorFailure: (error: unknown) => string;
  copyText: (value: string) => Promise<void>;
  exploreLink?: (service: string, time: TimeRangeControl) => string;
  monitorsLink?: (service: string) => string;
  monitorLink?: (id: string) => string;
};
export const ServicesContext = createContext<ServiceSource | null>(null);
export function useServices() {
  const source = useContext(ServicesContext);
  if (!source) throw new Error('Missing ServicesContext');
  return source;
}
/**
 * One service's version starts over the last 7 days and when that lookback began.
 * A service whose spans never carried a version has no deploys to show.
 */
export function useVersionStarts(service: string) {
  const { useRead } = useServices();
  const document = useMemo(() => versionStartsDocument(service), [service]);
  const read = useRead(document, true, [VERSION_FIELD]);
  const versions = useMemo(() => readVersionStarts(read.data?.result), [read.data]);
  const since = (read.data?.evalTime ?? Date.now()) - 7 * DAY;
  return { read, versions, since };
}

/** A failed telemetry read in the words Explore uses: the server's reasons, else Try again. */
export function describeServiceFailure(error: unknown): string {
  return describeExploreFailure(error).messages.join(' ');
}

/** A failed monitors read: the server's own words, else nothing beyond the title. */
export function describeMonitorReadFailure(error: unknown): string {
  return errorMessage(error, '');
}
