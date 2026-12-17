import { durationSeconds } from '../../charts/telemetry-chart-time';
import type {
  ConditionMonitorDocument,
  ConditionQuery,
} from '../../monitors/condition/conditionDocument';
import type { MetricAggregation } from '../../dashboards/dashboard-v1';
import {
  compareNames,
  formulaRefs,
  outputNames,
  type MetricsModel,
} from '../../telemetry/explore-metrics';
import type { MetricSeries } from '../../telemetry/metric-series';
import { durationWords } from '../../monitors/form/form-fields';

/** A monitor made from a chart starts at 1.5 times the level the chart shows. */
export const CHART_MONITOR_FACTOR = 1.5;

/** A monitor's shortest window: `_MIN_WINDOW_SECONDS` in `services/monitor_conditions.py`. */
export const MONITOR_MIN_WINDOW_SECONDS = 60;

/** The cadences a condition monitor may use, shortest first: `Monitor.cadence` in `contract.py`. */
export const MONITOR_CADENCES = ['1m', '5m', '15m', '1h', '2h', '6h'] as const;

/** A condition monitor's default cadence: `Monitor.cadence`'s default, `5m`. */
const DEFAULT_CADENCE_SECONDS = 300;

/**
 * Metric queries read raw points (`route_query` in `services/conditions/planner.py`), and a raw
 * window may span at most 12 cadences (D-10: `RAW_WINDOW_CADENCES` in
 * `services/conditions/limits.py`), so at most 3 days at the slowest cadence.
 */
export const RAW_WINDOW_CADENCES = 12;

/** Time aggregations whose value over a window is the sum of their values over its parts. */
const TOTALS: ReadonlySet<string> = new Set(['sum', 'count', 'increase']);

/** Three significant digits: a limit a person would type. */
function rounded(value: number): number {
  return value === 0 ? 0 : Number(value.toPrecision(3));
}

/**
 * The usual level of one output in what the chart drew: the mean of its points over every group
 * and the whole range, or null when it drew none.
 */
export function usualLevel(series: readonly MetricSeries[], output: string): number | null {
  let sum = 0;
  let count = 0;
  for (const entry of series) {
    if (entry.output !== output) {
      continue;
    }
    for (const [, value] of entry.points) {
      if (Number.isFinite(value)) {
        sum += value;
        count += 1;
      }
    }
  }
  return count ? sum / count : null;
}

/** How a query's points at the chart's step make its value over a longer window. */
export type WindowCombine = { combine: 'sum' | 'max' | 'min'; scale: number };

/**
 * How one query's points at the chart's step give its value over a longer window, or null when
 * they can't. StructQL reduces each series over a bucket (`time`) before it combines the series
 * (`space`; `metric_sql` in `packages/struct-ql/src/compile/raw.rs`), so a longer window's value
 * follows from the drawn values only where the two commute: the sum across series of a total
 * (`sum`, `count`, `increase`) adds up over the window, and so does a rate's, spread over the
 * window's length; the max of maxes is the window's max, and the min of mins its min. Any other
 * pair can't be read: two counters that take turns draw the same max increase in every 10 s
 * bucket, while each grows by half their sum in a minute; an average, a latest value or a
 * percentile of a minute isn't made of its buckets' either.
 */
export function windowCombine(
  metric: MetricAggregation | undefined,
  stepSeconds: number,
  windowSeconds: number
): WindowCombine | null {
  const time = metric?.time;
  const space = metric?.space;
  if (space === 'sum' && time !== undefined && TOTALS.has(time)) {
    return { combine: 'sum', scale: 1 };
  }
  if (space === 'sum' && time === 'rate') {
    return { combine: 'sum', scale: stepSeconds / windowSeconds };
  }
  if ((space === 'max' && time === 'max') || (space === 'min' && time === 'min')) {
    return { combine: space, scale: 1 };
  }
  return null;
}

/**
 * The usual level of one output over a window longer than the chart's step, as `windowCombine`
 * reads it: each group's points combined per window, and the mean taken over the windows that
 * hold a point. A bucket without a point counts as nothing happening: a counter exported once a
 * minute lands in one 10 s bucket of six, drawn at six times its rate. The first and last windows
 * are left out when others hold points, since the range may cover them only in part. Null when
 * the chart drew no point. It loops instead of spreading the windows into `Math.min`, since a
 * large result holds more of them than a call takes arguments.
 */
export function windowLevel(
  series: readonly MetricSeries[],
  output: string,
  { combine, scale }: WindowCombine,
  windowSeconds: number
): number | null {
  const windows: Array<{ at: number; value: number }> = [];
  let first = Infinity;
  let last = -Infinity;
  for (const entry of series) {
    if (entry.output !== output) {
      continue;
    }
    const own = new Map<number, { at: number; value: number }>();
    for (const [time, value] of entry.points) {
      if (!Number.isFinite(value)) {
        continue;
      }
      const at = Math.floor(time / (windowSeconds * 1000));
      const window = own.get(at);
      if (!window) {
        const made = { at, value };
        own.set(at, made);
        windows.push(made);
        first = Math.min(first, at);
        last = Math.max(last, at);
      } else if (combine === 'sum') {
        window.value += value;
      } else if (combine === 'max') {
        window.value = Math.max(window.value, value);
      } else {
        window.value = Math.min(window.value, value);
      }
    }
  }
  if (!windows.length) {
    return null;
  }
  const inner = windows.filter(({ at }) => at !== first && at !== last);
  const counted = inner.length ? inner : windows;
  let total = 0;
  for (const window of counted) {
    total += window.value;
  }
  return (scale * total) / counted.length;
}

