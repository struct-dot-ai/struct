import { expect, it } from 'vitest';
import type { DashboardQueryDoc } from './dashboard-v1';
import { flameRows, formatMicros, pickTrace, traceLayout, traceRequest } from './dashboard-trace';
import { withoutKey } from '../telemetry/explore-metrics';

const span = (id: string, parent: string, start: string, duration: number, status = 'ok') => ({
  id,
  parent,
  name: `op-${id}`,
  service: 'checkout',
  start,
  duration,
  status,
});

it('lays spans out by microsecond start offsets, depth and duration', () => {
  const layout = traceLayout({
    spans: [
      span('a', '', '2026-11-29T10:26:27.327419Z', 120),
      span('b', 'a', '2026-11-29T10:26:27.327694Z', 17),
      span('c', 'b', '2026-11-29T10:26:27.340000Z', 0.5, 'error'),
      span('d', 'gone', '2026-11-29T10:26:27.327419Z', 1),
    ],
  });
  expect(layout?.total).toBe(120_000);
  expect(
    layout?.spans.map(({ id, offset, length, depth, orphan }) => [
      id,
      offset,
      length,
      depth,
      orphan,
    ])
  ).toEqual([
    ['a', 0, 120_000, 0, false],
    ['b', 275, 17_000, 1, false],
    ['c', 12_581, 500, 2, false],
    ['d', 0, 1000, 0, true],
  ]);
  expect(traceLayout({ spans: [] })).toEqual({ spans: [], total: 0 });
});

it('lays out a very large trace without exceeding the argument limit', () => {
  const spans = Array.from({ length: 150_000 }, (_, index) => ({
    id: `s${index}`,
    parent: index ? `s${index - 1}` : '',
    name: 'step',
    service: 'checkout',
    start: `2026-11-29T10:00:00.${String(index).padStart(6, '0')}Z`,
    duration: 1,
    status: 'ok',
  }));
  const layout = traceLayout({ spans });
  expect(layout?.spans).toHaveLength(150_000);
  expect(layout?.total).toBe(149_999 + 1000);
  expect(layout?.spans[149_999].depth).toBe(149_999);
});

it('stacks overlapping flame siblings in sub-rows and keeps children below their parent band', () => {
  const span = (id: string, parent: string, start: number, duration: number) => ({
    id,
    parent,
    name: id,
    service: 'checkout',
    start: `2026-11-29T10:00:00.${String(start * 1000).padStart(6, '0')}Z`,
    duration,
    status: 'ok',
  });
  const layout = traceLayout({
    spans: [
      span('root', '', 0, 100),
      span('a', 'root', 0, 40),
      span('b', 'root', 10, 30),
      span('c', 'root', 20, 30),
      span('d', 'root', 40, 10),
      span('e', 'root', 50, 20),
      span('a1', 'a', 5, 10),
      span('b1', 'b', 15, 10),
      span('c1', 'c', 20, 10),
    ],
  });
  const rows = flameRows(layout?.spans ?? []).map(({ depth, spans }) => [
    depth,
    spans.map(({ id }) => id),
  ]);
  expect(rows).toEqual([
    [0, ['root']],
    [1, ['a', 'd', 'e']],
    [1, ['b']],
    [1, ['c']],
    [2, ['a1', 'b1']],
    [2, ['c1']],
  ]);
});

it('refuses to place spans without a parseable start', () => {
  expect(
    traceLayout({
      spans: [span('a', '', '2026-11-29T10:26:27.327419Z', 1), { ...span('b', 'a', '', 1) }],
    })
  ).toBeUndefined();
  const missing = withoutKey(span('a', '', '2026-11-29T10:26:27Z', 1), 'start');
  expect(traceLayout({ spans: [missing] })).toBeUndefined();
  expect(traceLayout({ spans: [span('a', '', '10:26:27', 1)] })).toBeUndefined();
  expect(traceLayout({ rows: [] })).toBeUndefined();
});

const doc = (select: string[], order?: Array<{ by: string; direction?: 'asc' | 'desc' }>) =>
  ({
    kind: 'query',
    result: 'raw',
    queries: [{ name: 'spans', signal: 'traces', select, ...(order ? { order } : {}) }],
  }) satisfies DashboardQueryDoc;
