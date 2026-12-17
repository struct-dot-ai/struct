import type { DesignChartColors } from '../../redesign/chartColors';
import { rangeChartSpec, type RangeMark, type RangePoint } from '../../redesign/rangeChartSpec';
import type { TimeWindow } from '../../redesign/timeWords';

/** A stretch of time shaded on the chart: a firing in the status red, a gap in grey. */
export type ValueSpan = { from: number; to: number; kind: 'firing' | 'gap' };

export type ValueChartData = {
  window: TimeWindow;
  /** The series' name in the tooltip. */
  name: string;
  points: readonly RangePoint[];
  /** The limit, drawn as a dashed status line; null when the rule has no single line. */
  limit: number | null;
  spans?: readonly ValueSpan[];
  /** Deploys and other moments. */
  marks?: readonly RangeMark[];
  height?: number;
};

export function valueChartSpec({
  window,
  name,
  points,
  limit,
  spans = [],
  marks = [],
  height = 96,
  colors,
}: ValueChartData & { colors: DesignChartColors }) {
  const base = rangeChartSpec({ window, series: [{ name, points }], marks, height, colors });
  // No axis of its own: the shaded layer comes first, and Vega-Lite would take a hidden axis from
  // it for the whole chart. The line's UTC axis stays.
  const x = {
    field: 'at',
    type: 'temporal' as const,
    title: null,
    scale: { type: 'utc' as const, domain: [window.from, window.to], padding: 0, nice: false },
  };
  const shaded = spans
    .map((span) => ({
      at: Math.max(span.from, window.from),
      to: Math.min(span.to, window.to),
      kind: span.kind,
    }))
    .filter((span) => span.to > span.at);
  const layer: object[] = [...base.layer];
  if (shaded.length > 0) {
    layer.unshift({
      data: { values: shaded },
      mark: { type: 'rect', opacity: 0.12, clip: true },
      encoding: {
        x,
        x2: { field: 'to' },
        color: {
          field: 'kind',
          type: 'nominal',
          legend: null,
          scale: { domain: ['firing', 'gap'], range: [colors.status, colors.inkMuted] },
        },
      },
    });
  }
  if (limit !== null && Number.isFinite(limit)) {
    layer.push({
      data: { values: [{ value: limit }] },
      mark: { type: 'rule', strokeWidth: 1, strokeDash: [3, 3], color: colors.status },
      encoding: { y: { field: 'value', type: 'quantitative', title: null, axis: null } },
    });
  }
  return { ...base, layer };
}
