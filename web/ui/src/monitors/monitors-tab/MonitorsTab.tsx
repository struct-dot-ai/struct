import { useMonitors } from '../source';
import type { MonitorFiringListItem } from '../models';
import { useEffect, useMemo, useRef } from 'react';
import { Link, useSearchParams } from 'react-router-dom';
import { outlinedButton, focusRing } from '../../redesign/classes';
import { FilterMenu } from '../../redesign/FilterMenu';
import { PageHeader } from '../../redesign/PageHeader';
import { SearchField } from '../../redesign/SearchField';
import { EmptyState, ErrorState, LoadingState } from '../../redesign/states';
import { cn } from '../../cn';
import { openFiringsByMonitor } from '../shared/open-firings';
import { MonitorAskDialog } from './MonitorAskDialog';
import { MonitorRowMenu } from './MonitorRowMenu';
import {
  buildMonitorsView,
  hasFilters,
  KIND_FILTER_LABELS,
  NO_FILTERS,
  notCheckingWhy,
  readFilters,
  STATE_FILTER_LABELS,
  STATE_FILTERS,
  stateNote,
  writeFilters,
  type MonitorsFilters,
} from './monitors-tab-view';
import { MonitorTile } from './MonitorTile';
import { NotCheckingCard } from './NotCheckingCard';
import { QuietTable } from './QuietTable';
import { useMonitorActions } from './useMonitorActions';
import type { MonitorsTabProps } from '../MonitorsPage';

const boxClass = 'border-edge overflow-hidden rounded-[8px] border';

const NO_OPEN_FIRINGS: ReadonlyMap<string, MonitorFiringListItem[]> = new Map();

