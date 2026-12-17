/**
 * Recharts-backed time-series chart for the backtest panel.
 *
 * Two modes:
 *
 *   * ``single`` — one series; either a non-grouped backtest's
 *     top-level buckets, or a single grouped focus on one group's
 *     series (driven by ``focusedGroupKey`` in the parent).
 *   * ``multi`` — N grouped series overlaid as colored lines + the
 *     threshold reference line. Used when the user wants to compare
 *     groups; the parent decides the visible group set (top-K by
 *     breach activity, plus whatever the user toggled in the legend).
 *
 * The chart cooperates with the per-group table via two callbacks:
 *
 *   * ``onSeriesClick(key)``  — clicking a line/area focuses that
 *     group (parent flips to ``single`` mode).
 *   * ``onSeriesHover(key)``  — hover bidirectionally highlights the
 *     same row in the table; non-hovered series fade out so the eye
 *     follows the highlighted group.
 */

import type { MonitorThreshold } from '../../models';
import type { MonitorPreviewBucket, MonitorPreviewGroupResult } from '../backtest/models';
import { useMemo } from 'react';
import {
  Area,
  AreaChart,
  CartesianGrid,
  Line,
  LineChart,
  ReferenceLine,
  XAxis,
  YAxis,
} from 'recharts';
import {
  type ChartConfig,
  ChartContainer,
  ChartTooltip,
  ChartTooltipContent,
} from '../../../redesign/chart';
import {
  colorForGroupIndex,
  formatShortDate,
  formatThreshold,
  formatYTick,
  groupKey,
  groupLabel,
  pickXTickFormatter,
  thresholdLabelPosition,
  utcTicks,
  valueRange,
} from './backtestUtils';

// Same palette + naming convention as the legacy panel — the user
// already sees ``--color-value`` / ``--color-breachValue`` referenced
// in dashboard charts, so single-series mode picks up the same
// styling.
const SINGLE_CHART_CONFIG = {
  value: { label: 'Value', color: 'var(--ink-muted)' },
  breachValue: { label: 'Breach', color: 'var(--destructive)' },
} satisfies ChartConfig;

type SingleProps = {
  mode: 'single';
  buckets: readonly MonitorPreviewBucket[];
  threshold: MonitorThreshold;
  xDomain: [number, number];
  /** Optional group identity — surfaced in the chart's title slot
   *  when the parent flipped to focus mode. ``null`` for non-grouped
   *  backtests. */
  focusedGroupName: string | null;
};

type MultiProps = {
  mode: 'multi';
  /** Groups to draw as lines on the chart. Already breach-first
   *  sorted server-side and trimmed to the top-N by the parent so
   *  the chart isn't a 30-line spaghetti. Groups beyond the N stay
   *  in the per-group table only. */
  groups: readonly MonitorPreviewGroupResult[];
  /** Hovered group key drives a bright/dim split — hovered group
   *  stays at full opacity; everything else fades. ``null`` = no
   *  hover, all groups at full opacity. */
  hoveredGroupKey: string | null;
  threshold: MonitorThreshold;
  xDomain: [number, number];
  onSeriesClick?: (key: string) => void;
  onSeriesHover?: (key: string | null) => void;
};

type Props = SingleProps | MultiProps;

export function BacktestChart(props: Props) {
  if (props.mode === 'single') {
    return <SingleChart {...props} />;
  }
  return <MultiChart {...props} />;
}

// ---------------------------------------------------------------------------
// Single-series chart — also used for "focus on one group" mode
// ---------------------------------------------------------------------------

