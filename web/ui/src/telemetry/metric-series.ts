import { seriesFill, WEB_SERIES } from '../charts/chartDesign';
import type { SeriesPoint } from '../charts/telemetry-chart';
import { seriesDashPatterns } from '../charts/telemetry-chart-colors';
import { durationSeconds, epochMicros } from '../charts/telemetry-chart-time';
import type { MetricAggregation } from '../dashboards/dashboard-v1';
import { groupFields } from './telemetry-group-fields';
import { compareNames, type CatalogMetric, type MetricsModel } from './explore-metrics';
import type { ExploreRange } from './explore-document';
import type { StructChartColorName } from '../charts/chartDesign';

/** One name a metrics run returns: a query, its compare copy, or a formula. */
export type MetricOutput = {
  name: string;
  label: string;
  unit: string;
  /** For a compare copy: the query it copies and how much earlier it reads. */
  source?: string;
  shift?: string;
};

export type MetricSeries = {
  key: string;
  output: string;
  group: string;
  label: string;
  color: StructChartColorName;
  dashed: boolean;
  /** Drawn lighter: a series past the legend's first entries (Explore's Metrics chart). */
  faint?: boolean;
  unit: string;
  /** [bucket epoch ms, value], oldest first; buckets without a value are left out. */
  points: Array<[number, number]>;
};

export type SeriesStats = { min: number; max: number; avg: number; last: number; lastAt: number };

/** A query's unit: its metric's, per second for `rate`, none for `count`. */
export function metricUnit(unit: string, metric: MetricAggregation | undefined): string {
  if (metric?.time === 'count') {
    return '{count}';
  }
  if (metric?.time === 'rate') {
    return `${unit && unit !== '1' ? unit : '{count}'}/s`;
  }
  return unit;
}

/** Labels and units for each output a metrics document returns, from the picked metrics. */
export function metricOutputs(
  model: MetricsModel,
  catalog: Record<string, CatalogMetric | undefined>
): MetricOutput[] {
  const queries = model.queries.map((query) => {
    const own = query.metric ? (catalog[query.metric.metric]?.unit ?? '') : '';
    return {
      name: query.name,
      label: query.metric ? `${query.name} · ${query.metric.metric}` : query.name,
      unit: query.metric && model.result !== 'distribution' ? metricUnit(own, query.metric) : own,
    };
  });
  const { compare } = model;
  const copies = compareNames(model);
  return [
    ...queries,
    ...(compare
      ? queries.map((query) => ({
          ...query,
          name: copies[query.name],
          source: query.name,
          shift: compare,
        }))
      : []),
    ...model.formulas.map((formula) => ({
      name: formula.name,
      label: formula.expression ? `${formula.name} = ${formula.expression}` : formula.name,
      unit: formula.unit,
    })),
  ];
}

/** "k=v|k2=v2" as "k=v, k2=v2", unescaped; `other` names how many groups it combines. */
export function groupLabel(group: string, otherGroups?: number): string {
  if (group === 'other') {
    return otherGroups === undefined ? 'Other' : `Other (${otherGroups} series)`;
  }
  return (
    groupFields(group)
      ?.map(([name, value]) => `${name}=${value}`)
      .join(', ') ?? group
  );
}

/**
 * The series a time series holds, one per output and group. A compare copy takes its query's
 * color, dashed; `other` is gray. Order: outputs as returned, then group text, `other` last.
 */
export function metricSeries(
  points: SeriesPoint[],
  outputs: MetricOutput[],
  otherGroups?: number
): MetricSeries[] {
  const byKey = new Map<string, MetricSeries>();
  for (const { bucket, group, values } of points) {
    const at = Date.parse(bucket);
    for (const [name, value] of Object.entries(values)) {
      if (value === null || !Number.isFinite(at)) {
        continue;
      }
      const key = JSON.stringify([name, group]);
      const output = outputs.find((candidate) => candidate.name === name);
      const series = byKey.get(key) ?? {
        key,
        output: name,
        group,
        label: [
          output?.label ?? name,
          group ? groupLabel(group, otherGroups) : '',
          output?.shift ? `${output.shift} earlier` : '',
        ]
          .filter(Boolean)
          .join(' · '),
        color: 'gray' as StructChartColorName,
        dashed: output?.shift !== undefined,
        unit: output?.unit ?? '',
        points: [],
      };
      series.points.push([at, value]);
      byKey.set(key, series);
    }
  }
  const order = (series: MetricSeries) => {
    const index = outputs.findIndex((output) => output.name === series.output);
    return index < 0 ? outputs.length : index;
  };
  const sorted = [...byKey.values()].sort(
    (a, b) =>
      order(a) - order(b) ||
      Number(a.group === 'other') - Number(b.group === 'other') ||
      a.group.localeCompare(b.group, 'en')
  );
  const colors = new Map<string, StructChartColorName>();
  for (const series of sorted) {
    series.points.sort(([a], [b]) => a - b);
    const output = outputs.find((candidate) => candidate.name === series.output);
    const identity = JSON.stringify([output?.source ?? series.output, series.group]);
    if (series.group === 'other') {
      continue;
    }
    const color = colors.get(identity) ?? WEB_SERIES[colors.size % WEB_SERIES.length];
    colors.set(identity, color);
    series.color = color;
  }
  return sorted;
}

