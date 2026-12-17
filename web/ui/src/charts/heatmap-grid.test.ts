import { expect, it } from 'vitest';
import {
  heatmapCellAt,
  heatmapData,
  heatmapHeight,
  heatmapRaster,
  heatmapWidth,
  timeBounds,
  valueBounds,
} from './heatmap-grid';
import {
  heatmapDates,
  heatmapPeriod,
  heatmapTicks,
  heatmapValue,
  heatmapRowTicks,
} from './heatmap-labels';

const range = { from: '2026-11-24T12:00:30Z', to: '2026-11-24T12:02:30Z' };
const buckets = [
  { lower: -10, upper: 0, count: 3 },
  { lower: 0, upper: 30, count: 1 },
];
const b = (minute: string, counts: Array<number | null>) => ({
  bucket: `2026-11-24T12:${minute}:00Z`,
  counts,
});
const result = {
  buckets,
  step: '1m',
  steps: [b('00', [3, 0]), b('02', [null, 1])],
};

it('plots partial time steps at their actual widths and uses the returned numeric edges', () => {
  const grid = heatmapData(result, range)?.grid;
  if (!grid) {
    throw new Error('Expected a heatmap grid');
  }
  expect(timeBounds(grid, 0)).toMatchObject({ x1: 0, x2: 0.25 });
  expect(timeBounds(grid, 1)).toMatchObject({ x1: 0.25, x2: 0.75 });
  expect(timeBounds(grid, 2)).toMatchObject({ x1: 0.75, x2: 1 });
  expect(valueBounds(grid, 0)).toEqual({ y1: 0.75, y2: 1 });
  expect(valueBounds(grid, 1)).toEqual({ y1: 0, y2: 0.75 });
  const raster = heatmapRaster(grid);
  expect(raster.columns).toEqual([0, 375, 1125, 1500]);
  expect(heatmapCellAt(raster, 0.4, 0.8)).toEqual({ column: 1, row: 0 });
  expect(heatmapCellAt(raster, 0.8, 0.3)).toEqual({ column: 2, row: 1 });
  expect(grid.columns).toEqual([[3, 0], undefined, [null, 1]]);
  expect(grid.maxCount).toBe(3);
});

it('keeps an inclusive relative end bucket without expanding the effective range', () => {
  const relative = heatmapData(
    {
      ...result,
      buckets: [
        { ...buckets[0], count: 1 },
        { ...buckets[1], count: 0 },
      ],
      steps: [b('00', [0, 0]), b('01', [0, 0]), b('02', [1, 0])],
    },
    { range: '2m' },
    '2026-11-24T12:02:00Z'
  )?.grid;
  if (!relative) {
    throw new Error('Expected a heatmap grid');
  }
  expect(relative.columns).toHaveLength(3);
  expect(timeBounds(relative, 2)).toMatchObject({ x1: 1, x2: 1 });
  const raster = heatmapRaster(relative);
  expect(raster.columns).toEqual([0, 750, 1499, 1500]);
  expect(heatmapCellAt(raster, 1, 0.9)).toEqual({ column: 2, row: 0 });
  expect(heatmapCellAt(raster, 1498.5 / heatmapWidth, 0.9)).toEqual({ column: 1, row: 0 });
  const hit = heatmapCellAt(raster, 1499.5 / heatmapWidth, 0.9);
  expect(hit).toEqual({ column: 2, row: 0 });
  expect(relative.columns[hit.column]?.[hit.row]).toBe(1);
  expect(
    heatmapData(result, { from: '2026-11-24T12:00:00Z', to: '2026-11-24T12:02:00Z' })
  ).toBeUndefined();
});

it('keeps coincident bucket edges and exactly 60,000 addressable cells', () => {
  const degenerate = [
    { lower: 7.5, upper: 7.5, count: 8 },
    { lower: 7.5, upper: 7.5, count: 0 },
  ];
  const grid = heatmapData({ ...result, buckets: degenerate }, range)?.grid;
  if (!grid) {
    throw new Error('Expected a heatmap grid');
  }
  expect(grid.buckets).toEqual(degenerate.map(({ lower, upper }) => ({ lower, upper })));
  expect(valueBounds(grid, 0)).toEqual({ y1: 0.5, y2: 1 });
  expect(valueBounds(grid, 1)).toEqual({ y1: 0, y2: 0.5 });
  const wide = {
    step: '1m',
    requestedStep: '10s',
    buckets: Array.from({ length: 40 }, (_, i) => ({ lower: i, upper: i + 1, count: 0 })),
    steps: [b('00', [0])],
  };
  const clock = '2026-11-24T12:00:59Z';
  expect(heatmapData(wide, { range: '25h' }, clock)).toBeUndefined();
  const atLimit = heatmapData(wide, { range: '1499m' }, clock);
  expect(atLimit?.requestedStep).toBe('10s');
  expect(atLimit?.grid?.columns).toHaveLength(1500);
  if (!atLimit?.grid) {
    throw new Error('Expected a maximum-size heatmap grid');
  }
  const raster = heatmapRaster(atLimit.grid);
  expect(raster.columns).toEqual(Array.from({ length: heatmapWidth + 1 }, (_, i) => i));
  for (let column = 0; column < heatmapWidth; column++) {
    expect(heatmapCellAt(raster, (column + 0.5) / heatmapWidth, 0).column).toBe(column);
  }
  expect(heatmapData(wide, { range: '24h' }, clock)?.grid?.columns).toHaveLength(1441);
});

