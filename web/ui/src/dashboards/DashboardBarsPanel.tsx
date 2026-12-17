import { useId } from 'react';
import type { BarsPanel, DashboardQueryDoc } from './dashboard-v1';
import { cn } from '../cn';
import { barsMeasures, rankedBars } from './dashboard-bars';
import { type DashboardPanelScope, useDashboardPanelRead } from './dashboard-read';
import { DashboardQueryEmpty, DashboardQueryError } from './DashboardQueryState';
import type { TelemetryQueryRequest } from './models';

const normal = new Intl.NumberFormat(undefined, { maximumSignificantDigits: 15 });
const scientific = new Intl.NumberFormat(undefined, {
  notation: 'scientific',
  maximumSignificantDigits: 15,
});

function formatBar(value: number, unit: string | undefined) {
  const magnitude = Math.abs(value);
  const format = magnitude >= 1e12 || (magnitude > 0 && magnitude < 1e-6) ? scientific : normal;
  const number = format.format(value === 0 ? 0 : value);
  if (unit === '%' || unit === 'percent') {
    return `${number}%`;
  }
  return unit ? `${number} ${unit}` : number;
}

export function DashboardBarsPanel({
  panel,
  query,
  request,
  scope,
  selectedMeasure,
  onMeasureChange,
}: {
  panel: BarsPanel;
  query: DashboardQueryDoc;
  request: TelemetryQueryRequest;
  scope: DashboardPanelScope;
  selectedMeasure: string;
  onMeasureChange: (measure: string) => void;
}) {
  const { read, retry } = useDashboardPanelRead(scope, request);
  const measureId = useId();
  const measures = barsMeasures(query);
  const measure = measures.includes(selectedMeasure) ? selectedMeasure : measures[0];
  const data = read.data;
  const ranked =
    measure && data
      ? rankedBars(query, data.result, measure, panel.max_series ?? 5, !!data.namesUnchecked)
      : null;
  if (read.isError || (data && !ranked)) {
    return <DashboardQueryError error={read.error} onRetry={retry} />;
  }
  if (!ranked) {
    return <p role="status">Loading panel…</p>;
  }

  const entries =
    ranked.kind === 'ranked'
      ? [
          ...ranked.visible,
          ...(ranked.other === undefined ? [] : [{ key: '', fields: null, value: ranked.other }]),
        ]
      : [];
  const bound = Math.max(0, ...entries.map(({ value }) => Math.abs(value))) || 1;
  const lower = Math.min(0, ...entries.map(({ value }) => value / bound));
  const upper = Math.max(0, ...entries.map(({ value }) => value / bound));
  const zero = lower === upper ? 0 : (-lower / (upper - lower)) * 100;

  return (
    <div className="space-y-2">
      {data?.namesUnchecked ? (
        <p role="status">
          Some field or metric names couldn’t be verified. Results may be incomplete.
        </p>
      ) : null}
      {ranked.kind === 'ungrouped' ? (
        <p role="status">Ranked bars need a query grouped by category.</p>
      ) : (
        <>
          {measures.length > 1 ? (
            <div className="flex min-w-0 items-center gap-2 text-xs">
              <label htmlFor={measureId}>Measure</label>
              <select
                id={measureId}
                className="bg-card text-foreground border-input focus-visible:ring-ring min-w-0 rounded-md border px-2 py-1 focus-visible:outline-none focus-visible:ring-2"
                value={measure}
                onChange={(event) => onMeasureChange(event.target.value)}
              >
                {measures.map((name) => (
                  <option key={name} value={name}>
                    {name}
                  </option>
                ))}
              </select>
            </div>
          ) : null}
          {entries.length ? (
            <ul aria-label={measure} className="space-y-2.5">
              {entries.map(({ key, fields, value }) => {
                const edge =
                  lower === upper ? zero : ((value / bound - lower) / (upper - lower)) * 100;
                return (
                  <li key={key} className="min-w-0 space-y-1">
                    <div className="text-foreground flex items-baseline justify-between gap-2 text-xs">
                      <div className="flex min-w-0 flex-wrap gap-x-2 [overflow-wrap:anywhere]">
                        {fields ? (
                          fields.map(([name, label]) => (
                            <span key={name} className="min-w-0">
                              <span className="text-muted-foreground">{name}: </span>
                              {label || '“”'}
                            </span>
                          ))
                        ) : (
                          <span>
                            Other{' '}
                            <span className="text-muted-foreground">
                              ({ranked.hidden} more {ranked.hidden === 1 ? 'group' : 'groups'})
                            </span>
                          </span>
                        )}
                      </div>
                      <span className="min-w-0 text-right font-medium tabular-nums [overflow-wrap:anywhere]">
                        {formatBar(value, panel.unit)}
                      </span>
                    </div>
                    <div aria-hidden className="bg-muted relative h-2 rounded-sm">
                      <span
                        className={cn(
                          'absolute inset-y-0 rounded-sm',
                          fields ? 'bg-series-0' : 'bg-muted-foreground'
                        )}
                        style={{
                          left: `${Math.min(zero, edge)}%`,
                          width: `${Math.abs(edge - zero)}%`,
                        }}
                      />
                      <span
                        className="bg-muted-foreground/70 absolute inset-y-0 w-px"
                        style={{ left: `min(${zero}%, calc(100% - 1px))` }}
                      />
                    </div>
                  </li>
                );
              })}
            </ul>
          ) : (
            <DashboardQueryEmpty text={panel.empty_text} />
          )}
          {ranked.truncated ? (
            <p role="status" className="text-xs">
              The saved query returned only some groups.
            </p>
          ) : null}
          {ranked.hidden > 0 && ranked.other === undefined ? (
            <p className="text-xs">
              {ranked.hidden} more{' '}
              {ranked.hidden === 1 ? 'returned group isn’t' : 'returned groups aren’t'} shown.
            </p>
          ) : null}
          {ranked.missing > 0 ? (
            <p className="text-xs">
              {ranked.missing}{' '}
              {ranked.missing === 1 ? 'returned group has' : 'returned groups have'} no numeric
              value for this measure.
            </p>
          ) : null}
        </>
      )}
    </div>
  );
}
