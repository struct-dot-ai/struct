import { afterEach, expect, it, vi } from 'vitest';
import { timeLabel, utcMoment, utcStamp } from './viewer-time';

afterEach(() => vi.useRealTimers());

it('shows times in UTC, with the year only for a time in another year', () => {
  vi.useFakeTimers({ now: new Date('2026-12-08T12:00:00Z') });
  expect(utcStamp('2026-12-08T08:52:00Z')).toBe('Dec 8, 08:52');
  expect(timeLabel({ from: '2020-01-01T00:00:00Z', to: '2020-01-01T01:00:00Z' })).toBe(
    'Jan 1, 2020, 00:00 – Jan 1, 2020, 01:00 UTC'
  );
  expect(timeLabel({ range: '3h' })).toBe('Last 3h');
  expect(utcMoment('2026-12-08T08:52:00Z')).toBe('Dec 8, 2026, 08:52 UTC');
  expect([utcStamp('not a time'), utcMoment(undefined)]).toEqual(['', '']);
});
