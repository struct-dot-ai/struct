import type { MouseEvent } from 'react';
import { Link, useNavigate, useSearchParams } from 'react-router-dom';
import { objectiveParts, sloRows, sloSummaryLine, type SloRow } from './slo-view';
import { focusRing, outlinedButton } from '../redesign/classes';
import { PageHeader } from '../redesign/PageHeader';
import { Pager } from '../redesign/Pager';
import { SearchField } from '../redesign/SearchField';
import { EmptyState, ErrorState, LoadingState } from '../redesign/states';
import { usePagedRows } from '../redesign/usePagedRows';
import { sloRoutes } from './routes';
import { cn } from '../cn';
import { useCanConfigureMonitors } from './source';
import { StateWord } from '../monitors/shared/StateWord';
import { useSloList } from './slo-data';
import { useSloAlertHealth } from './slo-data';
import { SloMenu } from './SloMenu';
import { useSloActions, type SloActions } from './useSloActions';
import type { MonitorsTabProps } from '../monitors/MonitorsPage';

const boxClass = 'border-edge overflow-hidden rounded-[8px] border';
const PAGE_SIZE = 50;

/** Budget left as the design draws it: a thin bar, the number, and how far over when spent. */
export function BudgetLeft({ row }: { row: Pick<SloRow, 'budget'> }) {
  const { budget } = row;
  return (
    <span className="flex min-w-0 items-center gap-2">
      {budget.known ? (
        <span aria-hidden="true" className="bg-track relative h-1 w-12 shrink-0 rounded-full">
          <span
            className="bg-bar absolute inset-y-0 left-0 rounded-full"
            style={{ width: `${budget.bar}%` }}
          />
        </span>
      ) : null}
      <span
        className={cn(
          'whitespace-nowrap tabular-nums',
          budget.known ? 'text-ink' : 'text-ink-mid',
          budget.known && budget.bar <= 10 && 'font-medium'
        )}
      >
        {budget.left}
      </span>
      {budget.over ? (
        <span className="text-status-strong whitespace-nowrap text-[11px] tabular-nums">
          {budget.over}
        </span>
      ) : null}
    </span>
  );
}

