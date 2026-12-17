import { expect, it } from 'vitest';
import type { DashboardQueryDoc, DashboardSubQuery } from './dashboard-v1';
import {
  compareQueryRequest,
  gridRow,
  metricLabelValues,
  parseDashboard,
  pickerOptions,
  pickerRequest,
  pickerSource,
  pickerValues,
  pickerWindow,
  queryRequest,
  readChoice,
  readWindow,
  writeChoice,
  writeWindow,
} from './dashboard-view-state';

it('moves the effective comparison window without changing saved operands or precision', () => {
  const query: DashboardQueryDoc = {
    kind: 'query',
    result: 'scalar',
    queries: [{ name: 'requests', signal: 'logs', filter: 'service.name = $svc', shift: '1h' }],
  };
  const choices = [{ field: 'service.name', name: 'svc', value: 'cart' }];
  const relative = compareQueryRequest(query, { range: '4h' }, choices, '1w');
  expect(relative).toMatchObject({
    document: {
      range: { last: '4h' },
      queries: [{ filter: 'service.name = $svc', shift: '608400s' }],
    },
    variables: choices,
  });
  const absolute = compareQueryRequest(
    query,
    { from: '2026-11-27T08:00:00.123456-08:00', to: '2026-11-27T08:00:00.123457-08:00' },
    choices,
    '1w'
  );
  expect(absolute?.document).toMatchObject({
    range: { start: '2026-11-20T16:00:00.123456Z', end: '2026-11-20T16:00:00.123457Z' },
    queries: [{ filter: 'service.name = $svc', shift: '1h' }],
  });
  expect(compareQueryRequest(query, { range: '4h' }, choices, '366d')).toBeNull();
  expect(query.queries?.[0]?.shift).toBe('1h');
});

it('accepts ordinary links and typed choices without taking window keys', () => {
  const next = new URLSearchParams({
    range: '24h',
    service: 'cart',
    'v.from': 'a%2Cb,100%25,~"all",~true,~1',
  });
  const service = { name: 'service', field: 'service.name', default: 'checkout' };
  const region = { name: 'from', field: 'region', multi: true, default: 'all' };
  expect(readChoice(next, service)).toBe('cart');
  expect(readChoice(next, region)).toEqual(['a,b', '100%', 'all', true, 1]);
  expect(readChoice(new URLSearchParams('v.from=%25'), region)).toBe('all');
  expect(readWindow(next, { range: '1h' })).toEqual({ range: '24h' });
  expect(writeWindow(next, { range: '60m' }, { range: '1h' }).get('range')).toBeNull();
  expect(writeWindow(next, { range: '1w' }, { range: '1h' }).get('range')).toBe('1w');
  expect(() => parseDashboard('{"format":"struct.dashboard/v1"}')).toThrow();
});

it('keeps finite row weights as authored, including equal defaults and extreme ratios', () => {
  expect(gridRow(['api:2', 'causes'])).toEqual({
    columns: [
      ['api', 2],
      ['causes', 1],
    ],
    overflowed: false,
  });
  expect(gridRow(['api', 'causes:1', 'retries:2000'])).toEqual({
    columns: [
      ['api', 1],
      ['causes', 1],
      ['retries', 2000],
    ],
    overflowed: false,
  });
});

it('normalizes overflowing rows without flooring small ratios', () => {
  const zeros = '0'.repeat(309);
  expect(gridRow([`api:2${zeros}`, `causes:1${zeros}`])).toEqual({
    columns: [
      ['api', 1],
      ['causes', 0.5],
    ],
    overflowed: true,
  });
  expect(gridRow([`api:1${zeros}00`, `causes:1${zeros}`, 'retries'])).toEqual({
    columns: [
      ['api', 1],
      ['causes', 0.01],
      ['retries', 0],
    ],
    overflowed: true,
  });
});

it('preserves distinct microsecond windows and ignores equivalent offsets', () => {
  const saved = { from: '2026-11-21T12:15:00.000001Z', to: '2026-11-21T12:15:00.000002Z' };
  const override = { ...saved, to: '2026-11-21T20:15:00.000003+08:00' };
  expect(readWindow(writeWindow(new URLSearchParams(), override, saved), saved)).toEqual(override);
  const equivalent = { ...saved, to: '2026-11-21T20:15:00.000002+08:00' };
  expect(writeWindow(new URLSearchParams(), equivalent, saved).size).toBe(0);
});

