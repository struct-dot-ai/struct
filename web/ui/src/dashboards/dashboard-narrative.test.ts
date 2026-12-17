import { expect, it } from 'vitest';
import type { DashboardQueryDoc, NarrativeFormatter } from './dashboard-v1';
import { formatNarrativeValue, narrativeToken, narrativeValues } from './dashboard-narrative';

const query = {
  kind: 'query',
  result: 'table',
  queries: [{ name: 'events', signal: 'logs', aggregation: 'count()' }],
} satisfies DashboardQueryDoc;
const row = (value: number | null, group = '', bucket?: string) => ({
  values: { events: value },
  group,
  bucket,
});

it('accepts only saved token paths and formatter names for each result kind', () => {
  const queries = {
    table: query,
    scalar: { ...query, result: 'scalar' },
    series: { ...query, result: 'time_series' },
    raw: { ...query, result: 'raw' },
    fields: { ...query, result: 'fields' },
  } satisfies Record<string, DashboardQueryDoc>;
  expect(narrativeToken(' table.top.http.route | pct ', queries)).toEqual({
    query: 'table',
    value: 'top.http.route',
    formatter: 'pct',
  });
  for (const token of ['series.max_at', 'raw.count', 'scalar.change']) {
    expect(narrativeToken(token, queries)).toBeDefined();
  }
  for (const token of [
    'scalar.min_at',
    'table.count |',
    'raw.max',
    'fields.count',
    'series.top.share',
    'series.count | time | date',
    'missing.count',
    'toString.count',
    'table.top.',
  ]) {
    expect(narrativeToken(token, queries)).toBeUndefined();
  }
});

it('reduces one effective series, keeping zero and picking the earliest tied extremum', () => {
  const buckets = [
    '2026-11-27T00:00:00Z',
    '2026-11-27T00:01:00Z',
    '2026-11-27T00:02:00Z',
    '2026-11-27T00:03:00Z',
  ];
  const plan = { ...query, result: 'time_series' } as const;
  const read = narrativeValues(plan, {
    points: [0, null, 5, 5].map((value, i) => row(value, '', buckets[i])),
  });
  expect(
    ['first', 'last', 'min', 'max', 'avg', 'sum', 'count', 'change', 'min_at', 'max_at'].map(
      (path) => read(path as Parameters<typeof read>[0])
    )
  ).toEqual([0, 5, 0, 5, 10 / 3, 10, 3, 5, buckets[0], buckets[2]].map((value) => ({ value })));
  expect(narrativeValues(plan, { points: [row(1, 'a'), row(2, 'b')] })('max')).toEqual({
    problem: 'ambiguous',
  });
  expect(
    narrativeValues({ ...plan, output: ['events', 'other'] }, { points: [row(0)] })('max')
  ).toEqual({ problem: 'ambiguous' });
  expect(narrativeValues(plan, { points: [row(null)] })('count')).toEqual({ problem: 'empty' });
  expect(
    narrativeValues({ ...query, result: 'scalar', output: [] }, { rows: [row(0)] })('last')
  ).toEqual({ value: 0 });
  expect(narrativeValues({ ...query, result: 'scalar' }, { rows: [row(0)] })('change')).toEqual({
    problem: 'missing',
  });
});

it('reads first ordered row fields literally and computes only complete additive shares', () => {
  const rows = [
    row(5, String.raw`service.name=Checkout [EU] \| cart\=hot \\ beta|status=error`),
    row(3, 'service.name=Search|status=ok'),
  ];
  const read = narrativeValues(query, { rows, ordered: true });
  expect(read('top.service.name')).toEqual({ value: 'Checkout [EU] | cart=hot \\ beta' });
  expect(read('top.status')).toEqual({ value: 'error' });
  expect(read('top.events')).toEqual({ value: 5 });
  expect(read('top.missing')).toEqual({ problem: 'missing' });
  expect(read('top.share')).toEqual({ value: 62.5 });
  expect(
    narrativeValues(query, { rows: [row(5, 'events=checkout')], ordered: true })('top.events')
  ).toEqual({ problem: 'ambiguous' });
  const capped = narrativeValues(query, { rows, ordered: true, truncated: true });
  expect(capped('top.events')).toEqual({ value: 5 });
  expect(capped('top.share')).toEqual({ problem: 'incomplete' });
  expect(capped('sum')).toEqual({ problem: 'incomplete' });
  expect(
    narrativeValues(
      { ...query, queries: [{ ...query.queries[0], aggregation: 'p95(duration)' }] },
      { rows, ordered: true }
    )('top.share')
  ).toEqual({ problem: 'missing' });
  expect(narrativeValues(query, { rows: [row(5), row(null)], ordered: true })('top.share')).toEqual(
    {
      problem: 'missing',
    }
  );
});

it('counts only a complete nonempty raw result', () => {
  const raw = { ...query, result: 'raw' } as const;
  const rows = [{ id: '1', fields: { body: 'Synthetic' } }];
  expect(narrativeValues(raw, { rows })('count')).toEqual({ value: 1 });
  expect(narrativeValues(raw, { rows, truncated: true })('count')).toEqual({
    problem: 'incomplete',
  });
  expect(narrativeValues(raw, { rows: [] })('count')).toEqual({ problem: 'empty' });
  expect(narrativeValues(raw, {})('count')).toEqual({ problem: 'missing' });
});

