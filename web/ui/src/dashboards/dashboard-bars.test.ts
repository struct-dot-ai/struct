import { expect, it } from 'vitest';
import type { DashboardQueryDoc } from './dashboard-v1';
import { barsMeasures, rankedBars } from './dashboard-bars';

const source = {
  kind: 'query',
  result: 'table',
  queries: [{ name: 'total', signal: 'logs', groupBy: ['service.name'], aggregation: 'count()' }],
} satisfies DashboardQueryDoc;
const row = (name: string, total: number | null) => ({
  group: `service.name=${name}`,
  values: { total },
});

it('keeps authored table order and combines only the complete additive overflow', () => {
  const rows = [row('Other', -5), row('west', 0), row('east', 8), row('north', -8)];
  expect(rankedBars(source, { rows, ordered: true }, 'total', 2, false)).toEqual({
    kind: 'ranked',
    visible: [
      { key: 'service.name=Other', fields: [['service.name', 'Other']], value: -5 },
      { key: 'service.name=west', fields: [['service.name', 'west']], value: 0 },
    ],
    other: 0,
    hidden: 2,
    missing: 0,
    truncated: false,
  });
});

it.each([2, 3, 4])('never adds Other on a server-limited page of %i groups', (length) => {
  const rows = Array.from({ length }, (_, index) => row(String(index), index));
  expect(
    rankedBars(source, { rows, ordered: true, truncated: true }, 'total', 3, false)
  ).toMatchObject({ other: undefined, truncated: true, hidden: Math.max(length - 3, 0) });
});

it('never adds Other when names are unchecked or a group has no finite measurement', () => {
  const rows = [row('a', 9), row('b', 3), row('c', null), row('d', Infinity)];
  expect(
    rankedBars(source, { rows: rows.slice(0, 2), ordered: true }, 'total', 1, true)
  ).toMatchObject({ other: undefined, hidden: 1 });
  expect(rankedBars(source, { rows, ordered: true }, 'total', 1, false)).toMatchObject({
    other: undefined,
    missing: 2,
    hidden: 1,
  });
});

it.each(['avg(duration)', 'p95(duration)', 'count_distinct(user.id)', 'rate()'])(
  'does not add overflow for %s',
  (aggregation) => {
    const query = { ...source, queries: [{ ...source.queries[0], aggregation }] };
    const rows = [row('a', 5), row('b', 8)];
    expect(rankedBars(query, { rows, ordered: true }, 'total', 1, false)).toMatchObject({
      other: undefined,
      hidden: 1,
      truncated: false,
    });
  }
);

it('accepts a direct quoted-field sum but does not treat formulas as additive', () => {
  const query: DashboardQueryDoc = {
    ...source,
    queries: [{ ...source.queries[0], aggregation: 'SUM ( "attributes.size(bytes)" )' }],
    formulas: [{ name: 'adjusted', expression: 'total / 100', unit: '%' }],
    output: ['adjusted', 'total', 'adjusted'],
  };
  const rows = [
    { group: 'service.name=a', values: { total: 5, adjusted: 0.05 } },
    { group: 'service.name=b', values: { total: -8, adjusted: -0.08 } },
  ];
  expect(barsMeasures(query)).toEqual(['adjusted', 'total']);
  expect(barsMeasures({ ...query, output: [] })).toEqual(['adjusted']);
  expect(rankedBars(query, { rows, ordered: true }, 'total', 1, false)).toMatchObject({
    other: -8,
  });
  expect(rankedBars(query, { rows, ordered: true }, 'adjusted', 1, false)).toMatchObject({
    other: undefined,
    hidden: 1,
  });
});

it('ranks each scalar measure by signed value and keeps server order for ties', () => {
  const query = { ...source, result: 'scalar' as const, output: ['total', 'other'] };
  const rows = [
    { ...row('a', -7), values: { total: -7, other: 12 } },
    { ...row('b', 0), values: { total: 0, other: -2 } },
    { ...row('c', 0), values: { total: 0, other: 0 } },
  ];
  expect(rankedBars(query, { rows, ordered: false }, 'total', 5, false)).toMatchObject({
    visible: [
      { value: 0, key: 'service.name=b' },
      { value: 0, key: 'service.name=c' },
      { value: -7 },
    ],
  });
  expect(rankedBars(query, { rows, ordered: false }, 'other', 5, false)).toMatchObject({
    visible: [{ value: 12 }, { value: 0 }, { value: -2 }],
  });
});

it('decodes literal multikey labels and distinguishes ungrouped and malformed results', () => {
  const result = {
    ordered: true,
    rows: [{ group: String.raw`http.route=/a\|b\=c\\d\||region=x\=y`, values: { total: 1 } }],
  };
  expect(rankedBars(source, result, 'total', 2, false)).toMatchObject({
    visible: [
      {
        fields: [
          ['http.route', '/a|b=c\\d|'],
          ['region', 'x=y'],
        ],
      },
    ],
  });
  expect(
    rankedBars(
      source,
      { ordered: true, rows: [{ group: '', values: { total: 1 } }] },
      'total',
      2,
      false
    )
  ).toEqual({ kind: 'ungrouped' });
  expect(
    rankedBars(source, { ...result, rows: [{ group: 'route=a|', values: {} }] }, 'total', 2, false)
  ).toBeNull();
  expect(rankedBars(source, { ...result, ordered: false }, 'total', 2, false)).toBeNull();
});

it('labels a repeated saved grouping field once', () => {
  const rows = [{ group: 'http.route=api|http.route=api', values: { total: 1 } }];
  expect(rankedBars(source, { ordered: true, rows }, 'total', 2, false)).toMatchObject({
    visible: [{ fields: [['http.route', 'api']] }],
  });
});
