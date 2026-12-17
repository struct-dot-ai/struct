import { useMonitors } from '../source';
import type {
  MonitorFiringListItem,
  MonitorFiringPage,
  MonitorFiringSummary,
  MonitorSeverity,
} from '../models';
import { useEffect, useMemo, useRef, type MouseEvent } from 'react';
import { keepPreviousData, useQuery } from '@tanstack/react-query';
import { useSearchParams } from 'react-router-dom';
import { focusRing, outlinedButton } from '../../redesign/classes';
import { FilterMenu } from '../../redesign/FilterMenu';
import { PageHeader } from '../../redesign/PageHeader';
import { Pager } from '../../redesign/Pager';
import { SearchField } from '../../redesign/SearchField';
import { SidePanelLayout } from '../../redesign/SidePanel';
import { EmptyState, ErrorState, LoadingState } from '../../redesign/states';
import { MINUTE } from '../../redesign/timeWords';
import { useSidePanelParam } from '../../redesign/useSidePanelParam';
import { useTimeRange, writeTimeRange } from '../../redesign/useTimeRange';
import { useMinuteClock } from '../../redesign/useMinuteClock';
import { cn } from '../../cn';
import { FiringPanel as DefaultPanel } from '../firing-panel/FiringPanel';
import { firingLasted } from '../firing-panel/firing-view';
import { monitorValueFormatter } from '../shared/monitor-values';
import { SendsTo } from '../shared/SendsTo';
import { SeverityWord } from '../shared/SeverityMark';
import { StateWord } from '../shared/StateWord';
import {
  FIRING_SEVERITY_FILTERS,
  FIRING_SEVERITY_LABELS,
  FIRING_STATE_FILTERS,
  FIRING_STATE_LABELS,
  FIRINGS_PAGE_PARAM,
  FIRINGS_PAGE_SIZE,
  FIRINGS_PANEL_PARAM,
  firingEnding,
  firingGroup,
  firingPanelValue,
  firingPeak,
  firingRowState,
  firingsByDay,
  firingsCountText,
  firingsQuery,
  hasFiringsFilters,
  NO_FIRINGS_FILTERS,
  readFiringPanelValue,
  readFiringsFilters,
  readFiringsPage,
  sliceSeconds,
  writeFiringsFilters,
  type FiringsFilters,
} from './firings-view';
import { FiringsCount } from './FiringsCount';
import type { MonitorsTabProps } from '../MonitorsPage';

const DEFAULT_RANGE = '7d';
const SEVERITIES: readonly string[] = ['critical', 'warning', 'info'];
const boxClass = 'border-edge overflow-hidden rounded-[8px] border';
const cell = 'px-2 py-[10px] align-baseline';
// The table is a container and picks its columns by its own width, which an open firing panel
// narrows: each column shows only where Monitor keeps at least 150 px beside the fixed ones.
const tableBoxClass = cn(boxClass, '@container');
const SHOWN = {
  lasted: 'hidden @min-[440px]:table-cell',
  severity: 'hidden @min-[560px]:table-cell',
  peak: 'hidden @min-[650px]:table-cell',
  ended: 'hidden @min-[800px]:table-cell',
  sentTo: 'hidden @min-[950px]:table-cell',
};

function severityOf(firing: MonitorFiringListItem): MonitorSeverity | null {
  return firing.severity && SEVERITIES.includes(firing.severity)
    ? (firing.severity as MonitorSeverity)
    : null;
}

function clock(at: string): string {
  return new Date(at).toISOString().slice(11, 16);
}

