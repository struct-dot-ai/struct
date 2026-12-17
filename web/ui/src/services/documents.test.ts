import { describe, expect, it } from 'vitest';
import {
  inventoryDocument,
  isTruncated,
  readSeries,
  readTable,
  servicesTableDocument,
  sparklinesDocument,
  stepFor,
} from './documents';

const HOUR = 60 * 60 * 1000;
const range = { from: Date.parse('2026-12-08T07:00:00Z'), to: Date.parse('2026-12-08T08:00:00Z') };

describe('service documents', () => {
  it('reads requests, errors and p95 per service over the fixed window, the 1,000 busiest', () => {
    const document = servicesTableDocument(range);
    expect(document).toMatchObject({
      result: 'table',
      range: { start: '2026-12-08T07:00:00.000Z', end: '2026-12-08T08:00:00.000Z' },
      output: ['requests', 'error_rate', 'p95'],
      formulas: [{ name: 'error_rate', expression: 'errors / requests * 100', unit: '%' }],
    });
    expect(document.queries).toEqual([
      expect.objectContaining({
        name: 'requests',
        aggregation: 'rate()',
        filter: "kind IN ('server', 'consumer')",
        groupBy: ['service.name'],
        order: [{ by: 'requests', direction: 'desc' }],
        limit: 1000,
      }),
      expect.objectContaining({
        name: 'errors',
        filter: "kind IN ('server', 'consumer') AND status = 'error'",
      }),
      expect.objectContaining({ name: 'p95', aggregation: 'p95(duration)' }),
    ]);
    const [, ...rest] = document.queries as Array<Record<string, unknown>>;
    expect(rest.every((query) => query.limit === undefined)).toBe(true);
  });

  it('reads the error share of the named services only, quoted, in at most 60 steps', () => {
    const document = sparklinesDocument(["checkout's", 'api'], range);
    expect(document).toMatchObject({ result: 'time_series', step: '1m', output: ['error_rate'] });
    expect(document.queries).toEqual([
      expect.objectContaining({
        name: 'requests',
        filter:
          "(service.name = 'checkout\\'s' OR service.name = 'api') AND kind IN ('server', 'consumer')",
        groupBy: ['service.name'],
      }),
      expect.objectContaining({ name: 'errors' }),
    ]);
  });

  it('picks the finest step that still fits the buckets', () => {
    expect(stepFor(range, 60)).toBe('1m');
    expect(stepFor(range, 6)).toBe('10m');
    expect(stepFor({ from: 0, to: 7 * 24 * HOUR }, 120)).toBe('3h');
  });

  it('finds every service that sent spans in 7 days, with or without a version', () => {
    expect(inventoryDocument().queries).toEqual([
      {
        name: 'spans',
        signal: 'traces',
        aggregation: 'count()',
        groupBy: ['service.name'],
        order: [{ by: 'spans', direction: 'desc' }],
        limit: 1000,
      },
    ]);
    expect(inventoryDocument().range).toEqual({ last: '7d' });
    expect(isTruncated({ rows: [], truncated: true })).toBe(true);
    expect(isTruncated({ rows: [] })).toBe(false);
  });
});

describe('reading answers', () => {
  it('reads group values back as Struct QL escapes them: \\, | and =', () => {
    // The answer's text is `service.name=a\\b\|c\=d`: the name `a\b|c=d`.
    const [row] = readTable({ rows: [{ group: 'service.name=a\\\\b\\|c\\=d', values: {} }] });
    expect(row.group).toEqual({ 'service.name': 'a\\b|c=d' });
    const series = readSeries(
      {
        points: [
          {
            bucket: '2026-12-08T07:00:00Z',
            group: 'service.name=checkout\\=blue',
            values: { error_rate: 1 },
          },
        ],
      },
      ['service.name']
    );
    expect([...series.keys()]).toEqual(['checkout=blue']);
  });

  it('reads table rows and time series points, oldest first', () => {
    expect(
      readTable({ rows: [{ group: 'service.name=api', values: { requests: 2, p95: null } }] })
    ).toEqual([{ group: { 'service.name': 'api' }, values: { requests: 2, p95: null } }]);
    const series = readSeries(
      {
        points: [
          { bucket: '2026-12-08T07:05:00Z', group: 'service.name=api', values: { error_rate: 1 } },
          {
            bucket: '2026-12-08T07:00:00Z',
            group: 'service.name=api',
            values: { error_rate: null },
          },
        ],
      },
      ['service.name']
    );
    expect(
      series
        .get('api')
        ?.get('error_rate')
        ?.map(({ value }) => value)
    ).toEqual([null, 1]);
  });

  it('reads nothing from an answer it does not recognise', () => {
    expect(readTable(null)).toEqual([]);
    expect(readTable({ rows: [{ values: { requests: 1 } }] })).toEqual([]);
    expect(readSeries({ points: [{ bucket: 'not a time', values: { error_rate: 1 } }] }).size).toBe(
      0
    );
  });
});
