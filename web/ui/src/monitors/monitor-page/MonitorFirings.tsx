import type { Monitor } from '../models';
import { useState } from 'react';
import { Pager } from '../../redesign/Pager';
import { ErrorState, LoadingState } from '../../redesign/states';
import { usePagedRows, type PagedRows } from '../../redesign/usePagedRows';
import { cn } from '../../cn';
import { groupWords } from '../firing-panel/firing-link';
import { firingLasted, isOpenFiring, readFiringFacts } from '../firing-panel/firing-view';
import { firingStateWord } from '../shared/monitor-state';
import { monitorValueFormatter } from '../shared/monitor-values';
import { StateWord } from '../shared/StateWord';
import { utcClock } from '../shared/time';
import {
  gapWhy,
  groupHead,
  HISTORY_SPAN,
  ribbonRows,
  ribbonTicks,
  type HistoryFiring,
} from './monitor-page-view';
import { MOST_FIRINGS, type AlertsRead, type HistoryRead } from './useMonitorHistory';
import type { UseQueryResult } from '@tanstack/react-query';

const PAGE_SIZE = 50;
const box = 'border-edge bg-sheet rounded-[8px] border';
const head = 'text-ink-mid text-[11px]';
/** State, Started, Ended, Lasted, Peak, group, Resolve; Ended and Resolve leave below `md`. */
const firingColumns =
  'grid-cols-[minmax(96px,1.2fr)_minmax(84px,1fr)_minmax(56px,0.7fr)_minmax(56px,0.7fr)_minmax(0,1fr)] md:grid-cols-[minmax(110px,1.2fr)_minmax(96px,1fr)_minmax(96px,1fr)_minmax(64px,0.7fr)_minmax(64px,0.7fr)_minmax(0,1fr)_76px]';
const gapColumns =
  'grid-cols-[minmax(84px,1fr)_minmax(84px,1fr)_minmax(0,1.5fr)] md:grid-cols-[150px_150px_130px_90px_minmax(0,1fr)]';

