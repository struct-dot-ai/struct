import { describe, expect, it } from 'vitest';
import { formatCount } from './format';
import {
  INVENTORY_LOOKBACK_SECONDS,
  readServiceArrivals,
  signalEntries,
  signalsSummary,
  signalsWindowFor,
} from './signals';

describe('signals', () => {
  it('matches relative ranges between 1m and 30d and falls back to 7d otherwise', () => {
    const cases = [
      ['1m', 60, 'last 1 minute'],
      ['1h', 3600, 'last 1 hour'],
      ['7d', INVENTORY_LOOKBACK_SECONDS, 'last 7 days'],
      ['30d', 30 * 86_400, 'last 30 days'],
      ['2w', 14 * 86_400, 'last 2 weeks'],
    ] as const;
    for (const [range, sinceSeconds, longLabel] of cases) {
      const want = { sinceSeconds, shortLabel: `last ${range}`, longLabel, matchesRange: true };
      expect(signalsWindowFor({ range })).toEqual(want);
    }
    const fallback = {
      sinceSeconds: INVENTORY_LOOKBACK_SECONDS,
      shortLabel: 'last 7d',
      longLabel: 'last 7 days',
      matchesRange: false,
    };
    const bad = [
      { from: '2026-12-28T08:00:00Z', to: '2026-12-28T09:00:00Z' },
      { range: '30s' },
      { range: 'invalid' },
    ];
    for (const state of bad) expect(signalsWindowFor(state)).toEqual(fallback);
  });

  it('reads traces, logs and metrics counts and ignores invalid entries', () => {
    const s = (count: number) => ({ lastSeenAt: '2026-12-29T09:00:00Z', count });
    const parsed = readServiceArrivals({
      since: '2026-12-22T09:00:00Z',
      truncated: true,
      services: [
        { serviceName: 'example-api', traces: s(12450), logs: s(3100), metrics: s(9640) },
        { serviceName: 'struct-ingest', traces: null, logs: null, metrics: s(4820) },
        { serviceName: 'audit-logger', traces: null, logs: s(0), metrics: s(-1) },
        { serviceName: '', metrics: s(1) },
        null,
      ],
    });
    expect(parsed.names).toEqual(['example-api', 'struct-ingest', 'audit-logger']);
    expect(parsed.truncated).toBe(true);
    expect(Object.fromEntries(parsed.byService)).toEqual({
      'example-api': { traces: 12450, logs: 3100, metrics: 9640 },
      'struct-ingest': { metrics: 4820 },
      'audit-logger': { logs: 0 },
    });
    const empty = { names: [], byService: new Map(), truncated: false };
    for (const bad of [null, { services: 'bad' }]) expect(readServiceArrivals(bad)).toEqual(empty);
  });

  it('formats compact counts and full-precision tooltips', () => {
    const want = '0 42 999 1K 4.8K 12.5K 1.5M'.split(' ');
    expect([0, 42, 999, 1000, 4820, 12450, 1_500_000].map(formatCount)).toEqual(want);
    expect([null, undefined, Number.NaN].map(formatCount)).toEqual(['–', '–', '–']);
    const win = signalsWindowFor({ range: '1h' });
    expect(signalEntries({ metrics: 4820, traces: 12450 })).toEqual([
      { key: 'traces', label: 'Traces', count: 12450 },
      { key: 'metrics', label: 'Metrics', count: 4820 },
    ]);
    const both = 'Traces: 12,450 · Metrics: 4,820 (last 1 hour)';
    expect(signalsSummary({ traces: 12450, metrics: 4820 }, win)).toBe(both);
    expect(signalsSummary(undefined, win)).toBe('No telemetry records in the last 1 hour');
    const unavail = 'Signal counts unavailable (last 1 hour; response truncated at 1,000 services)';
    expect(signalsSummary(undefined, win, true)).toBe(unavail);
  });
});
