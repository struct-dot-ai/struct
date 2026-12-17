import type { CSSProperties } from 'react';
import { focusRing } from '../redesign/classes';
import { EmptyState, LoadingState } from '../redesign/states';
import { ObservationError as ErrorState } from './ObservationError';
import { cn } from '../cn';
import { recordTime } from './observationDetail';
import { shownValue } from './observationTelemetry';
import type { LatestPlan } from './observationTelemetry';
import type { LatestRecordsQuery } from './useLatestRecords';

/** The list shows this many of the values its records carry; a record's panel shows all of its own. */
const SHOWN_VALUES = 3;

/**
 * "Latest events" (or "Latest spans" for an observation that sends no event) on one observation's
 * page: when each was captured, its name, up to three of the values it carries, and
 * its trace. A row opens its record in the panel beside the page.
 */
export function LatestRecords({
  latest,
  plan,
  selected,
  onOpen,
}: {
  latest: LatestRecordsQuery;
  plan: LatestPlan;
  selected: string | null;
  onOpen: (id: string) => void;
}) {
  const events = plan.signal === 'logs';
  const rows = latest.data?.rows;
  // The first values these records carry: a version that sent none of them takes no column.
  const indexed = plan.columns.map((column, index) => ({ ...column, index }));
  const carried = indexed.filter(({ index }) => rows?.some((row) => row.values[index] !== null));
  const columns = (carried.length > 0 ? carried : indexed).slice(0, SHOWN_VALUES);
  const panelOpen = selected !== null;
  // A phone shows the time and the name; the values and the trace join from `sm` up.
  const grid = {
    '--latest-columns': [
      '140px',
      'minmax(0,1.2fr)',
      ...columns.map(() => 'minmax(0,1fr)'),
      ...(panelOpen ? [] : ['88px']),
    ].join(' '),
  } as CSSProperties;
  const gridClass =
    'grid grid-cols-[124px_minmax(0,1fr)] gap-4 sm:[grid-template-columns:var(--latest-columns)]';
  const wide = 'hidden sm:block';
  // A failed refresh says so above the rows it last read, rather than passing them off as current.
  const stale =
    latest.isError && rows ? (
      <ErrorState
        size="panel"
        error={latest.error}
        title={
          events ? 'Could not refresh the latest events' : 'Could not refresh the latest spans'
        }
        onRetry={() => void latest.refetch()}
        retrying={latest.isFetching}
      />
    ) : null;
  let body;
  if (rows && rows.length > 0) {
    body = (
      <div
        role="table"
        aria-label={events ? 'Latest events' : 'Latest spans'}
        className="text-[12px]"
      >
        <div
          role="row"
          className={cn(gridClass, 'text-ink-mid border-hair border-b px-4 pb-2 text-[11px]')}
          style={grid}
        >
          <span role="columnheader">Time</span>
          <span role="columnheader">{events ? 'Event' : 'Span'}</span>
          {columns.map((column) => (
            <span role="columnheader" key={column.key} className={cn(wide, 'truncate')}>
              {column.label}
            </span>
          ))}
          {panelOpen ? null : (
            <span role="columnheader" className={wide}>
              Trace
            </span>
          )}
        </div>
        {rows.map((row) => {
          const open = row.id === selected;
          const when = recordTime(row.at);
          return (
            <div
              role="row"
              key={row.id}
              className={cn(
                gridClass,
                'border-hair text-ink-sec relative border-b px-4 py-[9px] last:border-b-0',
                open ? 'bg-fill-selected' : 'hover:bg-fill-hover'
              )}
              style={grid}
            >
              <button
                type="button"
                aria-pressed={open}
                aria-label={`${open ? 'Close' : 'Open'} ${row.name || (events ? 'event' : 'span')} of ${when}`}
                onClick={() => onOpen(open ? '' : row.id)}
                className={cn(
                  'absolute inset-0 cursor-pointer rounded-none bg-transparent',
                  focusRing
                )}
              />
              <span role="cell" className="tabular-nums">
                {when}
              </span>
              <span role="cell" className="text-ink truncate">
                {row.name || '–'}
              </span>
              {columns.map((column) => (
                <span role="cell" key={column.key} className={cn(wide, 'truncate')}>
                  {shownValue(row.values[column.index])}
                </span>
              ))}
              {panelOpen ? null : (
                <span role="cell" className={cn(wide, 'text-ink-mid font-mono text-[11px]')}>
                  {row.traceId ? `${row.traceId.slice(0, 8)}…` : '–'}
                </span>
              )}
            </div>
          );
        })}
      </div>
    );
  } else if (rows) {
    body = (
      <EmptyState
        size="pane"
        title={events ? 'No events in the last day' : 'No spans in the last day'}
      />
    );
  } else if (latest.isError) {
    body = (
      <ErrorState
        size="pane"
        error={latest.error}
        title={events ? 'Could not load the latest events' : 'Could not load the latest spans'}
        onRetry={() => void latest.refetch()}
        retrying={latest.isFetching}
      />
    );
  } else {
    body = (
      <LoadingState
        rows={4}
        label={events ? 'Loading the latest events' : 'Loading the latest spans'}
      />
    );
  }
  return (
    <section>
      <h2 className="text-ink m-0 mb-2 text-[12px] font-medium">
        {events ? 'Latest events' : 'Latest spans'}
      </h2>
      {stale}
      <div className="border-edge rounded-[8px] border py-2">{body}</div>
    </section>
  );
}