const rows = (...fields: Array<Record<string, unknown>>) => ({
  rows: fields.map((value, index) => ({ id: String(index), fields: value })),
});
const ids = rows({ trace_id: 'newer' }, { trace_id: 'older' }, { trace_id: 'older' });

it('picks latest and slowest from returned ranking evidence', () => {
  const evidence = rows(
    { trace_id: 'a', timestamp: '2026-11-29T10:00:00.000001Z', duration: 5 },
    { trace_id: 'b', timestamp: '2026-11-29T10:00:00.000002Z', duration: 9 },
    { trace_id: 'c', timestamp: '2026-11-29T10:00:00.000000Z', duration: 7 }
  );
  const query = doc(['trace_id', 'timestamp', 'duration'], [{ by: 'duration', direction: 'asc' }]);
  expect(pickTrace(query, 'latest', evidence)).toEqual({ traceId: 'b', candidates: 3 });
  expect(pickTrace(query, 'slowest', evidence)).toEqual({ traceId: 'b', candidates: 3 });
  expect(pickTrace(query, 'first', evidence)).toEqual({ traceId: 'a', candidates: 3 });
});

it('breaks a tie between equal returned ranks with the saved order', () => {
  const tied = rows(
    { trace_id: 'early', timestamp: '2026-11-29T10:00:00.000001Z' },
    { trace_id: 'late', timestamp: '2026-11-29T10:00:00.000001Z' },
    { trace_id: 'old', timestamp: '2026-11-29T10:00:00.000000Z' }
  );
  const fields = ['trace_id', 'timestamp'];
  expect(
    pickTrace(doc(fields, [{ by: 'timestamp', direction: 'asc' }]), 'latest', tied)
  ).toMatchObject({ traceId: 'late' });
  expect(pickTrace(doc(fields), 'latest', tied)).toMatchObject({ traceId: 'early' });
  expect(
    pickTrace(doc(fields, [{ by: 'timestamp', direction: 'asc' }]), 'latest', {
      rows: [
        ...tied.rows,
        { id: '3', fields: { trace_id: 'max', timestamp: '2026-11-29T10:00:01Z' } },
      ].reverse(),
    })
  ).toMatchObject({ traceId: 'max' });
});

it('orders by a log duration only as text, so slowest refuses to pick from it', () => {
  const logs = {
    kind: 'query',
    result: 'raw',
    queries: [
      {
        name: 'logs',
        signal: 'logs',
        select: ['trace_id'],
        order: [{ by: 'duration', direction: 'desc' }],
      },
    ],
  } satisfies DashboardQueryDoc;
  const result = rows({ trace_id: 'nine' }, { trace_id: 'hundred' });
  expect(pickTrace(logs, 'slowest', result)).toEqual({ undecided: true, field: 'duration' });
  const latest = {
    ...logs,
    queries: [{ ...logs.queries[0], order: [{ by: 'timestamp', direction: 'desc' }] }],
  } satisfies DashboardQueryDoc;
  expect(pickTrace(latest, 'latest', result)).toMatchObject({ traceId: 'nine' });
  expect(pickTrace(logs, 'slowest', rows({ trace_id: 'one' }, { trace_id: 'one' }))).toMatchObject({
    traceId: 'one',
  });
});

it('picks from the effective order when the ranking field is not returned', () => {
  expect(pickTrace(doc(['trace_id']), 'latest', ids)).toMatchObject({ traceId: 'newer' });
  expect(
    pickTrace(doc(['trace_id'], [{ by: 'timestamp', direction: 'asc' }]), 'latest', ids)
  ).toMatchObject({ traceId: 'older' });
  expect(pickTrace(doc(['trace_id'], [{ by: 'duration' }]), 'slowest', ids)).toMatchObject({
    traceId: 'newer',
  });
  expect(
    pickTrace(doc(['trace_id'], [{ by: 'duration', direction: 'asc' }]), 'slowest', ids)
  ).toMatchObject({ traceId: 'older' });
});