function SingleChart({ buckets, threshold, xDomain, focusedGroupName }: SingleProps) {
  const chartData = useMemo(
    () =>
      buckets.map((b) => ({
        at: new Date(b.at).getTime(),
        value: b.value ?? null,
        breached: b.breached ?? false,
        wouldHaveFired: b.wouldHaveFired ?? false,
        breachValue: b.breached ? (b.value ?? null) : null,
      })),
    [buckets]
  );

  if (chartData.length === 0) {
    return (
      <p className="text-muted-foreground py-8 text-center text-sm">
        {focusedGroupName
          ? `No data in this window for ${focusedGroupName}.`
          : 'No data in this window.'}
      </p>
    );
  }

  return (
    <ChartContainer config={SINGLE_CHART_CONFIG} className="mt-3 h-48 w-full">
      <AreaChart data={chartData} margin={{ top: 4, right: 8, left: 0, bottom: 0 }}>
        <defs>
          <linearGradient id="bktArea" x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" stopColor="var(--color-value)" stopOpacity={0.4} />
            <stop offset="100%" stopColor="var(--color-value)" stopOpacity={0.05} />
          </linearGradient>
          <linearGradient id="bktBreach" x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" stopColor="var(--color-breachValue)" stopOpacity={0.5} />
            <stop offset="100%" stopColor="var(--color-breachValue)" stopOpacity={0.05} />
          </linearGradient>
        </defs>
        <CartesianGrid strokeDasharray="3 3" className="stroke-muted" vertical={false} />
        <XAxis
          dataKey="at"
          type="number"
          domain={xDomain}
          scale="utc"
          tickFormatter={pickXTickFormatter(xDomain)}
          ticks={utcTicks(xDomain)}
          tickLine={false}
          axisLine={false}
          tickMargin={8}
          className="text-xs"
          allowDataOverflow={false}
        />
        <YAxis
          tickLine={false}
          axisLine={false}
          tickMargin={8}
          tickFormatter={formatYTick}
          className="text-xs"
          width={44}
        />
        <ChartTooltip
          cursor={{ strokeDasharray: '3 3' }}
          content={
            <ChartTooltipContent
              indicator="line"
              labelFormatter={(_, payload) => {
                const at = payload?.[0]?.payload?.at;
                return typeof at === 'number' ? formatShortDate(new Date(at)) : '';
              }}
            />
          }
        />
        <ReferenceLine
          y={threshold.value}
          stroke="var(--destructive)"
          strokeDasharray="3 3"
          label={{
            value: `threshold ${formatThreshold(threshold)}`,
            fontSize: 10,
            fill: 'var(--destructive)',
            position: thresholdLabelPosition(
              threshold.value,
              valueRange(
                chartData.map((d) => d.value),
                threshold.value
              )
            ),
          }}
        />
        <Area
          type="monotone"
          dataKey="value"
          stroke="var(--color-value)"
          fill="url(#bktArea)"
          strokeWidth={1.5}
          isAnimationActive={false}
          dot={false}
        />
        <Area
          type="monotone"
          dataKey="breachValue"
          stroke="var(--color-breachValue)"
          fill="url(#bktBreach)"
          strokeWidth={2}
          isAnimationActive={false}
          connectNulls={false}
          dot={false}
          activeDot={{ r: 4, fill: 'var(--color-breachValue)', strokeWidth: 0 }}
        />
      </AreaChart>
    </ChartContainer>
  );
}

// ---------------------------------------------------------------------------
// Multi-line chart — N groups, shared x-axis, threshold reference
// ---------------------------------------------------------------------------

type MultiPoint = { at: number } & Record<string, number | null>;

