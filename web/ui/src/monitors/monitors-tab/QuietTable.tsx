import { useMonitors } from '../source';
import type { Monitor } from '../models';
import { type MouseEvent } from 'react';
import { Link, useNavigate } from 'react-router-dom';
import { focusRing } from '../../redesign/classes';
import { Pager } from '../../redesign/Pager';
import { RowCheckbox, selectableRow } from '../../redesign/RowSelection';
import { usePagedRows } from '../../redesign/usePagedRows';
import { useRowSelection } from '../../redesign/useRowSelection';
import { cn } from '../../cn';
import { isSyntheticRule, kindPill, monitorRuleText, reviewText } from '../shared/monitor-facts';
import { SendsTo } from '../shared/SendsTo';
import { SeverityWord } from '../shared/SeverityMark';
import { StateWord } from '../shared/StateWord';
import { utcClock } from '../shared/time';
import { KindPill } from './KindPill';
import { MonitorRowMenu } from './MonitorRowMenu';
import type { MonitorView } from './monitors-tab-view';
import type { MonitorActions } from './useMonitorActions';

export const QUIET_PAGE_SIZE = 50;

const smallButton = `inline-flex h-6 cursor-pointer items-center whitespace-nowrap rounded-[6px] border border-edge bg-transparent px-2.5 text-[11px] text-ink transition-colors hover:bg-fill-hover disabled:pointer-events-none disabled:opacity-50 ${focusRing}`;

function checkedAt(monitor: Monitor, now: number) {
  const at = monitor.lastEvaluatedAt ? Date.parse(monitor.lastEvaluatedAt) : Number.NaN;
  if (!Number.isFinite(at)) {
    return null;
  }
  return (
    <time
      dateTime={monitor.lastEvaluatedAt ?? undefined}
      title={`${new Date(at).toISOString().slice(0, 16).replace('T', ' ')} UTC`}
    >
      {utcClock(at, now).replace(/ \d\d:\d\d$/, '')}
    </time>
  );
}

