import { describe, expect, it } from 'vitest';
import { formatCount } from './format';
import {
  INVENTORY_LOOKBACK_SECONDS,
  readServiceArrivals,
  signalEntries,
  signalsSummary,
  signalsWindowFor,
} from './signals';

describe('signalsWindowFor', () => {
  it('matches relative ranges between 1m and 30d and falls back to 7d otherwise', () => {
    for (const [range, sinceSeconds, longLabel] of [
      ['1m', 60, 'last 1 minute'],
      ['1h', 3600, 'last 1 hour'],
      ['7d', INVENTORY_LOOKBACK_SECONDS, 'last 7 days'],
      ['30d', 30 * 86_400, 'last 30 days'],
      ['2w', 14 * 86_400, 'last 2 weeks'],
    ] as const) {
      expect(signalsWindowFor({ range })).toEqual({
        sinceSeconds,
        shortLabel: `last ${range}`,
        longLabel,
        matchesRange: true,
      });
    }
    const fallback = {
      sinceSeconds: INVENTORY_LOOKBACK_SECONDS,
      shortLabel: 'last 7d',
      longLabel: 'last 7 days',
      matchesRange: false,
    };
    expect(signalsWindowFor({ from: '2026-12-28T08:00:00Z', to: '2026-12-28T09:00:00Z' })).toEqual(
      fallback
    );
    expect(signalsWindowFor({ range: '30s' })).toEqual(fallback);
    expect(signalsWindowFor({ range: 'invalid' })).toEqual(fallback);
  });
});

describe('readServiceArrivals', () => {
  it('reads traces, logs and metrics counts and ignores invalid entries', () => {
    const seen = (count: number) => ({ lastSeenAt: '2026-12-29T09:00:00Z', count });
    const parsed = readServiceArrivals({
      since: '2026-12-22T09:00:00Z',
      truncated: true,
      services: [
        { serviceName: 'example-api', traces: seen(12450), logs: seen(3100), metrics: seen(9640) },
        { serviceName: 'struct-ingest', traces: null, logs: null, metrics: seen(4820) },
        { serviceName: 'audit-logger', traces: null, logs: seen(0), metrics: seen(-1) },
        { serviceName: '', metrics: seen(1) },
        null,
      ],
    });
    expect(parsed.names).toEqual(['example-api', 'struct-ingest', 'audit-logger']);
    expect(parsed.truncated).toBe(true);
    expect(parsed.byService.get('example-api')).toEqual({
      traces: 12450,
      logs: 3100,
      metrics: 9640,
    });
    expect(parsed.byService.get('struct-ingest')).toEqual({ metrics: 4820 });
    expect(parsed.byService.get('audit-logger')).toEqual({ logs: 0 });
    expect(readServiceArrivals(null)).toEqual({
      names: [],
      byService: new Map(),
      truncated: false,
    });
    expect(readServiceArrivals({ services: 'bad' })).toEqual({
      names: [],
      byService: new Map(),
      truncated: false,
    });
  });
});

describe('signal formatting', () => {
  it('formats compact counts and full-precision tooltips', () => {
    expect([0, 42, 999, 1000, 4820, 12450, 1_500_000].map(formatCount)).toEqual([
      '0',
      '42',
      '999',
      '1K',
      '4.8K',
      '12.5K',
      '1.5M',
    ]);
    expect([null, undefined, Number.NaN].map(formatCount)).toEqual(['–', '–', '–']);

    const win = signalsWindowFor({ range: '1h' });
    expect(signalEntries({ metrics: 4820, traces: 12450 })).toEqual([
      { key: 'traces', label: 'Traces', count: 12450 },
      { key: 'metrics', label: 'Metrics', count: 4820 },
    ]);
    expect(signalsSummary({ traces: 12450, metrics: 4820 }, win)).toBe(
      'Traces: 12,450 · Metrics: 4,820 (last 1 hour)'
    );
    expect(signalsSummary(undefined, win)).toBe('No telemetry records in the last 1 hour');
    expect(signalsSummary(undefined, win, true)).toBe(
      'Signal counts unavailable (last 1 hour; response truncated at 1,000 services)'
    );
  });
});