it.each([" SuM ( 'attributes.payload(size)' ) ", 'sum("attributes.payload (size)")'])(
  'uses a server-validated quoted-field sum for top share: %s',
  (aggregation) => {
    const sum = { ...query, queries: [{ ...query.queries[0], aggregation }] };
    const wire = {
      rows: [row(5, 'service.name=Checkout'), row(3, 'service.name=Search')],
      ordered: true,
    };
    expect(formatNarrativeValue(narrativeValues(sum, wire)('top.share'), 'pct')).toEqual({
      text: '62.5%',
    });
  }
);

it('formats the built-in UTC timestamp group without interpreting a lookalike text field', () => {
  const raw = '2026-11-27 00:15:00.123456000';
  const byTime = {
    ...query,
    queries: [{ ...query.queries[0], groupBy: ['timestamp', 'attributes.example'] }],
  };
  const read = narrativeValues(byTime, {
    rows: [row(8, `timestamp=${raw}|attributes.example=${raw}`)],
    ordered: true,
  });
  const timestamp = new Date('2026-11-27T00:15:00.123Z');
  expect(formatNarrativeValue(read('top.timestamp'))).toEqual({ text: raw });
  expect(formatNarrativeValue(read('top.timestamp'), 'time')).toEqual({
    text: new Intl.DateTimeFormat(undefined, { timeStyle: 'short' }).format(timestamp),
  });
  expect(formatNarrativeValue(read('top.timestamp'), 'date')).toEqual({
    text: new Intl.DateTimeFormat(undefined, { dateStyle: 'medium' }).format(timestamp),
  });
  expect(formatNarrativeValue(read('top.attributes.example'), 'time')).toEqual({
    problem: 'incompatible',
  });
});

it('traces timestamp provenance through effective outputs and ordered formula dependencies', () => {
  const raw = '2026-11-27 00:15:00.123456000';
  const table: DashboardQueryDoc = {
    ...query,
    queries: [
      { name: 'Logs', signal: 'logs', groupBy: ['timestamp'] },
      { name: 'Spans', signal: 'traces', groupBy: ['timestamp'] },
      { name: 'Metric', signal: 'metrics', groupBy: ['timestamp'] },
      { name: 'e3', signal: 'metrics', groupBy: ['timestamp'] },
      { name: 'Total', signal: 'metrics' },
    ],
    formulas: [
      { name: 'FromLogs', expression: 'max(Logs, Spans) + Total + 1e3', unit: '1' },
      { name: 'FromMetrics', expression: 'abs(Metric)', unit: '1' },
      { name: 'Mixed', expression: 'FromMetrics + FromLogs', unit: '1' },
      { name: 'Later', expression: 'abs(FromLogs)', unit: '1' },
    ],
  };
  const label = (output?: DashboardQueryDoc['output']) =>
    narrativeValues(
      { ...table, output },
      { rows: [row(8, `timestamp=${raw}`)], ordered: true }
    )('top.timestamp');
  for (const output of ['Logs', 'Spans', 'FromLogs', 'Later', ['Logs', 'FromLogs'], []]) {
    expect(formatNarrativeValue(label(output), 'time')).toHaveProperty('text');
  }
  for (const output of ['Metric', 'FromMetrics', 'Mixed', ['Metric', 'Logs']]) {
    expect(formatNarrativeValue(label(output))).toEqual({ text: raw });
    for (const formatter of ['time', 'date'] as const) {
      expect(formatNarrativeValue(label(output), formatter)).toEqual({ problem: 'incompatible' });
    }
  }
});

it('uses one named output when the saved output list repeats that name', () => {
  const scalar = { ...query, result: 'scalar' as const, output: ['events', 'events'] };
  expect(narrativeValues(scalar, { rows: [row(8)] })('last')).toEqual({ value: 8 });
});

it('formats the declared units without coercing strings or inventing an epoch', () => {
  const instant = '2026-11-27T00:15:00.123456Z';
  const cases: Array<[string | number, NarrativeFormatter, string]> = [
    [1242.25, 'number', new Intl.NumberFormat().format(1242.25)],
    [1500, 'compact', new Intl.NumberFormat(undefined, { notation: 'compact' }).format(1500)],
    [
      12.5,
      'pct',
      new Intl.NumberFormat(undefined, { style: 'percent', maximumFractionDigits: 1 }).format(
        0.125
      ),
    ],
    [1500, 'duration', `${new Intl.NumberFormat().format(1.5)} s`],
    [12, 'rate', '12/s'],
    [1000, 'bytes', '1 kB'],
    [0, 'delta', new Intl.NumberFormat(undefined, { signDisplay: 'always' }).format(0)],
    [
      instant,
      'time',
      new Intl.DateTimeFormat(undefined, { timeStyle: 'short' }).format(new Date(instant)),
    ],
    [
      instant,
      'date',
      new Intl.DateTimeFormat(undefined, { dateStyle: 'medium' }).format(new Date(instant)),
    ],
  ];
  for (const [value, formatter, text] of cases) {
    expect(formatNarrativeValue({ value }, formatter)).toEqual({ text });
  }
  expect(formatNarrativeValue({ value: '*not emphasis*' })).toEqual({ text: '*not emphasis*' });
  expect(formatNarrativeValue({ value: '12' }, 'number')).toEqual({ problem: 'incompatible' });
  expect(formatNarrativeValue({ value: 12 }, 'time')).toEqual({ problem: 'incompatible' });
});
