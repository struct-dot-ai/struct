import { getGetSloPanelQueryKey } from './keys';
import { useId } from 'react';
import { hashKey, useQuery } from '@tanstack/react-query';
import { Link } from 'react-router-dom';
import { focusRing } from '../redesign/classes';
import type { SloPanel } from './dashboard-v1';
import { RouteBuilder } from './routes';
import { useDashboards } from './source';
import { cn } from '../cn';
import { StateWord } from '../monitors/shared/StateWord';
import { linePath } from '../slos/slo-chart';
import { useAlertHealth } from '../slos/slo-health';
import { budgetView, objectiveParts, sloStateOf, type AlertHealth } from '../slos/slo-view';
import { OPEN_READ_META, type DashboardReads } from './dashboard-read';
import type { GetSloPanelParams } from './models';
import type { SloPanelItem } from './models';

/**
 * What an SLO panel's read follows and goes through: this open of the dashboard, its Refresh and
 * auto refresh, and the dashboard's request owner (`read`) and four-read queue (`enqueue`).
 */
export type SloPanelScope = Pick<
  DashboardReads,
  'openId' | 'generation' | 'tick' | 'ticked' | 'read' | 'enqueue'
>;

/** What the panel asks for: one SLO by id, or every SLO of a service. */
function sloPanelParams(panel: SloPanel): GetSloPanelParams {
  return panel.slo ? { sloId: panel.slo } : { service: panel.service ?? '' };
}

const LINE_WIDTH = 300;
const LINE_HEIGHT = 36;

/** The budget left over the window as a small line: 0 to 100%, gaps kept. */
function BudgetLine({ item }: { item: SloPanelItem }) {
  const gradientId = useId();
  const budget = budgetView(item.slo.budget);
  const points = item.budgetSeries.map((point) => ({
    at: Date.parse(point.at),
    value: point.budgetLeftPercent ?? null,
  }));
  const from = Date.parse(item.slo.budget.windowStart);
  const to = Date.parse(item.slo.budget.asOf);
  const span = Math.max(1, to - from);
  const x = (at: number) => ((Math.min(to, Math.max(from, at)) - from) / span) * LINE_WIDTH;
  const y = (value: number) =>
    LINE_HEIGHT - 1 - (Math.max(0, Math.min(105, value)) / 105) * (LINE_HEIGHT - 2);
  const path = linePath(points, x, y);
  return (
    <svg
      aria-hidden="true"
      viewBox={`0 0 ${LINE_WIDTH} ${LINE_HEIGHT}`}
      preserveAspectRatio="none"
      className={cn(
        'block h-9 w-full',
        budget.known ? 'text-series-0' : 'text-ink-muted',
        budget.out && 'text-status'
      )}
    >
      <defs>
        <linearGradient id={gradientId} x1="0" y1="0" x2="0" y2="1">
          <stop stopColor="currentColor" stopOpacity={0.2} />
          <stop offset="1" stopColor="currentColor" stopOpacity={0.02} />
        </linearGradient>
      </defs>
      <path d={linePath(points, x, y, LINE_HEIGHT)} fill={`url(#${gradientId})`} />
      <path
        d={`M0 ${LINE_HEIGHT - 0.5} H${LINE_WIDTH}`}
        className="stroke-hair"
        fill="none"
        vectorEffect="non-scaling-stroke"
      />
      {path ? (
        <path
          d={path}
          stroke="currentColor"
          fill="none"
          strokeWidth={1.5}
          vectorEffect="non-scaling-stroke"
        />
      ) : null}
    </svg>
  );
}