export function FiringsTab({
  tabs,
  FiringPanel = DefaultPanel,
}: MonitorsTabProps & { FiringPanel?: typeof DefaultPanel }) {
  const { useMonitorList, useGroups, listFirings, countFirings, firingsKey, errorDetail } =
    useMonitors();
  const [params, setParams] = useSearchParams();
  const filters = readFiringsFilters(params);
  const page = readFiringsPage(params);
  const time = useTimeRange({ defaultRange: DEFAULT_RANGE, clear: [FIRINGS_PAGE_PARAM] });
  const minute = useMinuteClock();
  const panel = useSidePanelParam(FIRINGS_PANEL_PARAM);
  const opened = readFiringPanelValue(panel.value);

  // A range that ends now keeps ending now: read it again each minute.
  const refresh = useRef(time.refresh);
  refresh.current = time.refresh;
  useEffect(() => {
    if (!time.relative) {
      return undefined;
    }
    const timer = setInterval(() => refresh.current(), MINUTE);
    return () => clearInterval(timer);
  }, [time.relative]);

  const query = firingsQuery(filters, time.window);
  const listParams = {
    ...query,
    limit: FIRINGS_PAGE_SIZE,
    offset: (page - 1) * FIRINGS_PAGE_SIZE,
  };
  const list = useQuery<MonitorFiringPage>({
    queryKey: firingsKey(listParams),
    queryFn: ({ signal }) => listFirings(listParams, signal),
    placeholderData: keepPreviousData,
    refetchInterval: MINUTE,
  });
  const summaryParams = {
    ...query,
    since: query.since ?? '',
    bucket_seconds: sliceSeconds(time.window),
  };
  const summary = useQuery<MonitorFiringSummary>({
    queryKey: [...firingsKey(), 'summary', summaryParams],
    queryFn: ({ signal }) => countFirings(summaryParams, signal),
    placeholderData: keepPreviousData,
    refetchInterval: MINUTE,
  });
  const monitorList = useMonitorList();
  const groupsById = useGroups();
  const monitorsById = useMemo(
    () => new Map((monitorList.data ?? []).map((monitor) => [monitor.id, monitor])),
    [monitorList.data]
  );
  // Each monitor's way of writing its values, so Peak reads as the firing panel writes it.
  const formats = useMemo(
    () =>
      new Map(
        [...monitorsById].map(([id, monitor]) => [id, monitorValueFormatter(monitor)] as const)
      ),
    [monitorsById]
  );

  const update = (changes: Partial<FiringsFilters>, replace = false) =>
    setParams((current) => writeFiringsFilters(current, changes), { replace });
  const goToPage = (next: number) =>
    setParams((current) => {
      const updated = new URLSearchParams(current);
      if (next > 1) {
        updated.set(FIRINGS_PAGE_PARAM, String(next));
      } else {
        updated.delete(FIRINGS_PAGE_PARAM);
      }
      return updated;
    });
  // One write: the filters and the range together, back to the last seven days.
  const clearAll = () =>
    setParams((current) =>
      writeTimeRange(
        writeFiringsFilters(current, NO_FIRINGS_FILTERS),
        { range: DEFAULT_RANGE },
        DEFAULT_RANGE
      )
    );
  const retry = () => {
    void list.refetch();
    void summary.refetch();
  };

  const controls = (
    <>
      <SearchField label="Search firings" value={filters.q} onChange={(q) => update({ q }, true)} />
      <FilterMenu
        label="State"
        value={filters.state}
        options={FIRING_STATE_FILTERS.map((value) => ({
          value,
          label: FIRING_STATE_LABELS[value],
        }))}
        onChange={(state) => update({ state })}
      />
      <FilterMenu
        label="Severity"
        value={filters.severity}
        options={FIRING_SEVERITY_FILTERS.map((value) => ({
          value,
          label: FIRING_SEVERITY_LABELS[value],
        }))}
        onChange={(severity) => update({ severity })}
      />
    </>
  );

  const firings = list.data?.firings ?? [];
  // Lasted and the day headings follow the clock, in a fixed range too, whose read does not move.
  const now = Math.max(time.now, Date.parse(minute));
  const narrowed = hasFiringsFilters(filters) || !time.relative || 'from' in time.state;
  const refreshFailed =
    (list.isError && list.data !== undefined) || (summary.isError && summary.data !== undefined);

  const open = (firing: MonitorFiringListItem) =>
    panel.open(firingPanelValue(firing.monitorId, firing.id));
  const openFromRow = (event: MouseEvent, firing: MonitorFiringListItem) => {
    if ((event.target as HTMLElement).closest('button, a')) {
      return;
    }
    open(firing);
  };

  let body;
  if (list.isPending) {
    body = (
      <section className={boxClass}>
        <LoadingState rows={6} label="Loading firings" />
      </section>
    );
  } else if (list.isError && !list.data) {
    body = (
      <section className={boxClass}>
        <ErrorState
          error={list.error}
          detail={errorDetail?.(list.error)}
          size="pane"
          title="Could not load firings"
          onRetry={() => void list.refetch()}
          retrying={list.isFetching}
        />
      </section>
    );
  } else if (firings.length === 0 && page === 1) {
    body = narrowed ? (
      <div
        className={cn(boxClass, 'text-ink-mid flex items-center gap-3 px-4 py-[18px] text-[12px]')}
      >
        No firings match
        <button type="button" onClick={clearAll} className={cn(outlinedButton, 'h-6 px-2.5')}>
          Clear filters
        </button>
      </div>
    ) : (
      <section className={boxClass}>
        <EmptyState size="pane" title="No firings" />
      </section>
    );
  } else {
    const from = (page - 1) * FIRINGS_PAGE_SIZE + 1;
    const multiPage = page > 1 || Boolean(list.data?.hasMore);
    body = (
      <section
        className={cn(tableBoxClass, list.isPlaceholderData && 'opacity-60')}
        aria-busy={list.isPlaceholderData}
      >
        <table aria-label="Firings" className="w-full table-fixed border-collapse text-[12px]">
          <thead>
            <tr className="text-ink-mid text-left text-[11px]">
              <th
                scope="col"
                className="@min-[480px]:w-[150px] w-[118px] py-[9px] pl-4 pr-2 font-normal"
              >
                State
              </th>
              <th scope="col" className="px-2 py-[9px] font-normal">
                Monitor
              </th>
              <th scope="col" className="@min-[480px]:w-[64px] w-[56px] px-2 py-[9px] font-normal">
                Started
              </th>
              <th scope="col" className={cn(SHOWN.lasted, 'w-[90px] px-2 py-[9px] font-normal')}>
                Lasted
              </th>
              <th scope="col" className={cn(SHOWN.peak, 'w-[90px] px-2 py-[9px] font-normal')}>
                Peak
              </th>
              <th scope="col" className={cn(SHOWN.severity, 'w-[104px] px-2 py-[9px] font-normal')}>
                Severity
              </th>
              <th scope="col" className={cn(SHOWN.sentTo, 'px-2 py-[9px] font-normal')}>
                Sent to
              </th>
              <th scope="col" className={cn(SHOWN.ended, 'py-[9px] pl-2 pr-4 font-normal')}>
                How it ended
              </th>
            </tr>
          </thead>
          {firingsByDay(firings, now).map(({ day, firings: rows }) => (
            <tbody key={day}>
              {/* One cell per shown column: a span past the shown columns would add empty ones. */}
              <tr className="border-hair border-t">
                <th
                  scope="rowgroup"
                  colSpan={3}
                  className="text-ink whitespace-nowrap pb-2 pl-4 pr-4 pt-3 text-left text-[12px] font-semibold"
                >
                  {day}
                </th>
                <td className={SHOWN.lasted} />
                <td className={SHOWN.peak} />
                <td className={SHOWN.severity} />
                <td className={SHOWN.sentTo} />
                <td className={SHOWN.ended} />
              </tr>
              {rows.map((firing) => {
                const state = firingRowState(firing);
                const group = firingGroup(firing);
                const severity = severityOf(firing);
                const monitor = monitorsById.get(firing.monitorId);
                const deleted = Boolean(firing.monitorDeleted);
                const selected =
                  opened !== null &&
                  opened.monitorId === firing.monitorId &&
                  opened.firingId === firing.id;
                return (
                  <tr
                    key={firing.id}
                    onClick={deleted ? undefined : (event) => openFromRow(event, firing)}
                    className={cn(
                      'border-hair border-t transition-colors',
                      !deleted && 'hover:bg-fill-hover cursor-pointer',
                      selected && 'bg-fill-selected'
                    )}
                  >
                    <td className="py-[10px] pl-4 pr-2 align-baseline">
                      <StateWord state={state.look} word={state.word} />
                    </td>
                    <td className={cell}>
                      <span className="flex min-w-0 items-baseline gap-2.5">
                        {deleted ? (
                          <span
                            title={`${firing.monitorName} (deleted)`}
                            className="text-ink-mid min-w-0 truncate"
                          >
                            {firing.monitorName} (deleted)
                          </span>
                        ) : (
                          <button
                            type="button"
                            aria-pressed={selected}
                            title={firing.monitorName}
                            onClick={() => open(firing)}
                            className={cn(
                              'text-ink min-w-0 cursor-pointer truncate rounded-[4px] border-0 bg-transparent p-0 text-left font-medium hover:underline',
                              focusRing
                            )}
                          >
                            {firing.monitorName}
                          </button>
                        )}
                        {group ? (
                          <span
                            title={group}
                            className="text-ink-sec @min-[480px]:inline hidden min-w-0 shrink truncate font-mono text-[11px]"
                          >
                            {group}
                          </span>
                        ) : null}
                      </span>
                    </td>
                    <td className={cn(cell, 'tabular-nums')}>{clock(firing.startedAt)}</td>
                    <td className={cn(cell, SHOWN.lasted, 'tabular-nums')}>
                      {firingLasted(firing, now)}
                    </td>
                    <td className={cn(cell, SHOWN.peak, 'truncate tabular-nums')}>
                      {firingPeak(firing, formats.get(firing.monitorId))}
                    </td>
                    <td className={cn(cell, SHOWN.severity)}>
                      {severity ? <SeverityWord severity={severity} /> : null}
                    </td>
                    <td className={cn(cell, SHOWN.sentTo)}>
                      {monitor && !deleted ? (
                        <SendsTo monitor={monitor} groupsById={groupsById} />
                      ) : null}
                    </td>
                    <td
                      className={cn(
                        SHOWN.ended,
                        'text-ink-mid truncate py-[10px] pl-2 pr-4 align-baseline'
                      )}
                    >
                      {firingEnding(firing)}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          ))}
        </table>
        <div className="border-hair text-ink-mid border-t px-4 py-2.5 text-[11px] tabular-nums">
          {summary.data && !summary.isPlaceholderData
            ? firingsCountText(summary.data.total, summary.data.open)
            : ' '}
        </div>
        {multiPage ? (
          <Pager
            from={from}
            to={from + firings.length - 1}
            total={
              summary.data && !summary.isPlaceholderData && !summary.isError
                ? summary.data.total
                : undefined
            }
            hasPrevious={page > 1}
            hasNext={Boolean(list.data?.hasMore)}
            onPrevious={() => goToPage(page - 1)}
            onNext={() => goToPage(page + 1)}
            loading={list.isPlaceholderData}
          />
        ) : null}
      </section>
    );
  }

  return (
    <>
      <PageHeader title="Monitors" tabs={tabs} controls={controls} />
      <SidePanelLayout
        panel={
          opened ? (
            <FiringPanel
              key={panel.value}
              monitorId={opened.monitorId}
              firingId={opened.firingId}
              onClose={panel.close}
              onOpenFiring={(firing) => panel.open(firingPanelValue(firing.monitorId, firing.id))}
            />
          ) : null
        }
      >
        <div className="min-w-0 flex-1">
          <FiringsCount
            time={time}
            summary={summary.data}
            error={summary.isError ? summary.error : null}
            retrying={summary.isFetching}
            onRetry={() => void summary.refetch()}
          />
          {refreshFailed ? (
            <div role="alert" className="text-ink-mid mb-3 flex items-center gap-3 text-[11px]">
              Could not refresh firings; showing the last ones loaded.
              <button type="button" onClick={retry} className={cn(outlinedButton, 'h-6 px-2.5')}>
                Try again
              </button>
            </div>
          ) : null}
          {body}
        </div>
      </SidePanelLayout>
    </>
  );
}
