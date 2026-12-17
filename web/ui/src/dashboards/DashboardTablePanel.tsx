import { useLayoutEffect, useMemo, useRef } from 'react';
import { ArrowDown, ArrowUp } from 'lucide-react';
import { focusRing } from '../redesign/classes';
import { TableBody, TableCell, TableHead, TableHeader, TableRow } from '../redesign/table';
import type { DashboardQueryDoc, TablePanel } from './dashboard-v1';
import { cn } from '../cn';
import { type DashboardPanelScope, useDashboardPanelRead } from './dashboard-read';
import { type TableRows, tableCell, tableRows } from './dashboard-table';
import { columnKind, nextSort, sortedRows, type TableSort } from './dashboard-table-sort';
import { DashboardQueryEmpty, DashboardQueryError } from './DashboardQueryState';
import type { TelemetryQueryRequest } from './models';

const amount = new Intl.NumberFormat('en-US', { maximumSignificantDigits: 17 });

function RowsTable({
  data,
  title,
  wrap,
  maxRows,
  sort,
  onSort,
}: {
  data: TableRows;
  title: string;
  wrap: TablePanel['wrap'];
  maxRows: number;
  sort?: TableSort | null;
  onSort?: (column: string) => void;
}) {
  const viewport = useRef<HTMLDivElement>(null);
  const table = useRef<HTMLTableElement>(null);
  const cutoff = useRef<HTMLTableRowElement>(null);
  const measures = data.columns.map(({ key }) => key.startsWith('value:'));
  const capped = data.rows.length > maxRows;
  const wraps = new Set(typeof wrap === 'string' ? [wrap] : wrap);

  useLayoutEffect(() => {
    const scroller = viewport.current;
    const element = table.current;
    if (!scroller || !element) {
      return;
    }
    const end = cutoff.current;
    if (!end) {
      scroller.style.removeProperty('max-height');
      return;
    }
    const resize = () => {
      const rowsHeight = end.getBoundingClientRect().bottom - element.getBoundingClientRect().top;
      const scrollbar = scroller.offsetHeight - scroller.clientHeight;
      scroller.style.maxHeight = `${Math.ceil(rowsHeight + scrollbar)}px`;
    };
    resize();
    const observer = new ResizeObserver(resize);
    observer.observe(scroller);
    observer.observe(element);
    return () => observer.disconnect();
  }, [capped, data, maxRows, wrap]);

  return (
    <div
      ref={viewport}
      role="region"
      aria-label={`${title} rows`}
      tabIndex={0}
      className={cn(
        'focus-visible:ring-ring max-w-full overflow-auto focus-visible:outline-none focus-visible:ring-2',
        capped && '[scrollbar-gutter:stable]'
      )}
    >
      <table ref={table} aria-label={title} className="text-foreground w-full text-xs">
        <TableHeader className="bg-card [&_th]:bg-fill-hover sticky top-0 z-10">
          <TableRow>
            {data.columns.map(({ key, label }, index) => {
              const headerClass = cn(
                'h-8 px-2 font-medium text-ink-sec',
                measures[index] && 'text-right'
              );
              const sorted = sort?.column === key ? sort : null;
              if (!onSort) {
                return (
                  <TableHead key={key} scope="col" className={headerClass}>
                    {label}
                  </TableHead>
                );
              }
              const Arrow = sorted?.descending ? ArrowDown : ArrowUp;
              let order: 'ascending' | 'descending' | undefined;
              if (sorted) {
                order = sorted.descending ? 'descending' : 'ascending';
              }
              return (
                <TableHead key={key} scope="col" aria-sort={order} className={headerClass}>
                  <button
                    type="button"
                    title={`Sort by ${label}`}
                    onClick={() => onSort(key)}
                    className={cn(
                      'hover:text-foreground inline-flex max-w-full cursor-pointer items-center gap-1 rounded-[3px] border-0 bg-transparent p-0 text-left font-[inherit] text-inherit',
                      sorted && 'text-foreground',
                      focusRing
                    )}
                  >
                    <span className="truncate">{label}</span>
                    {sorted ? <Arrow aria-hidden className="size-3 shrink-0" /> : null}
                  </button>
                </TableHead>
              );
            })}
          </TableRow>
        </TableHeader>
        <TableBody>
          {data.rows.map(({ key, cells }, rowIndex) => (
            <TableRow key={key} ref={capped && rowIndex === maxRows - 1 ? cutoff : undefined}>
              {data.columns.map(({ key: columnKey, name }, index) => {
                const cell = cells[index];
                const text = tableCell(cell);
                const numeric =
                  measures[index] &&
                  typeof cell === 'number' &&
                  Number.isFinite(cell) &&
                  !text.includes('e');
                const wrapCell = wraps.has(name);
                return (
                  <TableCell
                    key={columnKey}
                    className={cn(
                      'px-2 py-1.5 align-top',
                      measures[index] && 'text-right tabular-nums'
                    )}
                  >
                    <div
                      className={cn(
                        measures[index] && 'ml-auto',
                        wrapCell
                          ? 'min-w-32 max-w-96 whitespace-pre-wrap [overflow-wrap:anywhere]'
                          : 'max-w-64 truncate'
                      )}
                      title={wrapCell && !numeric ? undefined : text}
                    >
                      {numeric && cell !== 0 ? amount.format(cell) : text}
                    </div>
                  </TableCell>
                );
              })}
            </TableRow>
          ))}
        </TableBody>
      </table>
    </div>
  );
}

export function DashboardTablePanel({
  panel,
  title,
  query,
  request,
  scope,
  sort = null,
  onSort,
}: {
  panel: TablePanel;
  title: string;
  query: DashboardQueryDoc;
  request: TelemetryQueryRequest;
  scope: DashboardPanelScope;
  /** The rows' order by a column: the rows already read, never a new read. */
  sort?: TableSort | null;
  /** Makes each header a button that sorts by its column, and again the other way. */
  onSort?: (sort: TableSort) => void;
}) {
  const { read, retry } = useDashboardPanelRead(scope, request);
  const result = read.data?.result;
  const data = useMemo(() => (result ? tableRows(query, result) : null), [query, result]);
  const rows = useMemo(() => (data ? sortedRows(data, sort) : []), [data, sort]);
  if (read.isError || (result && (!data || (data.rows.length && !data.columns.length)))) {
    return <DashboardQueryError error={read.error} onRetry={retry} />;
  }
  if (!data) {
    return <p role="status">Loading…</p>;
  }
  return (
    <div className="space-y-1.5">
      {read.data?.namesUnchecked ? (
        <p role="status">
          Some field or metric names couldn’t be verified. Results may be incomplete.
        </p>
      ) : null}
      {data.truncated ? (
        <p role="status">Some rows aren’t shown. Narrow the time range or query.</p>
      ) : null}
      {data.rows.length ? (
        <RowsTable
          data={rows === data.rows ? data : { ...data, rows }}
          title={title}
          wrap={panel.wrap}
          maxRows={panel.max_rows ?? 20}
          sort={sort}
          onSort={
            onSort
              ? (column) => {
                  const index = data.columns.findIndex(({ key }) => key === column);
                  onSort(
                    nextSort(sort, column, columnKind(data.rows.map(({ cells }) => cells[index])))
                  );
                }
              : undefined
          }
        />
      ) : (
        <DashboardQueryEmpty text={panel.empty_text} />
      )}
    </div>
  );
}
