import { describe, expect, it } from 'vitest';
import type { SeriesPoint } from '../charts/telemetry-chart';
import type { MetricAggregation } from '../dashboards/dashboard-v1';
import { readExploreLink, writeExploreLink, type ExploreDocument } from './explore-document';
import {
  addFormula,
  addLabelFilter,
  addQuery,
  breakdownDocument,
  breakdownLabels,
  breakdownQuery,
  breakdownsNote,
  readWindowLabels,
  canAddQuery,
  catalogAnswer,
  compareNames,
  defaultTop,
  compareDependents,
  formulaRefs,
  defaultAggregation,
  metricsProblem,
  metricsReady,
  removeQuery,
  updateFormula,
  updateQuery,
  lastSeenText,
  metricSpaces,
  metricTimes,
  pickMetric,
  readCatalogListing,
  readMetricDetail,
  readMetrics,
  setAggregation,
  setCompare,
  setGroupBy,
  setRange,
  setResult,
  shownOutputsUseComparison,
  starterMetrics,
  toggleOutput,
  removeFormula,
  unacceptedAggregation,
  writeMetrics,
  type MetricsModel,
} from './explore-metrics';
import {
  formatValue,
  groupLabel,
  metricOutputs,
  metricChartSpec,
  metricSeries,
  seriesStats,
  type MetricSeries,
} from './metric-series';

/** Top at its defaults on one query, as the Metrics tab's Top menu starts it. */
function withTop(model: MetricsModel, name: string): MetricsModel {
  return updateQuery(model, name, (query) => ({ ...query, top: defaultTop(query.metric) }));
}

function opened(document: ExploreDocument): MetricsModel {
  const model = readMetrics(document);
  if (!model) {
    throw new Error('the document must open in the Metrics tab');
  }
  return model;
}

it('follows comparison copies through shown formulas without unlocking hidden dependents', () => {
  const model = {
    ...opened(starterMetrics()),
    compare: '1d',
    formulas: [
      { name: 'F1', expression: 'A_1d * 2', unit: '1' },
      { name: 'F2', expression: 'A * 2', unit: '1' },
      { name: 'F3', expression: 'F1 + F2', unit: '1' },
    ],
  } satisfies MetricsModel;
  expect(shownOutputsUseComparison({ ...model, output: ['F2'] })).toBe(false);
  expect(shownOutputsUseComparison({ ...model, output: ['F3'] })).toBe(true);
  expect(shownOutputsUseComparison({ ...model, output: ['A_1d'] })).toBe(true);
  expect(compareDependents(model)).toEqual(['F1']);
});

function starter(): MetricsModel {
  return opened(starterMetrics());
}