function SloTile({
  item,
  showService,
  healthOf,
}: {
  item: SloPanelItem;
  showService: boolean;
  healthOf: AlertHealth;
}) {
  const { slo } = item;
  const { sloPages } = useDashboards();
  const budget = budgetView(slo.budget);
  const { state, note } = sloStateOf(slo, Date.now(), healthOf);
  const objective = objectiveParts(slo);
  const words = budget.known
    ? `budget left${budget.over ? `, ${budget.over}` : ''}`
    : `Budget left: ${budget.left}`;
  return (
    <div
      role="group"
      aria-label={slo.name}
      className="border-hair flex min-w-0 flex-col gap-1.5 border-t pt-2.5 first:border-t-0 first:pt-0"
    >
      <div className="flex min-w-0 items-baseline justify-between gap-2">
        <span className="flex min-w-0 items-baseline gap-2">
          {sloPages ? (
            <Link
              to={RouteBuilder.SLO(slo.id)}
              title={slo.name}
              className={cn(
                'text-ink min-w-0 truncate rounded-[4px] font-medium hover:underline',
                focusRing
              )}
            >
              {slo.name}
            </Link>
          ) : (
            <span title={slo.name} className="text-ink min-w-0 truncate font-medium">
              {slo.name}
            </span>
          )}
          {showService ? (
            <span title={slo.service} className="text-ink-mid min-w-0 truncate text-[11px]">
              {slo.service}
            </span>
          ) : null}
        </span>
        <StateWord
          state={state}
          note={note}
          className="bg-fill-hover shrink-0 rounded-md px-2 py-0.5"
        />
      </div>
      <div className="flex min-w-0 items-baseline gap-1.5">
        {budget.known ? (
          <span
            className={cn(
              'text-[24px] font-semibold tabular-nums leading-none tracking-tight',
              budget.out ? 'text-status-strong' : 'text-ink'
            )}
          >
            {budget.left}
          </span>
        ) : null}
        <span
          className={cn(
            'min-w-0 truncate text-[11px]',
            budget.out ? 'text-status-strong' : 'text-ink-mid'
          )}
        >
          {words}
        </span>
      </div>
      {slo.budget.error ? null : (
        <div
          role="img"
          aria-label={`Error budget left of ${slo.name} over the last ${slo.windowDays} days${
            budget.known ? `, now ${budget.left}.` : `. ${budget.left}.`
          }`}
        >
          <BudgetLine item={item} />
        </div>
      )}
      <div className="text-ink-mid flex min-w-0 justify-between gap-2 text-[11px] tabular-nums">
        <span className="min-w-0 truncate">
          {objective.target} {objective.window}
        </span>
        <span className="shrink-0">
          Burn, 1 h <span className="text-ink-sec font-medium">{budget.burn}</span>
        </span>
      </div>
    </div>
  );
}

function SloPanelRead({ panel, scope }: { panel: SloPanel; scope: SloPanelScope }) {
  const params = sloPanelParams(panel);
  const healthOf = useAlertHealth();
  const query = useQuery({
    // Keyed by this open of the dashboard, as `DashboardStatusCard` is, so a reopened dashboard's
    // Refresh never takes an earlier open's answer; SLO writes still reach it through the
    // `/api/slos/panel` prefix (`useRefreshSlos`).
    queryKey: [...getGetSloPanelQueryKey(params), scope.openId, scope.generation, scope.tick ?? 0],
    queryFn: ({ signal, queryKey }) => {
      // Auto refresh's next tick waits for this read: a tick moves the key, which
      // would cancel a read still running. A read already running when auto refresh starts, or
      // when its cadence changes, is found by its mark (`meta`).
      scope.ticked?.add(hashKey(queryKey));
      // Through the dashboard's request owner and its queue, as every other panel's read.
      return scope.enqueue(signal, () =>
        scope.read(signal, (request, api) => api.getSloPanel(params, request))
      );
    },
    meta: { [OPEN_READ_META]: scope.openId },
    retry: false,
    refetchOnWindowFocus: false,
  });
  if (query.isPending) {
    return <p role="status">Loading SLOs…</p>;
  }
  if (query.isError) {
    return (
      <div role="alert" className="flex flex-wrap items-center gap-2">
        <span>Could not load the SLOs.</span>
        <button
          type="button"
          onClick={() => void query.refetch()}
          disabled={query.isFetching}
          className={cn(
            'border-edge text-ink hover:bg-fill-hover inline-flex h-6 cursor-pointer items-center rounded-[6px] border bg-transparent px-2.5 text-[11px] disabled:opacity-50',
            focusRing
          )}
        >
          Try again
        </button>
      </div>
    );
  }
  const items = query.data.slos;
  if (items.length === 0) {
    return (
      <p>
        {panel.empty_text ??
          (panel.slo ? 'This SLO is not there any more' : `No SLOs on ${panel.service}`)}
      </p>
    );
  }
  return (
    <div className="flex min-w-0 flex-col gap-2.5">
      {items.map((item) => (
        <SloTile
          key={item.slo.id}
          item={item}
          showService={Boolean(panel.slo)}
          healthOf={healthOf}
        />
      ))}
    </div>
  );
}

/**
 * A dashboard's SLO panel: one SLO, or every SLO of a service, each with its
 * state, the budget left (red once spent), the budget over its own window, its objective and the
 * last hour's burn. Each SLO keeps its own window, whatever the dashboard's time; the panel reads
 * again with the dashboard's Refresh and auto refresh.
 */
export function DashboardSloPanel({ panel, scope }: { panel: SloPanel; scope: SloPanelScope }) {
  return <SloPanelRead panel={panel} scope={scope} />;
}
