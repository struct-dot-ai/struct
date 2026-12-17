import { parse, View } from 'vega';
import { expressionInterpreter } from 'vega-interpreter';
import { compile, type TopLevelSpec } from 'vega-lite';
import { describe, expect, it } from 'vitest';
import { chartSpec } from '../charts/telemetry-chart';
import type { ChartPanel, DashboardQueryDoc, TimeRange } from './dashboard-v1';
import { chartSources } from './dashboard-chart';

const range = {
  from: '2026-11-27T00:00:00.000001Z',
  to: '2026-11-27T00:05:00.000001Z',
} satisfies TimeRange;
const count = {
  kind: 'query',
  result: 'time_series',
  step: '1m',
  queries: [
    {
      name: 'n',
      signal: 'logs',
      aggregation: 'count()',
      filter: 'service.name = $service',
      groupBy: ['tag'],
    },
  ],
} satisfies DashboardQueryDoc;
const n = (minute: number, group: string, value: number) => ({
  bucket: `2026-11-27T00:0${minute}:00Z`,
  group,
  values: { n: value },
});
const rule = { mark: 'rule', y: 20, label: 'Limit' } as const;
const panel = (...layers: ChartPanel['layers']): ChartPanel => ({ type: 'chart', layers });

function plot(
  p: ChartPanel,
  points: Array<ReturnType<typeof n>>,
  query: DashboardQueryDoc = count,
  /** The step the server read the series at, when it widened the saved one. */
  step?: string
) {
  const sources = chartSources(p, { q: query }, range, []);
  if (!sources) {
    throw new Error('Unsupported chart');
  }
  return chartSpec(
    p,
    'Fixture',
    range,
    sources.layers,
    new Map([...sources.requests.keys()].map((key) => [key, { result: { points }, step }]))
  );
}

function ready(plot: ReturnType<typeof chartSpec>) {
  if (plot.state !== 'ready') {
    throw new Error(`Expected a plot, got ${plot.state}`);
  }
  return {
    legend: plot.legend,
    layers: plot.spec.layer as Array<{
      mark: { type: string; color?: string };
      data: { values: Array<{ x: number; x2: number; y: number; base: number; segment: number }> };
    }>,
  };
}

