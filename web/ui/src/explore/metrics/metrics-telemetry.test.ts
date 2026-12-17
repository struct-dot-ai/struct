import { describe, expect, it } from 'vitest';
import type { ExploreFailure, ExploreResult } from '../../telemetry/explore-results';
import { runOutcome } from './metrics-telemetry';

const busy: ExploreFailure = { messages: ['Telemetry is busy'], retryIn: 30, status: 503 };

describe('the outcome a Metrics run reports', () => {
  it('reports what it drew, a refusal with its status, and an answer the tab can’t show', () => {
    const drawn: ExploreResult = {
      kind: 'time_series',
      points: [
        { bucket: '2026-11-28T10:58:00Z', group: 'http.route=/a', values: { A: 2, B: null } },
        { bucket: '2026-11-28T10:59:00Z', group: 'http.route=/b', values: { A: 4, B: null } },
      ],
    } as unknown as ExploreResult;
    expect(runOutcome(undefined, drawn)).toEqual({ outcome: 'drawn', series: 2, points: 2 });
    expect(
      runOutcome(undefined, { kind: 'time_series', points: [] } as unknown as ExploreResult)
    ).toEqual({ outcome: 'empty', series: 0, points: 0 });
    expect(runOutcome({ failure: busy }, drawn)).toEqual({
      outcome: 'failed',
      series: 0,
      points: 0,
      status: 503,
    });
    expect(runOutcome(undefined, { kind: 'unsupported', message: 'rows' })).toEqual({
      outcome: 'failed',
      series: 0,
      points: 0,
      status: 200,
    });
    expect(runOutcome(undefined, undefined)).toBeNull();
  });

  it('reports nothing for a run the page held for another read’s delay: it sent nothing', () => {
    expect(runOutcome({ failure: { ...busy, held: true } }, undefined)).toBe('held');
  });
});
