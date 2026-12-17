import { useEffect, useId, useState } from 'react';
import { useQueryClient } from '@tanstack/react-query';
import type { DashboardV1 } from './dashboard-v1';
import { type DashboardReads, makeReadQueue, OPEN_READ_META } from './dashboard-read';
import { readChoice, readWindow } from './dashboard-view-state';

export const cadence = { Off: 0, '30s': 30_000, '1m': 60_000, '5m': 300_000 };
export type Cadence = keyof typeof cadence;

export type DashboardContentProps = {
  dashboard: DashboardV1;
  showCurrentMonitorEvidence?: boolean;
  search: URLSearchParams;
  setSearch: (update: (params: URLSearchParams) => URLSearchParams) => void;
} & Pick<DashboardReads, 'read' | 'dashboardId'>;

export const AUTO_REFRESH_CHOICES = Object.keys(cadence) as Cadence[];
export type AutoRefresh = Cadence;

/**
 * What one open of a dashboard reads with: its queue, its Refresh generation, auto refresh's ticks
 *, monitor evidence's refresh, and the window and variable choices in its link.
 * The viewer reads through this one place.
 */
export function useDashboardView({
  dashboard,
  dashboardId,
  read,
  search,
  showCurrentMonitorEvidence = false,
}: Omit<DashboardContentProps, 'setSearch' | 'dashboard'> & {
  dashboard: Pick<DashboardV1, 'time' | 'variables'>;
}) {
  const openId = useId();
  const [enqueue] = useState(makeReadQueue);
  const [generation, setGeneration] = useState(0);
  // Auto refresh's ticks, and the reads started since the last one.
  const [tick, setTick] = useState(0);
  const [ticked] = useState(() => new Set<string>());
  const [monitorRefresh, setMonitorRefresh] = useState(0);
  const [auto, setAuto] = useState<Cadence>('Off');
  const time = readWindow(search, dashboard.time);
  const scope = {
    read,
    openId,
    enqueue,
    generation,
    dashboardId,
    ticked: cadence[auto] ? ticked : undefined,
  };
  const variables = dashboard.variables ?? [];
  const choices = variables.map((variable) => ({
    name: variable.name,
    field: variable.field,
    multi: variable.multi,
    value: readChoice(search, variable),
  }));
  const cache = useQueryClient().getQueryCache();
  useEffect(() => {
    if (!cadence[auto]) {
      return;
    }
    // Reads already running when auto refresh starts hold its first tick, as reads a tick starts
    // hold the next one.
    ticked.clear();
    const running = [
      ...cache.findAll({ queryKey: ['dashboard-query', openId] }),
      // A card's read keyed outside `dashboard-query` (an SLO panel's) is marked with this open.
      ...cache.findAll({ predicate: (query) => query.meta?.[OPEN_READ_META] === openId }),
    ];
    for (const query of running) {
      if (query.state.fetchStatus !== 'idle') {
        ticked.add(query.queryHash);
      }
    }
    let timer: number | undefined;
    function schedule() {
      window.clearInterval(timer);
      if (document.visibilityState === 'visible') {
        timer = window.setInterval(() => {
          // A tick is skipped while a read started since the last one is still running or queued.
          if (
            [...ticked].some((hash) => (cache.get(hash)?.state.fetchStatus ?? 'idle') !== 'idle')
          ) {
            return;
          }
          ticked.clear();
          setTick((value) => value + 1);
        }, cadence[auto]);
      }
    }
    schedule();
    document.addEventListener('visibilitychange', schedule);
    return () => {
      window.clearInterval(timer);
      document.removeEventListener('visibilitychange', schedule);
    };
  }, [auto, cache, openId, ticked]);
  return {
    scope,
    time,
    variables,
    choices,
    tick,
    auto,
    setAuto,
    /** Whether auto refresh is on: a card's read mark says so. */
    autoOn: cadence[auto] > 0,
    monitorRefresh: showCurrentMonitorEvidence ? monitorRefresh : undefined,
    refresh: () => {
      setGeneration((value) => value + 1);
      if (showCurrentMonitorEvidence) {
        setMonitorRefresh((value) => value + 1);
      }
    },
  };
}
