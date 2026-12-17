import { Input } from '../../redesign/input';
import type { DashboardSubQuery } from '../../dashboards/dashboard-v1';
import {
  builderSignal,
  changeResult,
  signalFields,
  type BuilderDocument,
} from '../../telemetry/explore-document';

const selectStyle = 'bg-background border-input min-w-0 rounded-md border px-2 py-1.5 text-sm';
const fieldStyle = 'flex min-w-0 flex-col gap-1 text-xs font-medium';

export function ExploreBuilder({
  document,
  onChange,
}: {
  document: BuilderDocument;
  onChange: (next: BuilderDocument) => void;
}) {
  const [query] = document.queries;
  const series = document.result === 'time_series';
  const update = (partial: Partial<DashboardSubQuery>) =>
    onChange({ ...document, queries: [{ ...query, ...partial }] });
  const columns = query.select?.length ? query.select : ['timestamp'];
  const fields = signalFields[builderSignal(document)];
  const limitInput = (
    <Input
      type="number"
      min={1}
      max={1000}
      placeholder="Default"
      value={query.limit ?? ''}
      onChange={(event) =>
        update({
          limit: Number.isInteger(event.target.valueAsNumber)
            ? event.target.valueAsNumber
            : undefined,
        })
      }
    />
  );

  if (document.result === 'trace_summary') {
    return (
      <div className="grid gap-2 sm:grid-cols-2 lg:grid-cols-4">
        <label className={fieldStyle}>
          Trace limit
          {limitInput}
        </label>
        <p className="text-muted-foreground self-end text-xs sm:col-span-2 lg:col-span-3">
          Traces mode lists traces with a matching span, newest first. Choose Spans for span rows,
          time series or columns.
        </p>
      </div>
    );
  }

  return (
    <div className="space-y-3">
      <div className="grid gap-2 sm:grid-cols-2 lg:grid-cols-4">
        <label className={fieldStyle}>
          Query returns
          <select
            className={selectStyle}
            value={document.result}
            onChange={(event) =>
              onChange(changeResult(document, event.target.value === 'raw' ? 'raw' : 'time_series'))
            }
          >
            <option value="raw">Raw rows</option>
            <option value="time_series">Time series</option>
          </select>
          <span className="text-muted-foreground font-normal">
            Changing this resets result settings for the next run.
          </span>
        </label>
      </div>
      {series ? (
        <div className="grid gap-2 sm:grid-cols-2 lg:grid-cols-4">
          <label className={fieldStyle}>
            Aggregation
            <select
              className={selectStyle}
              value={query.aggregation}
              onChange={(event) => update({ aggregation: event.target.value })}
            >
              {fields.aggregations.map(([value, label]) => (
                <option key={value} value={value}>
                  {label}
                </option>
              ))}
            </select>
          </label>
          <label className={fieldStyle}>
            Bucket width
            <Input
              placeholder="1m"
              value={document.step}
              onChange={(event) => onChange({ ...document, step: event.target.value })}
            />
          </label>
          <fieldset className="sm:col-span-2">
            <legend className="mb-1 text-xs font-medium">Group by</legend>
            <div className="flex flex-wrap gap-x-3 gap-y-1">
              {fields.groups.map((group) => (
                <label key={group} className="inline-flex items-center gap-1.5 text-xs">
                  <input
                    type="checkbox"
                    checked={query.groupBy?.includes(group) ?? false}
                    onChange={(event) =>
                      update({
                        groupBy: event.target.checked
                          ? [...(query.groupBy ?? []), group]
                          : query.groupBy?.filter((field) => field !== group),
                      })
                    }
                  />
                  {fields.columns.find(([key]) => key === group)?.[1]}
                </label>
              ))}
            </div>
          </fieldset>
        </div>
      ) : (
        <div className="grid gap-2 sm:grid-cols-2 lg:grid-cols-4">
          <label className={fieldStyle}>
            Order by time
            <select
              className={selectStyle}
              value={query.order?.[0]?.direction ?? ''}
              onChange={(event) => {
                const direction = event.target.value;
                update({
                  order:
                    direction === 'asc' || direction === 'desc'
                      ? [{ by: 'timestamp', direction }]
                      : undefined,
                });
              }}
            >
              <option value="">Default</option>
              <option value="desc">Newest first</option>
              <option value="asc">Oldest first</option>
            </select>
          </label>
          <label className={fieldStyle}>
            Row limit
            {limitInput}
          </label>
          <fieldset className="sm:col-span-2">
            <legend className="mb-1 text-xs font-medium">Columns</legend>
            <div className="flex flex-wrap gap-x-3 gap-y-1">
              <label className="inline-flex items-center gap-1.5 text-xs">
                <input
                  type="checkbox"
                  checked={columns.includes('*')}
                  onChange={(event) => update({ select: event.target.checked ? ['*'] : undefined })}
                />
                All stored fields
              </label>
              {fields.columns.map(([field, label]) => (
                <label key={field} className="inline-flex items-center gap-1.5 text-xs">
                  <input
                    type="checkbox"
                    checked={columns.includes(field)}
                    disabled={columns.includes('*')}
                    onChange={(event) =>
                      update({
                        select: event.target.checked
                          ? [...columns, field]
                          : columns.filter((current) => current !== field),
                      })
                    }
                  />
                  {label}
                </label>
              ))}
            </div>
          </fieldset>
        </div>
      )}
    </div>
  );
}
