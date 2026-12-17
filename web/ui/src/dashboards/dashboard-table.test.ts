import { expect, it } from 'vitest';
import type { DashboardQueryDoc } from './dashboard-v1';
import { tableCell, tableRows } from './dashboard-table';

it('uses the effective raw projection order and preserves duplicate row IDs and literal cells', () => {
  const query = {
    kind: 'query',
    result: 'raw',
    output: ['traces'],
    queries: [
      { name: 'logs', signal: 'logs', select: ['body'] },
      { name: 'traces', signal: 'traces', select: ['trace_id', 'duration', 'attributes'] },
    ],
  } satisfies DashboardQueryDoc;
  const literal = '<b>checkout</b> | \\ =';
  const data = tableRows(query, {
    ordered: true,
    truncated: true,
    nextCursor: 'server-cursor',
    rows: [
      { id: 'span', fields: { duration: 0, trace_id: 'trace-a', attributes: { literal } } },
      { id: 'span', fields: { trace_id: 'trace-b', duration: 7.125 } },
    ],
  });
  expect(data?.columns.map(({ name }) => name)).toEqual(['trace_id', 'duration', 'attributes']);
  expect(data?.rows.map(({ cells }) => cells.map(tableCell))).toEqual([
    ['trace-a', '0', JSON.stringify({ literal })],
    ['trace-b', '7.125', '—'],
  ]);
  expect(new Set(data?.rows.map(({ key }) => key)).size).toBe(2);
  expect(data?.truncated).toBe(true);
});

it('uses returned fields for the server default and wildcard', () => {
  const query = { kind: 'query', result: 'raw' } as const;
  const wire = {
    ordered: true,
    rows: [{ id: 'row', fields: { timestamp: '2026-11-27T15:00:00Z' } }],
  };
  expect(tableRows(query, wire)?.columns.map(({ name }) => name)).toEqual(['timestamp']);

  const wildcard = {
    ...query,
    queries: [{ name: 'logs', signal: 'logs', select: ['*'] }],
  } satisfies DashboardQueryDoc;
  const rows = [
    ...wire.rows,
    { id: 'more', fields: { timestamp: '2026-11-27T12:00:00Z', extra: false } },
  ];
  expect(
    tableRows(wildcard, { ...wire, rows })?.rows.map(({ cells }) => cells.map(tableCell))
  ).toEqual([
    ['2026-11-27T15:00:00Z', '—'],
    ['2026-11-27T12:00:00Z', 'false'],
  ]);
});

it('shows percentile units without renaming the measure or shadowing another header', () => {
  const data = tableRows(
    { kind: 'query', result: 'table' },
    {
      ordered: true,
      rows: [{ group: 'P99 (ms)=east', values: { p95_ms: 1025, p99_ms: 2210 } }],
    }
  );
  expect(data?.columns.map(({ label }) => label)).toEqual(['P99 (ms)', 'P95 (ms)', 'p99_ms']);
  expect(data?.columns[1].name).toBe('p95_ms');
});

it('decodes grouped fields without collapsing colliding names or reordering rows', () => {
  const data = tableRows(
    { kind: 'query', result: 'table' },
    {
      ordered: true,
      rows: [
        {
          group: 'a\\=b=two\\|three|events=Checkout\\=west\\\\wing',
          values: { events: 0, rate: null },
        },
        { group: 'a\\=b=|events=Billing', values: { events: 7, rate: 1 } },
      ],
    }
  );
  expect(data?.columns.map(({ label }) => label)).toEqual([
    'a=b',
    'events (group)',
    'events (value)',
    'rate',
  ]);
  expect(data?.rows.map(({ cells }) => cells.map(tableCell))).toEqual([
    ['two|three', 'Checkout=west\\wing', '0', '—'],
    ['', 'Billing', '7', '1'],
  ]);
});

it('distinguishes empty ordered results from malformed or unordered replies', () => {
  const query = { kind: 'query', result: 'table' } as const;
  expect(tableRows(query, { ordered: true, rows: [] })?.rows).toEqual([]);
  expect(tableRows(query, { ordered: false, rows: [] })).toBeNull();
  expect(tableRows(query, { ordered: true, rows: [{ group: 'garbage', values: {} }] })).toBeNull();
  expect(
    tableRows({ ...query, result: 'raw' }, { ordered: true, rows: [{ id: 'bad' }] })
  ).toBeNull();
});

it('reserves literal header names before disambiguating a same-named group and output', () => {
  const query = {
    kind: 'query',
    result: 'table',
    queries: [{ name: 'events', signal: 'logs', groupBy: ['events', 'events (group)'] }],
    output: 'events',
  } satisfies DashboardQueryDoc;
  const data = tableRows(query, {
    ordered: true,
    rows: [{ group: 'events=checkout|events (group)=east', values: { events: 5 } }],
  });
  expect(data?.columns).toEqual([
    { key: 'group:events', name: 'events', label: 'events (group) 2' },
    { key: 'group:events (group)', name: 'events (group)', label: 'events (group)' },
    { key: 'value:events', name: 'events', label: 'events (value)' },
  ]);
  expect(data?.rows.map(({ cells }) => cells)).toEqual([['checkout', 'east', 5]]);
});
