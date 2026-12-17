import { describe, expect, it } from 'vitest';
import { axisLabels, chartScale, levelLabelBottoms, linePath } from './slo-chart';
import {
  alertStateOf,
  budgetView,
  burnText,
  goodWhenText,
  objectiveSentence,
  sloRows,
  sloStateOf,
  sloSummaryLine,
  type AlertHealth,
} from './slo-view';
import type { SloAlert } from '../dashboards/models';
import type { SloBudget } from '../dashboards/models';
import type { SloSummary } from '../dashboards/models';

const NOW = Date.parse('2026-12-08T12:00:00Z');

function budget(overrides: Partial<SloBudget> = {}): SloBudget {
  return {
    asOf: '2026-12-08T12:00:00Z',
    windowStart: '2026-11-08T12:00:00Z',
    total: 86400,
    bad: 86,
    allowedBad: 432,
    attainedPercent: 99.9005,
    budgetLeftPercent: 80.1,
    burn1h: 0.2,
    burn6h: 0.2,
    exhaustedInSeconds: null,
    error: null,
    ...overrides,
  };
}

function alert(kind: 'fast' | 'slow', overrides: Partial<SloAlert> = {}): SloAlert {
  return {
    kind,
    monitorId: `m-${kind}`,
    name: `SLO Ledger: ${kind} burn`,
    severity: kind === 'fast' ? 'critical' : 'warning',
    burnRate: kind === 'fast' ? 14.4 : 6,
    budgetPercent: kind === 'fast' ? 2 : 5,
    longWindowSeconds: kind === 'fast' ? 3600 : 21600,
    shortWindowSeconds: kind === 'fast' ? 300 : 1800,
    cadenceSeconds: 300,
    enabled: true,
    state: 'inactive',
    silencedUntil: null,
    ...overrides,
  };
}

function slo(overrides: Partial<SloSummary> = {}): SloSummary {
  return {
    id: 's1',
    name: 'Ledger availability',
    service: 'ledger-api',
    filter: null,
    indicator: 'availability',
    latencyThresholdMs: null,
    targetPercent: 99.5,
    windowDays: 30,
    enabled: true,
    notificationGroupIds: ['g1'],
    alerts: [alert('fast'), alert('slow')],
    budget: budget(),
    ...overrides,
  };
}

describe('budgetView', () => {
  it('reads a budget with room left', () => {
    expect(budgetView(budget())).toMatchObject({
      known: true,
      left: '80%',
      over: null,
      out: false,
      attained: '99.9%',
      burn: '0.2×',
    });
  });

  it('says how far over a spent budget is, with the bar at zero', () => {
    const view = budgetView(budget({ budgetLeftPercent: -312.4, bad: 1780 }));
    expect(view).toMatchObject({ known: true, out: true, left: '0%', over: '312% over', bar: 0 });
  });

  it('never rounds a little left to 0%', () => {
    expect(budgetView(budget({ budgetLeftPercent: 0.3 })).left).toBe('<1%');
  });

  it('does not stand in a number for a failed read, or for nothing counted', () => {
    expect(
      budgetView(budget({ error: 'ClickHouse timed out', budgetLeftPercent: null }))
    ).toMatchObject({ known: false, failed: true, left: 'Could not read', burn: '–' });
    expect(budgetView(budget({ total: 0, bad: 0, budgetLeftPercent: null }))).toMatchObject({
      known: false,
      left: 'Nothing counted yet',
    });
    expect(budgetView(undefined)).toMatchObject({ known: false, left: '–' });
  });

  it('writes very large burns whole', () => {
    expect(burnText(40)).toBe('40.0×');
    expect(burnText(12345.6)).toBe('12,346×');
    expect(burnText(null)).toBe('–');
  });
});

