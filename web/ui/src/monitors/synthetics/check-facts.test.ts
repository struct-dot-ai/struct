import { describe, expect, it } from 'vitest';
import {
  checkStateOf,
  lastRunText,
  matchesSearch,
  ranNowText,
  requestText,
  sortChecks,
  stoppedSince,
  openFiringsOf,
} from './check-facts';
import {
  noRunsYet,
  readRunSlots,
  runsDocument,
  runsLabel,
  runsStart,
  RUN_SLOTS,
  SLOT,
} from './check-runs';
import type { Monitor } from '../models';
import type { SyntheticMonitor } from './models';

const MINUTE = 60_000;
const NOW = Date.parse('2026-12-08T14:40:00Z');
const ago = (minutes: number) => new Date(NOW - minutes * MINUTE).toISOString();

function check(overrides: Partial<SyntheticMonitor> = {}): SyntheticMonitor {
  return {
    id: 'c1',
    name: 'Checkout API health',
    url: 'https://api.example.com/health',
    method: 'GET',
    headers: {},
    intervalSeconds: 60,
    timeoutSeconds: 10,
    assertions: { statuses: ['2xx'] },
    locations: ['us-west'],
    enabled: true,
    alertMonitorId: 'r1',
    severity: 'critical',
    consecutiveFailures: 0,
    nextRunAt: new Date(NOW + 30_000).toISOString(),
    lastRunAt: ago(0.5),
    lastStatusCode: 200,
    lastDurationMs: 140,
    createdAt: ago(60 * 24),
    updatedAt: ago(60),
    ...overrides,
  };
}

function rule(overrides: Partial<Monitor> = {}): Monitor {
  return {
    id: 'r1',
    name: 'Synthetic monitor: Checkout API health',
    severity: 'critical',
    sourceType: 'condition',
    sourceConfig: {},
    evaluationWindowSeconds: 120,
    cadenceSeconds: 60,
    forSeconds: 0,
    enabled: true,
    currentState: 'inactive',
    nextEvalAt: ago(0),
    createdAt: ago(60 * 24),
    updatedAt: ago(60),
    kind: 'synthetic',
    ...overrides,
  } as Monitor;
}

describe('checkStateOf', () => {
  it('says Off for a check that is off, whatever its rule says', () => {
    const state = checkStateOf(check({ enabled: false }), rule({ currentState: 'firing' }), NOW);
    expect(state).toMatchObject({ look: 'off', word: 'Off' });
  });

  it('follows its alert rule when it fires, with the failed runs in a row', () => {
    const state = checkStateOf(
      check({ consecutiveFailures: 4 }),
      rule({ currentState: 'firing' }),
      NOW
    );
    expect(state).toEqual({ look: 'firing', word: 'Firing', note: 'failed 4 runs in a row' });
  });

  it('says Can’t run with how long there was no run once its next run is 3 minutes late', () => {
    const late = check({ intervalSeconds: 300, lastRunAt: ago(42), nextRunAt: ago(37) });
    expect(stoppedSince(late, NOW)).toBe(NOW - 42 * MINUTE);
    expect(checkStateOf(late, rule(), NOW)).toEqual({
      look: 'cantrun',
      word: 'Can’t run',
      note: 'no run for 42 min',
    });
    expect(lastRunText(late, NOW)).toBe('42 min ago');
    // Two minutes late is still on time.
    expect(stoppedSince(check({ nextRunAt: ago(2) }), NOW)).toBeNull();
  });

  it('says Failing from the runs alone when it has no alert, red once 2 runs in a row failed', () => {
    const once = checkStateOf(
      check({ alertMonitorId: null, consecutiveFailures: 1 }),
      undefined,
      NOW
    );
    expect(once).toEqual({ look: 'pending', word: 'Failing', note: 'failed 1 run in a row' });
    const twice = checkStateOf(
      check({ alertMonitorId: null, consecutiveFailures: 2 }),
      undefined,
      NOW
    );
    expect(twice.look).toBe('firing');
  });

  it('says No run yet for a new check, and OK after a pass', () => {
    const fresh = check({
      lastRunAt: null,
      nextRunAt: null,
      updatedAt: ago(0.2),
      createdAt: ago(0.2),
    });
    expect(checkStateOf(fresh, rule(), NOW).word).toBe('No run yet');
    expect(lastRunText(fresh, NOW)).toBe('Due within a minute');
    expect(checkStateOf(check(), rule(), NOW)).toEqual({ look: 'ok', word: 'OK', note: null });
    expect(lastRunText(check(), NOW)).toBe('200 in 140 ms');
  });

  it('puts its alert’s firing or recovery before a silence or the rule’s health', () => {
    const until = new Date(NOW + 30 * MINUTE).toISOString();
    expect(
      checkStateOf(check(), rule({ currentState: 'recovering', silencedUntil: until }), NOW)
    ).toEqual({ look: 'recovering', word: 'Recovering', note: null });
    const unhealthy = rule({
      currentState: 'firing',
      health: { state: 'unhealthy' } as Monitor['health'],
    });
    expect(checkStateOf(check({ consecutiveFailures: 2 }), unhealthy, NOW)).toEqual({
      look: 'firing',
      word: 'Firing',
      note: 'failed 2 runs in a row',
    });
  });

  it('shows its rule’s silence when its runs pass', () => {
    const until = new Date(NOW + 30 * MINUTE).toISOString();
    const state = checkStateOf(check(), rule({ silencedUntil: until }), NOW);
    expect(state).toMatchObject({ look: 'silenced', word: 'Silenced', note: 'until 15:10' });
  });
});