export function MonitorsTab({ tabs }: MonitorsTabProps) {
  const [params, setParams] = useSearchParams();
  const filters = readFilters(params);
  const { useMonitorList, useOpenFirings, useGroups, newMonitorHref, errorDetail } = useMonitors();
  const list = useMonitorList();
  const openFirings = useOpenFirings();
  const groupsById = useGroups();
  const openByMonitor = useMemo(
    () => openFiringsByMonitor(openFirings.data?.firings),
    [openFirings.data]
  );
  // Until the open firings are read in full, Turn off asks first for every monitor. A refresh that
  // failed keeps the last read on the tiles, but the dialogs no longer count from it.
  const firingsKnown = !openFirings.isError && openFirings.data?.complete === true;
  const actions = useMonitorActions(
    openFirings.isError ? NO_OPEN_FIRINGS : openByMonitor,
    firingsKnown
  );
  const canConfigure = actions.changes !== null;
  useReportOpenFiringsRead(openFirings.isPending, openFirings.data?.complete);
  const now = Date.now();
  const monitors = list.data ?? [];
  const view = buildMonitorsView(monitors, filters, now);
  const filtered = hasFilters(filters);

  const update = (changes: Partial<MonitorsFilters>, replace = false) =>
    setParams((current) => writeFilters(current, changes), { replace });

  const kinds = view.kinds.includes(filters.kind) ? view.kinds : [...view.kinds, filters.kind];
  const controls = (
    <>
      <SearchField
        label="Search monitors"
        value={filters.q}
        onChange={(q) => update({ q }, true)}
      />
      <FilterMenu
        label="State"
        value={filters.state}
        options={STATE_FILTERS.map((value) => ({
          value,
          label: STATE_FILTER_LABELS[value],
          count: list.data ? view.stateCounts[value] : undefined,
        }))}
        onChange={(state) => update({ state })}
      />
      <FilterMenu
        label="Kind"
        value={filters.kind}
        options={kinds.map((value) => ({
          value,
          label: KIND_FILTER_LABELS[value],
          count: list.data ? view.kindCounts[value] : undefined,
        }))}
        onChange={(kind) => update({ kind })}
      />
      <button
        type="button"
        aria-pressed={filters.review}
        onClick={() => update({ review: !filters.review })}
        className={cn(
          'border-edge text-ink hover:bg-fill-hover inline-flex h-8 cursor-pointer items-center gap-1.5 whitespace-nowrap rounded-[6px] border bg-transparent px-2.5 text-[11px] transition-colors',
          filters.review && 'bg-fill-selected font-medium',
          focusRing
        )}
      >
        Needs review
        {view.reviewCount > 0 ? (
          <span className="text-ink-mid font-normal tabular-nums">{view.reviewCount}</span>
        ) : null}
      </button>
      {canConfigure && newMonitorHref ? (
        <Link to={newMonitorHref} className={outlinedButton}>
          New monitor
        </Link>
      ) : null}
    </>
  );

  const notes = new Map<string, string | null>();
  for (const item of [...view.hot, ...view.broken, ...view.quiet]) {
    notes.set(
      item.monitor.id,
      stateNote(item, openByMonitor.get(item.monitor.id), now, openFirings.data?.complete === true)
    );
  }
  const nothingShown = view.hot.length + view.broken.length + view.quiet.length === 0;

  let body;
  if (list.isPending) {
    body = (
      <section className={boxClass}>
        <LoadingState rows={6} label="Loading monitors" />
      </section>
    );
  } else if (list.isError) {
    body = (
      <section className={boxClass}>
        <ErrorState
          error={list.error}
          detail={errorDetail?.(list.error)}
          size="pane"
          title="Could not load monitors"
          onRetry={() => void list.refetch()}
          retrying={list.isFetching}
        />
      </section>
    );
  } else if (monitors.length === 0) {
    body = (
      <section className={boxClass}>
        <EmptyState size="pane" title="No monitors" />
      </section>
    );
  } else if (nothingShown) {
    body = (
      <div
        className={cn(boxClass, 'text-ink-mid flex items-center gap-3 px-4 py-[18px] text-[12px]')}
      >
        No monitors match
        {filtered ? (
          <button
            type="button"
            onClick={() => setParams((current) => writeFilters(current, NO_FILTERS))}
            className={cn(
              'border-edge text-ink hover:bg-fill-hover inline-flex h-6 cursor-pointer items-center whitespace-nowrap rounded-[6px] border bg-transparent px-2.5 text-[11px]',
              focusRing
            )}
          >
            Clear filters
          </button>
        ) : null}
      </div>
    );
  } else {
    body = (
      <>
        {view.hot.length > 0 || view.broken.length > 0 ? (
          <div className="mb-6 flex flex-wrap gap-4">
            {view.hot.map((item) => (
              <MonitorTile
                key={item.monitor.id}
                view={item}
                note={notes.get(item.monitor.id) ?? null}
                groupsById={groupsById}
                menu={<MonitorRowMenu view={item} canConfigure={canConfigure} actions={actions} />}
              />
            ))}
            {view.broken.length > 0 ? (
              <NotCheckingCard
                entries={view.broken.map((item) => ({
                  view: item,
                  note: notes.get(item.monitor.id) ?? null,
                  why: notCheckingWhy(item, openByMonitor.get(item.monitor.id), now),
                }))}
              />
            ) : null}
          </div>
        ) : null}
        {view.quiet.length > 0 ? (
          <QuietTable
            views={view.quiet}
            notes={notes}
            review={filters.review}
            canConfigure={canConfigure}
            groupsById={groupsById}
            actions={actions}
            resetKey={JSON.stringify(filters)}
          />
        ) : null}
      </>
    );
  }

  return (
    <>
      <PageHeader title="Monitors" tabs={tabs} controls={controls} />
      {body}
      <MonitorAskDialog actions={actions} groupsById={groupsById} />
    </>
  );
}

function useReportOpenFiringsRead(pending: boolean, complete: boolean | undefined) {
  const { reportRead } = useMonitors();
  const reported = useRef(false);
  useEffect(() => {
    if (reported.current || pending) {
      return;
    }
    reported.current = true;
    let outcome = 'unavailable';
    if (complete !== undefined) {
      outcome = complete ? 'complete' : 'capped';
    }
    try {
      reportRead?.('list', outcome);
    } catch {
      // Telemetry never breaks the page.
    }
  }, [pending, complete, reportRead]);
}