/**
 * How often a monitor with this window checks: every minute for a 1-minute window, otherwise the
 * default 5 minutes, or the shortest cadence whose 12 checks span the window. Null past 3 days,
 * which no cadence spans.
 */
export function monitorCadence(windowSeconds: number): string | null {
  const least = Math.max(
    windowSeconds / RAW_WINDOW_CADENCES,
    Math.min(windowSeconds, DEFAULT_CADENCE_SECONDS)
  );
  return MONITOR_CADENCES.find((cadence) => durationSeconds(cadence) >= least) ?? null;
}

/** The comparison copies a formula reads: the only ones a monitor needs. */
function readCopies(model: MetricsModel): Set<string> {
  const copies = new Set(Object.values(compareNames(model)));
  return new Set(
    model.formulas
      .flatMap((formula) => formulaRefs(model, formula.expression))
      .filter((name) => copies.has(name))
  );
}

/** A monitor from a chart: its condition, or why this chart's step can't be a monitor's window. */
export type ChartMonitor =
  | { ok: true; condition: ConditionMonitorDocument }
  | { ok: false; reason: string };

/**
 * The monitor made from a Metrics chart: the chart's queries and formulas (without Top,
 * which only ranks what a chart draws), each group checked over the chart's step, firing when the
 * first shown output goes above 1.5 times its usual level: the mean of the values the monitor's
 * own check reads. A comparison copy stays only when a formula reads it. A step under a minute
 * becomes the monitor's 1-minute window, read from the chart's points only where they give a
 * minute's value (`windowCombine`, `windowLevel`); for any other aggregation, or a formula, it
 * says why instead of proposing a limit. Null when the chart shows nothing a monitor could check.
 */
export function chartMonitor(
  model: MetricsModel,
  series: readonly MetricSeries[]
): ChartMonitor | null {
  const copies = compareNames(model);
  const copyNames = new Set(Object.values(copies));
  const read = readCopies(model);
  const on = outputNames(model).find((name) => !copyNames.has(name) || read.has(name));
  const step = durationSeconds(model.step);
  if (
    !on ||
    model.result !== 'time_series' ||
    model.queries.some((query) => !query.metric) ||
    !(step > 0)
  ) {
    return null;
  }
  const raised = step < MONITOR_MIN_WINDOW_SECONDS;
  const windowSeconds = raised ? MONITOR_MIN_WINDOW_SECONDS : step;
  const cadence = monitorCadence(windowSeconds);
  if (!cadence) {
    const slowest = MONITOR_CADENCES[MONITOR_CADENCES.length - 1];
    const longest = RAW_WINDOW_CADENCES * durationSeconds(slowest);
    return {
      ok: false,
      reason: `A monitor reads at most ${durationWords(longest)} of raw metric points at a time, and this chart’s step is ${durationWords(step)}. Choose a shorter range.`,
    };
  }
  let level: number | null;
  if (!raised) {
    level = usualLevel(series, on);
  } else {
    const source = model.queries.find(
      (candidate) => candidate.name === on || copies[candidate.name] === on
    );
    const points = `this chart’s ${durationWords(step)} points`;
    if (!source) {
      return {
        ok: false,
        reason: `A monitor checks at least 1 minute at a time, and a formula’s value over a minute can’t be worked out from ${points}. Choose a range of 1 hour or longer.`,
      };
    }
    const combine = windowCombine(source.metric, step, windowSeconds);
    if (!combine) {
      const reading = [source.metric?.time, source.metric?.space].filter(Boolean).join(' ');
      return {
        ok: false,
        reason: `A monitor checks at least 1 minute at a time, and a minute’s ${reading} can’t be worked out from ${points}: StructQL reads each series over the minute before it combines them. Choose a range of 1 hour or longer.`,
      };
    }
    level = windowLevel(series, on, combine, windowSeconds);
  }
  const query = (name: string, source: MetricsModel['queries'][number], shift?: string) =>
    ({
      name,
      signal: 'metrics',
      metric: source.metric,
      ...(source.filter ? { filter: source.filter } : {}),
      ...(source.groupBy?.length ? { groupBy: source.groupBy } : {}),
      ...(shift ? { shift } : {}),
    }) as ConditionQuery;
  return {
    ok: true,
    condition: {
      version: 'struct-condition/1',
      kind: 'monitor',
      queries: [
        ...model.queries.map((source) => query(source.name, source)),
        ...model.queries
          .filter((source) => read.has(copies[source.name]))
          .map((source) => query(copies[source.name], source, model.compare)),
      ],
      ...(model.formulas.length ? { formulas: model.formulas } : {}),
      window: raised ? '1m' : model.step,
      cadence,
      detect: {
        kind: 'threshold',
        on,
        op: '>',
        value: level === null ? 0 : rounded(level * CHART_MONITOR_FACTOR),
      },
    },
  };
}