function SlosTable({
  rows,
  canConfigure,
  actions,
  resetKey,
}: {
  rows: SloRow[];
  canConfigure: boolean;
  actions: SloActions;
  resetKey: string;
}) {
  const navigate = useNavigate();
  const paged = usePagedRows({ rows, pageSize: PAGE_SIZE, resetKey });
  const openRow = (event: MouseEvent<HTMLTableRowElement>, row: SloRow) => {
    if (event.metaKey || event.ctrlKey || event.shiftKey || event.button !== 0) {
      return;
    }
    if ((event.target as HTMLElement).closest('a, button, input, [role="menu"], [role="dialog"]')) {
      return;
    }
    void navigate(sloRoutes.slo(row.slo.id));
  };
  return (
    <div className={boxClass}>
      <table aria-label="SLOs" className="w-full table-fixed border-collapse text-[12px]">
        <thead>
          <tr className="text-ink-mid text-left text-[11px]">
            <th scope="col" className="py-[9px] pl-4 pr-3 font-normal">
              Name
            </th>
            <th scope="col" className="hidden w-[150px] px-2 py-[9px] font-normal md:table-cell">
              Objective
            </th>
            <th scope="col" className="hidden w-[84px] px-2 py-[9px] font-normal lg:table-cell">
              Attained
            </th>
            <th scope="col" className="w-[104px] px-2 py-[9px] font-normal sm:w-[170px]">
              Budget left
            </th>
            <th scope="col" className="hidden w-[80px] px-2 py-[9px] font-normal md:table-cell">
              Burn, 1 h
            </th>
            <th scope="col" className="w-[96px] px-2 py-[9px] font-normal sm:w-[170px]">
              State
            </th>
            <th scope="col" className="w-12 py-[9px] pl-2 pr-4">
              <span className="sr-only">Actions</span>
            </th>
          </tr>
        </thead>
        <tbody>
          {paged.rows.map((row) => {
            const { slo } = row;
            const objective = objectiveParts(slo);
            return (
              <tr
                key={slo.id}
                onClick={(event) => openRow(event, row)}
                className="border-hair hover:bg-fill-hover cursor-pointer border-t transition-colors"
              >
                <td className="py-[13px] pl-4 pr-3 align-baseline">
                  <span className="flex min-w-0 flex-col gap-0.5 sm:flex-row sm:items-baseline sm:gap-2.5">
                    <Link
                      to={sloRoutes.slo(slo.id)}
                      title={slo.name}
                      className={cn(
                        'text-ink min-w-0 max-w-full truncate rounded-[4px] font-medium hover:underline',
                        focusRing
                      )}
                    >
                      {slo.name}
                    </Link>
                    <span title={slo.service} className="text-ink-mid min-w-0 truncate text-[11px]">
                      {slo.service}
                    </span>
                  </span>
                </td>
                <td className="hidden px-2 py-[13px] align-baseline md:table-cell">
                  <span className="text-ink tabular-nums">{objective.target}</span>{' '}
                  <span className="text-ink-mid text-[11px]">{objective.window}</span>
                </td>
                <td
                  className={cn(
                    'hidden px-2 py-[13px] align-baseline tabular-nums lg:table-cell',
                    row.budget.attained === '–' ? 'text-ink-mid' : 'text-ink'
                  )}
                >
                  {row.budget.attained}
                </td>
                <td className="px-2 py-[13px] align-baseline">
                  <BudgetLeft row={row} />
                </td>
                <td
                  className={cn(
                    'hidden px-2 py-[13px] align-baseline tabular-nums md:table-cell',
                    row.budget.burn === '–' ? 'text-ink-mid' : 'text-ink'
                  )}
                >
                  {row.budget.burn}
                </td>
                <td className="px-2 py-[13px] align-baseline">
                  <StateWord state={row.state} note={row.note} />
                </td>
                <td className="py-[9px] pl-2 pr-4 text-right align-middle">
                  <SloMenu
                    slo={slo}
                    state={row.state}
                    canConfigure={canConfigure}
                    actions={actions}
                  />
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
      <Pager {...paged.pager} />
    </div>
  );
}

/**
 * The SLOs tab: search and New SLO on the tabs line; one row an SLO with
 * its objective, what it attained, the budget left, the last hour's burn and its state, out of
 * budget first. A failed read says so with Try again, also when older rows are still shown.
 */
export function SlosTab({ tabs }: MonitorsTabProps) {
  const [params, setParams] = useSearchParams();
  const query = params.get('q') ?? '';
  const list = useSloList();
  const canConfigure = useCanConfigureMonitors();
  const actions = useSloActions();
  const healthOf = useSloAlertHealth();
  const slos = list.data ?? [];
  const rows = sloRows(slos, query, Date.now(), healthOf);
  const summary = sloSummaryLine(rows);

  const setQuery = (q: string) =>
    setParams(
      (current) => {
        const next = new URLSearchParams(current);
        if (q) {
          next.set('q', q);
        } else {
          next.delete('q');
        }
        return next;
      },
      { replace: true }
    );

  const controls = (
    <>
      <SearchField label="Search SLOs" value={query} onChange={setQuery} />
      {canConfigure ? (
        <Link to={sloRoutes.create()} className={outlinedButton}>
          New SLO
        </Link>
      ) : null}
    </>
  );

  let body;
  if (list.isPending) {
    body = (
      <section className={boxClass}>
        <LoadingState rows={5} label="Loading SLOs" />
      </section>
    );
  } else if (list.isError && !list.data) {
    body = (
      <section className={boxClass}>
        <ErrorState
          error={list.error}
          size="pane"
          title="Could not load SLOs"
          onRetry={() => void list.refetch()}
          retrying={list.isFetching}
        />
      </section>
    );
  } else {
    // A failed read after an earlier one keeps what was read and says so, whatever it shows.
    const stale = list.isError ? (
      <div
        role="alert"
        className="border-edge text-ink mb-3 flex flex-wrap items-center gap-3 rounded-[8px] border px-4 py-2.5 text-[12px]"
      >
        <span className="min-w-0">Could not refresh SLOs. These are from the last read.</span>
        <button
          type="button"
          onClick={() => void list.refetch()}
          disabled={list.isFetching}
          className={cn(outlinedButton, 'h-6 px-2.5')}
        >
          Try again
        </button>
      </div>
    ) : null;
    let shown;
    if (slos.length === 0) {
      shown = (
        <section className={boxClass}>
          <EmptyState
            size="pane"
            title="No SLOs yet"
            action={
              canConfigure ? (
                <Link to={sloRoutes.create()} className={outlinedButton}>
                  New SLO
                </Link>
              ) : undefined
            }
          />
        </section>
      );
    } else if (rows.length === 0) {
      shown = (
        <div
          className={cn(
            boxClass,
            'text-ink-mid flex items-center gap-3 px-4 py-[18px] text-[12px]'
          )}
        >
          No SLOs match
          <button
            type="button"
            onClick={() => setQuery('')}
            className={cn(
              'border-edge text-ink hover:bg-fill-hover inline-flex h-6 cursor-pointer items-center whitespace-nowrap rounded-[6px] border bg-transparent px-2.5 text-[11px]',
              focusRing
            )}
          >
            Clear filters
          </button>
        </div>
      );
    } else {
      shown = (
        <section aria-label="SLOs">
          {summary ? <p className="text-ink-sec m-0 pb-2.5 text-[12px]">{summary}</p> : null}
          <SlosTable rows={rows} canConfigure={canConfigure} actions={actions} resetKey={query} />
        </section>
      );
    }
    body = (
      <>
        {stale}
        {shown}
      </>
    );
  }

  return (
    <>
      <PageHeader title="Monitors" tabs={tabs} controls={controls} />
      {body}
      {actions.dialog}
    </>
  );
}