describe('metrics documents', () => {
  it('starts a time series over the last hour with no metric and a step of at most 120 buckets', () => {
    expect(starterMetrics()).toEqual({
      version: 'struct-condition/1',
      kind: 'query',
      range: { last: '1h' },
      result: 'time_series',
      step: '1m',
      queries: [{ name: 'A', signal: 'metrics' }],
    });
    expect(setRange(starter(), { last: '7d' }).step).toBe('3h');
    expect(
      setRange(starter(), { start: '2026-11-28T00:00:00Z', end: '2026-11-28T02:00:00Z' }).step
    ).toBe('5m');
  });

  it('gives each metric type its fitting aggregation and offers only the values StructQL accepts', () => {
    expect(defaultAggregation('c', 'counter')).toEqual({ metric: 'c', time: 'rate', space: 'sum' });
    expect(defaultAggregation('u', 'updown_counter')).toEqual({
      metric: 'u',
      time: 'rate',
      space: 'sum',
    });
    expect(defaultAggregation('g', 'gauge')).toEqual({ metric: 'g', time: 'avg', space: 'avg' });
    expect(defaultAggregation('h', 'histogram')).toEqual({ metric: 'h', space: 'p95' });
    expect(metricTimes('counter')).toEqual(['latest', 'increase', 'rate']);
    expect(metricTimes('gauge')).toEqual(['latest', 'avg', 'min', 'max', 'sum', 'count']);
    expect(metricTimes('histogram')).toEqual([]);
    expect(metricSpaces('histogram')).not.toContain('sum');
    expect(metricSpaces('gauge')).toContain('sum');
  });

  it('adds top 10 by avg with groups, Other only for a sum, and drops it with several outputs', () => {
    let model = pickMetric(starter(), 'A', 'http.requests', 'counter');
    model = setGroupBy(model, 'A', ['http.route']);
    expect(model.queries[0].top).toEqual({ limit: 10, by: 'avg', other: true });
    model = setAggregation(model, 'A', { metric: 'http.requests', time: 'rate', space: 'avg' });
    expect(model.queries[0].top).toEqual({ limit: 10, by: 'avg', other: false });
    const gauge = setGroupBy(pickMetric(starter(), 'A', 'cpu', 'gauge'), 'A', ['host']);
    expect(gauge.queries[0].top?.other).toBe(false);
    const compared = setCompare(model, '1d');
    expect(compared.queries[0].top).toBeUndefined();
    expect(writeMetrics(compared).queries).toEqual([
      expect.objectContaining({ name: 'A', groupBy: ['http.route'] }),
      expect.objectContaining({ name: 'A_1d', shift: '1d', groupBy: ['http.route'] }),
    ]);
    expect(writeMetrics(compared).output).toEqual(['A', 'A_1d']);
  });

  it('writes several queries and formulas with a shared group by and listed outputs', () => {
    let model = pickMetric(starter(), 'A', 'errors', 'counter');
    model = setGroupBy(model, 'A', ['service.name']);
    model = pickMetric(addQuery(model), 'B', 'requests', 'counter');
    model = addFormula(model);
    expect(model.queries.map(({ groupBy }) => groupBy)).toEqual([
      ['service.name'],
      ['service.name'],
    ]);
    model = setGroupBy(model, 'B', ['service.name', 'http.route']);
    expect(model.queries.map(({ groupBy }) => groupBy)).toEqual([
      ['service.name', 'http.route'],
      ['service.name', 'http.route'],
    ]);
    model = toggleOutput(toggleOutput(model, 'A', false), 'B', false);
    const document = writeMetrics(model);
    expect(document.output).toEqual(['F1']);
    expect(document.formulas).toEqual([{ name: 'F1', expression: '', unit: '1' }]);
    expect(readMetrics(document)).toEqual(model);
  });

  it('reads back only what it can write: other documents stay in StructQL', () => {
    const model = setCompare(pickMetric(starter(), 'A', 'requests', 'counter'), '7d');
    const document = writeMetrics(model);
    expect((document.queries as unknown[])[1]).toEqual(
      expect.objectContaining({ name: 'A_7d', shift: '7d' })
    );
    expect(readMetrics(document)).toEqual(model);
    expect(readMetrics(JSON.parse(JSON.stringify(document)))).toEqual(model);
    const params = writeExploreLink(document);
    expect(JSON.parse(readExploreLink(params).text)).toEqual(document);
    expect(readMetrics({ ...document, output: 'A' })).toBeNull();
    expect(
      readMetrics({
        ...document,
        queries: [
          (document.queries as unknown[])[0],
          { name: 'A_7d', signal: 'metrics', shift: '1w' },
        ],
      })
    ).toBeNull();
    expect(readMetrics({ ...document, queries: [{ name: 'A', signal: 'logs' }] })).toBeNull();
    expect(readMetrics({ ...document, having: 'A > 1' })).toBeNull();
  });

  it('makes a histogram distribution without groups, top or comparison', () => {
    let model = setGroupBy(pickMetric(starter(), 'A', 'latency', 'histogram'), 'A', ['route']);
    model = setResult(setCompare(model, '1d'), 'distribution');
    expect(writeMetrics(model)).toEqual({
      version: 'struct-condition/1',
      kind: 'query',
      range: { last: '1h' },
      result: 'distribution',
      step: '1m',
      queries: [{ name: 'A', signal: 'metrics', metric: { metric: 'latency', space: 'p95' } }],
    });
    expect(readMetrics(writeMetrics(model))).toEqual(model);
  });
});

describe('metric catalog', () => {
  it('reads the listing defensively and says "about" for an hourly last_seen', () => {
    const listing = readCatalogListing({
      metrics: [
        {
          name: 'http.server.duration',
          type: 'histogram',
          unit: 'ms',
          description: 'Server latency',
          labels: ['http.route'],
          last_seen: '2026-11-30T09:00:00Z',
          last_seen_precision: 'hour',
        },
        { name: 'queue.depth', type: 'gauge', last_seen: '2026-11-30T09:58:00Z' },
        { type: 'gauge' },
        'junk',
      ],
      total: 9,
    });
    expect(listing.metrics.map(({ name }) => name)).toEqual([
      'http.server.duration',
      'queue.depth',
    ]);
    expect(listing.total).toBe(9);
    const now = Date.parse('2026-11-30T10:00:00Z');
    expect(lastSeenText(listing.metrics[0], now)).toBe('Last seen about 60 min ago');
    expect(lastSeenText(listing.metrics[1], now)).toBe('Last seen 2 min ago');
    expect(readCatalogListing(null)).toEqual({ metrics: [], total: 0 });
  });

  it('reads a detail with label values and the series count', () => {
    expect(
      readMetricDetail({
        metric: { name: 'h', type: 'histogram', unit: 's', labels: [] },
        series: 12,
        labels: [{ name: 'http.route', distinct_values: 2, values: ['/a', '/b'] }, { bad: 1 }],
        buckets: 'exponential',
      })
    ).toMatchObject({
      series: 12,
      labels: [{ name: 'http.route', values: ['/a', '/b'] }],
      exponential: true,
    });
  });
});