it.each([['checkout'], [17], [false], [[]]])('preserves multi defaults %j', (value) => {
  const variable = { name: 'field', field: 'body', multi: true, default: value };
  const expected = Array.isArray(value) ? value : [value];
  expect(readChoice(new URLSearchParams(), variable)).toEqual(expected);
  expect(readChoice(new URLSearchParams('field=~null'), variable)).toEqual(expected);
  expect(readChoice(new URLSearchParams('field=cart'), variable)).toEqual(['cart']);
  expect(readChoice(new URLSearchParams('field=all'), variable)).toBe('all');
});

it('writes only typed, non-default selections and leaves unrelated URL state in place', () => {
  const variable = { name: 'from', field: 'body', multi: true, default: [false, '7'] };
  const params = new URLSearchParams('range=2h&team=x&v.from=checkout');
  const value = [true, 17, '17', 'a,b', '100%', '~true', 'all', '', '🍃'];
  const encoded = writeChoice(params, variable, value);
  expect(readChoice(new URLSearchParams(encoded.toString()), variable)).toEqual(value);
  expect(writeChoice(params, variable, ['7', false]).toString()).toBe('range=2h&team=x');
  expect(writeChoice(params, variable, []).toString()).toBe(params.toString());
  expect(writeChoice(params, variable, 'all').get('v.from')).toBe('all');
  expect(writeChoice(params, { ...variable, default: undefined }, 'all').has('v.from')).toBe(false);
  expect(readChoice(new URLSearchParams('v.from=%25'), { ...variable, default: [] })).toEqual([]);
});

it('uses the first referring query signal and retains typed, current, and recent field choices', () => {
  const example = (signal: DashboardSubQuery['signal'], filter: string): DashboardQueryDoc => ({
    kind: 'query',
    result: 'scalar',
    queries: [{ name: 'source', signal, filter }],
  });
  const cpu: DashboardQueryDoc = {
    kind: 'query',
    result: 'scalar',
    queries: [
      {
        name: 'cpu',
        signal: 'metrics',
        filter: 'state IN $svc',
        metric: { metric: 'system.cpu.utilization', time: 'avg', space: 'sum' },
      },
    ],
  };
  const queries = {
    ignored: example('logs', "body = '$svc'"),
    traces: example('traces', 'service.name = $svc'),
    cpu,
  };
  expect(pickerSource(queries, 'svc')).toEqual({ signal: 'traces' });
  expect(pickerSource({ ignored: queries.ignored, cpu }, 'svc')).toEqual({
    signal: 'metrics',
    metric: { metric: 'system.cpu.utilization', time: 'avg', space: 'sum' },
  });
  expect(pickerSource(queries, 'unused')).toEqual({ signal: 'logs' });
  const variable = { name: 'svc', field: 'attributes.fixture' };
  expect(pickerOptions({ ...variable, default: false }, 'logs', ['true', 'false'], false)).toEqual([
    false,
    true,
  ]);
  expect(pickerOptions({ ...variable, default: 17 }, 'logs', ['23', '17'], 19)).toEqual([
    19, 17, 23,
  ]);
  expect(pickerOptions({ ...variable, field: 'severity_number' }, 'logs', ['17'], 'all')).toEqual([
    17,
  ]);
  expect(pickerOptions(variable, 'logs', ['17', 'false', 'all'], 'all')).toEqual(['17', 'false']);
  expect(pickerOptions({ ...variable, multi: true }, 'logs', ['all'], [false, 'false'])).toEqual([
    false,
    'false',
    'all',
  ]);
});

it('keeps sub-millisecond durations and adjacent microsecond timestamps numeric in the URL', () => {
  const duration = { name: 'pick', field: 'duration', multi: true };
  const timestamp = { name: 'time', field: 'timestamp' };
  const durationValues = pickerOptions(duration, 'traces', ['1.7091', '1.5e-05'], 'all');
  expect(durationValues).toEqual([1.7091, 0.000015]);
  const [first, second] = pickerOptions(
    timestamp,
    'traces',
    ['2026-11-27T23:28:11.123456Z', '2026-11-27T23:28:11.123457Z'],
    'all'
  );
  expect([first, second]).toEqual([1795822091.123456, 1795822091.123457]);
  const params = writeChoice(new URLSearchParams(), duration, durationValues);
  const link = new URLSearchParams(writeChoice(params, timestamp, second).toString());
  expect(readChoice(link, duration)).toEqual(durationValues);
  expect(readChoice(link, timestamp)).toBe(second);
});