/** Min, max, mean and last of the returned points (the last: the latest bucket with a value). */
export function seriesStats(series: MetricSeries): SeriesStats | null {
  if (!series.points.length) {
    return null;
  }
  let min = Infinity;
  let max = -Infinity;
  let sum = 0;
  for (const [, value] of series.points) {
    min = Math.min(min, value);
    max = Math.max(max, value);
    sum += value;
  }
  const [lastAt, last] = series.points[series.points.length - 1];
  return { min, max, avg: sum / series.points.length, last, lastAt };
}

const BYTES: Array<[string, number, string]> = [
  ['By', 1, 'B'],
  ['KiBy', 1024, 'KiB'],
  ['MiBy', 1024 ** 2, 'MiB'],
  ['GiBy', 1024 ** 3, 'GiB'],
  ['TiBy', 1024 ** 4, 'TiB'],
];
const TIMES: Array<[string, number, string]> = [
  ['ns', 1e-9, 'ns'],
  ['us', 1e-6, 'µs'],
  ['ms', 1e-3, 'ms'],
  ['s', 1, 's'],
  ['min', 60, 'min'],
  ['h', 3600, 'h'],
  ['d', 86400, 'd'],
];

/**
 * How to show values of a unit near a magnitude: multiply by `factor` and write `label`. Bytes
 * and durations move to the largest unit the magnitude reaches; `{thing}` reads as "thing".
 */
export function unitScale(unit: string, magnitude: number): { factor: number; label: string } {
  const slash = unit.lastIndexOf('/');
  const per = slash > 0 ? unit.slice(slash) : '';
  const base = slash > 0 ? unit.slice(0, slash) : unit;
  for (const family of [BYTES, TIMES]) {
    const own = family.find(([name]) => name === base);
    if (own) {
      const size = Math.abs(magnitude) * own[1];
      const chosen = [...family].reverse().find(([, scale]) => size >= scale) ?? family[0];
      return { factor: own[1] / chosen[1], label: chosen[2] + per };
    }
  }
  if (base === '1' || base === '') {
    return { factor: 1, label: per };
  }
  if (base === '{count}') {
    return { factor: 1, label: per };
  }
  return { factor: 1, label: base.replace(/^\{(.*)\}$/, '$1') + per };
}

/** A unit's family base (bytes as `By`, durations as `s`, keeping any `/per`) and the factor to it. */
function unitBase(unit: string): { base: string; toBase: number } {
  const slash = unit.lastIndexOf('/');
  const per = slash > 0 ? unit.slice(slash) : '';
  const base = slash > 0 ? unit.slice(0, slash) : unit;
  for (const family of [BYTES, TIMES]) {
    const own = family.find(([name]) => name === base);
    const root = family.find(([, scale]) => scale === 1);
    if (own && root) {
      return { base: root[0] + per, toBase: own[1] };
    }
  }
  return { base: unit, toBase: 1 };
}

const whole = new Intl.NumberFormat('en-US', { maximumFractionDigits: 0 });
const fraction = new Intl.NumberFormat('en-US', { maximumSignificantDigits: 4 });
const usd = new Intl.NumberFormat('en-US', { style: 'currency', currency: 'USD' });
const number = (value: number) =>
  Math.abs(value) >= 1000 || Number.isInteger(value) ? whole.format(value) : fraction.format(value);

/** One value with its unit, scaled to read: 1.5 GiB, 230 ms, 12 requests/s, 99.5%. */
export function formatValue(value: number, unit: string): string {
  if (unit === 'USD') {
    return usd.format(value);
  }
  const { factor, label } = unitScale(unit, value);
  const text = number(value * factor);
  if (!label) {
    return text;
  }
  return label === '%' || label.startsWith('/') ? `${text}${label}` : `${text} ${label}`;
}

export type MetricView = 'line' | 'area' | 'bar';