describe('the Synthetics table', () => {
  it('sorts firing and failing checks first, then by name', () => {
    const rows = ['OK b', 'Off a', 'Firing c', 'OK a'].map((name) => ({
      check: check({ name }),
      state: checkStateOf(
        check({ enabled: !name.startsWith('Off') }),
        rule({ currentState: name.startsWith('Firing') ? 'firing' : 'inactive' }),
        NOW
      ),
    }));
    expect(sortChecks(rows).map((row) => row.check.name)).toEqual([
      'Firing c',
      'OK a',
      'OK b',
      'Off a',
    ]);
  });

  it('searches the name and the URL, and shows the request without its scheme', () => {
    expect(matchesSearch(check(), 'API.EXAMPLE')).toBe(true);
    expect(matchesSearch(check(), 'checkout')).toBe(true);
    expect(matchesSearch(check(), 'docs')).toBe(false);
    expect(requestText(check({ method: 'HEAD' }))).toBe('HEAD api.example.com/health');
  });

  it('writes Run now’s line', () => {
    const at = NOW - 10 * MINUTE;
    expect(
      ranNowText({ passed: true, attempts: 1, statusCode: 200, durationSeconds: 0.12 }, at, NOW)
    ).toBe('Ran now, 14:30: passed. 200 in 120 ms, 1 try');
    expect(
      ranNowText(
        {
          passed: false,
          attempts: 2,
          statusCode: null,
          durationSeconds: 10,
          errorType: 'timeout',
          error: 'no answer within 10 s',
        },
        at,
        NOW
      )
    ).toBe('Ran now, 14:30: failed. No answer in 10.0 s, 2 tries. No answer within 10 s');
  });
});

describe('the last 24 hours', () => {
  it('reads the least success of each half-hour by check, a gap as no run', () => {
    const start = runsStart(NOW);
    expect(start).toBe(Date.parse('2026-12-07T15:00:00Z'));
    const doc = runsDocument(start, NOW);
    expect(doc.queries[0]).toMatchObject({
      metric: { metric: 'synthetic.monitor.success', time: 'min', space: 'min' },
      groupBy: ['resource.struct.synthetic.monitor_id'],
    });
    const iso = (slot: number) => new Date(start + slot * SLOT).toISOString();
    const slots = readRunSlots(
      {
        points: [
          // The server's group, as it answers: "<group key>=<check id>".
          { bucket: iso(0), group: 'resource.struct.synthetic.monitor_id=c1', value: 1 },
          { bucket: iso(46), group: 'resource.struct.synthetic.monitor_id=c1', value: 0 },
          { bucket: iso(47), group: ['c1'], value: 1 },
          { bucket: iso(-1), group: ['c1'], value: 0 },
          { bucket: iso(3), group: ['c2'], value: null },
        ],
      },
      start
    );
    const c1 = slots.get('c1') ?? [];
    expect(c1).toHaveLength(RUN_SLOTS);
    expect([c1[0], c1[1], c1[46], c1[47]]).toEqual(['passed', 'none', 'failed', 'passed']);
    expect(slots.has('c2')).toBe(false);
    expect(runsLabel(c1)).toBe(
      'Last 24 hours: 1 half-hour with a failed run, 2 with only passes, 45 with no run'
    );
    expect(runsLabel(undefined)).toBe('Last 24 hours: no run');
  });

  it('reads a workspace whose metrics have no run yet as no run, and any other refusal as a failure', () => {
    expect(
      noRunsYet([
        "queries[runs].metric: unknown metric 'synthetic.monitor.success'; use describe_telemetry with signal metrics to list metrics",
      ])
    ).toBe(true);
    const unknownId =
      "queries[runs].groupBy: unknown field 'resource.struct.synthetic.monitor_id' for metrics; did you mean …";
    expect(noRunsYet([unknownId])).toBe(true);
    expect(noRunsYet([unknownId, "queries[runs].step: unknown step '7m'"])).toBe(false);
    expect(noRunsYet(["queries[runs].groupBy: unknown field 'resource.x' for metrics"])).toBe(
      false
    );
    expect(noRunsYet(undefined)).toBe(false);
  });
});

describe('openFiringsOf', () => {
  const firing = { id: 'f1', monitorId: 'r1', startedAt: '2026-12-08T10:00:00Z' } as never;

  it('knows a rule has none only from a read that was not cut short', () => {
    expect(openFiringsOf({ firings: [firing], complete: false }, 'r1')).toEqual([firing]);
    expect(openFiringsOf({ firings: [firing], complete: true }, 'r2')).toEqual([]);
    expect(openFiringsOf({ firings: [firing], complete: false }, 'r2')).toBeUndefined();
    expect(openFiringsOf(undefined, 'r1')).toBeUndefined();
    expect(openFiringsOf({ firings: [firing], complete: true }, null)).toBeUndefined();
  });
});
