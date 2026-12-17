import { describe, expect, it } from 'vitest';
import { levelOf } from './log-rows';
import {
  detailKey,
  keepListed,
  LIVE_PAGES,
  NEARBY_MOST,
  nearbyDocuments,
  nearbyLimit,
  rangeInstant,
} from './logs-documents';

describe('Nearby’s split', () => {
  it('cuts a log’s time to the microsecond, in UTC', () => {
    expect(rangeInstant('2026-12-09T10:05:00.1234Z')).toBe('2026-12-09T10:05:00.123400Z');
    expect(rangeInstant('2026-12-09T10:05:00.123456789Z')).toBe('2026-12-09T10:05:00.123456Z');
    expect(rangeInstant('2026-12-09T10:05:00Z')).toBe('2026-12-09T10:05:00.000000Z');
    expect(rangeInstant('2026-12-09T12:05:00.5+02:00')).toBe('2026-12-09T10:05:00.500000Z');
    expect(rangeInstant('not a time')).toBeNull();
  });

  it('reads a log earlier in the same millisecond before the selected one, in one order by id', () => {
    const { before, after } = nearbyDocuments(
      "service.name = 'checkout'",
      'b',
      '2026-12-09T10:05:00.123400Z',
      4,
      4
    );
    // A log at .123200 is before .123400: the millisecond (.123) would have put it after.
    expect(before.range).toEqual({
      start: '2026-12-09T09:05:00.123Z',
      end: '2026-12-09T10:05:00.123400Z',
    });
    expect(after.range).toEqual({
      start: '2026-12-09T10:05:00.123400Z',
      end: '2026-12-09T11:05:00.123Z',
    });
    expect(before.queries).toEqual([
      expect.objectContaining({
        order: [
          { by: 'timestamp', direction: 'desc' },
          { by: 'id', direction: 'desc' },
        ],
      }),
    ]);
    expect(after.queries).toEqual([
      expect.objectContaining({
        filter: "service.name = 'checkout' AND id != 'b'",
        order: [
          { by: 'timestamp', direction: 'asc' },
          { by: 'id', direction: 'asc' },
        ],
      }),
    ]);
  });
});

describe('a log’s level', () => {
  it('reads a missing severity number as none, so the word decides', () => {
    const row = (fields: Record<string, unknown>) => ({ id: 'a', fields });
    expect(levelOf(row({ severity_text: 'ERROR', severity_number: null }))).toEqual({
      word: 'ERROR',
      error: true,
    });
    expect(levelOf(row({ severity_text: 'INFO', severity_number: null }))).toEqual({
      word: 'INFO',
      error: false,
    });
    expect(levelOf(row({ severity_text: 'INFO', severity_number: 17 }))).toEqual({
      word: 'INFO',
      error: true,
    });
  });
});

describe('Nearby’s limit', () => {
  it('grows by 5 a step and stops at the 1,000 rows a query may ask for', () => {
    expect([0, 1, 2].map(nearbyLimit)).toEqual([4, 9, 14]);
    expect(nearbyLimit(199)).toBe(999);
    expect(nearbyLimit(200)).toBe(NEARBY_MOST);
    expect(nearbyLimit(500)).toBe(1_000);
  });
});

describe('Live’s bounds', () => {
  it('follows enough pages of 100 to hold the 240 new logs it keeps', () => {
    expect(LIVE_PAGES).toBe(3);
  });
});

describe('a log’s own reads', () => {
  it('keep only the reads of logs the list still holds', () => {
    const at = '2026-12-09T10:05:00.123400Z';
    const kept = detailKey({ id: 'b', fields: { timestamp: at } }) ?? '';
    const gone = detailKey({ id: 'a', fields: { timestamp: at } }) ?? '';
    expect(kept).toBe(JSON.stringify(['b', at]));
    expect(detailKey({ id: 'c', fields: { timestamp: 'not a time' } })).toBeNull();
    expect(keepListed({ [kept]: 1, [gone]: 2 }, new Set([kept]))).toEqual({ [kept]: 1 });
  });
});