describe('metric series', () => {
  const outputs = [
    { name: 'A', label: 'A · requests', unit: '{request}/s' },
    { name: 'A_1d', label: 'A · requests', unit: '{request}/s', source: 'A', shift: '1d' },
  ];
  const points: SeriesPoint[] = [
    { bucket: '2026-11-30T09:00:00Z', group: 'route=/a', values: { A: 2, A_1d: 1 } },
    { bucket: '2026-11-30T09:01:00Z', group: 'route=/a', values: { A: 4, A_1d: null } },
    { bucket: '2026-11-30T09:00:00Z', group: 'other', values: { A: 9 } },
  ];

  it('labels the other series, dashes a comparison in its query’s color and computes stats', () => {
    const series = metricSeries(points, outputs, 7);
    expect(series.map(({ label }) => label)).toEqual([
      'A · requests · route=/a',
      'A · requests · Other (7 series)',
      'A · requests · route=/a · 1d earlier',
    ]);
    expect(series[2].color).toBe(series[0].color);
    expect(series[2].dashed).toBe(true);
    expect(series[1].color).toBe('gray');
    expect(seriesStats(series[0])).toEqual({
      min: 2,
      max: 4,
      avg: 3,
      last: 4,
      lastAt: Date.parse('2026-11-30T09:01:00Z'),
    });
  });

  it('formats values from the metric unit', () => {
    expect(formatValue(1536, 'By')).toBe('1.5 KiB');
    expect(formatValue(3 * 1024 ** 3, 'By')).toBe('3 GiB');
    expect(formatValue(0.25, 's')).toBe('250 ms');
    expect(formatValue(1500, 'ms')).toBe('1.5 s');
    expect(formatValue(12, '{request}/s')).toBe('12 request/s');
    expect(formatValue(12, '{count}/s')).toBe('12/s');
    expect(formatValue(99.5, '%')).toBe('99.5%');
    expect(formatValue(1234567, '1')).toBe('1,234,567');
  });

  it('draws every series with a crosshair that lists each value at the hovered bucket', () => {
    const series = metricSeries(points, outputs, 7);
    const { spec, legend } = metricChartSpec({
      series,
      view: 'line',
      range: { last: '1h' },
      step: '1m',
      evalTime: '2026-11-30T10:00:00Z',
      title: 'Metric time series',
    });
    const crosshair = spec.layer[spec.layer.length - 1] as {
      data: { values: Array<Record<string, unknown>> };
      encoding: { tooltip: Array<{ title: string }> };
    };
    expect(crosshair.encoding.tooltip.map(({ title }) => title)).toEqual([
      'Bucket (UTC)',
      ...series.map(({ label }) => label),
    ]);
    expect(crosshair.data.values[0]).toMatchObject({
      s0: '2 request/s',
      s1: '9 request/s',
      s2: '1 request/s',
    });
    expect(legend.map(({ title }) => title)).toEqual([
      'A · requests · route=/a · 4 request/s',
      'A · requests · Other (7 series) · 9 request/s',
      'A · requests · route=/a · 1d earlier · 1 request/s',
    ]);
    expect(legend[2].dash).toBeDefined();
  });
});

describe('breakdowns', () => {
  const counter = pickMetric(starter(), 'A', 'http.server.requests', 'counter');
  const window = {
    start: '2026-11-30T10:00:00.000001Z',
    end: '2026-11-30T11:00:00.000001Z',
    span: 3_600_000_000n,
  };

  it('breaks down one ungrouped time series query, and says why several outputs get none', () => {
    expect(breakdownQuery(counter)?.name).toBe('A');
    expect(breakdownsNote(counter)).toBeNull();
    expect(breakdownQuery(starter())).toBeNull();
    expect(breakdownQuery(setGroupBy(counter, 'A', ['http.route']))).toBeNull();
    expect(breakdownsNote(setGroupBy(counter, 'A', ['http.route']))).toBeNull();
    expect(breakdownQuery(setResult(counter, 'distribution'))).toBeNull();
    expect(breakdownsNote(setResult(counter, 'distribution'))).toBeNull();
    for (const several of [addQuery(counter), addFormula(counter), setCompare(counter, '1d')]) {
      expect(breakdownQuery(several)).toBeNull();
      expect(breakdownsNote(several)).toBe(
        'Breakdowns show for a single query without formulas or a comparison.'
      );
    }
  });

  it('orders window labels with two or more values, own before resource keys, fewest values first', () => {
    expect(
      breakdownLabels([
        { name: 'resource.host.name', distinct: 2 },
        { name: 'resource.pod', distinct: null },
        { name: 'http.route', distinct: 40 },
        { name: 'status', distinct: 2 },
        { name: 'method', distinct: 2 },
        { name: 'region', distinct: 1 },
        { name: 'priority', distinct: null },
        { name: 'service.name', distinct: 3 },
      ])
    ).toEqual([
      'method',
      'status',
      'service.name',
      'http.route',
      'priority',
      'resource.host.name',
      'resource.pod',
    ]);
  });

  it('reads one label over the run window and step with the top 5, and Other only for a sum', () => {
    const query = counter.queries[0];
    expect(breakdownDocument(counter, query, 'http.route', window)).toEqual({
      version: 'struct-condition/1',
      kind: 'query',
      range: { start: window.start, end: window.end },
      result: 'time_series',
      step: counter.step,
      queries: [
        {
          name: 'A',
          signal: 'metrics',
          metric: { metric: 'http.server.requests', time: 'rate', space: 'sum' },
          groupBy: ['http.route'],
          top: { limit: 5, by: 'avg', other: true },
        },
      ],
    });
    const gauge = pickMetric(updateFilter(starter(), "host = 'a'"), 'A', 'process.memory', 'gauge');
    const document = breakdownDocument(gauge, gauge.queries[0], 'state', window);
    expect(document.queries).toEqual([
      {
        name: 'A',
        signal: 'metrics',
        metric: { metric: 'process.memory', time: 'avg', space: 'avg' },
        filter: "host = 'a'",
        groupBy: ['state'],
        top: { limit: 5, by: 'avg', other: false },
      },
    ]);
  });

  it('reads the window labels response, its uncounted labels and whether it is partial', () => {
    expect(
      readWindowLabels({
        metric: 'http.server.requests',
        labels: [
          { name: 'http.route', distinctValues: 40 },
          { name: 'priority', distinctValues: null },
          { distinctValues: 2 },
        ],
        discoveryNotice: { partial: true, failedParts: [] },
      })
    ).toEqual({
      labels: [
        { name: 'http.route', distinct: 40 },
        { name: 'priority', distinct: null },
      ],
      partial: true,
    });
    expect(readWindowLabels({ error: "no metric named 'x'", labels: [] })).toEqual({
      labels: [],
      partial: false,
      error: "no metric named 'x'",
    });
  });
});