describe('Dashboard chart layers', () => {
  it('runs a mixed plot with the CSP interpreter on one time and value domain', async () => {
    const bar = { mark: 'bar', query: 'q', stack: true } as const;
    const line = { mark: 'line', query: 'q', role: 'baseline' } as const;
    const chart = plot(panel(bar, line, rule), [
      n(0, 'tag=a', 5),
      n(1, 'tag=a', 7),
      n(1, 'tag=b', 4),
      n(1, 'tag=c', -3),
    ]);
    if (chart.state !== 'ready') {
      throw new Error('Expected a plot');
    }
    const { spec } = compile(chart.spec as TopLevelSpec);
    expect(spec.scales?.map(({ name }) => name)).toEqual(['x', 'y']);
    const view = new View(parse(spec, undefined, { ast: true }), {
      expr: expressionInterpreter,
      renderer: 'none',
    });
    try {
      await view.runAsync();
      expect(view.scale('x').domain()).toEqual([
        Date.parse(range.from) + 0.001,
        Date.parse(range.to) + 0.001,
      ]);
      const [low, high] = view.scale('y').domain();
      expect(low).toBeLessThanOrEqual(-3);
      expect(high).toBeGreaterThanOrEqual(20);
    } finally {
      view.finalize();
    }
  });

  it('shares exact requests, composes native absolute shifts and refuses unsupported documents whole', () => {
    const today = { mark: 'area', query: 'q' } as const;
    const before = { mark: 'line', query: 'q', shift: '1w' } as const;
    const query = { ...count, queries: [{ ...count.queries[0], shift: '2h' }] };
    const choices = [{ name: 'service', field: 'service.name', value: 'cart' }];
    const sources = chartSources(panel(today, today, before, rule), { q: query }, range, choices);
    expect(sources?.layers.map((layer) => layer.index)).toEqual([0, 1, 2]);
    expect([...(sources?.requests.values() ?? [])]).toMatchObject([
      {
        document: { range: { start: range.from, end: range.to }, queries: [{ shift: '2h' }] },
        variables: choices,
      },
      {
        document: { range: { start: range.from, end: range.to }, queries: [{ shift: '612000s' }] },
        variables: choices,
      },
    ]);
    expect(
      chartSources(panel(today, { mark: 'event', query: 'markers' }), { q: query }, range, choices)
    ).toBeUndefined();
    expect(
      chartSources(
        panel(today, { ...rule, ...{ from: 'monitor.threshold' } }),
        { q: query },
        range,
        choices
      )
    ).toBeUndefined();
    expect(
      chartSources(panel(today, { ...before, shift: '366d' }), { q: query }, range, choices)
        ?.invalid
    ).toBe(true);
  });

  it('honors authored order, leaves gaps and draws the fixed rule at its saved number', () => {
    const line = { mark: 'line', query: 'q', role: 'baseline', label: 'Earlier' } as const;
    const result = ready(
      plot(panel({ mark: 'area', query: 'q' }, line, rule), [n(0, '', 6), n(1, '', 9), n(3, '', 7)])
    );
    expect(result.layers.map(({ mark }) => mark.type)).toEqual([
      'area',
      'point',
      'line',
      'point',
      'rule',
      'text',
    ]);
    expect(result.layers[0].data.values.map(({ segment }) => segment)).toEqual([1, 1, 2]);
    expect(result.layers[1].data.values).toHaveLength(1);
    expect(result.layers[4].data.values[0].y).toBe(20);
    expect(result.legend.map(({ title }) => title)).toEqual(['n', 'Earlier']);
    expect(plot(panel(line), []).state).toBe('empty');
  });

  it('draws the buckets a widened read returned: its step joins the line and sizes the bars, not the saved step', () => {
    // Saved at 1m, read at 5m: two buckets 5 minutes apart are neighbours, not a gap.
    const points = [n(0, '', 4), n(5, '', 6)];
    const line = panel({ mark: 'line', query: 'q' });
    const saved = ready(plot(line, points));
    expect(saved.layers.map(({ mark }) => mark.type)).toEqual(['line', 'point']);
    expect(saved.layers[0].data.values.map(({ segment }) => segment)).toEqual([1, 2]);
    const widened = ready(plot(line, points, count, '5m'));
    expect(widened.layers.map(({ mark }) => mark.type)).toEqual(['line']);
    expect(widened.layers[0].data.values.map(({ segment }) => segment)).toEqual([1, 1]);

    const bar = panel({ mark: 'bar', query: 'q' });
    const width = (step?: string) =>
      ready(plot(bar, points, count, step)).layers[0].data.values.map(({ x, x2 }) => x2 - x);
    // The first bucket starts a microsecond before the window, so its bar is clipped to it.
    expect(width()[0]).toBeCloseTo(60_000 - 0.001, 3);
    expect(width('5m')[0]).toBeCloseTo(300_000 - 0.001, 3);
  });

  it('uses exact escaped group pins and folds only additive overflow without mixing outputs or buckets', () => {
    const p = panel({ mark: 'line', query: 'q', role: 'series', roles: { 'x|a=b': 'error' } });
    p.max_series = 2;
    const points = [
      n(0, 'tag=z', 2),
      n(1, 'tag=z', 4),
      n(0, 'tag=c', 8),
      n(0, 'tag=b', 1),
      n(0, String.raw`tag=x\|a\=b`, 3),
    ];
    const result = ready(plot(p, points));
    expect(result.legend.map(({ title, color }) => [title, color])).toEqual([
      [String.raw`tag=x\|a\=b · n`, 'red'],
      ['tag=b · n', 'teal'],
      ['Other · n', 'gray'],
    ]);
    const other = result.layers.filter(({ mark }) => mark.type === 'line').pop();
    expect(other?.data.values.map(({ y }) => y)).toEqual([10, 4]);
    for (const aggregation of ['COUNT()', 'count ( )', ' SuM (duration) ']) {
      const equivalent = { ...count, queries: [{ ...count.queries[0], aggregation }] };
      expect(plot(p, points, equivalent)).toEqual(plot(p, points));
    }
    for (const query of [
      { ...count.queries[0], groupBy: [] },
      { ...count.queries[0], perEntity: { by: ['trace_id'], aggregation: 'count()' } },
    ]) {
      expect(plot(p, points, { ...count, queries: [query] }).state).toBe('overflow');
    }
    const nonadditive = {
      ...count,
      queries: [{ ...count.queries[0], aggregation: 'p95(duration)' }],
    };
    expect(plot(p, points, nonadditive).state).toBe('overflow');
    expect(
      plot(
        {
          ...p,
          layers: [
            {
              ...p.layers[0],
              roles: { b: 'ok', c: 'ok', z: 'ok' },
            } as ChartPanel['layers'][number],
          ],
        },
        points
      ).state
    ).toBe('overflow');
  });

  it('lays grouped bars side by side and accumulates positive and negative stacks independently', () => {
    const values = [
      n(1, 'status=error', 5),
      n(1, 'status=ok', 7),
      n(1, 'status=retry', -2),
      n(1, 'status=unset', -3),
    ];
    const bar = { mark: 'bar', query: 'q', roles: { error: 'error' } } as const;
    const grouped = ready(plot(panel(bar), values)).layers.map(({ data }) => data.values[0]);
    const stacked = ready(plot(panel({ ...bar, stack: true }), values));
    expect(grouped.map(({ x2, x }) => x2 - x)).toEqual([15_000, 15_000, 15_000, 15_000]);
    expect(grouped.map(({ x }) => x - grouped[0].x)).toEqual([0, 15_000, 30_000, 45_000]);
    expect(stacked.legend[0].color).toBe('red');
    expect(stacked.layers.map(({ data }) => [data.values[0].base, data.values[0].y])).toEqual([
      [0, 5],
      [5, 12],
      [0, -2],
      [-2, -5],
    ]);
  });
});
