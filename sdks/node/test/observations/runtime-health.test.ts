/**
 * Observation health conditions on Node:
 * repeats, one-shot recoveries and stops, the condition cap, and one table per process.
 */
import { afterEach, describe, expect, it } from 'vitest';

import { Health, MAX_CONDITIONS, MAX_TRANSITIONS } from '../../src/observations/runtime/health.js';

interface Row {
  key: string;
  reason: string;
  sequence: number;
  overflow: number;
  stream: string;
}

function table(now: { t: number }): { health: Health; rows: Row[] } {
  const rows: Row[] = [];
  const logger = {
    emit(record: { attributes?: Record<string, string | number> }) {
      const a = record.attributes ?? {};
      rows.push({
        key: String(a['struct.observations.condition_key']),
        reason: String(a['struct.observations.reason']),
        sequence: Number(a['struct.observations.process_sequence']),
        overflow: Number(a['struct.observations.overflow_count']),
        stream: String(a['struct.observations.stream_id']),
      });
    },
  };
  return { health: new Health(() => logger, () => now.t), rows };
}

afterEach(() => {
  Health.resetSharedForTests();
});

describe('health conditions', () => {
  it('repeat every 60 s while they last, and are sent once more as recovered', () => {
    const now = { t: 0 };
    const { health, rows } = table(now);
    health.report('configuration', 'http_503', 'configuration_unavailable');
    health.collect();
    health.collect();
    now.t += 59_999;
    health.collect();
    now.t += 1;
    health.collect();
    expect(rows.map((r) => r.reason)).toEqual(['configuration_unavailable', 'configuration_unavailable']);
    health.recover('configuration');
    health.collect();
    health.collect();
    now.t += 120_000;
    health.collect();
    expect(rows.map((r) => r.reason)).toEqual([
      'configuration_unavailable',
      'configuration_unavailable',
      'recovered',
    ]);
    expect(rows.map((r) => r.sequence)).toEqual([1, 2, 3]);
  });

  it('send a condition that clears inside one report interval, then its recovery, in order', () => {
    const now = { t: 0 };
    const { health, rows } = table(now);
    health.collect();
    now.t = 200;
    health.report('configuration', 'http_503', 'configuration_unavailable');
    now.t = 700;
    health.recover('configuration');
    now.t = 1_000;
    health.collect();
    expect(rows.map((r) => [r.key, r.reason, r.sequence])).toEqual([
      ['configuration', 'configuration_unavailable', 1],
      ['configuration', 'recovered', 2],
    ]);
    now.t += 120_000;
    health.collect();
    expect(rows).toHaveLength(2);
    expect(health.keys()).toEqual([]);
  });

  it('keep the schedule of a condition reported again unchanged, with no extra record', () => {
    const now = { t: 0 };
    const { health, rows } = table(now);
    health.report('configuration', 'http_503', 'configuration_unavailable');
    health.collect();
    for (let i = 0; i < 5; i++) {
      now.t += 10_000;
      health.report('configuration', 'http_503', 'configuration_unavailable');
      health.collect();
    }
    now.t += 9_999;
    health.collect();
    now.t += 1;
    health.collect();
    expect(rows.map((r) => [r.reason, r.sequence])).toEqual([
      ['configuration_unavailable', 1],
      ['configuration_unavailable', 2],
    ]);
  });

  it('reported for a time recover by themselves once it passes without another report', () => {
    const now = { t: 0 };
    const { health, rows } = table(now);
    const lose = () => health.report('lost:queue_full:orders', 'queue_full', 'capacity_rejected', 'orders', 100_000);
    lose();
    health.collect();
    now.t = 90_000;
    lose();
    health.collect();
    now.t = 189_999;
    health.collect();
    expect(rows.map((r) => r.reason)).toEqual(['capacity_rejected', 'capacity_rejected', 'capacity_rejected']);
    now.t = 190_000;
    health.collect();
    expect(rows.map((r) => r.reason).slice(3)).toEqual(['recovered']);
    expect(health.keys()).toEqual([]);
    now.t = 400_000;
    health.collect();
    expect(rows).toHaveLength(4);
  });

  it('send every change of a flapping condition in order, then repeat its last state on the same cadence', () => {
    const now = { t: 0 };
    const { health, rows } = table(now);
    health.report('configuration', 'http_503', 'configuration_unavailable');
    health.recover('configuration');
    health.report('configuration', 'timeout', 'configuration_unavailable');
    health.recover('configuration');
    health.report('configuration', 'http_401', 'configuration_forbidden');
    health.collect();
    expect(rows.map((r) => r.reason)).toEqual([
      'configuration_unavailable',
      'recovered',
      'configuration_unavailable',
      'recovered',
      'configuration_forbidden',
    ]);
    expect(rows.map((r) => r.sequence)).toEqual([1, 2, 3, 4, 5]);
    now.t += 59_999;
    health.collect();
    now.t += 1;
    health.collect();
    expect(rows.slice(5).map((r) => r.reason)).toEqual(['configuration_forbidden']);
  });

  it(`keep at most ${MAX_TRANSITIONS} changes waiting, count the rest, and still send each latest state`, () => {
    const now = { t: 0 };
    const { health, rows } = table(now);
    for (let i = 0; i < MAX_TRANSITIONS / 2 + 1; i++) {
      health.report('configuration', 'http_503', 'configuration_unavailable');
      health.recover('configuration');
    }
    health.report('process:core', 'core_failed', 'installation_failed');
    health.collect();
    expect(rows).toHaveLength(MAX_TRANSITIONS + 2);
    expect(rows.slice(0, MAX_TRANSITIONS).map((r) => r.reason)).toEqual(
      Array.from({ length: MAX_TRANSITIONS }, (_, i) => (i % 2 === 0 ? 'configuration_unavailable' : 'recovered'))
    );
    expect(rows.slice(MAX_TRANSITIONS).map((r) => [r.key, r.reason])).toEqual([
      ['configuration', 'recovered'],
      ['process:core', 'installation_failed'],
    ]);
    expect(rows.at(-1)!.overflow).toBe(3);
    expect(health.keys()).toEqual(['process:core']);
  });

  it('send each record once when the logger collects again from inside a send', () => {
    const now = { t: 0 };
    const reasons: string[] = [];
    let health: Health;
    const logger = {
      emit(record: { attributes?: Record<string, string | number> }) {
        reasons.push(String(record.attributes?.['struct.observations.reason']));
        health.collect();
      },
    };
    health = new Health(() => logger, () => now.t);
    health.report('configuration', 'http_503', 'configuration_unavailable');
    health.report('process:core', 'core_failed', 'installation_failed');
    health.collect();
    expect(reasons).toEqual(['configuration_unavailable', 'installation_failed']);
    health.recover('configuration');
    now.t += 60_000;
    health.collect();
    expect(reasons.slice(2)).toEqual(['recovered', 'installation_failed']);
  });

  it('send every waiting change before a fallback record when the logger collects from inside a send at the cap', () => {
    const now = { t: 0 };
    const rows: Array<[string, string, number]> = [];
    let health: Health;
    let nested = false;
    const logger = {
      emit(record: { attributes?: Record<string, string | number> }) {
        const a = record.attributes ?? {};
        rows.push([String(a['struct.observations.condition_key']), String(a['struct.observations.reason']), Number(a['struct.observations.process_sequence'])]);
        if (!nested) {
          nested = true;
          health.collect();
        }
      },
    };
    health = new Health(() => logger, () => now.t);
    for (let i = 0; i < MAX_TRANSITIONS / 2; i++) {
      health.report('configuration', 'http_503', 'configuration_unavailable');
      health.recover('configuration');
    }
    health.report('process:core', 'core_failed', 'installation_failed');
    health.collect();
    expect(rows.slice(0, MAX_TRANSITIONS).every(([key]) => key === 'configuration')).toBe(true);
    expect(rows.slice(MAX_TRANSITIONS).map(([key, reason]) => [key, reason])).toEqual([['process:core', 'installation_failed']]);
    expect(rows.map(([, , sequence]) => sequence)).toEqual(Array.from({ length: MAX_TRANSITIONS + 1 }, (_, i) => i + 1));
  });

  it('send a dropped one-shot condition once when the logger collects from inside a fallback send', () => {
    const now = { t: 0 };
    const rows: Array<[string, string]> = [];
    let health: Health;
    let nested = false;
    const logger = {
      emit(record: { attributes?: Record<string, string | number> }) {
        const a = record.attributes ?? {};
        const key = String(a['struct.observations.condition_key']);
        rows.push([key, String(a['struct.observations.reason'])]);
        if (key === 'process:core' && !nested) {
          nested = true;
          health.collect();
        }
      },
    };
    health = new Health(() => logger, () => now.t);
    for (let i = 0; i < MAX_TRANSITIONS / 2; i++) {
      health.report('configuration', 'http_503', 'configuration_unavailable');
      health.recover('configuration');
    }
    health.report('process:core', 'core_failed', 'installation_failed');
    health.report('metric-registration:obs_1', 'metric_unregistered', 'stopped', 'obs_1');
    health.collect();
    expect(rows.slice(MAX_TRANSITIONS)).toEqual([
      ['process:core', 'installation_failed'],
      ['metric-registration:obs_1', 'stopped'],
    ]);
    now.t += 120_000;
    health.collect();
    expect(rows.filter(([key]) => key === 'metric-registration:obs_1')).toHaveLength(1);
  });

  it('send a change queued from inside a send instead of the dropped one it replaces, once', () => {
    const now = { t: 0 };
    const rows: Array<[string, string, string, number, number]> = [];
    let health: Health;
    let reported = false;
    const logger = {
      emit(record: { attributes?: Record<string, string | number> }) {
        const a = record.attributes ?? {};
        rows.push([
          String(a['struct.observations.condition_key']),
          String(a['struct.observations.reason']),
          String(a['struct.observations.code']),
          Number(a['struct.observations.process_sequence']),
          Number(a['struct.observations.overflow_count']),
        ]);
        if (!reported) {
          reported = true;
          health.report('process:core', 'core_restart_failed', 'installation_failed');
          health.collect();
        }
      },
    };
    health = new Health(() => logger, () => now.t);
    for (let i = 0; i < MAX_TRANSITIONS / 2; i++) {
      health.report('configuration', 'http_503', 'configuration_unavailable');
      health.recover('configuration');
    }
    health.report('process:core', 'core_failed', 'installation_failed');
    health.collect();
    expect(rows.slice(0, MAX_TRANSITIONS).every(([key]) => key === 'configuration')).toBe(true);
    expect(rows.slice(MAX_TRANSITIONS)).toEqual([['process:core', 'installation_failed', 'core_restart_failed', MAX_TRANSITIONS + 1, 1]]);
    expect(rows.map((row) => row[3])).toEqual(Array.from({ length: MAX_TRANSITIONS + 1 }, (_, i) => i + 1));
    now.t = 59_999;
    health.collect();
    expect(rows).toHaveLength(MAX_TRANSITIONS + 1);
    now.t = 60_000;
    health.collect();
    expect(rows.slice(MAX_TRANSITIONS + 1).map(([key, , code]) => [key, code])).toEqual([['process:core', 'core_restart_failed']]);
  });

  it('send a stopped condition once', () => {
    const now = { t: 0 };
    const { health, rows } = table(now);
    health.report('client_policy', 'client_not_approved', 'stopped');
    health.collect();
    now.t += 120_000;
    health.collect();
    expect(rows.map((r) => r.reason)).toEqual(['stopped']);
  });

  it(`hold at most ${MAX_CONDITIONS} conditions and count the rest`, () => {
    const now = { t: 0 };
    const { health, rows } = table(now);
    for (let i = 0; i < MAX_CONDITIONS + 5; i++) health.report(`transform:/app/f${i}.ts`, 'parse_error', 'installation_failed');
    health.collect();
    expect(health.keys()).toHaveLength(MAX_CONDITIONS);
    expect(rows).toHaveLength(MAX_CONDITIONS);
    expect(rows.at(-1)!.overflow).toBe(5);
  });

  it('keep one table, sequence and stream per process across runtime starts', () => {
    const rows: Row[] = [];
    const logger = () => ({
      emit(record: { attributes?: Record<string, string | number> }) {
        const a = record.attributes ?? {};
        rows.push({
          key: String(a['struct.observations.condition_key']),
          reason: String(a['struct.observations.reason']),
          sequence: Number(a['struct.observations.process_sequence']),
          overflow: Number(a['struct.observations.overflow_count']),
          stream: String(a['struct.observations.stream_id']),
        });
      },
    });
    const first = Health.shared(logger);
    first.report('configuration', 'http_503', 'configuration_unavailable');
    first.collect();
    // The runtime stops and a new one starts: same table.
    const second = Health.shared(logger);
    expect(second).toBe(first);
    second.recover('configuration');
    second.collect();
    expect(rows.map((r) => [r.reason, r.sequence])).toEqual([
      ['configuration_unavailable', 1],
      ['recovered', 2],
    ]);
    expect(new Set(rows.map((r) => r.stream)).size).toBe(1);
  });
});