export function MonitorFirings({
  monitor,
  alerts,
  gaps,
  now,
  selectedId,
  onOpen,
  onResolve,
}: {
  monitor: Monitor;
  alerts: UseQueryResult<AlertsRead>;
  gaps: UseQueryResult<HistoryRead>;
  now: number;
  selectedId: string | null;
  onOpen: (firingId: string) => void;
  onResolve?: (firing: HistoryFiring) => void;
}) {
  const [showGaps, setShowGaps] = useState(false);
  const rows = [...(alerts.data?.firings ?? [])].sort(
    (a, b) => Date.parse(b.startedAt) - Date.parse(a.startedAt)
  );
  const paged = usePagedRows({ rows, pageSize: PAGE_SIZE, resetKey: monitor.id });
  const gapRows = gaps.data?.firings ?? [];
  const window = { from: now - HISTORY_SPAN, to: now };
  const format = monitorValueFormatter(monitor);
  const column = groupHead(monitor);

  let gapToggle: string | null = null;
  if (gaps.data && gapRows.length > 0) {
    const many = gaps.data.capped
      ? `the latest ${gapRows.length.toLocaleString('en-US')}`
      : gapRows.length.toLocaleString('en-US');
    gapToggle = showGaps
      ? 'Hide times it was not checked'
      : `Show ${many} ${gapRows.length === 1 ? 'time' : 'times'} it was not checked`;
  }

  let body;
  if (alerts.isError && !alerts.data) {
    body = (
      <ErrorState
        size="pane"
        error={alerts.error}
        title="Could not load its firings"
        onRetry={() => void alerts.refetch()}
        retrying={alerts.isFetching}
      />
    );
  } else if (!alerts.data) {
    body = <LoadingState size="pane" label="Loading its firings" />;
  } else {
    // The line shows the firings and the times it was not checked, so a monitor that only failed
    // its checks still gets one; a failed refresh says so whether or not it had rows.
    const ribbon = ribbonRows(rows, gaps.data?.firings ?? [], window, now);
    const ticks = ribbonTicks(window);
    body = (
      <>
        {alerts.isError ? (
          <p role="alert" className="text-ink-mid m-0 pb-2 text-[11px]">
            Could not refresh its firings; showing them as last loaded.{' '}
            <button
              type="button"
              onClick={() => void alerts.refetch()}
              className="text-ink underline"
            >
              Try again
            </button>
          </p>
        ) : null}
        {ribbon.length > 0 ? (
          <>
            <div className={box}>
              <div
                className={cn(
                  head,
                  'grid grid-cols-[minmax(0,110px)_minmax(0,1fr)] gap-3.5 px-4 py-2 md:grid-cols-[150px_minmax(0,1fr)]'
                )}
              >
                <span className="truncate">{column}</span>
                <span aria-hidden="true" className="relative block h-4">
                  {ticks.map((tick, index) => (
                    <span
                      key={tick.at}
                      className={cn(
                        'absolute top-0 whitespace-nowrap',
                        index === ticks.length - 1 && '-translate-x-full',
                        index > 0 && index < ticks.length - 1 && 'max-md:hidden'
                      )}
                      style={{ left: `${tick.left}%` }}
                    >
                      {tick.label}
                    </span>
                  ))}
                </span>
              </div>
              {ribbon.map((line) => (
                <div
                  key={line.key}
                  className="border-hair grid grid-cols-[minmax(0,110px)_minmax(0,1fr)] items-center gap-3.5 border-t px-4 py-2 md:grid-cols-[150px_minmax(0,1fr)]"
                >
                  <span className="min-w-0 truncate font-mono text-[11px]">{line.name}</span>
                  <span className="bg-fill-hover relative block h-3 rounded-[2px]">
                    {line.gaps.map((gap) => (
                      <span
                        key={gap.id}
                        role="img"
                        aria-label={gap.label}
                        title={gap.label}
                        className="absolute inset-y-0 min-w-[3px] rounded-[2px] bg-[repeating-linear-gradient(135deg,var(--color-ink-muted)_0_2px,transparent_2px_4px)] opacity-70"
                        style={{ left: `${gap.left}%`, width: `${gap.width}%` }}
                      />
                    ))}
                    {line.blocks.map((block) => (
                      <button
                        key={block.id}
                        type="button"
                        aria-label={block.label}
                        aria-pressed={selectedId === block.id}
                        title={block.label}
                        onClick={() => onOpen(block.id)}
                        className={cn(
                          'absolute inset-y-0 min-w-[3px] cursor-pointer rounded-[2px] border-0 p-0',
                          block.look === 'firing' ||
                            block.look === 'recovering' ||
                            block.look === 'pending'
                            ? 'bg-status'
                            : 'bg-ink-muted',
                          selectedId === block.id && 'ring-ink ring-2 ring-offset-1'
                        )}
                        style={{ left: `${block.left}%`, width: `${block.width}%` }}
                      />
                    ))}
                  </span>
                </div>
              ))}
            </div>
            <div className="h-4" />
          </>
        ) : null}
        {rows.length === 0 ? (
          <div className={cn(box, 'text-ink-mid px-4 py-3.5 text-[12px]')}>
            Has not fired in the last 30 days
          </div>
        ) : (
          <FiringsTable
            rows={rows}
            paged={paged}
            capped={alerts.data.capped}
            column={column}
            format={format}
            now={now}
            selectedId={selectedId}
            onOpen={onOpen}
            onResolve={onResolve}
          />
        )}
      </>
    );
  }

  return (
    <section aria-labelledby="monitor-firings" className="pt-7">
      <div className="flex min-h-6 items-center justify-between gap-3 pb-2.5">
        <h2 id="monitor-firings" className="m-0 text-[13px] font-semibold">
          Firings
        </h2>
        <span className="inline-flex items-center gap-3 text-[11px]">
          {gapToggle ? (
            <button
              type="button"
              onClick={() => setShowGaps((shown) => !shown)}
              aria-expanded={showGaps}
              className="text-ink-mid hover:text-ink underline"
            >
              {gapToggle}
            </button>
          ) : null}
          <span className="text-ink-mid">Last 30 days</span>
        </span>
      </div>
      {gaps.isError ? (
        <p role="alert" className="text-ink-mid m-0 pb-2 text-[11px]">
          {gaps.data
            ? 'Could not refresh the times it was not checked; showing them as last loaded.'
            : 'Could not load the times it was not checked, so none are marked.'}{' '}
          <button type="button" onClick={() => void gaps.refetch()} className="text-ink underline">
            Try again
          </button>
        </p>
      ) : null}
      {body}
      {showGaps && gapRows.length > 0 ? (
        <div className={cn(box, 'mt-3.5')}>
          <div className={cn(head, gapColumns, 'grid gap-3.5 px-4 py-2')}>
            <span className="max-md:hidden">Not checked</span>
            <span>Started</span>
            <span className="max-md:hidden">Ended</span>
            <span>Lasted</span>
            <span>Why</span>
          </div>
          {gapRows.map((gap) => (
            <div
              key={gap.id}
              className={cn(
                gapColumns,
                'border-hair grid items-baseline gap-3.5 border-t px-4 py-2.5 text-[12px] tabular-nums'
              )}
            >
              <span className="text-ink-mid flex items-baseline gap-[7px] max-md:hidden">
                <span
                  aria-hidden="true"
                  className="border-ink-muted size-[7px] self-center rounded-full border-[1.5px]"
                />
                Not checked
              </span>
              <span className="whitespace-nowrap">{utcClock(Date.parse(gap.startedAt), now)}</span>
              <span className="whitespace-nowrap max-md:hidden">
                {gap.endedAt ? utcClock(Date.parse(gap.endedAt), now) : 'Now'}
              </span>
              <span>{firingLasted(gap, now)}</span>
              <span className="text-ink-sec min-w-0 break-words">{gapWhy(gap)}</span>
            </div>
          ))}
        </div>
      ) : null}
    </section>
  );
}

