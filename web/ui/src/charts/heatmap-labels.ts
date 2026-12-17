import { type HeatmapGrid, heatmapHeight, heatmapWidth, timeBounds } from './heatmap-grid';

const day = new Intl.DateTimeFormat('en-US', { month: 'short', day: 'numeric', timeZone: 'UTC' });
const fullDay = new Intl.DateTimeFormat('en-US', {
  month: 'short',
  day: 'numeric',
  year: 'numeric',
  timeZone: 'UTC',
});
const clock = new Intl.DateTimeFormat('en-US', {
  hour: '2-digit',
  minute: '2-digit',
  hourCycle: 'h23',
  timeZone: 'UTC',
});
const preciseClock = new Intl.DateTimeFormat('en-US', {
  hour: '2-digit',
  minute: '2-digit',
  second: '2-digit',
  hourCycle: 'h23',
  timeZone: 'UTC',
});
const date = (at: bigint) => new Date(Number(at / 1000n));
const minute = 60_000_000n;
const sameDay = (a: Date, b: Date) => fullDay.format(a) === fullDay.format(b);

export function heatmapDates(grid: HeatmapGrid) {
  const from = date(grid.start);
  const to = date(grid.end);
  if (sameDay(from, to)) {
    return fullDay.format(from);
  }
  const first = from.getUTCFullYear() === to.getUTCFullYear() ? day : fullDay;
  return `${first.format(from)} – ${fullDay.format(to)}`;
}

/** Keep the entire step, including its date when the window or the step crosses midnight. */
export function heatmapPeriod(grid: HeatmapGrid, column: number) {
  const { at } = timeBounds(grid, column);
  const start = date(at);
  const end = date(at + grid.width);
  const time = at % minute || grid.width % minute ? preciseClock : clock;
  const withDates = !sameDay(start, end) || !sameDay(date(grid.start), date(grid.end));
  const prefix = withDates ? `${day.format(start)} ` : '';
  const until = sameDay(start, end) ? '' : `${day.format(end)} `;
  return {
    label: `${prefix}${time.format(start)}–${until}${time.format(end)}`,
    detail: `${fullDay.format(start)} from ${time.format(start)} until ${until}${time.format(end)} UTC`,
  };
}

/** Interior labels sit at real column edges, even when the window clips the first or last step. */
export function heatmapTicks(grid: HeatmapGrid, columns: number[], plotWidth: number) {
  const from = date(grid.start);
  const to = date(grid.end);
  const days = !sameDay(from, to) && plotWidth >= 210;
  const time =
    grid.width % minute || grid.start % minute || grid.end % minute ? preciseClock : clock;
  const spanDays = grid.end - grid.start >= 2n * 24n * 60n * minute;
  function label(at: Date) {
    if (spanDays) {
      return day.format(at);
    }
    return days ? `${day.format(at)} ${time.format(at)}` : time.format(at);
  }
  const spacing = days && !spanDays ? 148 : 76;
  const intervals = Math.min(grid.columns.length, Math.floor(plotWidth / spacing));
  const ticks = [{ position: 0, label: label(from) }];
  const endLabel = label(to);
  for (let i = 1; i < intervals; i++) {
    const index = Math.round((i * grid.columns.length) / intervals);
    const position = columns[index] / heatmapWidth;
    const text = label(date(timeBounds(grid, index).at));
    const prev = ticks[ticks.length - 1];
    if (
      (position - prev.position) * plotWidth >= spacing * 0.8 &&
      (1 - position) * plotWidth >= spacing * 0.8 &&
      text !== prev.label &&
      text !== endLabel
    ) {
      ticks.push({ position, label: text });
    }
  }
  ticks.push({ position: 1, label: endLabel });
  return ticks;
}

const numbers = new Intl.NumberFormat('en-US', { maximumSignificantDigits: 17 });
export function heatmapValue(n: number, unit?: string) {
  return `${numbers.format(n)}${unit ? ` ${unit}` : ''}`;
}

export type HeatmapEdges = { min: string; max: string; interior: (row: number) => string };

/** Only label real bucket boundaries. Ensure uneven rows never push labels into each other. */
export function heatmapRowTicks(
  grid: HeatmapGrid,
  rows: number[],
  plotHeight: number,
  unit?: string,
  edges?: HeatmapEdges
) {
  const count = grid.buckets.length;
  const stride = Math.ceil(count / Math.floor(plotHeight / 24));
  const ticks: Array<{ y: number; label: string }> = [];
  let lastY = 0;
  for (let i = stride; i < count; i += stride) {
    const y = (rows[i] * plotHeight) / heatmapHeight;
    if (y - lastY < 22 || plotHeight - y < 22) {
      continue;
    }
    const row = count - i;
    const label = edges ? edges.interior(row) : heatmapValue(grid.buckets[row].lower, unit);
    if (!label || label === ticks[ticks.length - 1]?.label) {
      continue;
    }
    ticks.push({ y, label });
    lastY = y;
  }
  return ticks;
}
