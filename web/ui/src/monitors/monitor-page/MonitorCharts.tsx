import { useMonitors } from '../source';
import type { Monitor } from '../models';
import { useEffect, useRef } from 'react';
import { liveRefreshMs } from '../condition/monitorLifecycle';
import { ErrorState, LoadingState } from '../../redesign/states';
import { TimeBar } from '../../redesign/TimeBar';
import type { TimeRangeControl } from '../../redesign/useTimeRange';
import { monitorLimit, monitorValueFormatter } from '../shared/monitor-values';
import { StateWord } from '../shared/StateWord';
import { useKeptData } from '../shared/useKeptData';
import { ValueChart } from '../shared/ValueChart';
import { chartGroups, readWindow, visibleLast } from './chart-groups';
import type { HistoryFiring } from './monitor-page-view';

/** The most charts drawn; groups past it are named in a note. */
const MOST_CHARTS = 12;

/**
 * A window that ends now moves on at the monitor's pace (`period`), so a page left open reads and
 * charts the checks that follow; a fixed window stays where it is.
 */
function useLiveWindow(time: TimeRangeControl, period: number | false) {
  const refresh = useRef(time.refresh);
  useEffect(() => {
    refresh.current = time.refresh;
  });
  useEffect(() => {
    if (!time.relative || period === false) {
      return undefined;
    }
    const timer = setInterval(() => refresh.current(), period);
    return () => clearInterval(timer);
  }, [time.relative, period]);
}

export function MonitorCharts({
  monitor,
  time,
  alerts,
}: {
  monitor: Monitor;
  time: TimeRangeControl;
  /** The page's firings read: each group's state follows its rows (`chartGroups`). */
  alerts?: readonly HistoryFiring[];
}) {
  useLiveWindow(time, monitor.enabled ? liveRefreshMs(monitor) : false);
  const window = readWindow(time.window, time.now);
  const { useSeries, useDeploys, errorDetail } = useMonitors();
  const read = useSeries(monitor.id, {
    start: new Date(window.from).toISOString(),
    end: new Date(window.to).toISOString(),
  });
  // A read for a window that moved on, or that a write asked for, keeps the charts it had if it fails.
  const series = useKeptData(monitor.id, read);

  const deploys = useDeploys(time.window);
  const { marks } = deploys;
  // A deploys read that failed leaves the charts up and says the marks are missing or old.
  const deploysNote = deploys.isError ? (
    <p role="alert" className="text-ink-mid m-0 pb-2 text-[11px]">
      {deploys.hasData
        ? 'Could not refresh the deploys; showing them as last loaded.'
        : 'Could not load the deploys; the charts show none.'}{' '}
      <button type="button" onClick={() => void deploys.refetch?.()} className="text-ink underline">
        Try again
      </button>
    </p>
  ) : null;

  let body;
  if (read.isError && !series) {
    body = (
      <ErrorState
        size="pane"
        error={read.error}
        detail={errorDetail?.(read.error)}
        title="Could not load the charts"
        onRetry={() => void read.refetch()}
        retrying={read.isFetching}
      />
    );
  } else if (!series) {
    body = <LoadingState size="pane" label="Loading the charts" />;
  } else if (series.queryError) {
    body = (
      <ErrorState
        size="pane"
        error={series.queryError}
        title="Its query failed"
        detail={series.queryError}
        onRetry={() => void read.refetch()}
        retrying={read.isFetching}
      />
    );
  } else {
    const groups = chartGroups(series, time.now, alerts);
    const shown = groups.slice(0, MOST_CHARTS);
    const hidden = groups.length - shown.length + (series.groupsTruncated ?? 0);
    // The rule's one line, if it has one: a condition's stored threshold copy is not its rule.
    const limit = monitorLimit(monitor)?.value ?? null;
    const format = monitorValueFormatter(monitor, series.unitLabel ?? null);
    body = (
      <>
        {read.isError ? (
          <p role="alert" className="text-ink-mid m-0 pb-2 text-[11px]">
            Could not refresh the charts; showing them as last loaded.{' '}
            <button
              type="button"
              onClick={() => void read.refetch()}
              className="text-ink underline"
            >
              Try again
            </button>
          </p>
        ) : null}
        <div className="flex flex-wrap gap-4">
          {shown.map((group) => {
            const now = visibleLast(group.points, time.window);
            return (
              <div
                key={group.key}
                className="border-edge bg-sheet flex min-w-0 flex-[1_1_320px] flex-col gap-2.5 rounded-[8px] border px-4 py-3.5"
              >
                <div className="flex min-w-0 items-baseline justify-between gap-3">
                  <span className="min-w-0 truncate font-mono text-[11px]">{group.name}</span>
                  <StateWord state={group.look} word={group.word} note={group.note} />
                </div>
                <div className="flex min-w-0 items-baseline gap-2">
                  <span className="text-ink text-[26px] font-medium tabular-nums leading-none tracking-[-0.02em]">
                    {now === null ? '—' : format(now)}
                  </span>
                  {limit !== null ? (
                    <span className="text-ink-mid truncate text-[12px]">limit {format(limit)}</span>
                  ) : null}
                </div>
                <ValueChart
                  window={time.window}
                  name={group.name || monitor.name}
                  points={group.points}
                  limit={limit}
                  spans={group.spans}
                  marks={marks}
                  label={`${group.name || monitor.name}, ${group.word}`}
                  onSelect={time.setWindow}
                />
              </div>
            );
          })}
        </div>
        {hidden > 0 ? (
          <p className="text-ink-mid m-0 pt-2 text-[11px]">
            {hidden.toLocaleString('en-US')} more {hidden === 1 ? 'group' : 'groups'} not drawn.
          </p>
        ) : null}
      </>
    );
  }

  return (
    <section aria-label="Values" className="pt-[22px]">
      <TimeBar time={time} className="pb-3.5" />
      {deploysNote}
      {body}
    </section>
  );
}