it('keeps a metric label named timestamp as the text it was discovered as', () => {
  const stamp = { name: 'stamp', field: 'timestamp' };
  const values = pickerOptions(stamp, 'metrics', ['2026-11-27T23:28:11.123456Z'], 'all');
  expect(values).toEqual(['2026-11-27T23:28:11.123456Z']);
  const link = new URLSearchParams(writeChoice(new URLSearchParams(), stamp, values[0]).toString());
  expect(readChoice(link, stamp)).toBe('2026-11-27T23:28:11.123456Z');
});

it.each([
  [{ range: '24h' }, { range: '24h' }],
  [{ range: '1d' }, { range: '1d' }],
  [{ range: '1440m' }, { range: '1440m' }],
  [{ range: '90m' }, { range: '90m' }],
  [{ range: '25h' }, { range: '24h' }],
  [{ range: '1w' }, { range: '24h' }],
  [
    { from: '2026-12-01T00:00:00Z', to: '2026-12-02T00:00:00Z' },
    { from: '2026-12-01T00:00:00Z', to: '2026-12-02T00:00:00Z' },
  ],
  [
    { from: '2026-12-01T09:00:00+08:00', to: '2026-12-01T11:00:00+08:00' },
    { from: '2026-12-01T09:00:00+08:00', to: '2026-12-01T11:00:00+08:00' },
  ],
  [
    { from: '2026-11-28T00:00:00Z', to: '2026-12-01T08:00:00.000001+08:00' },
    { from: '2026-11-30T00:00:00.000001Z', to: '2026-12-01T08:00:00.000001+08:00' },
  ],
  [
    { from: '2026-12-01T00:00:00Z', to: '2026-12-02T00:00:00.000001Z' },
    { from: '2026-12-01T00:00:00.000001Z', to: '2026-12-02T00:00:00.000001Z' },
  ],
])(
  'reads a picker field no rollup serves over %j as %j: at most its last 24 hours',
  (shown, read) => {
    expect(pickerWindow(shown)).toEqual(read);
  }
);

it('counts a traces or logs picker field by value, so a rollup can serve it, and lists a metric field', () => {
  const variable = { name: 'svc', field: 'service.name' };
  expect(pickerRequest(variable, { signal: 'logs' }, { range: '1w' })).toEqual({
    document: {
      kind: 'query',
      result: 'table',
      range: { last: '7d' },
      queries: [
        {
          name: 'options',
          signal: 'logs',
          aggregation: 'count()',
          groupBy: ['service.name'],
          order: [
            { by: 'options', direction: 'desc' },
            { by: 'service.name', direction: 'asc' },
          ],
          limit: 11,
        },
      ],
    },
  });
  const metric = { metric: 'system.cpu.utilization', time: 'avg', space: 'sum' } as const;
  const window = { from: '2026-12-01T00:00:00Z', to: '2026-12-01T06:00:00Z' };
  expect(pickerRequest(variable, { signal: 'metrics', metric }, window)).toEqual({
    document: {
      kind: 'query',
      result: 'fields',
      range: { start: window.from, end: window.to },
      queries: [{ name: 'options', signal: 'metrics', metric, select: ['service.name'] }],
    },
  });
});

it.each([
  ['logs', 'kind', 'attributes.kind'],
  ['logs', 'status', 'attributes.status'],
  ['traces', 'kind', 'kind'],
  ['traces', 'status', 'status'],
  ['logs', 'attributes.kind', 'attributes.kind'],
] as const)(
  'counts a %s picker on %s by %s, whose groups are the values its filter compares',
  (signal, field, group) => {
    const { document } = pickerRequest({ name: 'v', field }, { signal }, { range: '1h' });
    expect(document.queries).toEqual([
      expect.objectContaining({
        groupBy: [group],
        order: [
          { by: 'options', direction: 'desc' },
          { by: group, direction: 'asc' },
        ],
      }),
    ]);
  }
);

