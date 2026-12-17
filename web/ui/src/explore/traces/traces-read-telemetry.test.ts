import { beforeEach, expect, it, vi } from 'vitest';
import { ExploreHeld } from '../../telemetry/explore-results';
import { setExploreTracker } from '../../telemetry/transport';
import { HttpError, HttpHeaders } from '../test/source';
import { observeTracesTabRead } from './traces-read-telemetry';

const trackEvent = vi.hoisted(() =>
  vi.fn<(name: string, properties: Record<string, unknown>) => void>()
);
setExploreTracker(trackEvent);

beforeEach(() => {
  setExploreTracker(trackEvent);
  trackEvent.mockReset();
});

function refusal(status: number) {
  const config = { headers: new HttpHeaders() };
  return new HttpError('HTTP failure', undefined, config, undefined, {
    status,
    statusText: '',
    headers: {},
    data: {},
    config,
  });
}

const sent = () =>
  trackEvent.mock.calls.map(([name, { durationMs, ...rest }]) => ({
    name,
    ...rest,
    durationMs: typeof durationMs,
  }));

it('sends one event per read: a success, a failure with its status, and a read the page held as cancelled', async () => {
  const signal = new AbortController().signal;
  await expect(observeTracesTabRead('count', signal, () => Promise.resolve(1))).resolves.toBe(1);
  await expect(
    observeTracesTabRead('facets', signal, () => Promise.reject(refusal(429)))
  ).rejects.toThrow();
  await expect(
    observeTracesTabRead('duration', signal, () => Promise.reject(new Error('offline')))
  ).rejects.toThrow('offline');
  const held = new ExploreHeld({ messages: ['Query budget used'], retryIn: 4, held: true });
  await expect(observeTracesTabRead('trace', signal, () => Promise.reject(held))).rejects.toBe(
    held
  );
  expect(sent()).toEqual([
    { name: 'explore.traces_tab_read', read: 'count', outcome: 'success', durationMs: 'number' },
    {
      name: 'explore.traces_tab_read',
      read: 'facets',
      outcome: 'failure',
      status: 429,
      durationMs: 'number',
    },
    {
      name: 'explore.traces_tab_read',
      read: 'duration',
      outcome: 'failure',
      status: 0,
      durationMs: 'number',
    },
    { name: 'explore.traces_tab_read', read: 'trace', outcome: 'cancelled', durationMs: 'number' },
  ]);
});

it('counts an aborted read as cancelled, and a failing logger never fails the read', async () => {
  const stop = new AbortController();
  const pending = observeTracesTabRead('trace', stop.signal, () =>
    Promise.reject(new DOMException('The read was stopped.', 'AbortError'))
  );
  stop.abort();
  await expect(pending).rejects.toThrow('The read was stopped.');
  expect(sent()).toEqual([
    { name: 'explore.traces_tab_read', read: 'trace', outcome: 'cancelled', durationMs: 'number' },
  ]);
  trackEvent.mockImplementation(() => {
    throw new Error('no telemetry');
  });
  await expect(
    observeTracesTabRead('count', stop.signal, () => Promise.resolve('rows'))
  ).resolves.toBe('rows');
});