function updateFilter(model: MetricsModel, filter: string): MetricsModel {
  return { ...model, queries: [{ ...model.queries[0], filter }] };
}
describe('metrics documents StructQL accepts', () => {
  const counter = (model: MetricsModel, name: string) =>
    pickMetric(model, name, 'requests', 'counter');

  it('blocks Add query when linked formulas use every builder query name', () => {
    const model = opened({
      ...starterMetrics(),
      queries: [
        {
          name: 'Q',
          signal: 'metrics',
          metric: { metric: 'requests', time: 'rate', space: 'sum' },
        },
      ],
      formulas: ['A', 'B', 'C', 'D', 'E', 'F'].map((name) => ({
        name,
        expression: 'Q',
        unit: '1',
      })),
      output: ['Q'],
    });
    expect(canAddQuery(model)).toBe(false);
    expect(addQuery(model)).toBe(model);
    const room = removeFormula(model, 'C');
    expect(canAddQuery(room)).toBe(true);
    expect(addQuery(room).queries.map(({ name }) => name)).toEqual(['Q', 'C']);
  });

  it('counts compare copies against the six-query cap', () => {
    let model = counter(starter(), 'A');
    model = addQuery(addQuery(model));
    model = setCompare(model, '1d');
    expect(writeMetrics(model).queries).toHaveLength(6);
    expect(canAddQuery(model)).toBe(false);
    expect(addQuery(model)).toBe(model);
    const four = addQuery(addQuery(addQuery(counter(starter(), 'A'))));
    expect(setCompare(four, '1d')).toBe(four);
  });

  it('writes a weekly comparison as a 7d shift that reads back', () => {
    const model = setCompare(counter(starter(), 'A'), '7d');
    const document = writeMetrics(model);
    expect(document.queries).toEqual([
      expect.objectContaining({ name: 'A' }),
      expect.objectContaining({ name: 'A_7d', shift: '7d' }),
    ]);
    expect(readMetrics(document)).toEqual(model);
  });

  it('keeps compare names within 32 characters and unique across the document', () => {
    const long = 'Q'.repeat(31);
    const document = {
      version: 'struct-condition/1',
      kind: 'query',
      range: { last: '1h' },
      result: 'time_series',
      step: '1m',
      queries: [
        { name: long, signal: 'metrics' },
        { name: 'Q', signal: 'metrics' },
        { name: 'Q_1d', signal: 'metrics' },
      ],
      output: [long, 'Q', 'Q_1d'],
    };
    const compared = setCompare(opened(document), '1d');
    const names = (writeMetrics(compared).queries as Array<{ name: string }>).map(
      ({ name }) => name
    );
    expect(new Set(names).size).toBe(names.length);
    expect(names.every((name) => name.length <= 32)).toBe(true);
    expect(names.slice(3)).toEqual([`${'Q'.repeat(29)}_1d`, 'Q_1d2', 'Q_1d_1d']);
    expect(readMetrics(writeMetrics(compared))).toEqual(compared);
  });

  it('allocates names across queries and formulas', () => {
    const document = {
      version: 'struct-condition/1',
      kind: 'query',
      range: { last: '1h' },
      result: 'time_series',
      step: '1m',
      queries: [{ name: 'F1', signal: 'metrics' }],
      formulas: [{ name: 'A', expression: 'F1 * 2', unit: '1' }],
      output: ['A'],
    };
    const model = opened(document);
    const added = addFormula(addQuery(model));
    const names = [
      ...added.queries.map(({ name }) => name),
      ...added.formulas.map(({ name }) => name),
    ];
    expect(new Set(names).size).toBe(names.length);
  });

  it('gives every query the same groups, and flags shown results that group differently', () => {
    let model = setGroupBy(counter(starter(), 'A'), 'A', ['http.route']);
    model = counter(addQuery(model), 'B');
    expect(model.queries.map(({ groupBy }) => groupBy)).toEqual([['http.route'], ['http.route']]);
    model = setGroupBy(model, 'B', ['service.name']);
    expect(model.queries.map(({ groupBy }) => groupBy)).toEqual([
      ['service.name'],
      ['service.name'],
    ]);
    expect(metricsProblem(model)).toBeNull();
    let constant = addFormula(model);
    constant = updateFormula(constant, 'F1', { name: 'F1', expression: '42', unit: '1' });
    expect(metricsProblem(constant)).toMatch(/group differently/);
    expect(metricsReady(constant)).toBe(false);
  });

  it('upgrades a v0 draft only when an edit needs version 1', () => {
    const v0 = { ...writeMetrics(counter(starter(), 'A')), version: 'struct-condition/0' };
    const model = opened(v0);
    expect(writeMetrics(model)).toEqual(v0);
    expect(setGroupBy(model, 'A', ['http.route']).version).toBe('struct-condition/1');
    expect(counter(addQuery(model), 'B').version).toBe('struct-condition/1');
    expect(updateFormula(model, 'none', { name: 'none', expression: '', unit: '1' }).version).toBe(
      'struct-condition/0'
    );
  });

  it('picks a step that divides the comparison, or explains why it cannot run', () => {
    const wide = setRange(counter(starter(), 'A'), { last: '200d' });
    expect(wide.step).toBe('2d');
    expect(setCompare(wide, '7d').step).toBe('7d');
    const daily = setCompare(wide, '1d');
    expect(daily.step).toBe('2d');
    expect(metricsProblem(daily)).toMatch(/needs a step that divides 1d/);
    expect(metricsReady(daily)).toBe(false);
    expect(setRange(setCompare(counter(starter(), 'A'), '7d'), { last: '200d' }).step).toBe('7d');
  });

  it('switches Distribution back to a time series when a non-histogram is picked', () => {
    const histogram = setResult(pickMetric(starter(), 'A', 'latency', 'histogram'), 'distribution');
    expect(pickMetric(histogram, 'A', 'other.latency', 'histogram').result).toBe('distribution');
    expect(pickMetric(histogram, 'A', 'requests', 'counter').result).toBe('time_series');
  });

  it('wraps an existing filter before adding a clause', () => {
    expect(addLabelFilter("http.route = '/a' OR http.route = '/b'", 'service.name', 'api')).toBe(
      "(http.route = '/a' OR http.route = '/b') AND service.name = 'api'"
    );
  });

  it('names a label the filter language can name, qualifying keywords and refusing whitespace', () => {
    expect(addLabelFilter(undefined, 'not', 'enabled')).toBe("attributes.not = 'enabled'");
    expect(addLabelFilter(undefined, 'In', 'x')).toBe("attributes.In = 'x'");
    expect(addLabelFilter(undefined, 'feature flag', 'on')).toBeNull();
    expect(addLabelFilter(undefined, 'k8s.pod/name', "it's")).toBe("k8s.pod/name = 'it\\'s'");
    expect(addLabelFilter(undefined, 'http.route', '/a')).toBe("http.route = '/a'");
  });

  it('keeps queries a formula uses, and re-enables Top on the single output', () => {
    let model = counter(addQuery(counter(starter(), 'A')), 'B');
    model = updateFormula(addFormula(model), 'F1', { name: 'F1', expression: 'A / B', unit: '1' });
    expect(removeQuery(model, 'B')).toBe(model);
    let grouped = setGroupBy(counter(starter(), 'A'), 'A', ['http.route']);
    grouped = setCompare(grouped, '1d');
    expect(grouped.queries[0].top).toBeUndefined();
    grouped = setCompare(grouped, undefined);
    expect(grouped.queries[0].top).toBeUndefined();
    expect(withTop(grouped, 'A').queries[0].top).toEqual({ limit: 10, by: 'avg', other: true });
  });
});

