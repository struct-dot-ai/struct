/**
 * Explore's chart look for the page's light or dark mode, and the palette names in a spec resolved
 * to that mode's colours (`resolveChartNames`), for a renderer that draws only concrete colours.
 */
import {
  DESIGN_CHART_COLORS,
  DESIGN_CHART_PALETTE,
  type StructChartColorName,
  type StructChartMode,
} from './chartDesign';
import { roleColors } from './telemetry-chart-colors';

export type ChartMode = StructChartMode;

/** Everything Explore's own drawing takes from a mode. */
export type ChartLook = {
  /** Each palette name's colour. */
  palette: Readonly<Record<StructChartColorName, string>>;
  /** Trace fills are independent of the heatmap's ordered shades. */
  trace: { ok: string; error: string };
};

function look(mode: ChartMode): ChartLook {
  return {
    palette: DESIGN_CHART_PALETTE[mode],
    trace: {
      ok: DESIGN_CHART_COLORS[mode].series[0],
      error: DESIGN_CHART_PALETTE[mode][roleColors.error],
    },
  };
}

const LOOKS: Readonly<Record<ChartMode, ChartLook>> = { light: look('light'), dark: look('dark') };

/** The same object comes back for the same mode, so it can sit in a memo. */
export function chartLook(mode: ChartMode): ChartLook {
  return LOOKS[mode];
}

type Json = Record<string, unknown>;

function isRecord(value: unknown): value is Json {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

const COLOR_CHANNELS = ['color', 'fill', 'stroke'];
const VIEW_LISTS = ['layer', 'hconcat', 'vconcat', 'concat'];
const MARK_OVERLAYS = ['point', 'line'];
const LINE_MARKS = ['line', 'area', 'trail'];
const CHANNEL_GUIDES = ['axis', 'legend', 'header'];

function isColorKey(key: string): boolean {
  return (
    key === 'color' ||
    key === 'fill' ||
    key === 'stroke' ||
    key === 'background' ||
    key.endsWith('Color')
  );
}

/**
 * The spec with every palette name used as a colour replaced by this mode's colour, wherever a
 * colour can go: a mark and its `point` and `line` overlays; on the `color`, `fill` and `stroke`
 * channels their `value`, conditions and `scale.range`; titles, views, guides and facet headers;
 * a brush's mark and a colour input's value; and the top-level `background`. A colour is a name,
 * a gradient (each stop's `color`) or `{condition, value}`. Data, fields, text and any other
 * string stay as they are. A line, area or trail mark loses its `point` overlay.
 */
export function resolveChartNames(spec: object, mode: ChartMode): Json {
  const names: Readonly<Record<string, string>> = DESIGN_CHART_PALETTE[mode];
  const color = (value: unknown): unknown => {
    if (typeof value === 'string') {
      return Object.prototype.hasOwnProperty.call(names, value) ? names[value] : value;
    }
    if (!isRecord(value)) {
      return value;
    }
    const resolved: Json = { ...value };
    if (Array.isArray(resolved.stops)) {
      resolved.stops = resolved.stops.map((stop) =>
        isRecord(stop) && 'color' in stop ? { ...stop, color: color(stop.color) } : stop
      );
    }
    if ('value' in resolved) {
      resolved.value = color(resolved.value);
    }
    if (Array.isArray(resolved.condition)) {
      resolved.condition = resolved.condition.map(color);
    } else if (isRecord(resolved.condition)) {
      resolved.condition = color(resolved.condition);
    }
    return resolved;
  };
  const styled = (value: unknown): unknown =>
    isRecord(value)
      ? Object.fromEntries(
          Object.entries(value).map(([key, child]) => [key, isColorKey(key) ? color(child) : child])
        )
      : value;
  const mark = (value: unknown): unknown => {
    const resolved = styled(value);
    if (!isRecord(resolved)) {
      return resolved;
    }
    if (typeof resolved.type === 'string' && LINE_MARKS.includes(resolved.type)) {
      delete resolved.point;
    }
    for (const overlay of MARK_OVERLAYS) {
      if (isRecord(resolved[overlay])) {
        resolved[overlay] = styled(resolved[overlay]);
      }
    }
    return resolved;
  };
  const colorChannel = (def: unknown): unknown => {
    if (!isRecord(def)) {
      return def;
    }
    const resolved: Json = { ...def };
    if ('value' in resolved) {
      resolved.value = color(resolved.value);
    }
    if (Array.isArray(resolved.condition)) {
      resolved.condition = resolved.condition.map(colorChannel);
    } else if (isRecord(resolved.condition)) {
      resolved.condition = colorChannel(resolved.condition);
    }
    if (isRecord(resolved.scale) && Array.isArray(resolved.scale.range)) {
      resolved.scale = { ...resolved.scale, range: resolved.scale.range.map(color) };
    }
    return resolved;
  };
  const guides = (def: unknown): unknown => {
    if (!isRecord(def)) {
      return def;
    }
    const resolved: Json = { ...def };
    for (const guide of CHANNEL_GUIDES) {
      if (isRecord(resolved[guide])) {
        resolved[guide] = styled(resolved[guide]);
      }
    }
    return resolved;
  };
  const param = (value: unknown): unknown => {
    if (!isRecord(value)) {
      return value;
    }
    const resolved: Json = { ...value };
    if (isRecord(resolved.select) && isRecord(resolved.select.mark)) {
      resolved.select = { ...resolved.select, mark: styled(resolved.select.mark) };
    }
    if (isRecord(resolved.bind) && resolved.bind.input === 'color' && 'value' in resolved) {
      resolved.value = color(resolved.value);
    }
    return resolved;
  };
  const facet = (value: unknown): unknown => {
    if (!isRecord(value)) {
      return value;
    }
    const resolved = guides(value) as Json;
    for (const key of ['row', 'column']) {
      if (isRecord(resolved[key])) {
        resolved[key] = guides(resolved[key]);
      }
    }
    return resolved;
  };
  const view = (node: unknown): unknown => {
    if (!isRecord(node)) {
      return node;
    }
    const resolved: Json = { ...node };
    if (isRecord(resolved.mark)) {
      resolved.mark = mark(resolved.mark);
    }
    if (isRecord(resolved.encoding)) {
      resolved.encoding = Object.fromEntries(
        Object.entries(resolved.encoding).map(([key, def]) => {
          const withGuides = guides(def);
          return [key, COLOR_CHANNELS.includes(key) ? colorChannel(withGuides) : withGuides];
        })
      );
    }
    for (const key of ['title', 'view']) {
      if (isRecord(resolved[key])) {
        resolved[key] = styled(resolved[key]);
      }
    }
    if ('background' in resolved) {
      resolved.background = color(resolved.background);
    }
    if (Array.isArray(resolved.params)) {
      resolved.params = resolved.params.map(param);
    }
    if (isRecord(resolved.facet)) {
      resolved.facet = facet(resolved.facet);
    }
    for (const key of VIEW_LISTS) {
      const children = resolved[key];
      if (Array.isArray(children)) {
        resolved[key] = children.map(view);
      }
    }
    if ('spec' in resolved) {
      resolved.spec = view(resolved.spec);
    }
    return resolved;
  };
  return view(spec) as Json;
}