it('maps mixed coincident bucket edges to distinct painted and inspectable pixel rows', () => {
  const edges = [1, 1, 1, 1 + Number.EPSILON, 1 + Number.EPSILON];
  const counts = [1, 0, 0, 1];
  const bins = counts.map((count, row) => ({ lower: edges[row], upper: edges[row + 1], count }));
  const grid = heatmapData({ ...result, buckets: bins, steps: [b('00', counts)] }, range)?.grid;
  if (!grid) {
    throw new Error('Expected a heatmap grid');
  }
  expect(grid.buckets).toEqual(bins.map(({ lower, upper }) => ({ lower, upper })));
  const raster = heatmapRaster(grid);
  expect(raster.rows).toEqual([0, 1, heatmapHeight - 2, heatmapHeight - 1, heatmapHeight]);
  for (const [row, count] of counts.entries()) {
    const index = counts.length - row - 1;
    const center = (raster.rows[index] + raster.rows[index + 1]) / (2 * heatmapHeight);
    const hit = heatmapCellAt(raster, 0.125, center);
    expect(hit).toEqual({ column: 0, row });
    expect(grid.columns[hit.column]?.[hit.row]).toBe(count);
  }
});

it.each([
  null,
  { ...result, step: '5ms' },
  { ...result, requestedStep: '2m' },
  { buckets },
  { ...result, buckets: [] },
  { ...result, steps: [] },
  { ...result, steps: [b('00', [3, -1])] },
  { ...result, steps: [b('00', [3.5])] },
  { ...result, steps: [b('00', [0, 0, 0])] },
  { ...result, steps: [b('00', [3]), b('00', [1])] },
  { ...result, steps: [{ bucket: '2026-11-24T12:00:30Z', counts: [1] }] },
  { ...result, buckets: [buckets[0], { lower: -1, upper: 30, count: 1 }] },
])('rejects a malformed successful envelope: %j', (response) => {
  expect(heatmapData(response, range)).toBeUndefined();
});

it('recognizes the stepped empty result even without an evaluation time', () => {
  expect(heatmapData({ step: '1m', buckets: [], steps: [] }, { range: '1h' })).toEqual({
    step: '1m',
    requestedStep: undefined,
  });
});

it('shows the complete UTC step across midnight and preserves seconds on short steps', () => {
  const grid = heatmapData(
    { ...result, steps: [{ bucket: '2026-11-24T23:59:00Z', counts: [3, 1] }] },
    {
      from: '2026-11-24T23:59:30Z',
      to: '2026-11-25T00:00:30Z',
    }
  )?.grid;
  if (!grid) {
    throw new Error('Expected a heatmap');
  }
  expect(heatmapDates(grid)).toBe('Nov 24 – Nov 25, 2026');
  expect(heatmapPeriod(grid, 0).label).toBe('Nov 24 23:59–Nov 25 00:00');
  const short = heatmapData({ ...result, step: '10s', steps: [b('01', [1, 0])] }, range)?.grid;
  if (!short) {
    throw new Error('Expected a ten-second heatmap');
  }
  expect(heatmapPeriod(short, 1).label).toBe('12:00:40–12:00:50');
  expect(heatmapValue(12345.625, 'ms')).toBe('12,345.625 ms');
});

it('spaces time and value labels at real edges and drops crowded labels', () => {
  const grid = heatmapData(result, range)?.grid;
  if (!grid) {
    throw new Error('Expected a heatmap');
  }
  const { columns, rows } = heatmapRaster(grid);
  expect(heatmapTicks(grid, columns, 560).map((tick) => tick.label)).toEqual([
    '12:00:30',
    '12:01:00',
    '12:02:00',
    '12:02:30',
  ]);
  expect(heatmapTicks(grid, columns, 135)).toHaveLength(2);
  const fullDay = { ...grid, end: grid.start + 86_400_000_000n };
  expect(heatmapTicks(fullDay, columns, 135)).toEqual([
    { position: 0, label: '12:00:30' },
    { position: 1, label: '12:00:30' },
  ]);
  expect(heatmapRowTicks(grid, rows, 120, 'ms')).toEqual([{ y: 90, label: '0 ms' }]);
});
