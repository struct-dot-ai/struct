import { describe, expect, it } from 'vitest';
import { readRawRows, starterSpans } from './spans';

describe('starterSpans', () => {
  it('reads raw span rows over the range with the span list’s columns, newest first, 100 at most', () => {
    expect(JSON.stringify(starterSpans({ last: '1h' }))).toBe(
      JSON.stringify({
        version: 'struct-condition/1',
        kind: 'query',
        range: { last: '1h' },
        result: 'raw',
        queries: [
          {
            name: 'spans',
            signal: 'traces',
            select: [
              'timestamp',
              'service.name',
              'span.name',
              'kind',
              'status',
              'duration',
              'trace_id',
              'span_id',
            ],
            limit: 100,
          },
        ],
      })
    );
  });
});

describe('readRawRows', () => {
  it('reads the rows, whether more matched and the next cursor, and nothing from another payload', () => {
    const rows = [
      { id: 'r1', fields: { timestamp: '2026-12-13T21:41:44.239036Z' }, locator: 'l1' },
    ];
    expect(readRawRows({ rows, ordered: true })).toEqual({
      rows,
      truncated: false,
      cursor: undefined,
    });
    expect(readRawRows({ rows: [], ordered: true })).toEqual({
      rows: [],
      truncated: false,
      cursor: undefined,
    });
    expect(readRawRows({ rows, truncated: true, nextCursor: 'c2' })).toEqual({
      rows,
      truncated: true,
      cursor: 'c2',
    });
    for (const payload of [
      null,
      [],
      { rows: null },
      { rows: [{ fields: {} }] },
      { rows: [{ id: 'r1', fields: null }] },
      { points: [] },
    ]) {
      expect(readRawRows(payload)).toBeNull();
    }
  });
});