/** The firings table, 50 to a page, with **Resolve** on each open row. */
function FiringsTable({
  rows,
  paged,
  capped,
  column,
  format,
  now,
  selectedId,
  onOpen,
  onResolve,
}: {
  rows: HistoryFiring[];
  paged: PagedRows<HistoryFiring>;
  /** The read stopped at 2,000 firings started in the 30 days. */
  capped: boolean;
  column: string;
  format: (value: number) => string;
  now: number;
  selectedId: string | null;
  onOpen: (firingId: string) => void;
  onResolve?: (firing: HistoryFiring) => void;
}) {
  return (
    <>
      <div className={box}>
        <div className={cn(head, firingColumns, 'grid gap-3.5 px-4 py-2')}>
          <span>State</span>
          <span>Started</span>
          <span className="max-md:hidden">Ended</span>
          <span>Lasted</span>
          <span>Peak</span>
          <span className="truncate">{column}</span>
          <span className="max-md:hidden" />
        </div>
        {paged.rows.map((firing) => {
          const state = firingStateWord(firing);
          const open = isOpenFiring(firing);
          const peak = readFiringFacts(firing).peak;
          const group = groupWords(firing.groupDimensions);
          const started = utcClock(Date.parse(firing.startedAt), now);
          const selected = selectedId === firing.id;
          return (
            <div
              key={firing.id}
              className={cn(
                firingColumns,
                'border-hair relative grid min-h-6 items-center gap-3.5 border-t px-4 py-2.5 text-[12px] tabular-nums',
                selected ? 'bg-fill-selected' : 'hover:bg-fill-hover'
              )}
            >
              <button
                type="button"
                aria-pressed={selected}
                aria-label={`${state.word}, started ${started} UTC${group ? `, ${group}` : ''}`}
                onClick={() => onOpen(firing.id)}
                className="absolute inset-0 h-full w-full cursor-pointer border-0 bg-transparent p-0"
              />
              <StateWord
                state={state.look}
                word={state.word}
                note={open ? firingLasted(firing, now) : undefined}
              />
              <span className="whitespace-nowrap">{started}</span>
              <span className="text-ink-mid whitespace-nowrap max-md:hidden">
                {firing.endedAt ? utcClock(Date.parse(firing.endedAt), now) : 'Still open'}
              </span>
              <span>{firingLasted(firing, now)}</span>
              <span className="truncate">{peak === null ? '' : format(peak)}</span>
              <span className="min-w-0 truncate font-mono text-[11px]">{group}</span>
              <span className="flex justify-end max-md:hidden">
                {open && onResolve ? (
                  <button
                    type="button"
                    onClick={() => onResolve(firing)}
                    className="border-edge bg-sheet text-ink hover:bg-fill-hover relative z-[1] inline-flex h-6 items-center whitespace-nowrap rounded-[6px] border px-2.5 text-[11px]"
                  >
                    Resolve
                  </button>
                ) : null}
              </span>
            </div>
          );
        })}
      </div>
      {rows.length > PAGE_SIZE ? <Pager {...paged.pager} /> : null}
      {capped ? (
        <p className="text-ink-mid m-0 pt-2 text-[11px]">
          Showing the newest {MOST_FIRINGS.toLocaleString('en-US')} firings of the last 30 days.
        </p>
      ) : null}
    </>
  );
}
