import { useMonitors, type MonitorSource } from '../source';
import type { ListMonitorFiringsParams } from '../models';
import { useEffect, useRef } from 'react';
import { useQuery } from '@tanstack/react-query';
import { MINUTE } from '../../redesign/timeWords';
import { HISTORY_SPAN, isCantRunEpisode, type HistoryFiring } from './monitor-page-view';

const PAGE = 200;
const MOST_PAGES = 10;
/** The most firings one read collects, page by page. */
export const MOST_FIRINGS = PAGE * MOST_PAGES;

/** Rows that are times the monitor was not checked: data gap markers, failed checks, can't-run. */
export const GAP_STATES = ['no_data', 'evaluation_error', 'unhealthy'] as const;

export type HistoryRead = { firings: HistoryFiring[]; capped: boolean };
/**
 * The alerts read: `capped` past 2,000 started in 30 days. `allOpen` only when one page held every
 * open alert: across pages, a firing that closes between two reads moves an unread one back past
 * the next offset, so a read of several pages can miss one. `openCapped` when the open read
 * stopped at 2,000 with more left.
 */
export type AlertsRead = HistoryRead & { allOpen: boolean; openCapped: boolean };

/** Every page, up to 2,000 rows; `onePage` when the first page held them all. */
async function readPages(
  listFirings: MonitorSource['listFirings'],
  params: Omit<ListMonitorFiringsParams, 'limit' | 'offset'>,
  signal: AbortSignal
): Promise<HistoryRead & { onePage: boolean }> {
  const firings: HistoryFiring[] = [];
  for (let page = 0; page < MOST_PAGES; page += 1) {
    const data = await listFirings({ ...params, limit: PAGE, offset: page * PAGE }, signal);
    firings.push(...data.firings);
    if (!data.hasMore) {
      return { firings, capped: false, onePage: page === 0 };
    }
  }
  return { firings, capped: true, onePage: false };
}

/**
 * The monitor's last 30 days, refreshed every minute: its alerts (the newest 2,000 that started in
 * the 30 days, `capped` past that, and every open one, however old) and the times it was not
 * checked: the newest 200 gap marks and open Can't run episodes, and the episodes that ended, which
 * are stored `resolved` and so are found among the resolved rows by their `unhealthy` details. The
 * list filters on when a firing started, so an alert open for longer than 30 days takes its own
 * read. Both keys sit under `/monitors/firings`, so every firing change refreshes them.
 */
export function useMonitorHistory(monitorId: string) {
  const { listFirings, firingsKey } = useMonitors();
  const alerts = useQuery({
    queryKey: [...firingsKey(), { monitor_id: monitorId, history: 'alerts' }],
    queryFn: async ({ signal }): Promise<AlertsRead> => {
      const since = new Date(Date.now() - HISTORY_SPAN).toISOString();
      const [recent, open] = await Promise.all([
        readPages(
          listFirings,
          { monitor_id: monitorId, open_only: false, alerts_only: true, since },
          signal
        ),
        readPages(
          listFirings,
          { monitor_id: monitorId, open_only: true, alerts_only: true },
          signal
        ),
      ]);
      const byId = new Map(recent.firings.map((firing) => [firing.id, firing]));
      for (const firing of open.firings) {
        if (!byId.has(firing.id)) {
          byId.set(firing.id, firing);
        }
      }
      return {
        firings: [...byId.values()],
        capped: recent.capped,
        allOpen: open.onePage,
        openCapped: open.capped,
      };
    },
    refetchInterval: MINUTE,
    enabled: Boolean(monitorId),
  });
  useReportOpenAlertsRead(monitorId, alerts.isPending, alerts.data);
  const gaps = useQuery({
    queryKey: [...firingsKey(), { monitor_id: monitorId, history: 'gaps' }],
    queryFn: async ({ signal }): Promise<HistoryRead> => {
      const since = new Date(Date.now() - HISTORY_SPAN).toISOString();
      const [marks, resolved] = await Promise.all([
        listFirings(
          { monitor_id: monitorId, open_only: false, state: [...GAP_STATES], since, limit: PAGE },
          signal
        ),
        readPages(
          listFirings,
          { monitor_id: monitorId, open_only: false, state: ['resolved'], since },
          signal
        ),
      ]);
      const firings = [...marks.firings, ...resolved.firings.filter(isCantRunEpisode)].sort(
        (a, b) => Date.parse(b.startedAt) - Date.parse(a.startedAt)
      );
      return { firings, capped: marks.hasMore || resolved.capped };
    },
    refetchInterval: MINUTE,
    enabled: Boolean(monitorId),
  });
  return { alerts, gaps };
}

function useReportOpenAlertsRead(
  monitorId: string,
  pending: boolean,
  read: Pick<AlertsRead, 'allOpen' | 'openCapped'> | undefined
) {
  const { reportRead } = useMonitors();
  const reported = useRef<string | null>(null);
  let outcome = 'unavailable';
  if (read?.allOpen) {
    outcome = 'complete';
  } else if (read) {
    outcome = read.openCapped ? 'capped' : 'incomplete';
  }
  useEffect(() => {
    if (reported.current === monitorId || pending) {
      return;
    }
    reported.current = monitorId;
    try {
      reportRead?.('detail', outcome);
    } catch {
      // Telemetry never breaks the page.
    }
  }, [monitorId, pending, outcome, reportRead]);
}