describe('metric catalog answers', () => {
  it('fails a read the database refused instead of caching it as empty', () => {
    expect(() => catalogAnswer({ error: 'Code: 241. Memory limit exceeded' })).toThrow(
      'Memory limit exceeded'
    );
    expect(catalogAnswer({ metrics: [] })).toEqual({ metrics: [] });
  });

  it('keeps partial results with the parts that hit a limit', () => {
    const notice = {
      partial: true,
      failed_parts: [{ signal: 'metrics', part: 'series', reason: 'timeout' }],
    };
    const listing = readCatalogListing({
      metrics: [{ name: 'requests' }],
      total: 1,
      discovery_notice: {
        ...notice,
        failed_parts: [{ signal: 'metrics', part: 'rollup.coverage', reason: 'memory' }],
      },
    });
    expect(listing.metrics).toHaveLength(1);
    expect(listing.partial).toEqual(['rollup.coverage (memory)']);
    const detail = readMetricDetail({ series: 0, labels: [], discovery_notice: notice });
    expect(detail.series).toBeUndefined();
    expect(detail.partial).toEqual(['series (timeout)']);
  });
});

describe('metric charts', () => {
  const series = (key: string, unit: string, points: Array<[number, number]>): MetricSeries => ({
    key,
    output: key,
    group: '',
    label: key,
    color: 'blue' as MetricSeries['color'],
    dashed: false,
    unit,
    points,
  });
  const at = (minute: number) => Date.parse('2026-11-30T09:00:00Z') + minute * 60_000;
  const chart = (entries: MetricSeries[], view: 'line' | 'area' | 'bar') =>
    metricChartSpec({
      series: entries,
      view,
      range: { start: '2026-11-30T09:00:00Z', end: '2026-11-30T09:10:00Z' },
      step: '1m',
      title: 'Metric time series',
    });
  type Layer = { mark: { type: string }; data: { values: Array<Record<string, number>> } };

  it('handles more points than a function call takes arguments', () => {
    const many = Array.from({ length: 200_000 }, (_, index): [number, number] => [index, index]);
    expect(() => chart([series('A', '1', many)], 'line')).not.toThrow();
    expect(seriesStats(series('A', '1', many))?.max).toBe(199_999);
  });

  it('breaks lines at missing buckets and marks a lone value as a point', () => {
    const { spec } = chart(
      [
        series('A', '1', [
          [at(0), 1],
          [at(2), 3],
          [at(3), 4],
        ]),
      ],
      'line'
    );
    const [line, point] = spec.layer as Layer[];
    expect(line.data.values.map(({ segment }) => segment)).toEqual([1, 2, 2]);
    expect(point.mark.type).toBe('point');
    expect(point.data.values.map(({ x }) => x)).toEqual([at(0)]);
  });

  it('stacks positive and negative bars of one unit from zero', () => {
    const { spec } = chart(
      [
        series('A', '1', [[at(0), 5]]),
        series('B', '1', [[at(0), 7]]),
        series('C', '1', [[at(0), -2]]),
        series('D', '1', [[at(0), -3]]),
      ],
      'bar'
    );
    const bars = (spec.layer as Layer[]).filter(({ mark }) => mark.type === 'bar');
    expect(bars.map(({ data }) => [data.values[0].base, data.values[0].y])).toEqual([
      [0, 5],
      [5, 12],
      [0, -2],
      [-2, -5],
    ]);
  });

  it('distinguishes a comparison bar in the same color without changing its stack position', () => {
    const base = series('A', '1', [[at(0), 5]]);
    const prior = { ...series('A_1d', '1', [[at(0), 3]]), dashed: true };
    const { spec, legend } = chart([base, prior], 'bar');
    const [current, shifted] = spec.layer as Layer[];
    expect(current.mark).not.toHaveProperty('strokeDash');
    expect(shifted.mark).toMatchObject({
      stroke: base.color,
      fillOpacity: 0.35,
      strokeDash: legend[1].dash,
    });
    expect(shifted.data.values[0]).toMatchObject({ base: 5, y: 8 });
  });

  it('scales compatible units to one axis and keeps different units apart', () => {
    const same = chart(
      [series('A', 'ms', [[at(0), 1000]]), series('B', 's', [[at(0), 1]])],
      'line'
    );
    const [a, b] = (same.spec.layer as Layer[]).filter(({ mark }) => mark.type === 'line');
    expect(a.data.values[0].y).toBe(b.data.values[0].y);
    expect(same.mixedUnits).toBe(false);
    const mixed = chart(
      [series('A', 'By', [[at(0), 5]]), series('B', '{request}', [[at(0), 7]])],
      'bar'
    );
    expect(mixed.mixedUnits).toBe(true);
    const bars = (mixed.spec.layer as Layer[]).filter(({ mark }) => mark.type === 'bar');
    expect(bars.map(({ data }) => data.values[0].base)).toEqual([0, 0]);
    expect(bars[0].data.values[0].x2).toBe(bars[1].data.values[0].x);
  });

  it('unescapes group keys for labels', () => {
    expect(groupLabel('http.route=/a\\|b|service.name=api')).toBe(
      'http.route=/a|b, service.name=api'
    );
  });
});