export function QuietTable({
  views,
  notes,
  review,
  canConfigure,
  groupsById,
  actions,
  resetKey,
}: {
  views: readonly MonitorView[];
  notes: ReadonlyMap<string, string | null>;
  /** "Needs review" is on: each row says why instead of its rule. */
  review: boolean;
  canConfigure: boolean;
  groupsById: ReadonlyMap<string, { name: string }>;
  actions: MonitorActions;
  /** A new search or filter starts again at the first page. */
  resetKey: string;
}) {
  const { monitorOpenHref, isManaged } = useMonitors();
  const canPick = (monitor: Monitor) =>
    canConfigure && !isManaged?.(monitor) && !isSyntheticRule(monitor);
  const { changes, silencing } = actions;
  const remove = changes?.remove;
  const navigate = useNavigate();
  const paged = usePagedRows({ rows: views, pageSize: QUIET_PAGE_SIZE, resetKey });
  const pickable = paged.rows.filter((view) => canPick(view.monitor));
  const selection = useRowSelection(pickable.map((view) => view.monitor.id));
  const picked = pickable.filter((view) => selection.isSelected(view.monitor.id));
  const now = Date.now();

  const pickedMonitors = (keep: (view: MonitorView) => boolean) =>
    picked.filter(keep).map((view) => view.monitor);
  // Unpicks the monitors a bulk action changed, once it is done (after its dialog, if it asks), so
  // the ones that failed stay picked for another try.
  const afterBulk = (promise: Promise<ReadonlyArray<{ id: string }>>) => {
    void promise.then((done) => done.forEach(({ id }) => selection.toggle(id, false)));
  };
  const bulk: Array<{ label: string; run: () => void }> = [];
  if (silencing && picked.some((view) => view.state !== 'off' && view.state !== 'silenced')) {
    bulk.push({
      label: 'Silence for 1 hour',
      run: () =>
        afterBulk(
          silencing.silence(
            pickedMonitors((view) => view.state !== 'off' && view.state !== 'silenced'),
            'hour'
          )
        ),
    });
  }
  if (silencing && picked.some((view) => view.state === 'silenced')) {
    bulk.push({
      label: 'End silence',
      run: () =>
        afterBulk(silencing.endSilence(pickedMonitors((view) => view.state === 'silenced'))),
    });
  }
  if (changes && picked.some((view) => view.state !== 'off')) {
    bulk.push({
      label: 'Turn off',
      run: () => afterBulk(changes.turnOff(pickedMonitors((view) => view.state !== 'off'))),
    });
  }
  if (changes && picked.some((view) => view.state === 'off')) {
    bulk.push({
      label: 'Turn on',
      run: () => afterBulk(changes.turnOn(pickedMonitors((view) => view.state === 'off'))),
    });
  }
  if (remove && picked.length > 0) {
    bulk.push({
      label: 'Delete',
      run: () => afterBulk(remove(pickedMonitors(() => true))),
    });
  }

  const openRow = (event: MouseEvent<HTMLTableRowElement>, monitor: Monitor) => {
    if (event.metaKey || event.ctrlKey || event.shiftKey || event.button !== 0) {
      return;
    }
    if ((event.target as HTMLElement).closest('a, button, input, [role="menu"], [role="dialog"]')) {
      return;
    }
    void navigate(monitorOpenHref(monitor));
  };

  return (
    <section aria-label="Quiet monitors">
      <div className="flex min-h-6 flex-wrap items-center justify-between gap-3 pb-2.5">
        <h2 className="text-ink m-0 text-[13px] font-semibold">Quiet</h2>
        {selection.anySelected ? (
          <div
            role="toolbar"
            aria-label="Selected monitors"
            className="flex flex-wrap items-center justify-end gap-2"
          >
            <span className="text-ink text-[11px] font-medium tabular-nums">
              {selection.count} selected
            </span>
            {bulk.map((action) => (
              <button
                key={action.label}
                type="button"
                disabled={actions.pending}
                onClick={action.run}
                className={smallButton}
              >
                {action.label}
              </button>
            ))}
            <button
              type="button"
              onClick={selection.clear}
              className={cn(
                'text-ink-mid hover:text-ink cursor-pointer rounded-[4px] border-0 bg-transparent px-1 text-[11px]',
                focusRing
              )}
            >
              Clear
            </button>
          </div>
        ) : null}
      </div>
      <div className="border-edge overflow-hidden rounded-[8px] border">
        <table aria-label="Monitors" className="w-full table-fixed border-collapse text-[12px]">
          <thead>
            <tr className={cn(selectableRow, 'text-ink-mid text-left text-[11px]')}>
              <th scope="col" className="w-9 py-[9px] pl-4 pr-0 font-normal">
                {pickable.length > 0 ? (
                  <RowCheckbox
                    checked={selection.headerState}
                    onCheckedChange={selection.toggleAll}
                    label="Select every monitor on this page"
                    shown={selection.anySelected}
                  />
                ) : null}
              </th>
              <th scope="col" className="py-[9px] pl-2 pr-3.5 font-normal">
                Name
              </th>
              <th scope="col" className="w-[124px] px-2 py-[9px] font-normal sm:w-[190px]">
                State
              </th>
              <th scope="col" className="hidden w-[104px] px-2 py-[9px] font-normal md:table-cell">
                Severity
              </th>
              <th scope="col" className="hidden w-[170px] px-2 py-[9px] font-normal lg:table-cell">
                Sends to
              </th>
              <th scope="col" className="hidden w-[64px] px-2 py-[9px] font-normal md:table-cell">
                Checked
              </th>
              <th scope="col" className="w-12 py-[9px] pl-2 pr-4">
                <span className="sr-only">Actions</span>
              </th>
            </tr>
          </thead>
          <tbody>
            {paged.rows.map((view) => {
              const { monitor, state } = view;
              const pill = kindPill(monitor);
              const why = review ? reviewText(monitor, now) : '';
              const sub = why || monitorRuleText(monitor);
              const pickableRow = canPick(monitor);
              return (
                <tr
                  key={monitor.id}
                  onClick={(event) => openRow(event, monitor)}
                  className={cn(
                    selectableRow,
                    'border-hair hover:bg-fill-hover cursor-pointer border-t transition-colors',
                    selection.isSelected(monitor.id) && 'bg-fill-selected'
                  )}
                >
                  <td className="py-[13px] pl-4 pr-0 align-baseline">
                    {pickableRow ? (
                      <RowCheckbox
                        checked={selection.isSelected(monitor.id)}
                        onCheckedChange={(on) => selection.toggle(monitor.id, on)}
                        label={`Select ${monitor.name}`}
                        shown={selection.anySelected}
                      />
                    ) : null}
                  </td>
                  <td className="py-[13px] pl-2 pr-3.5 align-baseline">
                    <span className="flex min-w-0 items-baseline gap-2.5">
                      <Link
                        to={monitorOpenHref(monitor)}
                        title={monitor.name}
                        className={cn(
                          'text-ink min-w-0 max-w-full truncate rounded-[4px] font-medium hover:underline',
                          focusRing
                        )}
                      >
                        {monitor.name}
                      </Link>
                      {/* Below 640 px a row shows only its name: the pill would squeeze it to a letter. */}
                      {pill ? <KindPill className="hidden sm:inline">{pill}</KindPill> : null}
                      {sub ? (
                        <span
                          title={sub}
                          className={cn(
                            'hidden min-w-0 flex-1 truncate text-[11px] sm:inline',
                            why ? 'text-ink-sec' : 'text-ink-mid'
                          )}
                        >
                          {sub}
                        </span>
                      ) : null}
                    </span>
                  </td>
                  <td className="px-2 py-[13px] align-baseline">
                    <StateWord state={state} note={notes.get(monitor.id)} />
                  </td>
                  <td className="hidden px-2 py-[13px] align-baseline md:table-cell">
                    <SeverityWord severity={monitor.severity} />
                  </td>
                  <td className="hidden px-2 py-[13px] align-baseline lg:table-cell">
                    <SendsTo monitor={monitor} groupsById={groupsById} />
                  </td>
                  <td className="text-ink-mid hidden px-2 py-[13px] align-baseline text-[11px] tabular-nums md:table-cell">
                    {checkedAt(monitor, now)}
                  </td>
                  <td className="py-[9px] pl-2 pr-4 text-right align-middle">
                    <MonitorRowMenu view={view} canConfigure={canConfigure} actions={actions} />
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
        <Pager {...paged.pager} />
      </div>
    </section>
  );
}