it('lists a table read’s values of the field in its order, without the empty value, ten at most', () => {
  const digits = Array.from({ length: 10 }, (_, digit) => String(digit));
  const rows = ['', 'a|b=c', ...digits].map((value, index) => ({
    group: `http.route=${value.replace(/[\\|=]/g, '\\$&')}`,
    values: { options: 100 - index },
  }));
  expect(pickerValues('http.route', 'traces', { rows, ordered: true })).toEqual([
    'a|b=c',
    ...digits.slice(0, 9),
  ]);
  expect(
    pickerValues('http.route', 'traces', { rows: [{ group: 'other=x' }, { values: {} }] })
  ).toEqual([]);
  expect(pickerValues('state', 'metrics', { fields: { state: ['user', '', 7, 'idle'] } })).toEqual([
    'user',
    'idle',
  ]);
  expect(pickerValues('state', 'metrics', undefined)).toEqual([]);
});

it('lists each table group as the stored value its filter compares: a time as RFC 3339, a logs kind as stored', () => {
  // A table labels a traces or logs timestamp with ClickHouse's text of the stored time, to the nanosecond.
  const times = { rows: [{ group: 'timestamp=2026-11-27 23:28:11.123456789' }] };
  for (const signal of ['traces', 'logs'] as const) {
    expect(pickerValues('timestamp', signal, times)).toEqual(['2026-11-27T23:28:11.123456Z']);
  }
  expect(
    pickerValues('timestamp', 'logs', {
      rows: [
        { group: 'timestamp=2026-11-27 23:28:11' },
        { group: 'timestamp=2026-11-27 23:28:11.5' },
      ],
    })
  ).toEqual(['2026-11-27T23:28:11.000000Z', '2026-11-27T23:28:11.500000Z']);
  // A metric label named timestamp is an attribute's text, as is a traces attribute named so.
  expect(
    pickerValues('timestamp', 'metrics', { fields: { timestamp: ['2026-11-27 23:28:11'] } })
  ).toEqual(['2026-11-27 23:28:11']);
  expect(
    pickerValues('attributes.timestamp', 'traces', {
      rows: [{ group: 'attributes.timestamp=2026-11-27 23:28:11' }],
    })
  ).toEqual(['2026-11-27 23:28:11']);
  // A logs kind is grouped by its attribute name, so two stored spellings stay two values.
  const kinds = {
    rows: [{ group: 'attributes.kind=Server' }, { group: 'attributes.kind=server' }],
  };
  expect(pickerValues('kind', 'logs', kinds)).toEqual(['Server', 'server']);
  expect(pickerValues('kind', 'traces', { rows: [{ group: 'kind=server' }] })).toEqual(['server']);
});

it('lists a metric label’s values from the label read’s answer, and none it didn’t read', () => {
  const hosts = Array.from({ length: 12 }, (_, host) => `host-${host}`);
  expect(metricLabelValues({ labels: [], values: ['user', '', 'idle'] })).toEqual(['user', 'idle']);
  expect(metricLabelValues({ values: hosts })).toEqual(hosts.slice(0, 10));
  expect(metricLabelValues({ values: [] })).toEqual([]);
  // No rolled-up hour held the label's values, or the read couldn't confirm the metric: nothing read them.
  expect(metricLabelValues({ labels: [], values: null })).toBeUndefined();
  expect(metricLabelValues({ error: 'could not confirm metric x', values: ['a'] })).toBeUndefined();
  expect(metricLabelValues(undefined)).toBeUndefined();
});

it('sends the unchanged saved filter and only the referenced typed choices', () => {
  const filter = "service.name = $usd AND body = '$notAVar'";
  const query = {
    kind: 'query',
    result: 'scalar',
    step: '2w',
    queries: [{ name: 'logs', signal: 'logs', filter, shift: '1w' }],
  } satisfies DashboardQueryDoc;
  const usd = { name: 'usd', field: 'service.name', value: 'cart' };
  const request = queryRequest(query, { range: '1w' }, [
    usd,
    { name: 'notAVar', field: 'body', value: false },
  ]);
  expect(request.document.range).toEqual({ last: '7d' });
  expect(request.document.step).toBe('14d');
  expect(request.document.queries?.[0]).toMatchObject({ filter, shift: '7d' });
  expect(request.variables).toEqual([usd]);
  const fieldFilter = 'attributes.price$usd > 0 AND $usd.x = 1 AND $usd[] = 2';
  const fieldQuery = { ...query, queries: [{ ...query.queries[0], filter: fieldFilter }] };
  expect(queryRequest(fieldQuery, { range: '1w' }, [usd])).not.toHaveProperty('variables');
});
