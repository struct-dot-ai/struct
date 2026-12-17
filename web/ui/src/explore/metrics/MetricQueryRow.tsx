import { forwardRef, useEffect, useState, type ComponentProps } from 'react';
import { Check, ChevronDown, X } from 'lucide-react';
import { menuItem, quietIconButton } from '../../redesign/classes';
import {
  DropdownMenu,
  DropdownMenuCheckboxItem,
  DropdownMenuContent,
  DropdownMenuLabel,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '../../redesign/dropdown-menu';
import { Popover, PopoverContent, PopoverTrigger } from '../../redesign/popover';
import type { MetricAggregation } from '../../dashboards/dashboard-v1';
import {
  addLabelFilter,
  canTop,
  defaultTop,
  dependents,
  isAdditive,
  MAX_GROUP_KEYS,
  metricSpaces,
  metricTimes,
  pickMetric,
  readMetricDetail,
  removeQuery,
  setAggregation,
  setGroupBy,
  TOP_BY,
  TOP_LIMITS,
  unacceptedAggregation,
  updateQuery,
  withoutKey,
  type CatalogMetric,
  type MetricQuery,
  type MetricsModel,
  type MetricTime,
  type MetricTop,
  type TopBy,
} from '../../telemetry/explore-metrics';
import { cn } from '../../cn';
import { RefusalNotice } from '../RefusalNotice';
import { MetricPicker, PartialNotice } from './MetricPicker';
import {
  builderInput,
  menuContent,
  menuTrigger,
  metricKind,
  queryOf,
  queryTitle,
} from './metrics-ui';
import { isPlainEnter } from './plain-enter';
import { useCatalogRead, type CatalogReadContext } from './useCatalogRead';

const choice = cn(menuItem, 'pl-7');

/** A field-row button that opens a menu: its words, then a chevron. */
const MenuButton = forwardRef<HTMLButtonElement, ComponentProps<'button'>>(function MenuButton(
  { children, className, ...props },
  ref
) {
  return (
    <button ref={ref} type="button" className={cn(menuTrigger, className)} {...props}>
      <span className="min-w-0 truncate">{children}</span>
      <ChevronDown aria-hidden className="text-ink-mid size-3.5 shrink-0" />
    </button>
  );
});

function topWords(top: MetricTop): string {
  const by = TOP_BY.find(([value]) => value === top.by)?.[1].toLowerCase() ?? top.by;
  return `Top ${top.limit} ${by}`;
}

/** Group by: the metric's labels to pick, up to four, and any other label typed by name. */
/**
 * Why a query can't be removed: the formulas that use it, named as their rows are ("Formula", or
 * "Formula F2" among several), to edit first.
 */
function removalBlocked(model: MetricsModel, users: string[]): string {
  if (model.formulas.length <= 1) {
    return 'The formula uses this query. Edit it before removing the query.';
  }
  const named = users.map((name) => `Formula ${name}`);
  const last = named[named.length - 1];
  return named.length > 1
    ? `${named.slice(0, -1).join(', ')} and ${last} use this query. Edit them before removing the query.`
    : `${last} uses this query. Edit it before removing the query.`;
}

function GroupByMenu({
  label,
  groupBy,
  labels,
  onOpen,
  onChange,
}: {
  label: string;
  groupBy: string[];
  labels: string[];
  onOpen: () => void;
  onChange: (groupBy: string[]) => void;
}) {
  const [open, setOpen] = useState(false);
  const [typed, setTyped] = useState('');
  const full = groupBy.length >= MAX_GROUP_KEYS;
  const choices = [...new Set([...groupBy, ...labels])];
  const toggle = (key: string) =>
    onChange(
      groupBy.includes(key) ? groupBy.filter((current) => current !== key) : [...groupBy, key]
    );
  return (
    <Popover
      open={open}
      onOpenChange={(next) => {
        setOpen(next);
        if (next) {
          onOpen();
        }
      }}
    >
      <PopoverTrigger asChild>
        <MenuButton aria-label={label}>
          {groupBy.length ? `by ${groupBy.join(', ')}` : 'Group by'}
        </MenuButton>
      </PopoverTrigger>
      <PopoverContent align="start" sideOffset={4} className={cn(menuContent, 'w-64')}>
        <div role="group" aria-label={label} className="flex flex-col">
          <button
            type="button"
            aria-pressed={groupBy.length === 0}
            className={cn(choice, 'hover:bg-fill-hover w-full border-0 bg-transparent text-left')}
            onClick={() => {
              onChange([]);
              setOpen(false);
            }}
          >
            {groupBy.length === 0 ? (
              <Check aria-hidden className="absolute left-2 size-3.5" />
            ) : null}
            None
          </button>
          <div className="max-h-64 overflow-y-auto">
            {choices.map((key) => {
              const on = groupBy.includes(key);
              return (
                <button
                  key={key}
                  type="button"
                  aria-pressed={on}
                  disabled={!on && full}
                  className={cn(
                    choice,
                    'hover:bg-fill-hover w-full border-0 bg-transparent text-left font-mono disabled:opacity-50'
                  )}
                  onClick={() => toggle(key)}
                >
                  {on ? <Check aria-hidden className="absolute left-2 size-3.5" /> : null}
                  <span className="min-w-0 truncate">{key}</span>
                </button>
              );
            })}
          </div>
          <form
            className="border-hair mt-1 border-t px-1 pt-1.5"
            onSubmit={(event) => {
              event.preventDefault();
              // A label is its exact key: `route ` and `route` are two labels. Only a blank one is
              // left out.
              const key = typed;
              if (key.trim() && !groupBy.includes(key) && !full) {
                onChange([...groupBy, key]);
              }
              setTyped('');
            }}
          >
            <input
              type="text"
              aria-label="Group by another label"
              value={typed}
              disabled={full}
              autoComplete="off"
              spellCheck={false}
              onChange={(event) => setTyped(event.target.value)}
              className={cn(builderInput, 'w-full')}
            />
          </form>
          {full ? (
            <p className="text-ink-mid m-0 px-2 pt-1.5 text-[11px]">
              Up to {MAX_GROUP_KEYS} labels.
            </p>
          ) : null}
        </div>
      </PopoverContent>
    </Popover>
  );
}

/** Top: how many groups, ranked by what, and the rest summed as Other where values add up. */
function TopMenu({
  label,
  top,
  metric,
  onChange,
}: {
  label: string;
  top: MetricTop | undefined;
  metric: MetricAggregation | undefined;
  onChange: (top: MetricTop | undefined) => void;
}) {
  const limits = [...new Set<number>([...TOP_LIMITS, ...(top ? [top.limit] : [])])].sort(
    (a, b) => a - b
  );
  const additive = isAdditive(metric);
  const current = top ?? defaultTop(metric);
  return (
    <DropdownMenu modal={false}>
      <DropdownMenuTrigger asChild>
        <MenuButton aria-label={label}>{top ? topWords(top) : 'All groups'}</MenuButton>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="start" className={menuContent}>
        <DropdownMenuRadioGroup
          value={top ? String(top.limit) : 'all'}
          onValueChange={(value) =>
            onChange(value === 'all' ? undefined : { ...current, limit: Number(value) })
          }
        >
          {limits.map((limit) => (
            <DropdownMenuRadioItem key={limit} value={String(limit)} className={choice}>
              Top {limit}
            </DropdownMenuRadioItem>
          ))}
          <DropdownMenuRadioItem value="all" className={choice}>
            All
          </DropdownMenuRadioItem>
        </DropdownMenuRadioGroup>
        {top ? (
          <>
            <DropdownMenuSeparator className="bg-hair -mx-1 my-1 h-px" />
            <DropdownMenuRadioGroup
              value={top.by}
              onValueChange={(value) => onChange({ ...top, by: value as TopBy })}
            >
              {TOP_BY.map(([by, words]) => (
                <DropdownMenuRadioItem key={by} value={by} className={choice}>
                  {words}
                </DropdownMenuRadioItem>
              ))}
            </DropdownMenuRadioGroup>
            <DropdownMenuSeparator className="bg-hair -mx-1 my-1 h-px" />
            <DropdownMenuCheckboxItem
              checked={top.other}
              disabled={!additive}
              onCheckedChange={(other) => onChange({ ...top, other: other })}
              className={choice}
            >
              Sum the rest as Other
            </DropdownMenuCheckboxItem>
            {!additive ? (
              <p className="text-ink-mid m-0 max-w-[220px] px-2 pb-1 text-[11px]">
                Other adds the remaining groups, so it needs a sum.
              </p>
            ) : null}
          </>
        ) : null}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

/** Advanced: the time and space aggregation, offering only what the metric's type accepts. */
function AggregationMenu({
  label,
  metric,
  type,
  onChange,
}: {
  label: string;
  metric: MetricAggregation;
  type: CatalogMetric['type'];
  onChange: (metric: MetricAggregation) => void;
}) {
  const times = [...new Set([...metricTimes(type), ...(metric.time ? [metric.time] : [])])];
  const noTime = type === undefined || type === 'histogram' || metric.time === undefined;
  const spaces = [...new Set([...metricSpaces(type), metric.space])];
  return (
    <DropdownMenu modal={false}>
      <DropdownMenuTrigger asChild>
        <MenuButton aria-label={label} className="font-mono">
          {[metric.time, metric.space].filter(Boolean).join(' · ')}
        </MenuButton>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="start" className={menuContent}>
        {times.length || noTime ? (
          <>
            <DropdownMenuLabel className="text-ink-mid px-2 py-1 text-[11px] font-normal">
              Over time
            </DropdownMenuLabel>
            <DropdownMenuRadioGroup
              value={metric.time ?? ''}
              onValueChange={(value) =>
                onChange({ ...metric, time: (value || undefined) as MetricTime | undefined })
              }
            >
              {noTime ? (
                <DropdownMenuRadioItem value="" className={choice}>
                  None
                </DropdownMenuRadioItem>
              ) : null}
              {times.map((time) => (
                <DropdownMenuRadioItem key={time} value={time} className={cn(choice, 'font-mono')}>
                  {time}
                </DropdownMenuRadioItem>
              ))}
            </DropdownMenuRadioGroup>
            <DropdownMenuSeparator className="bg-hair -mx-1 my-1 h-px" />
          </>
        ) : null}
        <DropdownMenuLabel className="text-ink-mid px-2 py-1 text-[11px] font-normal">
          Across series
        </DropdownMenuLabel>
        <DropdownMenuRadioGroup
          value={metric.space}
          onValueChange={(space) => onChange({ ...metric, space })}
        >
          {spaces.map((space) => (
            <DropdownMenuRadioItem key={space} value={space} className={cn(choice, 'font-mono')}>
              {space}
            </DropdownMenuRadioItem>
          ))}
        </DropdownMenuRadioGroup>
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

/**
 * One metrics query's controls (Struct's query card re-laid out as the design's field
 * row, with no letter): the metric, its series count, Group by, Top, the aggregation, the filter
 * and, with several queries, Remove. A metric, Group by, Top or aggregation choice is a pick and
 * runs; typing in the filter waits for Run query or Enter.
 */
export function MetricQueryRow({
  model,
  query,
  catalog,
  picked,
  reads,
  onPickMetric,
  edit,
  pick,
  run,
}: {
  model: MetricsModel;
  query: MetricQuery;
  catalog: Record<string, CatalogMetric | undefined>;
  /** Metrics picked in this Explore: their detail (labels, series) is read. */
  picked: string[];
  reads: CatalogReadContext;
  onPickMetric: (metric: CatalogMetric) => void;
  /** A typed or structural edit: no read. */
  edit: (model: MetricsModel) => void;
  /** A choice: the draft becomes `model` and runs. */
  pick: (model: MetricsModel) => void;
  run: () => void;
}) {
  const { name, metric } = query;
  const metricName = metric?.metric;
  const [wantLabels, setWantLabels] = useState(false);
  const [blocked, setBlocked] = useState(false);
  const {
    read: detail,
    refused,
    retry,
    waitIn,
  } = useCatalogRead(
    reads,
    'explore-metric-detail',
    [metricName ?? ''],
    metricName !== undefined && (picked.includes(metricName) || wantLabels),
    { signal: 'metrics', field: metricName },
    readMetricDetail
  );
  const confirmed = detail.data?.metric;
  const listed = metricName ? catalog[metricName] : undefined;
  const info = metricName ? (confirmed ?? listed) : undefined;
  const type = info?.type;
  const exponential = detail.data?.exponential;
  // The detail confirms a metric's type, unit and buckets: the catalog the draft and the chart
  // read follows it, for a metric it already lists and for one it doesn't yet (a link's metric
  // whose Group by was opened before any pick).
  useEffect(() => {
    if (!listed) {
      if (confirmed) {
        onPickMetric({ ...confirmed, ...(exponential !== undefined ? { exponential } : {}) });
      }
      return;
    }
    if (
      (exponential !== undefined && exponential !== listed.exponential) ||
      (confirmed && (confirmed.type !== listed.type || confirmed.unit !== listed.unit))
    ) {
      onPickMetric({
        ...listed,
        ...(confirmed ? { type: confirmed.type, unit: confirmed.unit } : {}),
        exponential,
      });
    }
  }, [confirmed, exponential, listed, onPickMetric]);
  const unaccepted = metric && type ? unacceptedAggregation(type, metric, model.result) : [];
  const labels = detail.data?.labels.length
    ? detail.data.labels.map((label) => label.name)
    : (info?.labels ?? []);
  const groupBy = query.groupBy ?? [];
  const series = model.result === 'time_series';
  const of = queryOf(model, name);
  const title = queryTitle(model, name);
  const users = dependents(model, name);
  // Struct's Add filter, offered on the field: the filter with one more label value ANDed in.
  const suggestions = (detail.data?.labels ?? [])
    .flatMap(({ name: label, values }) =>
      values.map((value) => addLabelFilter(query.filter, label, value))
    )
    .filter((filter): filter is string => filter !== null)
    .slice(0, 50);
  const listId = `metric-filters-${name}`;
  const shownSeries =
    detail.data?.series !== undefined ? `${detail.data.series.toLocaleString()} series` : null;

  return (
    <div role="group" aria-label={title} className="flex min-w-0 flex-col gap-1.5">
      <div className="flex min-w-0 flex-wrap items-center gap-2">
        <MetricPicker
          label={`Metric${of}`}
          value={metricName}
          kind={metricKind(info)}
          onPick={(chosen) => {
            onPickMetric(chosen);
            pick(pickMetric(model, name, chosen.name, chosen.type));
          }}
          reads={reads}
        />
        {shownSeries ? (
          <span className="text-ink-mid shrink-0 whitespace-nowrap text-[11px] tabular-nums">
            {shownSeries}
          </span>
        ) : null}
        {detail.data && detail.data.series === undefined ? (
          <span className="text-ink-mid shrink-0 whitespace-nowrap text-[11px]">
            Series count unavailable
          </span>
        ) : null}
        {metric ? (
          <AggregationMenu
            label={`Aggregation${of}`}
            metric={metric}
            type={type}
            onChange={(next) => pick(setAggregation(model, name, next))}
          />
        ) : null}
        {series && metric ? (
          <GroupByMenu
            label={`Group by${of}`}
            groupBy={groupBy}
            labels={labels}
            onOpen={() => setWantLabels(true)}
            onChange={(next) => pick(setGroupBy(model, name, next))}
          />
        ) : null}
        {series && groupBy.length > 0 && canTop(model, name) ? (
          <TopMenu
            label={`Top${of}`}
            top={query.top}
            metric={metric}
            onChange={(top) =>
              pick(
                updateQuery(model, name, (current) => {
                  const rest = withoutKey(current, 'top');
                  return top ? { ...rest, top } : rest;
                })
              )
            }
          />
        ) : null}
        <input
          type="text"
          aria-label={`Filter series${of}`}
          list={suggestions.length ? listId : undefined}
          placeholder={`${labels[0] ?? 'service.name'} = '…'`}
          value={query.filter ?? ''}
          spellCheck={false}
          autoComplete="off"
          onChange={(event) =>
            edit(
              updateQuery(model, name, (current) => ({
                ...current,
                filter: event.target.value || undefined,
              }))
            )
          }
          onKeyDown={(event) => {
            if (isPlainEnter(event)) {
              event.preventDefault();
              run();
            }
          }}
          className={cn(builderInput, 'flex-[999_1_220px]')}
        />
        {suggestions.length ? (
          <datalist id={listId}>
            {suggestions.map((filter) => (
              <option key={filter} value={filter} />
            ))}
          </datalist>
        ) : null}
        {model.queries.length > 1 ? (
          <button
            type="button"
            aria-label={`Remove the ${title.toLowerCase()}`}
            title={`Remove the ${title.toLowerCase()}`}
            className={quietIconButton}
            onClick={() => (users.length ? setBlocked(true) : edit(removeQuery(model, name)))}
          >
            <X aria-hidden className="size-3.5" />
          </button>
        ) : null}
      </div>
      {blocked && users.length ? (
        <p role="status" className="text-ink-mid m-0 text-[12px]">
          {removalBlocked(model, users)}
        </p>
      ) : null}
      <PartialNotice parts={detail.data?.partial} />
      {unaccepted.length && metricName ? (
        <p role="status" className="text-ink m-0 text-[12px]">
          The catalog confirms {metricName} is a {type?.replace('_', ' ')}, and StructQL doesn’t
          accept {unaccepted.join(' or ')} for it. Choose another aggregation.
        </p>
      ) : null}
      {waitIn > 0 ? (
        <p role="status" className="text-ink-mid m-0 text-[12px]">
          Reading the metric’s labels in {waitIn} s…
        </p>
      ) : null}
      {refused ? (
        <RefusalNotice
          key={refused.failedAt}
          subject="The metric's labels couldn't load."
          failure={refused.failure}
          failedAt={refused.failedAt}
          onRetry={retry}
          holdIn={reads.holdIn}
        />
      ) : null}
    </div>
  );
}
