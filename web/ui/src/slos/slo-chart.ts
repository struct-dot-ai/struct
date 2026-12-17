import type { SloChartSeries } from './SloChart';

export type SloChartPoint = { at: number; value: number | null };

const dayLabel = new Intl.DateTimeFormat('en-US', {
  month: 'short',
  day: 'numeric',
  timeZone: 'UTC',
});
const clockLabel = new Intl.DateTimeFormat('en-GB', {
  hour: '2-digit',
  minute: '2-digit',
  hour12: false,
  timeZone: 'UTC',
});

/** Four labels along the axis, every one in UTC; the last says so. */
export function axisLabels(from: number, to: number, axis: 'days' | 'hours'): string[] {
  const format = axis === 'days' ? dayLabel : clockLabel;
  return [0, 1, 2, 3].map((step) => {
    const text = format.format(new Date(from + ((to - from) * step) / 3));
    return step === 3 ? `${text} UTC` : text;
  });
}

/** The axis's ends: the data's lowest and highest, widened to `floor` and `top`. */
export function chartScale(
  series: readonly SloChartSeries[],
  lines: ReadonlyArray<{ value: number }>,
  floor: number,
  top: number
): { low: number; high: number } {
  const values = series
    .flatMap((one) => one.points.map((point) => point.value))
    .filter((value): value is number => value !== null && Number.isFinite(value));
  const low = Math.min(floor, ...values);
  const high = Math.max(
    top,
    ...values.map((value) => value * 1.1),
    ...lines.map((l) => l.value * 1.15)
  );
  return { low, high: high > low ? high : low + 1 };
}

/** An SVG path through the points; a null point lifts the pen, so a gap stays a gap. */
export function linePath(
  points: readonly SloChartPoint[],
  x: (at: number) => number,
  y: (value: number) => number,
  baseline?: number
): string {
  let path = '';
  let pen = false;
  // For area fills, close each run separately so gaps stay empty.
  const closeRun = () => {
    if (pen && baseline !== undefined) {
      path += `V${baseline} Z `;
    }
    pen = false;
  };
  for (const point of points) {
    if (point.value === null || !Number.isFinite(point.value)) {
      closeRun();
      continue;
    }
    const px = x(point.at).toFixed(1);
    if (!pen && baseline !== undefined) {
      path += `M${px} ${baseline} `;
    }
    path += `${!pen && baseline === undefined ? 'M' : 'L'}${px} ${y(point.value).toFixed(1)} `;
    pen = true;
  }
  closeRun();
  return path.trim();
}

/**
 * Where each level line's label sits, in px above the plot's bottom: on its line, and raised just
 * enough to stay `gap` px above the label below it, so close lines (14.4× and 6× on a 400× axis)
 * never print over each other. The lowest label stays on its line. In the order given.
 */
export function levelLabelBottoms(heights: readonly number[], gap: number): number[] {
  const order = heights
    .map((height, index) => ({ height, index }))
    .sort((a, b) => a.height - b.height);
  const placed = new Array<number>(heights.length);
  let below = Number.NEGATIVE_INFINITY;
  for (const { height, index } of order) {
    const at = Math.max(height, below + gap);
    placed[index] = at;
    below = at;
  }
  return placed;
}
