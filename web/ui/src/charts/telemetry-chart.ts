import type {
  AreaLayer,
  BarLayer,
  ChartPanel,
  DashboardQueryDoc,
  EventLayer,
  LineLayer,
  SemanticRole,
  TimeRange,
} from '../dashboards/dashboard-v1';
import { heightPreset } from '../dashboards/dashboard-height';
import { DESIGN_AREA_OPACITY, seriesFill } from './chartDesign';
import { roleColors, roleTextColors, seriesDashPatterns } from './telemetry-chart-colors';
import { eventMarks, type EventProjection } from './telemetry-chart-events';
import { durationSeconds, epochMicros } from './telemetry-chart-time';
import type { StructChartColorName } from './chartDesign';

type SeriesLayer = LineLayer | AreaLayer | BarLayer;
export type SeriesPoint = { bucket: string; group: string; values: Record<string, number | null> };
export type ChartLayer =
  | { layer: SeriesLayer; query: Pick<DashboardQueryDoc, 'step' | 'queries'> }
  | { layer: EventLayer; projection: EventProjection };
export type ChartLayerSource = { index: number; key: string } & ChartLayer;
/** One series' buckets, for a hover readout: each bucket's start and end, and its value. */
export type SeriesReadout = {
  id: string;
  points: Array<{ from: number; to: number; value: number }>;
};
export type ChartData = {
  result: { points?: unknown; rows?: unknown; truncated?: unknown };
  evalTime?: string | null;
  /** The step the series' buckets were read at when Struct widened the query's own (DASH-STEP-1). */
  step?: string;
};
const automaticRoles: SemanticRole[] = ['primary', 'secondary', 'tertiary'];

function pinnedRole(roles: SeriesLayer['roles'], group: string): SemanticRole | undefined {
  if (!roles || !group) {
    return undefined;
  }
  if (Object.prototype.hasOwnProperty.call(roles, group)) {
    return roles[group];
  }
  const single = /^(?:\\.|[^=|\\])+?=((?:\\.|[^=|\\])*)$/.exec(group)?.[1];
  const value = single?.replace(/\\([\\=|])/g, '$1');
  return value !== undefined && Object.prototype.hasOwnProperty.call(roles, value)
    ? roles[value]
    : undefined;
}

type Series = {
  name: string;
  group: string;
  pin?: SemanticRole;
  points: Map<number, number>;
};

function layerSeries(
  layer: SeriesLayer,
  query: Pick<DashboardQueryDoc, 'queries'>,
  points: SeriesPoint[],
  cap: number
) {
  const groups = new Map<string, Series>();
  for (const { bucket, group, values } of points) {
    const at = Date.parse(bucket);
    if (!Number.isFinite(at)) {
      continue;
    }
    for (const [name, value] of Object.entries(values)) {
      if (value === null || !Number.isFinite(value)) {
        continue;
      }
      const key = JSON.stringify([group, name]);
      const series = groups.get(key) ?? {
        name,
        group,
        pin: pinnedRole(layer.roles, group),
        points: new Map<number, number>(),
      };
      series.points.set(at, value);
      groups.set(key, series);
    }
  }
  const ordered = [...groups.keys()].sort().flatMap((key) => groups.get(key) ?? []);
  const pinned = ordered.filter((s): s is Series & { pin: SemanticRole } => s.pin !== undefined);
  const plain = ordered.filter((s) => s.pin === undefined);
  if (pinned.length > cap) {
    return null;
  }
  const named: Array<Series & { role: SemanticRole }> = [];
  const groupRoles = new Map<string, SemanticRole>();
  const other = new Map<string, Series & { role: SemanticRole }>();
  for (const series of plain) {
    const { name, group, points } = series;
    const role =
      layer.role === 'series'
        ? (groupRoles.get(group) ?? automaticRoles[groupRoles.size])
        : (layer.role ?? 'primary');
    if (role && named.length + pinned.length < cap) {
      named.push({ ...series, role });
      groupRoles.set(group, role);
      continue;
    }
    const output = query.queries?.find((sub) => sub.name === name);
    if (
      !output?.groupBy?.length ||
      output.signal === 'metrics' ||
      output.perEntity ||
      !/^(?:count\(\)|sum\(.+\))$/i.test(output.aggregation?.replace(/\s/g, '') ?? '')
    ) {
      return null;
    }
    const combined = other.get(name) ?? {
      name,
      group: '',
      role: 'other' as const,
      points: new Map<number, number>(),
    };
    for (const [at, value] of points) {
      const sum = (combined.points.get(at) ?? 0) + value;
      if (!Number.isFinite(sum)) {
        return null;
      }
      combined.points.set(at, sum);
    }
    other.set(name, combined);
  }
  return [
    ...pinned.map((s) => ({ ...s, role: s.pin })),
    ...named,
    ...[...other.values()].map((s) => ({ ...s, group: 'Other' })),
  ];
}