function MultiChart({
  groups,
  hoveredGroupKey,
  threshold,
  xDomain,
  onSeriesClick,
  onSeriesHover,
}: MultiProps) {
  // Pivot the per-group buckets into a single wide row per timestamp:
  //   { at, "tool=search": 0.10, "tool=brave": 0.05, ... }
  // Recharts wants this shape for a multi-Line chart with a shared
  // x-axis. Sparse groups (a group that's missing for some buckets)
  // get ``null`` at those timestamps — the Line ``connectNulls=true``
  // bridges short gaps, ``false`` would break the visual into many
  // tiny disconnected segments which is harder to read.
  const { chartData, dynamicConfig } = useMemo(() => {
    const tsSet = new Set<number>();
    const groupKeys: string[] = [];
    const perGroupMap = new Map<string, Map<number, number | null>>();
    for (const g of groups) {
      const key = groupKey(g.groupDimensions);
      groupKeys.push(key);
      const bucketMap = new Map<number, number | null>();
      for (const b of g.buckets) {
        const ts = new Date(b.at).getTime();
        tsSet.add(ts);
        bucketMap.set(ts, b.value ?? null);
      }
      perGroupMap.set(key, bucketMap);
    }
    const sortedTs = Array.from(tsSet).sort((a, b) => a - b);
    const data: MultiPoint[] = sortedTs.map((ts) => {
      const row: MultiPoint = { at: ts };
      for (const key of groupKeys) {
        const v = perGroupMap.get(key)?.get(ts);
        row[key] = v ?? null;
      }
      return row;
    });

    const cfg: ChartConfig = {};
    groups.forEach((g, i) => {
      const k = groupKey(g.groupDimensions);
      cfg[k] = {
        label: groupLabel(g.groupDimensions),
        color: colorForGroupIndex(i),
      };
    });
    return { chartData: data, dynamicConfig: cfg };
  }, [groups]);

  if (chartData.length === 0 || groups.length === 0) {
    return (
      <p className="text-muted-foreground py-8 text-center text-sm">No data in this window.</p>
    );
  }

  return (
    <ChartContainer config={dynamicConfig} className="mt-3 h-56 w-full">
      <LineChart data={chartData} margin={{ top: 4, right: 8, left: 0, bottom: 0 }}>
        <CartesianGrid strokeDasharray="3 3" className="stroke-muted" vertical={false} />
        <XAxis
          dataKey="at"
          type="number"
          domain={xDomain}
          scale="utc"
          tickFormatter={pickXTickFormatter(xDomain)}
          ticks={utcTicks(xDomain)}
          tickLine={false}
          axisLine={false}
          tickMargin={8}
          className="text-xs"
          allowDataOverflow={false}
        />
        <YAxis
          tickLine={false}
          axisLine={false}
          tickMargin={8}
          tickFormatter={formatYTick}
          className="text-xs"
          width={44}
        />
        <ChartTooltip
          cursor={{ strokeDasharray: '3 3' }}
          content={<MultiChartTooltipContent groupConfig={dynamicConfig} />}
        />
        <ReferenceLine
          y={threshold.value}
          stroke="var(--destructive)"
          strokeDasharray="3 3"
          label={{
            value: `threshold ${formatThreshold(threshold)}`,
            fontSize: 10,
            fill: 'var(--destructive)',
            position: thresholdLabelPosition(
              threshold.value,
              valueRange(
                groups.flatMap((g) => g.buckets.map((b) => b.value)),
                threshold.value
              )
            ),
          }}
        />
        {groups.map((g, i) => {
          const key = groupKey(g.groupDimensions);
          const hovered = hoveredGroupKey === key;
          const dimmedByHover = hoveredGroupKey !== null && !hovered;
          const stroke = colorForGroupIndex(i);
          // Hover state: hovered group brighter + thicker, peers fade.
          // No hidden tier — all groups passed in are always drawn
          // (parent trims to top-N before passing in).
          let opacity = 1;
          let strokeWidth = 1.5;
          if (dimmedByHover) {
            opacity = 0.25;
          } else if (hovered) {
            strokeWidth = 2.25;
          }
          return (
            <Line
              key={key}
              type="monotone"
              // Function-form ``dataKey`` bypasses Recharts' string-
              // path resolution. Our group keys (``groupKey()``)
              // include literal dots from OTel attribute names — e.g.
              // ``gen_ai.tool.name=search`` — and Recharts treats
              // string dataKeys as lodash-style paths
              // (``_.get(row, 'gen_ai.tool.name=search')`` →
              // ``row.gen_ai.tool['name=search']`` → undefined). The
              // function-form skips that and bracket-accesses our flat
              // wide row directly.
              dataKey={(row: Record<string, number | null>) => row[key]}
              name={key}
              stroke={stroke}
              strokeOpacity={opacity}
              strokeWidth={strokeWidth}
              dot={false}
              isAnimationActive={false}
              connectNulls
              onClick={() => onSeriesClick?.(key)}
              onMouseEnter={() => onSeriesHover?.(key)}
              onMouseLeave={() => onSeriesHover?.(null)}
              className="cursor-pointer"
            />
          );
        })}
      </LineChart>
    </ChartContainer>
  );
}