describe('review follow-ups', () => {
  const counter = (model: MetricsModel, name: string) =>
    pickMetric(model, name, 'requests', 'counter');

  it('reads formula operands as the server does: copies count, function names do not', () => {
    const model = setCompare(setGroupBy(counter(starter(), 'A'), 'A', ['http.route']), '1d');
    expect(formulaRefs(model, 'A_1d * 2')).toEqual(['A_1d']);
    const named = opened({
      version: 'struct-condition/1',
      kind: 'query',
      range: { last: '1h' },
      result: 'time_series',
      step: '1m',
      queries: [
        { name: 'max', signal: 'metrics' },
        { name: 'A', signal: 'metrics' },
      ],
      output: ['A'],
    });
    expect(formulaRefs(named, 'max(A, 0) + 1e3')).toEqual(['A']);
  });

  it('keeps a comparison and its query while a formula uses the copy', () => {
    let model = setCompare(counter(addQuery(counter(starter(), 'A')), 'B'), '1d');
    model = updateFormula(addFormula(model), 'F1', {
      name: 'F1',
      expression: 'A_1d * 2',
      unit: '1',
    });
    expect(removeQuery(model, 'A')).toBe(model);
    expect(setCompare(model, undefined)).toBe(model);
    expect(setCompare(model, '7d')).toBe(model);
  });

  it('keeps Top on the returned query and off its hidden comparison copy', () => {
    const metric = { metric: 'requests', time: 'rate', space: 'sum' };
    const linked = opened({
      version: 'struct-condition/1',
      kind: 'query',
      range: { last: '1h' },
      result: 'time_series',
      step: '1m',
      queries: [
        { name: 'A', signal: 'metrics', metric, groupBy: ['http.route'] },
        { name: 'A_1d', signal: 'metrics', metric, groupBy: ['http.route'], shift: '1d' },
      ],
      output: ['A'],
    });
    const topped = withTop(linked, 'A');
    const document = writeMetrics(topped);
    const queries = document.queries as Array<Record<string, unknown>>;
    expect(queries[0].top).toEqual({ limit: 10, by: 'avg', other: true });
    expect(queries[1]).not.toHaveProperty('top');
    expect(readMetrics(document)).toEqual(topped);
  });

  it('keeps formula operands and shown outputs on a compare copy that a removal renames', () => {
    const metric = { metric: 'requests', time: 'rate', space: 'sum' };
    const query = (name: string, shift?: string) => ({
      name,
      signal: 'metrics',
      metric,
      ...(shift ? { shift } : {}),
    });
    const base = { version: 'struct-condition/1', kind: 'query', range: { last: '1h' } };
    const linked = opened({
      ...base,
      result: 'time_series',
      step: '1m',
      queries: [query('Q'), query('Q_1d'), query('Q_1d2', '1d'), query('Q_1d_1d', '1d')],
      formulas: [{ name: 'F1', expression: 'Q_1d2 * 2', unit: '1' }],
      output: ['Q', 'Q_1d2', 'F1'],
    });
    const removed = writeMetrics(removeQuery(linked, 'Q_1d'));
    expect((removed.queries as Array<{ name: string }>).map(({ name }) => name)).toEqual([
      'Q',
      'Q_1d',
    ]);
    expect(removed.formulas).toEqual([{ name: 'F1', expression: 'Q_1d * 2', unit: '1' }]);
    expect(removed.output).toEqual(['Q', 'Q_1d', 'F1']);

    const occupied = opened({
      ...base,
      result: 'time_series',
      step: '1m',
      queries: [query('Q'), query('Q_1d2', '1d')],
      formulas: [
        { name: 'Q_1d', expression: 'Q + 1', unit: '1' },
        { name: 'F1', expression: 'Q_1d2 * 2', unit: '1' },
      ],
      output: ['Q_1d2', 'F1'],
    });
    const freed = removeFormula(occupied, 'Q_1d');
    expect(writeMetrics(freed).formulas).toEqual([
      { name: 'F1', expression: 'Q_1d * 2', unit: '1' },
    ]);
    expect(freed.output).toEqual(['Q_1d', 'F1']);
    expect(metricsProblem(freed)).toBeNull();
  });

  it('flags only the aggregations the server refuses for a type', () => {
    const metric = (time: string | undefined, space: string) =>
      ({ metric: 'x', ...(time ? { time } : {}), space }) as MetricAggregation;
    expect(unacceptedAggregation('histogram', metric('increase', 'p95'), 'time_series')).toEqual(
      []
    );
    expect(unacceptedAggregation('histogram', metric('avg', 'sum'), 'time_series')).toEqual([
      'time avg',
      'space sum',
    ]);
    expect(unacceptedAggregation('histogram', metric('rate', 'sum'), 'distribution')).toEqual([]);
    expect(unacceptedAggregation('gauge', metric(undefined, 'p95'), 'time_series')).toEqual([
      'a missing time',
    ]);
    expect(unacceptedAggregation('gauge', metric('rate', 'avg'), 'time_series')).toEqual([
      'time rate',
    ]);
    expect(unacceptedAggregation('counter', metric('avg', 'sum'), 'time_series')).toEqual([
      'time avg',
    ]);
    expect(
      unacceptedAggregation('updown_counter', metric('increase', 'sum'), 'time_series')
    ).toEqual([]);
  });

  it('keeps a shown comparison copy shown when the shift changes or the comparison goes', () => {
    const metric = { metric: 'requests', time: 'rate', space: 'sum' };
    const linked = opened({
      version: 'struct-condition/1',
      kind: 'query',
      range: { last: '1h' },
      result: 'time_series',
      step: '1m',
      queries: [
        { name: 'A', signal: 'metrics', metric, groupBy: ['http.route'] },
        { name: 'B', signal: 'metrics', metric, groupBy: ['service.name'] },
        { name: 'A_1d', signal: 'metrics', metric, groupBy: ['http.route'], shift: '1d' },
        { name: 'B_1d', signal: 'metrics', metric, groupBy: ['service.name'], shift: '1d' },
      ],
      output: ['A_1d'],
    });
    expect(metricsReady(linked)).toBe(true);
    const weekly = setCompare(linked, '7d');
    expect(weekly.output).toEqual(['A_7d']);
    expect(metricsReady(weekly)).toBe(true);
    const none = setCompare(linked, undefined);
    expect(none.output).toEqual(['A']);
    expect(metricsReady(none)).toBe(true);
  });

  it('never reads inherited properties as compare copies', () => {
    const names = compareNames({ queries: [{ name: 'toString' }], formulas: [] });
    expect('toString' in names).toBe(false);
  });

  it('gives a distribution the metric unit, whatever time it carries', () => {
    const model = setResult(pickMetric(starter(), 'A', 'latency', 'histogram'), 'distribution');
    const withTime = updateQuery(model, 'A', (query) => ({
      ...query,
      metric: { metric: 'latency', space: 'p95', time: 'rate' },
    }));
    const catalog = {
      latency: { name: 'latency', unit: 'ms', description: '', labels: [], lastSeenHour: false },
    };
    expect(metricOutputs(withTime, catalog)[0].unit).toBe('ms');
  });
});