/**
 * A dashboard or Explore chart as a Vega-Lite spec, with its legend: coloured series and red for
 * the status roles (`roleColors`).
 */
export function chartSpec(
  panel: Pick<ChartPanel, 'unit' | 'layers' | 'height' | 'max_series'>,
  title: string,
  time: TimeRange,
  sources: ChartLayerSource[],
  data: Map<string, ChartData>
) {
  const end =
    time.range !== undefined
      ? Math.max(
          ...[...data.values()]
            .map((read) => Number(epochMicros(read.evalTime ?? '')) / 1000)
            .filter(Number.isFinite)
        )
      : Number(epochMicros(time.to)) / 1000;
  const start =
    time.range !== undefined
      ? end - durationSeconds(time.range) * 1000
      : Number(epochMicros(time.from)) / 1000;
  const bounded = Number.isFinite(start) && end > start;
  const span = end - start;
  let tickFormat = '%b %d';
  if (span < 1_000) {
    tickFormat = '%H:%M:%S.%L';
  } else if (span <= 120_000) {
    tickFormat = '%H:%M:%S';
  } else if (span <= 86_400_000) {
    tickFormat = '%H:%M';
  }
  const x = {
    field: 'x',
    type: 'quantitative',
    scale: { ...(bounded ? { domain: [start, end], nice: false } : {}), zero: false },
    axis: {
      title: 'UTC',
      labelExpr: `utcFormat(toDate(datum.value), '${tickFormat}')`,
      tickCount: 4,
    },
  };
  const y = {
    field: 'y',
    type: 'quantitative',
    axis: { title: panel.unit ?? null },
    scale: { zero: panel.layers.some(({ mark }) => mark === 'area' || mark === 'bar') },
  };
  const layers: object[] = [];
  // Which series each layer draws, by legend id: `null` for a rule or an event layer, which no
  // legend entry isolates.
  const owners: Array<string | null> = [];
  const readouts: SeriesReadout[] = [];
  const draw = (owner: string | null, ...drawn: object[]) => {
    layers.push(...drawn);
    drawn.forEach(() => owners.push(owner));
  };
  const legend: Array<{
    id: string;
    title: string;
    color: StructChartColorName;
    dash?: number[];
    opacity?: number;
  }> = [];
  const usedColors = new Map<string, number>();
  let hasData = false;
  let eventsTruncated = false;
  for (const [index, layer] of panel.layers.entries()) {
    if (layer.mark === 'rule') {
      const label = layer.label ?? String(layer.y);
      const color = roleColors[layer.role ?? 'threshold'];
      draw(null, {
        data: { values: [{ y: layer.y, label }] },
        mark: { type: 'rule', color, strokeDash: seriesDashPatterns[1] },
        encoding: {
          y,
          tooltip: [
            { field: 'label', title: 'Reference' },
            { field: 'y', type: 'quantitative', title: 'Value' },
          ],
        },
      });
      if (layer.label) {
        draw(null, {
          data: { values: [{ y: layer.y, label }] },
          mark: {
            type: 'text',
            color: roleTextColors[layer.role ?? 'threshold'],
            align: 'right',
            baseline: 'bottom',
            dx: -4,
            dy: -3,
          },
          encoding: { x: { value: 'width' }, y, text: { field: 'label' } },
        });
      }
      continue;
    }
    const source = sources.find((s) => s.index === index);
    if (!source) {
      return { state: 'error' as const };
    }
    const read = data.get(source.key);
    const result = read?.result;
    if ('projection' in source) {
      const marks = eventMarks(source.layer, source.projection, result?.rows, x, start, end);
      if (!marks) {
        return { state: 'error' as const };
      }
      eventsTruncated ||= result?.truncated === true;
      if (marks.layers.length) {
        hasData = true;
        draw(null, ...marks.layers);
        legend.push({
          id: `event-${index}`,
          title: source.layer.label ?? source.layer.query,
          color: marks.color,
          dash: marks.strokeDash,
        });
      }
      continue;
    }
    const series = layerSeries(
      source.layer,
      source.query,
      (result?.points as SeriesPoint[] | undefined) ?? [],
      panel.max_series ?? 5
    );
    if (!series) {
      return { state: 'overflow' as const };
    }
    hasData ||= series.length > 0;
    // The buckets as read: a step Struct widened the query's own to, past the buckets a dashboard
    // draws (DASH-STEP-1), sets the gaps and the bar widths, not the saved step.
    const step = durationSeconds(read?.step ?? source.query.step ?? '') * 1000;
    const stack = new Map<number, [number, number]>();
    for (const [slot, entry] of series.entries()) {
      const color = roleColors[entry.role];
      const used = usedColors.get(color) ?? 0;
      const isBar = layer.mark === 'bar';
      // Distinguish paired outcomes even when their hues are hard to tell apart.
      const pairedError = entry.role === 'error' && series.some(({ role }) => role === 'ok');
      const dash = isBar
        ? undefined
        : seriesDashPatterns[(used + Number(pairedError)) % seriesDashPatterns.length];
      const opacity = isBar ? 1 - 0.14 * (used % 5) : undefined;
      usedColors.set(color, used + 1);
      const label = [
        layer.label,
        entry.group,
        !layer.label || series.length > 1 ? entry.name : '',
        !layer.label && source.layer.shift ? `${source.layer.shift} earlier` : '',
      ]
        .filter(Boolean)
        .join(' · ');
      const id = JSON.stringify([index, entry.group, entry.name]);
      legend.push({
        id,
        title: label,
        color,
        dash,
        opacity,
      });
      const times = [...entry.points].sort(([a], [b]) => a - b);
      readouts.push({
        id,
        points: times.map(([at, value], i) => ({
          from: at,
          to: Number.isFinite(step) ? at + step : (times[i + 1]?.[0] ?? end),
          value,
        })),
      });
      let segment = 0;
      const values = times.map(([at, value], i) => {
        const separated = at - times[i - 1]?.[0] !== step;
        if (separated) {
          segment++;
        }
        const totals = stack.get(at) ?? [0, 0];
        const side = value < 0 ? 0 : 1;
        const base = layer.mark === 'bar' && layer.stack ? totals[side] : 0;
        totals[side] = base + value;
        stack.set(at, totals);
        const startAt = bounded ? Math.max(at, start) : at;
        const stopAt = bounded ? Math.min(at + step, end) : at + step;
        const grouped = layer.mark === 'bar' && !layer.stack;
        const width = grouped ? (stopAt - startAt) / series.length : stopAt - startAt;
        const from = grouped ? startAt + slot * width : startAt;
        return {
          t: new Date(at).toISOString(),
          label,
          value,
          x: from,
          x2: from + width,
          y: base + value,
          base,
          segment,
          layer: index,
          isolated: separated && times[i + 1]?.[0] - at !== step,
        };
      });
      if (values.some((point) => !Number.isFinite(point.y))) {
        return { state: 'overflow' as const };
      }
      const tooltip = [
        { field: 'label', title: 'Series' },
        { field: 't', title: 'Bucket (UTC)' },
        { field: 'value', type: 'quantitative', title: panel.unit ?? 'Value' },
      ];
      const mark = isBar
        ? {
            type: 'bar',
            color: series.length === 1 ? seriesFill(color, 'bar') : color,
            opacity,
            clip: true,
          }
        : {
            type: layer.mark,
            clip: true,
            ...(layer.mark === 'area'
              ? {
                  line: { stroke: color, strokeDash: dash },
                  fill: seriesFill(color, 'area'),
                  fillOpacity: DESIGN_AREA_OPACITY,
                }
              : { stroke: color, strokeDash: dash }),
          };
      draw(id, {
        data: { values },
        mark,
        encoding: {
          x,
          y: { ...y, stack: null },
          tooltip,
          ...(isBar
            ? { x2: { field: 'x2' }, y2: { field: 'base' } }
            : { detail: { field: 'segment' } }),
        },
      });
      if (!isBar && values.some(({ isolated }) => isolated)) {
        draw(id, {
          data: { values: values.filter(({ isolated }) => isolated) },
          mark: { type: 'point', filled: true, color, size: 20, clip: true },
          encoding: { x, y, tooltip },
        });
      }
    }
  }
  if (!hasData && sources.length && !panel.layers.some(({ mark }) => mark === 'rule')) {
    return { state: 'empty' as const, eventsTruncated };
  }
  return {
    state: 'ready' as const,
    emptySeries: !hasData && sources.length > 0,
    eventsTruncated,
    spec: {
      description: title,
      height: { s: 104, m: 154, l: 234 }[heightPreset(panel.height)],
      layer: layers,
    },
    legend,
    /** The instants at the plot's edges, when the window is known. */
    domain: bounded ? ([start, end] as const) : null,
    /** For each layer of `spec.layer`, the legend id of the series it draws, or `null`. */
    owners,
    readouts,
  };
}