// ---------------------------------------------------------------------------
// Custom multi-chart hover tooltip
//
// recharts' default content lists every series in ``payload`` — for a
// 30-group chart that's a 30-row pile-up that obscures the chart and
// overflows the preview. Our cap:
//
//   1. Filter null values (groups with no data at this timestamp).
//   2. Sort by value DESC so the user reads the highest-impact groups
//      first (matches the breach-first mental model from the table).
//   3. Cap at TOOLTIP_GROUP_CAP rows; surface the remainder as
//      "+N more groups" subtext so the user knows the cap exists.
//
// The visual conventions mirror shadcn's ``ChartTooltipContent``
// (border, background, font sizing) so the tooltip looks of-a-piece
// with non-grouped charts elsewhere in the product.
// ---------------------------------------------------------------------------

const TOOLTIP_GROUP_CAP = 10;

type MultiTooltipProps = {
  /** ChartConfig for the multi-line chart — used to resolve a
   *  ``dataKey`` to its display label (the group's friendly name) and
   *  its color (matching the line on the chart). */
  groupConfig: ChartConfig;
  // recharts injects ``active`` and ``payload`` at runtime. We don't
  // declare them as required props because recharts' type for
  // ``Tooltip.content``-as-element is loose, and adding a stricter
  // type here would force a cast at the call site. The runtime guard
  // below covers undefined cases.
  active?: boolean;
  payload?: Array<{
    dataKey?: unknown;
    name?: string | number;
    value?: number | string | null;
    payload?: { at?: number };
    color?: string;
  }>;
};

export function MultiChartTooltipContent({ groupConfig, active, payload }: MultiTooltipProps) {
  if (!active || !payload || payload.length === 0) {
    return null;
  }

  // Pull the timestamp off the first item's underlying data row —
  // every payload entry shares the same ``payload.at`` because they
  // represent the same x-axis position.
  const at = payload[0]?.payload?.at;
  const labelText = typeof at === 'number' ? formatShortDate(new Date(at)) : '';

  // Filter null values + sort DESC by numeric value so the most-
  // relevant rows appear first. Non-numeric values (shouldn't happen
  // in practice, but defensive) sort to the bottom.
  const numericItems = payload
    .map((item) => {
      const v = typeof item.value === 'number' ? item.value : null;
      return v === null ? null : { item, value: v };
    })
    .filter(
      (x): x is { item: NonNullable<MultiTooltipProps['payload']>[number]; value: number } =>
        x !== null
    );

  numericItems.sort((a, b) => b.value - a.value);

  const totalShown = numericItems.length;
  const visible = numericItems.slice(0, TOOLTIP_GROUP_CAP);
  const hiddenCount = Math.max(0, totalShown - TOOLTIP_GROUP_CAP);

  return (
    <div className="border-border/50 bg-background grid min-w-[8rem] max-w-[20rem] items-start gap-1 rounded-lg border px-2.5 py-1.5 text-xs shadow-xl">
      {labelText !== '' && <div className="font-medium">{labelText}</div>}
      {visible.length === 0 ? (
        <p className="text-muted-foreground">No data at this point.</p>
      ) : (
        <div className="grid gap-1">
          {visible.map(({ item, value }) => {
            const key = String(
              item.name ??
                (typeof item.dataKey === 'string' || typeof item.dataKey === 'number'
                  ? item.dataKey
                  : '')
            );
            const cfg = groupConfig[key];
            const label = cfg?.label ?? key;
            const color =
              ('color' in (cfg ?? {}) ? (cfg as { color?: string }).color : undefined) ??
              item.color ??
              'var(--ink-muted)';
            return (
              <div key={key} className="flex items-center justify-between gap-2 leading-none">
                <div className="flex min-w-0 items-center gap-1.5">
                  <span
                    aria-hidden
                    className="size-2 shrink-0 rounded-[2px]"
                    style={{ backgroundColor: color }}
                  />
                  <span className="text-muted-foreground truncate">{label}</span>
                </div>
                <span className="text-foreground font-mono font-medium tabular-nums">
                  {formatYTick(value)}
                </span>
              </div>
            );
          })}
        </div>
      )}
      {hiddenCount > 0 && (
        <p className="text-muted-foreground mt-0.5 text-[10px]">
          +{hiddenCount} more {hiddenCount === 1 ? 'group' : 'groups'} at this point
        </p>
      )}
    </div>
  );
}
