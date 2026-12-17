import { describe, expect, it } from 'vitest';
import { durationSeconds } from '../../charts/telemetry-chart-time';
import { readConditionConfig } from '../../monitors/condition/conditionDocument';
import { TIME_PRESETS } from '../../redesign/timeWords';
import type { MetricAggregation } from '../../dashboards/dashboard-v1';
import {
  stepFor,
  type MetricSpace,
  type MetricTime,
  type MetricsModel,
} from '../../telemetry/explore-metrics';
import type { MetricSeries } from '../../telemetry/metric-series';
import { conditionRuleOf } from '../../monitors/form/conditionRule';
import { cadenceChoices, windowChoices } from '../../monitors/form/form-fields';
import {
  chartMonitor,
  MONITOR_CADENCES,
  MONITOR_MIN_WINDOW_SECONDS,
  RAW_WINDOW_CADENCES,
  usualLevel,
  windowCombine,
} from './chart-monitor';

/** The condition of a chart that makes a monitor; it fails the test when it makes none. */
function conditionOf(model: MetricsModel, drawn: MetricSeries[]) {
  const made = chartMonitor(model, drawn);
  if (!made?.ok) {
    throw new Error(`No monitor: ${made ? made.reason : 'nothing to check'}`);
  }
  return made.condition;
}

const duration = { metric: 'http.server.duration', space: 'p95' } as const;

function series(output: string, values: number[], group = ''): MetricSeries {
  return {
    key: JSON.stringify([output, group]),
    output,
    group,
    label: output,
    color: 'gray',
    dashed: false,
    unit: 'ms',
    points: values.map((value, index) => [index * 60_000, value]),
  };
}

/** A series with these [epoch ms, value] points. */
function drawnAt(output: string, points: Array<[number, number]>): MetricSeries {
  return { ...series(output, []), points };
}

const base: MetricsModel = {
  version: 'struct-condition/1',
  range: { last: '1h' },
  step: '1m',
  result: 'time_series',
  queries: [
    {
      name: 'A',
      metric: duration,
      filter: "service.name = 'api'",
      groupBy: ['http.route'],
      top: { limit: 5, by: 'avg', other: false },
    },
  ],
  formulas: [],
};

