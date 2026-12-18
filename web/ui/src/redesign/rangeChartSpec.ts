import { seriesFill } from '../charts/chartDesign';
import type { DesignChartColors } from './chartColors';
import { DESIGN_AREA_OPACITY } from './chartProfile';
import { formatUtcTime, type TimeWindow } from './timeWords';

export const DEFAULT_RANGE_HEIGHT = 160;

/** One reading of a series: when (epoch ms) and its value; null leaves a gap. */
export type RangePoint = { at: number; value: number | null };

export type RangeSeries = { name: string; points: readonly RangePoint[] };

/**
 * A moment marked on the chart: a deploy or another event in ink, a firing in the status red
 * (red is the only colour of status).
 */
export type RangeMark = { at: number; label: string; kind?: 'event' | 'firing' };

/** What a range chart draws. */
export type RangeChartData = {
  /** The time the chart spans; the x axis covers exactly this, in UTC. */
  window: TimeWindow;
  series: readonly RangeSeries[];
  /**
   * A dashed series to compare with, already moved onto `window` (for example the same series a
   * day earlier, shifted by a day).
   */
  comparison?: RangeSeries;
  marks?: readonly RangeMark[];
  /** `line` (default), `area` or `bar`. */
  kind?: 'line' | 'area' | 'bar';
  /** Draw the series in the status red: errors, failures, firing values. */
  status?: boolean;
  /** The plot's height in px (default 160). */
  height?: number;
};

const SERIES_MARKS = {
  line: { type: 'line', strokeWidth: 1.5, interpolate: 'monotone' },
  area: { type: 'area', line: true, opacity: DESIGN_AREA_OPACITY },
  // Square ends: the web chart profile rounds bar ends, and Vega-Lite draws rounded stacked bars
  // in groups that this chart's clip cuts to zero height, so no bar would show.
  bar: { type: 'bar', opacity: 0.9, cornerRadiusEnd: 0 },
} as const;

type Row = {
  at: number;
  /** `at` in UTC words, for the tooltip: Vega-Lite's own time format would use local time. */
  time: string;
  value: number | null;
  series: string;
  role: 'series' | 'comparison';
};

/** The chart's Vega-Lite spec, built from the redesign's chart colours for one mode. */
export function rangeChartSpec({
  window,
  series,
  comparison,
  marks = [],
  kind = 'line',
  status = false,
  height = DEFAULT_RANGE_HEIGHT,
  colors,
}: RangeChartData & { colors: DesignChartColors }) {
  const rows: Row[] = series.flatMap(({ name, points }) =>
    points.map(({ at, value }) => ({
      at,
      time: formatUtcTime(at, true),
      value,
      series: name,
      role: 'series' as const,
    }))
  );
  const compared: Row[] = comparison
    ? comparison.points.map(({ at, value }) => ({
        at,
        time: formatUtcTime(at, true),
        value,
        series: comparison.name,
        role: 'comparison' as const,
      }))
    : [];
  const names = series.map(({ name }) => name);
  const range = status
    ? names.map((_, index) => (index === 0 ? colors.status : colors.statusSoft))
    : names.map((_, index) => colors.series[index % colors.series.length]);
  // Labels people read are in the mid ink (the skin's muted ink is under 4.5:1 in Light). The
  // x labels keep a gap, so a narrow chart drops every other one instead of running them together.
  const x = {
    field: 'at',
    type: 'temporal' as const,
    title: null,
    // The plot's edges are exactly the window (no bar padding, no rounding), because the range
    // brush maps them straight to `window.from` and `window.to`.
    scale: {
      type: 'utc' as const,
      domain: [window.from, window.to],
      padding: 0,
      nice: false,
    },
    axis: {
      grid: false,
      tickCount: 6,
      labelOverlap: true,
      labelSeparation: 8,
      labelColor: colors.inkMid,
    },
  };
  const y = {
    field: 'value',
    type: 'quantitative' as const,
    title: null,
    axis: {
      tickCount: 3,
      grid: true,
      gridColor: colors.hair,
      domain: false,
      labelColor: colors.inkMid,
      // A series that is zero throughout has a zero-width domain, whose one tick Vega writes as
      // "0.000000". Every other label stays as Vega writes it.
      labelExpr: "datum.value === 0 ? '0' : datum.label",
    },
  };
  const color = {
    field: 'series',
    type: 'nominal' as const,
    legend:
      names.length > 1 ? { orient: 'top' as const, title: null, labelColor: colors.inkMid } : null,
    scale: { domain: names, range },
  };
  const tooltip = [
    { field: 'series', title: 'Series' },
    { field: 'time', title: 'Time (UTC)' },
    { field: 'value', type: 'quantitative' as const, title: 'Value' },
  ];
  // One series that is not a status is filled with its colour fading down, and is not stacked.
  const singleFill = names.length === 1 && !status && kind !== 'line';
  let seriesMark: object = SERIES_MARKS[kind];
  if (singleFill && kind === 'bar') {
    seriesMark = { type: 'bar', cornerRadiusEnd: 2, fill: seriesFill(range[0], kind) };
  } else if (singleFill && kind === 'area') {
    seriesMark = {
      type: 'area',
      line: { stroke: range[0] },
      fill: seriesFill(range[0], kind),
      fillOpacity: DESIGN_AREA_OPACITY,
    };
  }
  const layer: object[] = [
    {
      data: { values: rows },
      // Rows can fall outside the window, and an explicit domain does not clip them.
      mark: { ...seriesMark, clip: true },
      encoding: {
        x,
        ...(singleFill ? { y: { ...y, stack: null } } : { y, color }),
        tooltip,
      },
    },
  ];
  if (compared.length) {
    layer.push({
      data: { values: compared },
      mark: {
        type: 'line',
        strokeWidth: 1.2,
        strokeDash: [4, 3],
        interpolate: 'monotone',
        color: colors.inkMuted,
        clip: true,
      },
      encoding: { x, y, tooltip },
    });
  }
  if (marks.length) {
    layer.push({
      data: {
        values: marks
          .filter(({ at }) => at >= window.from && at <= window.to)
          .map(({ at, label, kind: markKind = 'event' }) => ({ at, label, markKind })),
      },
      mark: { type: 'rule', strokeWidth: 1, strokeDash: [2, 2] },
      encoding: {
        x,
        color: {
          field: 'markKind',
          type: 'nominal',
          legend: null,
          scale: { domain: ['event', 'firing'], range: [colors.inkMuted, colors.status] },
        },
        tooltip: [{ field: 'label', title: 'Mark' }],
      },
    });
  }
  return {
    width: 'container',
    height,
    autosize: { type: 'fit-x', contains: 'padding' },
    layer,
    resolve: { scale: { color: 'independent' } },
  };
}
