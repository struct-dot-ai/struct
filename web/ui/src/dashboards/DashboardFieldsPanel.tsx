import { useMemo } from 'react';
import { TableBody, TableCell, TableHead, TableHeader, TableRow } from '../redesign/table';
import type { DashboardQueryDoc, FieldsPanel } from './dashboard-v1';
import { dashboardFields } from './dashboard-fields';
import { type DashboardPanelScope, useDashboardPanelRead } from './dashboard-read';
import { DashboardQueryEmpty, DashboardQueryError } from './DashboardQueryState';
import type { TelemetryQueryRequest } from './models';

const countFormat = new Intl.NumberFormat();
const shareFormat = new Intl.NumberFormat(undefined, {
  style: 'percent',
  maximumFractionDigits: 2,
});

export function DashboardFieldsPanel({
  panel,
  query,
  request,
  scope,
}: {
  panel: FieldsPanel;
  query: DashboardQueryDoc;
  request: TelemetryQueryRequest;
  scope: DashboardPanelScope;
}) {
  const { read, retry } = useDashboardPanelRead(scope, request);
  const result = read.data?.result;
  const top = panel.top ?? 5;
  const groups = useMemo(
    () => (result ? dashboardFields(query, result, top) : null),
    [query, result, top]
  );
  if (read.isError || (result && !groups)) {
    return <DashboardQueryError error={read.error} onRetry={retry} />;
  }
  if (!groups) {
    return <p role="status">Loading…</p>;
  }
  return (
    <div className="space-y-4">
      {read.data?.namesUnchecked ? (
        <p role="status">
          Some field or metric names couldn’t be verified. Results may be incomplete.
        </p>
      ) : null}
      {groups.every(({ values }) => values?.length === 0) ? (
        <DashboardQueryEmpty text={panel.empty_text} />
      ) : (
        groups.map(({ name, values }) => {
          const nameClass =
            'text-foreground text-left text-xs font-medium [overflow-wrap:anywhere]';
          if (!values?.length) {
            return (
              <div key={name} className="space-y-1">
                <p className={nameClass}>{name}</p>
                <p className="text-xs">
                  {values ? 'No values in this window.' : 'Field was not returned.'}
                </p>
              </div>
            );
          }
          const count = values.some((row) => row.count !== undefined);
          const share = values.some((row) => row.share !== undefined);
          return (
            <table key={name} className="text-foreground w-full text-xs">
              <caption className={`pb-1 ${nameClass}`}>{name}</caption>
              <TableHeader className="bg-fill-hover">
                <TableRow>
                  <TableHead scope="col" className="text-ink-sec h-7 px-2 font-medium">
                    Value
                  </TableHead>
                  {count ? (
                    <TableHead scope="col" className="text-ink-sec h-7 px-2 text-right font-medium">
                      Count
                    </TableHead>
                  ) : null}
                  {share ? (
                    <TableHead scope="col" className="text-ink-sec h-7 px-2 text-right font-medium">
                      Share
                    </TableHead>
                  ) : null}
                </TableRow>
              </TableHeader>
              <TableBody>
                {values.map((row) => (
                  <TableRow key={row.value}>
                    <TableCell className="w-full whitespace-pre-wrap px-2 py-1.5 align-top [overflow-wrap:anywhere]">
                      {row.value}
                    </TableCell>
                    {count ? (
                      <TableCell className="px-2 py-1.5 text-right align-top tabular-nums">
                        {row.count === undefined ? '—' : countFormat.format(row.count)}
                      </TableCell>
                    ) : null}
                    {share ? (
                      <TableCell className="px-2 py-1.5 text-right align-top tabular-nums">
                        <div className="flex items-center justify-end gap-2">
                          {row.share !== undefined ? (
                            <span
                              aria-hidden="true"
                              className="bg-fill-selected h-1.5 w-14 rounded-full"
                            >
                              <span
                                className="bg-series-0 block h-full rounded-full"
                                style={{ width: `${Math.min(1, Math.max(0, row.share)) * 100}%` }}
                              />
                            </span>
                          ) : null}
                          <span className="min-w-12">
                            {row.share === undefined ? '—' : shareFormat.format(row.share)}
                          </span>
                        </div>
                      </TableCell>
                    ) : null}
                  </TableRow>
                ))}
              </TableBody>
            </table>
          );
        })
      )}
    </div>
  );
}