describe('sloStateOf', () => {
  it('is Off when the SLO is off, whatever its alerts say', () => {
    expect(
      sloStateOf(slo({ enabled: false, alerts: [alert('fast', { state: 'firing' })] }), NOW)
    ).toEqual({
      state: 'off',
      note: null,
    });
  });

  it('takes the alert that needs attention first and names it', () => {
    expect(
      sloStateOf(slo({ alerts: [alert('fast'), alert('slow', { state: 'firing' })] }), NOW)
    ).toEqual({ state: 'firing', note: 'slow burn' });
    expect(
      sloStateOf(
        slo({ alerts: [alert('fast', { state: 'firing' }), alert('slow', { state: 'firing' })] }),
        NOW
      )
    ).toEqual({ state: 'firing', note: 'fast and slow burn' });
  });

  it('says until when both alerts are silenced', () => {
    const until = '2026-12-08T13:00:00Z';
    expect(
      sloStateOf(
        slo({
          alerts: [
            alert('fast', { silencedUntil: until }),
            alert('slow', { silencedUntil: until }),
          ],
        }),
        NOW
      )
    ).toEqual({ state: 'silenced', note: 'until 13:00' });
  });

  it('reads a missing alert monitor as one that cannot run', () => {
    expect(
      sloStateOf(slo({ alerts: [alert('fast', { monitorId: null }), alert('slow')] }), NOW).state
    ).toBe('cantrun');
  });

  it('puts a firing alert ahead of a missing one', () => {
    expect(
      sloStateOf(
        slo({ alerts: [alert('fast', { monitorId: null }), alert('slow', { state: 'firing' })] }),
        NOW
      )
    ).toEqual({ state: 'firing', note: 'slow burn' });
  });

  // The SLO read has no health; the monitors list does. Repeated failed checks leave the last
  // state as it was, inactive or firing.
  const broken =
    (...ids: string[]): AlertHealth =>
    (monitorId) =>
      ids.includes(monitorId) ? { state: 'unhealthy', failedChecksInARow: 3 } : undefined;

  it("says Can't run for a burn monitor that can't run, whatever its last state", () => {
    expect(alertStateOf(alert('fast'), NOW, broken('m-fast'))).toBe('cantrun');
    expect(alertStateOf(alert('fast', { state: 'firing' }), NOW, broken('m-fast'))).toBe('cantrun');
    expect(sloStateOf(slo(), NOW, broken('m-fast')).state).toBe('cantrun');
    expect(
      sloStateOf(
        slo({ alerts: [alert('fast', { state: 'firing' }), alert('slow')] }),
        NOW,
        broken('m-fast', 'm-slow')
      ).state
    ).toBe('cantrun');
    // Health not known yet: the last state.
    expect(alertStateOf(alert('fast', { state: 'firing' }), NOW)).toBe('firing');
  });

  it("puts a healthy firing or recovering alert ahead of one that can't run", () => {
    expect(
      sloStateOf(
        slo({ alerts: [alert('fast'), alert('slow', { state: 'firing' })] }),
        NOW,
        broken('m-fast')
      )
    ).toEqual({ state: 'firing', note: 'slow burn' });
    expect(
      sloStateOf(
        slo({ alerts: [alert('fast', { state: 'recovering' }), alert('slow')] }),
        NOW,
        broken('m-slow')
      )
    ).toEqual({ state: 'recovering', note: 'fast burn' });
  });
});

