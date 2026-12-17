import { describe, expect, it } from 'vitest';
import {
  monitorsByService,
  monitorState,
  serviceState,
  sinceText,
  type OpenFiringSource,
  type ServiceMonitorSource,
} from './health';

const MINUTE = 60 * 1000;
const HOUR = 60 * MINUTE;
const now = Date.parse('2026-12-08T09:00:00Z');

function monitor(patch: Partial<ServiceMonitorSource>): ServiceMonitorSource {
  return {
    id: 'm',
    name: 'Monitor',
    enabled: true,
    currentState: 'inactive',
    services: ['api'],
    ...patch,
  };
}

function firing(patch: Partial<OpenFiringSource>): OpenFiringSource {
  return {
    monitorId: 'm',
    state: 'firing',
    startedAt: new Date(now - 38 * MINUTE).toISOString(),
    ...patch,
  };
}

describe('service health', () => {
  it('maps a monitor to the design’s five words, ignoring one that is off', () => {
    expect(monitorState(monitor({ currentState: 'firing' }))).toBe('firing');
    expect(monitorState(monitor({ currentState: 'recovering' }))).toBe('recovering');
    expect(monitorState(monitor({ currentState: 'no_data' }))).toBe('nodata');
    expect(
      monitorState(monitor({ currentState: 'resolved', health: { state: 'unhealthy' } }))
    ).toBe('cantrun');
    expect(monitorState(monitor({ currentState: 'pending' }))).toBe('ok');
    expect(monitorState(monitor({ currentState: 'firing', enabled: false }))).toBeNull();
  });

  it('lists each service’s monitors worst first, with how long each has been in its state', () => {
    const byService = monitorsByService(
      [
        monitor({ id: 'ok', name: 'Latency', services: ['api', 'web'] }),
        monitor({ id: 'm', name: 'Errors', currentState: 'firing' }),
        monitor({
          id: 'broken',
          name: 'Lag',
          health: { state: 'unhealthy', failedChecksInARow: 3 },
        }),
        monitor({ id: 'none', name: 'Every service', services: [], currentState: 'firing' }),
        monitor({ id: 'unknown', name: 'Unreadable', services: null, currentState: 'firing' }),
      ],
      [firing({})],
      now
    );
    expect(byService.get('api')).toEqual([
      { id: 'm', name: 'Errors', state: 'firing', note: '38 min' },
      { id: 'broken', name: 'Lag', state: 'cantrun', note: '3 failed checks' },
      { id: 'ok', name: 'Latency', state: 'ok', note: '' },
    ]);
    expect(serviceState(byService.get('api'))).toBe('firing');
    expect(serviceState(byService.get('web'))).toBe('ok');
    expect([...byService.keys()].sort()).toEqual(['api', 'web']);
  });

  it('says time unknown when the open firing was past the pages read, and nothing when a complete read has none', () => {
    const firingMonitor = [monitor({ id: 'm', name: 'Errors', currentState: 'firing' })];
    expect(monitorsByService(firingMonitor, [], now, false).get('api')).toEqual([
      { id: 'm', name: 'Errors', state: 'firing', note: 'time unknown' },
    ]);
    expect(monitorsByService(firingMonitor, [], now, true).get('api')).toEqual([
      { id: 'm', name: 'Errors', state: 'firing', note: '' },
    ]);
    expect(monitorsByService([monitor({})], [], now, false).get('api')?.[0].note).toBe('');
  });

  it('says how long in whole minutes, hours or days', () => {
    expect(sinceText(now - 10_000, now)).toBe('1 min');
    expect(sinceText(now - 3 * HOUR - 5 * MINUTE, now)).toBe('3 h');
    expect(sinceText(now - 50 * HOUR, now)).toBe('2 d');
  });
});