describe('metric chart follow-ups', () => {
  const at = (minute: number) => Date.parse('2026-11-30T09:00:00Z') + minute * 60_000;
  const series = (key: string, points: Array<[number, number]>): MetricSeries => ({
    key,
    output: key,
    group: '',
    label: key,
    color: 'blue' as MetricSeries['color'],
    dashed: false,
    unit: '1',
    points,
  });
  type Layer = { mark: { type: string }; data: { values: Array<Record<string, number | string>> } };

  it('keeps the crosshair sparse: a bucket lists only the series it has', () => {
    const { spec } = metricChartSpec({
      series: [series('A', [[at(0), 1]]), series('B', [[at(1), 2]])],
      view: 'line',
      range: { start: '2026-11-30T09:00:00Z', end: '2026-11-30T09:10:00Z' },
      step: '1m',
      title: 'Metric time series',
    });
    const layers = spec.layer as Layer[];
    const crosshair = layers[layers.length - 1];
    expect(crosshair.data.values.map((row) => Object.keys(row).sort())).toEqual([
      ['s0', 't', 'x'],
      ['s1', 't', 'x'],
    ]);
  });

  it('draws a faint series’ lone bucket as a faint point, as its line is', () => {
    const lone = { ...series('A', [[at(2), 5]]), faint: true };
    for (const view of ['line', 'area'] as const) {
      const { spec } = metricChartSpec({
        series: [lone],
        view,
        range: { start: '2026-11-30T09:00:00Z', end: '2026-11-30T09:10:00Z' },
        step: '1m',
        title: 'Metric time series',
      });
      const layers = spec.layer as Array<Layer & { mark: { opacity?: number } }>;
      const marks = layers.filter(({ mark }) => mark.type === view || mark.type === 'point');
      expect(marks.map(({ mark }) => [mark.type, mark.opacity])).toEqual([
        [view, 0.35],
        ['point', 0.35],
      ]);
      if (view === 'area') {
        expect(marks[0].mark).toMatchObject({ line: { opacity: 0.35 } });
      }
    }
  });

  it('draws the bucket a relative range returns at its inclusive end', () => {
    const { spec } = metricChartSpec({
      series: [
        series('A', [
          [at(59), 1],
          [at(60), 2],
        ]),
      ],
      view: 'bar',
      range: { last: '1h' },
      step: '1m',
      evalTime: '2026-11-30T10:00:00Z',
      title: 'Metric time series',
    });
    const [bars] = spec.layer as Layer[];
    const last = bars.data.values[1];
    expect(Number(last.x2)).toBeGreaterThan(Number(last.x));
    const fixed = metricChartSpec({
      series: [series('A', [[at(59), 1]])],
      view: 'bar',
      range: { start: '2026-11-30T09:00:00Z', end: '2026-11-30T10:00:00Z' },
      step: '1m',
      title: 'Metric time series',
    });
    const [fixedBars] = fixed.spec.layer as Layer[];
    expect(Number(fixedBars.data.values[0].x2)).toBe(at(60));
  });

  it('puts time ticks on whole intervals whose labels differ, and pads a flat line', () => {
    type Axis = { values?: number[]; labelExpr: string; format?: string };
    type Encoded = {
      encoding: { x: { axis: Axis }; y: { axis: Axis; scale: { domain?: number[] } } };
    };
    const chart = (start: string, end: string, values: number[]) =>
      metricChartSpec({
        series: [
          series(
            'A',
            values.map((value, index) => [at(index), value])
          ),
        ],
        view: 'line',
        range: { start, end },
        step: '1m',
        title: 'Metric time series',
      }).spec.layer as unknown as Encoded[];
    const [short] = chart('2026-11-30T09:00:00Z', '2026-11-30T09:04:00Z', [4, 6]);
    expect(short.encoding.x.axis.values).toEqual([at(0), at(1), at(2), at(3), at(4)]);
    expect(short.encoding.x.axis.labelExpr).toContain("'%H:%M'");
    expect(short.encoding.y.axis.format).toBe(',~r');
    expect(short.encoding.y.scale.domain).toBeUndefined();
    const [seconds] = chart('2026-11-30T09:00:00Z', '2026-11-30T09:01:00Z', [1]);
    expect(seconds.encoding.x.axis.values).toEqual([
      at(0),
      at(0) + 15_000,
      at(0) + 30_000,
      at(0) + 45_000,
      at(1),
    ]);
    expect(seconds.encoding.x.axis.labelExpr).toContain("'%H:%M:%S'");
    const [days] = chart('2026-11-30T00:00:00Z', '2026-12-02T00:00:00Z', [1]);
    expect(days.encoding.x.axis.labelExpr).toContain("'%b %d %H:%M'");
    const [flat] = chart('2026-11-30T09:00:00Z', '2026-11-30T09:04:00Z', [1, 1, 1]);
    expect(flat.encoding.y.scale.domain).toEqual([0.9, 1.1]);
  });
});