it('does not guess when neither evidence nor order decides, and never falls back to the first row', () => {
  expect(pickTrace(doc(['trace_id']), 'slowest', ids)).toEqual({
    undecided: true,
    field: 'duration',
  });
  expect(pickTrace(doc(['trace_id'], [{ by: 'duration' }]), 'latest', ids)).toEqual({
    undecided: true,
    field: 'timestamp',
  });
  expect(
    pickTrace(
      doc(['trace_id', 'duration']),
      'slowest',
      rows({ trace_id: 'a', duration: 3 }, { trace_id: 'b' })
    )
  ).toEqual({ undecided: true, field: 'duration' });
  expect(
    pickTrace(doc(['trace_id']), 'slowest', rows({ trace_id: 'only' }, { trace_id: 'only' }))
  ).toEqual({ traceId: 'only', candidates: 2 });
});

it('skips rows without a usable trace id and reports empty results', () => {
  expect(
    pickTrace(
      doc(['trace_id']),
      'first',
      rows({ trace_id: '' }, { trace_id: 'has space' }, { trace_id: 'ok-1' })
    )
  ).toEqual({ traceId: 'ok-1', candidates: 1 });
  expect(pickTrace(doc(['trace_id']), 'first', rows({ trace_id: null }))).toEqual({ empty: true });
  expect(pickTrace(doc(['trace_id']), 'latest', { rows: [] })).toEqual({ empty: true });
  expect(pickTrace(doc(['trace_id']), 'first', { spans: [] })).toBeUndefined();
});

it('reads stored column names from a select-all query', () => {
  const stored = rows(
    { TraceId: 'quick', Timestamp: '2026-11-29T10:00:00.5Z', Duration: 42_000_000 },
    { TraceId: 'slow', Timestamp: '2026-11-29T10:00:00.1Z', Duration: 120_000_000 }
  );
  expect(pickTrace(doc(['*']), 'slowest', stored)).toMatchObject({ traceId: 'slow' });
  expect(pickTrace(doc(['*']), 'latest', stored)).toMatchObject({ traceId: 'quick' });
});

it('reads one picked trace over the raw read’s window, fixed at its evaluation time', () => {
  const base = (range: Record<string, string>) => ({
    document: { kind: 'query', result: 'raw', range },
    variables: [],
  });
  const trace = (range: Record<string, string>) => ({
    document: { kind: 'query', result: 'trace', traceId: 'abc', range },
  });
  const evalTime = '2026-11-29T11:13:25.393772+00:00';
  expect(traceRequest(base({ last: '1h' }), 'abc', undefined, evalTime)).toEqual(
    trace({ start: '2026-11-29T10:13:25.393772Z', end: '2026-11-29T11:13:25.393773Z' })
  );
  expect(traceRequest(base({ last: '1h' }), 'abc', '1d', evalTime)).toEqual(
    trace({ start: '2026-11-28T10:13:25.393772Z', end: '2026-11-28T11:13:25.393773Z' })
  );
  const absolute = { start: '2026-11-29T10:00:00Z', end: '2026-11-29T11:00:00.00025Z' };
  expect(traceRequest(base(absolute), 'abc', undefined, evalTime)).toEqual(trace(absolute));
  expect(traceRequest(base(absolute), 'abc', '2h', undefined)).toEqual(
    trace({ start: '2026-11-29T08:00:00.000000Z', end: '2026-11-29T09:00:00.000250Z' })
  );
  expect(
    traceRequest(
      base({ start: '2026-11-29T10:00:00Z', end: '2026-11-29T11:00:00.0000005Z' }),
      'abc',
      '1h',
      undefined
    )
  ).toEqual(trace({ start: '2026-11-29T09:00:00.000000Z', end: '2026-11-29T10:00:00.000001Z' }));
  expect(
    traceRequest(
      base({ start: '1969-12-31T23:59:59.5Z', end: '1970-01-01T00:00:00.25Z' }),
      'abc',
      '1s',
      undefined
    )
  ).toEqual(trace({ start: '1969-12-31T23:59:58.500000Z', end: '1969-12-31T23:59:59.250000Z' }));
  expect(traceRequest(base({ last: '1h' }), 'abc', undefined, undefined)).toBeUndefined();
  expect([0, 275, 1500, 2_500_000].map(formatMicros)).toEqual([
    '0 µs',
    '275 µs',
    '1.5 ms',
    '2.5 s',
  ]);
});