describe('sloRows', () => {
  const rows = sloRows(
    [
      slo({ id: 'a', name: 'B healthy', budget: budget({ budgetLeftPercent: 80 }) }),
      slo({ id: 'b', name: 'A over', budget: budget({ budgetLeftPercent: -20 }) }),
      slo({
        id: 'c',
        name: 'C failed',
        budget: budget({ error: 'down', budgetLeftPercent: null }),
      }),
      slo({ id: 'd', name: 'D low', budget: budget({ budgetLeftPercent: 5, burn1h: 40 }) }),
      slo({ id: 'e', name: 'E far over', budget: budget({ budgetLeftPercent: -300 }) }),
    ],
    '',
    NOW
  );

  it('puts the furthest over first, then the least left, and what cannot be read last', () => {
    expect(rows.map((row) => row.slo.id)).toEqual(['e', 'b', 'd', 'a', 'c']);
  });

  it('counts out of budget and burning fast, and says nothing when neither', () => {
    expect(sloSummaryLine(rows)).toBe('2 out of budget, 1 burning fast');
    expect(sloSummaryLine(rows.filter((row) => row.slo.id === 'a'))).toBeNull();
  });

  it("orders by health too: an SLO whose alert can't run reads so in its row", () => {
    const [row] = sloRows([slo()], '', NOW, (monitorId) =>
      monitorId === 'm-slow' ? { state: 'unhealthy' } : undefined
    );
    expect(row.state).toBe('cantrun');
  });

  it('searches names and services', () => {
    expect(sloRows([slo({ name: 'Login', service: 'auth-gateway' })], 'AUTH', NOW)).toHaveLength(1);
    expect(sloRows([slo({ name: 'Login', service: 'auth-gateway' })], 'ledger', NOW)).toHaveLength(
      0
    );
  });
});

describe('objectiveSentence', () => {
  it('says what a latency SLO counts', () => {
    expect(
      objectiveSentence(
        slo({
          indicator: 'latency',
          latencyThresholdMs: 500,
          targetPercent: 97,
          filter: "http.route = '/v1/entries'",
        })
      )
    ).toBe(
      "97% of requests to ledger-api where http.route = '/v1/entries' answer in at most 500 ms, over 30 days"
    );
  });

  it('counts a request of exactly the threshold as good, as the server does (duration > threshold is bad)', () => {
    expect(goodWhenText(slo({ indicator: 'latency', latencyThresholdMs: 500 }))).toBe(
      'At most 500 ms'
    );
  });
});

describe('the SLO charts', () => {
  it('lifts the pen over a gap', () => {
    const path = linePath(
      [
        { at: 0, value: 1 },
        { at: 1, value: null },
        { at: 2, value: 3 },
        { at: 3, value: 4 },
      ],
      (at) => at * 10,
      (value) => value
    );
    expect(path).toBe('M0.0 1.0 M20.0 3.0 L30.0 4.0');
  });

  it('closes the budget fill at both sides of missing data', () => {
    const path = linePath(
      [
        { at: 0, value: 1 },
        { at: 1, value: null },
        { at: 2, value: 3 },
        { at: 3, value: 4 },
      ],
      (at) => at,
      (value) => value,
      10
    );
    expect(path).toBe('M0.0 10 L0.0 1.0 V10 Z M2.0 10 L2.0 3.0 L3.0 4.0 V10 Z');
  });

  it('reaches below zero for a spent budget and above the alert lines', () => {
    const scale = chartScale(
      [
        {
          name: 'Budget left',
          tone: 'ink',
          points: [
            { at: 0, value: -40 },
            { at: 1, value: 20 },
          ],
        },
      ],
      [{ value: 14.4 }],
      0,
      100
    );
    expect(scale.low).toBe(-40);
    expect(scale.high).toBe(100);
  });

  it('keeps level labels apart: close lines raise the upper label, a lone line keeps its place', () => {
    // 14.4× and 6× on an axis to 400× are about 2 px apart on a 96 px chart.
    expect(levelLabelBottoms([3, 1], 14)).toEqual([15, 1]);
    expect(levelLabelBottoms([60, 1], 14)).toEqual([60, 1]);
    expect(levelLabelBottoms([1, 4, 6], 14)).toEqual([1, 15, 29]);
  });

  it('labels the axis in UTC and says so', () => {
    const from = Date.parse('2026-12-08T05:30:00Z');
    expect(axisLabels(from, from + 6 * 3_600_000, 'hours')).toEqual([
      '05:30',
      '07:30',
      '09:30',
      '11:30 UTC',
    ]);
  });
});
