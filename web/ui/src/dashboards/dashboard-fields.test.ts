import { expect, it } from 'vitest';
import type { DashboardQueryDoc } from './dashboard-v1';
import { dashboardFields } from './dashboard-fields';

const query = {
  kind: 'query',
  result: 'fields',
  queries: [{ name: 'discovery', signal: 'logs' }],
} satisfies DashboardQueryDoc;

it('takes field order from the effective output and keeps returned value order and literal text', () => {
  const selected: DashboardQueryDoc = {
    ...query,
    output: ['chosen'],
    queries: [
      { name: 'decoy', signal: 'logs', select: ['body'] },
      { name: 'chosen', signal: 'logs', limit: 3, select: ['service', 'route'] },
    ],
  };
  const result = {
    matched: 20,
    fields: {
      body: ['decoy'],
      route: ['[cart](https://example.test)', '17'],
      service: ['checkout'],
    },
    top: {
      service: [{ value: 'checkout', count: 8, share: 0.4 }],
      route: [
        { value: 'not-in-fields', count: 19, share: 0.95 },
        { value: '17', count: 4, share: 0.2 },
        { value: '[cart](https://example.test)', count: 5, share: 0.25 },
      ],
    },
  };

  expect(dashboardFields(selected, result, 1)).toEqual([
    { name: 'service', values: [{ value: 'checkout', count: 8, share: 0.4 }] },
    { name: 'route', values: [{ value: '[cart](https://example.test)', count: 5, share: 0.25 }] },
  ]);
  expect(dashboardFields(selected, result, 20)?.[1]?.values).toHaveLength(2);
});

it('distinguishes an omitted field from an empty list and never infers missing statistics', () => {
  const selected: DashboardQueryDoc = {
    ...query,
    queries: [{ ...query.queries[0], select: ['route', 'absent', 'empty'] }],
  };
  expect(
    dashboardFields(
      selected,
      {
        fields: { route: ['00', '17', 'no metadata'], empty: [] },
        matched: 100,
        top: {
          route: [
            { value: '00', count: 0, share: '0' },
            { value: '17', count: 1.5, share: 0.01 },
          ],
          absent: [{ value: 'not in fields', count: 12, share: 0.12 }],
        },
      },
      5
    )
  ).toEqual([
    {
      name: 'route',
      values: [{ value: '00', count: 0 }, { value: '17', share: 0.01 }, { value: 'no metadata' }],
    },
    { name: 'absent', values: null },
    { name: 'empty', values: [] },
  ]);
});

it('supports values-only fields without parsing values, and refuses a malformed value map', () => {
  expect(dashboardFields(query, { fields: { b: ['false', '01'], a: [] } }, 5)).toEqual([
    { name: 'b', values: [{ value: 'false' }, { value: '01' }] },
    { name: 'a', values: [] },
  ]);
  expect(dashboardFields(query, { fields: { a: [12] } }, 5)).toBeNull();
  expect(dashboardFields(query, { fields: [] }, 5)).toBeNull();
});