const TICK_INTERVALS = [
  1, 5, 15, 30, 60, 120, 300, 600, 900, 1800, 3600, 7200, 10800, 21600, 43200, 86400, 172800,
  604800, 1209600, 2592000,
].map((seconds) => seconds * 1000);

/**
 * UTC ticks on whole multiples of the smallest interval that fits at most five intervals across
 * the window. Labels distinguish adjacent ticks. Past 30-day intervals, Vega places the ticks.
 */
function timeTicks(start: number, end: number): { values: number[]; format: string } | null {
  const interval = TICK_INTERVALS.find((step) => (end - start) / step <= 5);
  if (interval === undefined) {
    return null;
  }
  const values: number[] = [];
  for (let at = Math.ceil(start / interval) * interval; at <= end; at += interval) {
    values.push(at);
  }
  if (interval < 60_000) {
    return { values, format: '%H:%M:%S' };
  }
  if (interval >= 86_400_000) {
    return { values, format: '%b %d' };
  }
  return { values, format: end - start > 86_400_000 ? '%b %d %H:%M' : '%H:%M' };
}

/** How much of a faint series shows: enough to see its shape behind the named ones. */
const FAINT_OPACITY = 0.35;

/**
 * A Vega-Lite spec for metric series, drawn by the shared chart renderer: line, area or
 * stacked bars over the run's window, and a crosshair whose tooltip lists every drawn series'
 * value at the hovered bucket. A relative range is `(start, end]`, so its axis runs one step past
 * a bucket returned at `end`. Lines break where a bucket has no value, and a lone value is a
 * point. Compatible units (bytes, durations) scale to one axis unit; series in different units
 * (`mixedUnits`) get no axis unit and their bars sit side by side instead of stacking.
 */