describe('a monitor from a chart', () => {
  it('takes the chart’s query without Top and fires above 1.5 times its usual level', () => {
    const drawn = [series('A', [100, 200], 'http.route=/a'), series('A', [300], 'http.route=/b')];
    expect(usualLevel(drawn, 'A')).toBe(200);
    expect(conditionOf(base, drawn)).toEqual({
      version: 'struct-condition/1',
      kind: 'monitor',
      queries: [
        {
          name: 'A',
          signal: 'metrics',
          metric: duration,
          filter: "service.name = 'api'",
          groupBy: ['http.route'],
        },
      ],
      window: '1m',
      cadence: '1m',
      detect: { kind: 'threshold', on: 'A', op: '>', value: 300 },
    });
  });

  it('watches the shown formula, drops a comparison no formula reads, and rounds the limit', () => {
    const model: MetricsModel = {
      ...base,
      queries: [
        { name: 'A', metric: duration },
        { name: 'B', metric: { metric: 'http.server.requests', time: 'rate', space: 'sum' } },
      ],
      compare: '1d',
      formulas: [{ name: 'F1', expression: 'A / B', unit: '1' }],
      output: ['F1', 'A_1d'],
    };
    const condition = conditionOf(model, [series('F1', [0.12345, 0.12345])]);
    expect(condition.queries.map((query) => query.name)).toEqual(['A', 'B']);
    expect(condition.formulas).toEqual([{ name: 'F1', expression: 'A / B', unit: '1' }]);
    expect(condition.detect).toEqual({ kind: 'threshold', on: 'F1', op: '>', value: 0.185 });
  });

  it('keeps the comparison when a formula reads a copy, and starts at 0 without points', () => {
    const model: MetricsModel = {
      ...base,
      queries: [{ name: 'A', metric: duration }],
      compare: '7d',
      formulas: [{ name: 'F1', expression: 'A - A_7d', unit: 'ms' }],
      output: ['F1'],
    };
    const condition = conditionOf(model, []);
    expect(condition.queries).toEqual([
      { name: 'A', signal: 'metrics', metric: duration },
      { name: 'A_7d', signal: 'metrics', metric: duration, shift: '7d' },
    ]);
    expect(condition.detect).toMatchObject({ on: 'F1', value: 0 });
  });

  it('keeps only the copies a formula reads, and never watches a copy none reads', () => {
    const requests = { metric: 'http.server.requests', time: 'rate', space: 'sum' } as const;
    const model: MetricsModel = {
      ...base,
      queries: [
        { name: 'A', metric: duration },
        { name: 'B', metric: requests },
      ],
      compare: '1d',
      formulas: [{ name: 'F1', expression: 'B - B_1d', unit: '1' }],
      output: ['A_1d', 'F1'],
    };
    const condition = conditionOf(model, [series('A_1d', [9]), series('F1', [2])]);
    expect(condition.queries).toEqual([
      { name: 'A', signal: 'metrics', metric: duration },
      { name: 'B', signal: 'metrics', metric: requests },
      { name: 'B_1d', signal: 'metrics', metric: requests, shift: '1d' },
    ]);
    expect(condition.detect).toMatchObject({ on: 'F1', value: 3 });
    // A copy a formula reads may be watched itself.
    const read = conditionOf({ ...model, output: ['B_1d', 'F1'] }, [series('B_1d', [4])]);
    expect(read.detect).toMatchObject({ on: 'B_1d', value: 6 });
  });

  it.each([
    ['15m', '1m', '1m'],
    ['1h', '1m', '1m'],
    ['4h', '5m', '5m'],
    ['1d', '15m', '5m'],
    ['7d', '3h', '15m'],
    ['30d', '12h', '1h'],
  ])(
    'turns the %s preset’s chart into a window of %s checked every %s, within the monitor’s limits',
    (last, window, cadence) => {
      expect(TIME_PRESETS.map((preset) => preset.range)).toContain(last);
      const range = { last };
      // A rate's sum reads over a raised window too, so every preset makes a monitor.
      const rates = [{ name: 'A', metric: { metric: 'jobs.done', time: 'rate', space: 'sum' } }];
      const condition = conditionOf(
        { ...base, queries: rates, range, step: stepFor(range) ?? '' } as MetricsModel,
        [series('A', [10])]
      );
      expect([condition.window, condition.cadence]).toEqual([window, cadence]);
      // The form reads it as it reads any condition, and its menus hold both values.
      const read = readConditionConfig({ condition, preset: null });
      expect(read.status).toBe('ok');
      const rule = conditionRuleOf(condition);
      const windowSeconds = rule.windowSeconds ?? 0;
      const cadenceSeconds = rule.cadenceSeconds ?? 0;
      expect(windowChoices(windowSeconds).map(({ value }) => value)).toContain(
        String(windowSeconds)
      );
      expect(cadenceChoices(cadenceSeconds).map(({ value }) => value)).toContain(
        String(cadenceSeconds)
      );
      // The server's limits: a window of 1m to 30d, a condition cadence, 12 cadences of raw points.
      expect(windowSeconds).toBeGreaterThanOrEqual(MONITOR_MIN_WINDOW_SECONDS);
      expect(windowSeconds).toBeLessThanOrEqual(30 * 86_400);
      expect(MONITOR_CADENCES).toContain(condition.cadence);
      expect(windowSeconds).toBeLessThanOrEqual(RAW_WINDOW_CADENCES * cadenceSeconds);
      expect(windowSeconds).toBe(durationSeconds(window));
    }
  );

  it('reads a 10 s chart’s total or rate over the 1-minute window, however often it was sent', () => {
    const short: MetricsModel = { ...base, range: { last: '15m' }, step: '10s' };
    const counting = (time: string) =>
      ({
        ...short,
        queries: [{ name: 'A', metric: { metric: 'jobs.done', time, space: 'sum' } }],
      }) as MetricsModel;
    // A point in every 10 s bucket from 30 s past a minute, so the first and last minutes are
    // partial…
    const dense = (value: number) =>
      drawnAt(
        'A',
        Array.from({ length: 90 }, (_, at): [number, number] => [30_000 + at * 10_000, value])
      );
    // …or a counter exported once a minute, which lands in one bucket of six (StructQL divides a
    // bucket's increase by the bucket's length, so its rate draws six times higher).
    const sparse = (value: number) =>
      drawnAt(
        'A',
        Array.from({ length: 15 }, (_, at): [number, number] => [20_000 + at * 60_000, value])
      );
    // 60 jobs a minute: 10 in each bucket, or 60 in one.
    expect(conditionOf(counting('increase'), [dense(10)]).detect).toMatchObject({ value: 90 });
    expect(conditionOf(counting('increase'), [sparse(60)]).detect).toMatchObject({ value: 90 });
    // One a second: drawn as 1/s in each bucket, or as 6/s in one.
    expect(conditionOf(counting('rate'), [dense(1)]).detect).toMatchObject({ value: 1.5 });
    expect(conditionOf(counting('rate'), [sparse(6)]).detect).toMatchObject({ value: 1.5 });
    // A formula's value over a minute isn't made of its 10 s values: it says so.
    const formulas: MetricsModel['formulas'] = [{ name: 'F1', expression: 'A * 2', unit: 'ms' }];
    for (const time of ['increase', 'rate', 'avg']) {
      expect(
        chartMonitor({ ...counting(time), formulas, output: ['F1'] }, [drawnAt('F1', [[0, 10]])])
      ).toEqual({
        ok: false,
        reason:
          'A monitor checks at least 1 minute at a time, and a formula’s value over a minute can’t be worked out from this chart’s 10 s points. Choose a range of 1 hour or longer.',
      });
    }
  });

  it('refuses the max of two counters that take turns, whose minute StructQL reads per counter first', () => {
    // Two counters each add 10 every 20 s, in turn: every 10 s bucket's largest increase is 10,
    // while each counter grows by 30 a minute, so a minute's max is 30, not the buckets' 60.
    const turns = drawnAt(
      'A',
      Array.from({ length: 36 }, (_, at): [number, number] => [at * 10_000, 10])
    );
    const counters = (space: MetricSpace): MetricsModel => ({
      ...base,
      range: { last: '15m' },
      step: '10s',
      queries: [{ name: 'A', metric: { metric: 'jobs.done', time: 'increase', space } }],
    });
    expect(chartMonitor(counters('max'), [turns])).toEqual({
      ok: false,
      reason:
        'A monitor checks at least 1 minute at a time, and a minute’s increase max can’t be worked out from this chart’s 10 s points: StructQL reads each series over the minute before it combines them. Choose a range of 1 hour or longer.',
    });
    // Their sum is 20 a bucket, read as 60 a minute: 1.5 times is 90.
    const summed = drawnAt(
      'A',
      Array.from({ length: 36 }, (_, at): [number, number] => [at * 10_000, 20])
    );
    expect(conditionOf(counters('sum'), [summed]).detect).toMatchObject({ value: 180 });
  });

  describe('each time and space pair over a raised window', () => {
    const TIMES: Array<MetricTime | undefined> = [
      'latest',
      'avg',
      'min',
      'max',
      'sum',
      'count',
      'increase',
      'rate',
      undefined,
    ];
    const SPACES: MetricSpace[] = ['sum', 'avg', 'min', 'max', 'p50', 'p75', 'p90', 'p95', 'p99'];
    const READ = new Set([
      'sum sum',
      'count sum',
      'increase sum',
      'rate sum',
      'max max',
      'min min',
    ]);

    /**
     * Raw points of three series over six minutes, each [seconds, value]; a counter's value is
     * its increase since its last point. One every 20 s, one once a minute at 35 s past it, and
     * one every 10 s in the third to fifth minutes only.
     */
    const raw: Array<Array<[number, number]>> = [
      Array.from({ length: 18 }, (_, at): [number, number] => [at * 20, (at % 3) + 1]),
      Array.from({ length: 6 }, (_, at): [number, number] => [at * 60 + 35, 4 + at]),
      Array.from({ length: 18 }, (_, at): [number, number] => [120 + at * 10, at % 2 ? 2 : 5]),
    ];
    const timeOf = (time: MetricTime | undefined, values: number[], seconds: number) => {
      switch (time) {
        case 'latest':
          return values[values.length - 1];
        case 'avg':
          return values.reduce((sum, value) => sum + value, 0) / values.length;
        case 'min':
          return values.reduce((min, value) => Math.min(min, value), Infinity);
        case 'max':
          return values.reduce((max, value) => Math.max(max, value), -Infinity);
        case 'count':
          return values.length;
        case 'rate':
          return values.reduce((sum, value) => sum + value, 0) / seconds;
        case 'sum':
        case 'increase':
        case undefined:
          return values.reduce((sum, value) => sum + value, 0);
      }
    };
    const spaceOf = (space: MetricSpace, values: number[]) => {
      if (space === 'sum') {
        return values.reduce((sum, value) => sum + value, 0);
      }
      if (space === 'min') {
        return values.reduce((min, value) => Math.min(min, value), Infinity);
      }
      if (space === 'max') {
        return values.reduce((max, value) => Math.max(max, value), -Infinity);
      }
      return values.reduce((sum, value) => sum + value, 0) / values.length;
    };
    /** What StructQL gives per bucket of `seconds`: each series over it first, then across them. */
    const buckets = (metric: MetricAggregation, seconds: number) => {
      const out = new Map<number, number>();
      const starts = [...new Set(raw.flat().map(([at]) => Math.floor(at / seconds) * seconds))];
      for (const start of starts.sort((a, b) => a - b)) {
        const perSeries = raw
          .map((points) =>
            points.filter(([at]) => at >= start && at < start + seconds).map(([, value]) => value)
          )
          .filter((values) => values.length)
          .map((values) => timeOf(metric.time, values, seconds));
        out.set(start, spaceOf(metric.space, perSeries));
      }
      return out;
    };

    for (const time of TIMES) {
      for (const space of SPACES) {
        const pair = [time, space].filter(Boolean).join(' ');
        const metric = { metric: 'm', ...(time ? { time } : {}), space } as MetricAggregation;
        const model: MetricsModel = {
          ...base,
          range: { last: '15m' },
          step: '10s',
          queries: [{ name: 'A', metric }],
        };
        const drawn = [
          drawnAt(
            'A',
            [...buckets(metric, 10)].map(([at, value]): [number, number] => [at * 1000, value])
          ),
        ];
        if (READ.has(`${time} ${space}`)) {
          it(`reads ${pair} as the monitor’s own minute does`, () => {
            // The monitor's value each minute, its first and last minutes left out as partial.
            const minutes = [...buckets(metric, 60).values()].slice(1, -1);
            const mean = minutes.reduce((sum, value) => sum + value, 0) / minutes.length;
            expect(windowCombine(metric, 10, 60)).not.toBeNull();
            expect(conditionOf(model, drawn).detect).toMatchObject({
              value: Number((mean * 1.5).toPrecision(3)),
            });
          });
        } else {
          it(`says why ${pair} can’t be read over a minute`, () => {
            expect(chartMonitor(model, drawn)).toEqual({
              ok: false,
              reason: `A monitor checks at least 1 minute at a time, and a minute’s ${pair} can’t be worked out from this chart’s 10 s points: StructQL reads each series over the minute before it combines them. Choose a range of 1 hour or longer.`,
            });
          });
        }
        it(`takes ${pair} at a 1-minute step as drawn: the chart’s points are the monitor’s`, () => {
          const minute = [...buckets(metric, 60)].map(([at, value]): [number, number] => [
            at * 1000,
            value,
          ]);
          const mean = minute.reduce((sum, [, value]) => sum + value, 0) / minute.length;
          expect(
            conditionOf({ ...model, range: { last: '1h' }, step: '1m' }, [drawnAt('A', minute)])
              .detect
          ).toMatchObject({
            value: Number((mean * 1.5).toPrecision(3)),
          });
        });
      }
    }
  });

  it('reads a result past the chart’s limits without spreading its points into a call', () => {
    // 4 hours at 10 s, 1,000 groups, a point a minute each: 240,000 windows.
    const groups = Array.from({ length: 1000 }, () =>
      drawnAt(
        'A',
        Array.from({ length: 240 }, (_, at): [number, number] => [at * 60_000 + 5_000, 6])
      )
    ).map((entry, index) => ({ ...entry, key: String(index), group: `host=${index}` }));
    const large: MetricsModel = {
      ...base,
      range: { last: '4h' },
      step: '10s',
      queries: [{ name: 'A', metric: { metric: 'jobs.done', time: 'rate', space: 'sum' } }],
    };
    // 6/s in one bucket of six is 1/s over the minute.
    expect(conditionOf(large, groups).detect).toMatchObject({ value: 1.5 });
  });

  it('says why a step longer than 3 days can’t be a monitor’s window', () => {
    expect(chartMonitor({ ...base, range: { last: '400d' }, step: '7d' }, [])).toEqual({
      ok: false,
      reason:
        'A monitor reads at most 3 days of raw metric points at a time, and this chart’s step is 7 days. Choose a shorter range.',
    });
  });

  it('makes no monitor from a distribution or a query without a metric', () => {
    expect(chartMonitor({ ...base, result: 'distribution' }, [])).toBeNull();
    expect(chartMonitor({ ...base, queries: [{ name: 'A' }] }, [])).toBeNull();
  });
});