export function metricChartSpec({
  series,
  view,
  range,
  step,
  evalTime,
  title,
  height = 234,
}: {
  series: MetricSeries[];
  view: MetricView;
  range: ExploreRange;
  step: string;
  evalTime?: string | null;
  title: string;
  height?: number;
}) {
  const fixed = 'start' in range;
  const width = durationSeconds(step) * 1000;
  const evaluated = Number(epochMicros(evalTime ?? '')) / 1000;
  const start = fixed
    ? Number(epochMicros(range.start)) / 1000
    : evaluated - durationSeconds(range.last) * 1000;
  const latest = series.reduce(
    (last, { points }) => Math.max(last, points[points.length - 1]?.[0] ?? -Infinity),
    -Infinity
  );
  const relativeEnd = latest >= evaluated ? latest + width : evaluated;
  const end = fixed ? Number(epochMicros(range.end)) / 1000 : relativeEnd;
  const bounded = Number.isFinite(start) && Number.isFinite(end) && end > start;
  const bases = series.map(({ unit }) => unitBase(unit));
  const units = [...new Set(bases.map(({ base }) => base))];
  const shared = units.length === 1 ? units[0] : null;
  const magnitude = series.reduce(
    (maximum, { points }, index) =>
      points.reduce(
        (largest, [, value]) => Math.max(largest, Math.abs(value * bases[index].toBase)),
        maximum
      ),
    0
  );
  const scale =
    shared !== null && shared !== 'USD' ? unitScale(shared, magnitude) : { factor: 1, label: '' };
  const stacked = view === 'bar' && shared !== null;
  const ticks = bounded ? timeTicks(start, end) : null;
  const x = {
    field: 'x',
    type: 'quantitative',
    scale: { ...(bounded ? { domain: [start, end], nice: false } : {}), zero: false },
    axis: {
      title: 'UTC',
      labelExpr: `utcFormat(toDate(datum.value), '${ticks?.format ?? '%b %d'}')`,
      ...(ticks ? { values: ticks.values } : { tickCount: 4 }),
    },
  };
  const plotted = series.flatMap(({ points }, index) =>
    points.map(([, value]) => value * bases[index].toBase * scale.factor)
  );
  const flat =
    view === 'line' && plotted.length > 0 && plotted.every((value) => value === plotted[0])
      ? plotted[0]
      : null;
  const pad = flat === null ? 0 : Math.abs(flat) / 10 || 1;
  const y = {
    field: 'y',
    type: 'quantitative',
    axis: { title: (shared === 'USD' ? 'USD' : scale.label) || null, format: ',~r' },
    scale: {
      zero: view !== 'line',
      ...(flat === null ? {} : { domain: [flat - pad, flat + pad] }),
    },
  };
  const stack = new Map<number, [number, number]>();
  const layers: object[] = [];
  for (const [slot, entry] of series.entries()) {
    let segment = 0;
    const values = entry.points.map(([at, value], index) => {
      const separated = index === 0 || at - entry.points[index - 1][0] !== width;
      if (separated) {
        segment++;
      }
      const scaled = value * bases[slot].toBase * scale.factor;
      const totals = stack.get(at) ?? [0, 0];
      const side = scaled < 0 ? 0 : 1;
      const base = stacked ? totals[side] : 0;
      totals[side] = base + scaled;
      stack.set(at, totals);
      const startAt = bounded ? Math.max(at, start) : at;
      const stopAt = bounded ? Math.min(at + width, end) : at + width;
      const share = view === 'bar' && !stacked ? (stopAt - startAt) / series.length : 0;
      const from = share ? startAt + slot * share : startAt;
      return {
        x: from,
        x2: share ? from + share : stopAt,
        y: base + scaled,
        base,
        segment,
        isolated: separated && entry.points[index + 1]?.[0] - at !== width,
        t: new Date(at).toISOString(),
        label: entry.label,
        value: formatValue(value, entry.unit),
      };
    });
    const tooltip = [
      { field: 'label', title: 'Series' },
      { field: 't', title: 'Bucket (UTC)' },
      { field: 'value', title: 'Value' },
    ];
    const fade = entry.faint ? { opacity: FAINT_OPACITY } : {};
    if (view === 'bar') {
      layers.push({
        data: { values },
        mark: {
          type: 'bar',
          color:
            series.length === 1 && !entry.dashed ? seriesFill(entry.color, 'bar') : entry.color,
          clip: true,
          ...fade,
          ...(entry.dashed
            ? { fillOpacity: 0.35, stroke: entry.color, strokeDash: seriesDashPatterns[1] }
            : {}),
        },
        encoding: {
          x,
          x2: { field: 'x2' },
          y: { ...y, stack: null },
          y2: { field: 'base' },
          tooltip,
        },
      });
      continue;
    }
    const dash = entry.dashed ? seriesDashPatterns[1] : undefined;
    layers.push({
      data: { values },
      mark: {
        type: view,
        clip: true,
        ...fade,
        ...(view === 'area'
          ? {
              // Vega-Lite generates a separate line mark that does not inherit area opacity.
              line: { stroke: entry.color, strokeDash: dash, ...fade },
              fill: seriesFill(entry.color, 'area'),
              fillOpacity: entry.dashed ? 0.08 : 0.2,
            }
          : { stroke: entry.color, strokeDash: dash }),
      },
      encoding: {
        x,
        y: { ...y, stack: null },
        tooltip,
        detail: { field: 'segment' },
        order: { value: slot },
      },
    });
    if (values.some(({ isolated }) => isolated)) {
      layers.push({
        data: { values: values.filter(({ isolated }) => isolated) },
        mark: {
          type: 'point',
          filled: true,
          color: entry.color,
          size: 20,
          clip: true,
          ...fade,
        },
        encoding: { x, y: { ...y, stack: null }, tooltip },
      });
    }
  }
  const rows = new Map<number, Record<string, string | number>>();
  for (const [index, entry] of series.entries()) {
    for (const [at, value] of entry.points) {
      const row = rows.get(at) ?? { x: at, t: new Date(at).toISOString() };
      row[`s${index}`] = formatValue(value, entry.unit);
      rows.set(at, row);
    }
  }
  const crosshair = [...rows.values()].sort((a, b) => Number(a.x) - Number(b.x));
  if (crosshair.length) {
    layers.push({
      data: { values: crosshair },
      mark: { type: 'rule', color: 'gray', strokeWidth: 1 },
      params: [
        {
          name: 'crosshair',
          select: {
            type: 'point',
            fields: ['x'],
            nearest: true,
            on: 'pointerover',
            clear: 'pointerout',
          },
        },
      ],
      encoding: {
        x,
        opacity: { condition: { param: 'crosshair', empty: false, value: 0.7 }, value: 0 },
        tooltip: [
          { field: 't', title: 'Bucket (UTC)' },
          ...series.map((entry, index) => ({ field: `s${index}`, title: entry.label })),
        ],
      },
    });
  }
  return {
    mixedUnits: shared === null,
    /** The x axis's ends in epoch ms (what a drag across the plot selects within), when known. */
    domain: bounded ? { from: start, to: end } : null,
    spec: { description: title, height, layer: layers },
    legend: series.map((entry) => {
      const stats = seriesStats(entry);
      return {
        id: entry.key,
        title: stats ? `${entry.label} · ${formatValue(stats.last, entry.unit)}` : entry.label,
        color: entry.color,
        dash: entry.dashed ? seriesDashPatterns[1] : undefined,
        ...(entry.faint ? { opacity: FAINT_OPACITY } : {}),
      };
    }),
  };
}
