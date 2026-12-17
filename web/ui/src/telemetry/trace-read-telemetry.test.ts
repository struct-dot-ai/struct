import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { CanceledError } from '../explore/test/source';
import { observeTraceRead } from './trace-read-telemetry';
import { setExploreTracker } from './transport';

const track = vi.hoisted(() =>
  vi.fn<(name: string, properties: Record<string, unknown>) => void>()
);
beforeEach(() => {
  setExploreTracker(track);
});

const started = 'explore.trace_read_started';
const outcome = 'explore.trace_read_outcome';
const success = { result: { kind: 'trace_summary', traceId: 'private trace value' } };

function deferred() {
  let resolve!: (value: typeof success) => void;
  let reject!: (error: Error) => void;
  const promise = new Promise<typeof success>((accept, refuse) => {
    resolve = accept;
    reject = refuse;
  });
  return { promise, resolve, reject };
}

afterEach(() => {
  track.mockReset();
  vi.restoreAllMocks();
});

it('starts before the read and pairs concurrent outcomes without logging inputs or results', async () => {
  const signal = new AbortController().signal;
  let now = 0;
  vi.spyOn(performance, 'now').mockImplementation(() => now);
  const first = deferred();
  const second = deferred();
  const calls = track.mock.calls;

  const list = observeTraceRead('list', signal, () => {
    expect(track).toHaveBeenCalledExactlyOnceWith(started, {
      readId: expect.any(String),
      readType: 'list',
    });
    return first.promise;
  });
  now = 10;
  const page = observeTraceRead('next_page', signal, () => second.promise);
  const listIdentity = calls[0][1];
  const pageIdentity = calls[1][1];
  expect(calls).toEqual([
    [started, { readId: expect.any(String), readType: 'list' }],
    [started, { readId: expect.any(String), readType: 'next_page' }],
  ]);
  expect(listIdentity?.readId).not.toBe(pageIdentity?.readId);

  now = 24;
  second.resolve(success);
  await expect(page).resolves.toBe(success);
  now = 31;
  const error = new Error('private API response');
  first.reject(error);
  await expect(list).rejects.toBe(error);
  expect(calls.slice(2)).toEqual([
    [outcome, { ...pageIdentity, outcome: 'success', durationMs: 14 }],
    [outcome, { ...listIdentity, outcome: 'failure', durationMs: 31 }],
  ]);
});

it('reports cancellation on abort without waiting for a late response or reporting it twice', async () => {
  const controller = new AbortController();
  const pending = deferred();
  const read = observeTraceRead('expansion', controller.signal, () => pending.promise);
  const identity = track.mock.calls[0][1];
  controller.abort();
  expect(track.mock.calls.slice(1)).toEqual([
    [outcome, { ...identity, outcome: 'cancelled', durationMs: expect.any(Number) }],
  ]);
  pending.resolve(success);
  await expect(read).resolves.toBe(success);
  expect(track).toHaveBeenCalledTimes(2);
});

it('reports an abort thrown during read startup only once', async () => {
  const controller = new AbortController();
  await expect(
    observeTraceRead('list', controller.signal, () => {
      controller.abort();
      controller.signal.throwIfAborted();
      return Promise.resolve(success);
    })
  ).rejects.toBe(controller.signal.reason);
  expect(track.mock.calls.map(([name, props]) => [name, props?.outcome])).toEqual([
    [started, undefined],
    [outcome, 'cancelled'],
  ]);
});

it('does not count an already-aborted read as an attempted request', async () => {
  const signal = AbortSignal.abort();
  const load = vi.fn();
  const read = vi.fn(() => {
    signal.throwIfAborted();
    load();
    return Promise.resolve(success);
  });
  await expect(observeTraceRead('span_detail', signal, read)).rejects.toBe(signal.reason);
  expect(read).toHaveBeenCalledOnce();
  expect(load).not.toHaveBeenCalled();
  expect(track).not.toHaveBeenCalled();
});

it.each([
  new CanceledError('private stale workspace reason'),
  new DOMException('private transport abort reason', 'AbortError'),
])('classifies cancellation without a signal abort (%s)', async (error) => {
  const signal = new AbortController().signal;
  await expect(observeTraceRead('span_detail', signal, () => Promise.reject(error))).rejects.toBe(
    error
  );
  expect(track.mock.calls.slice(1)).toEqual([
    [outcome, { ...track.mock.calls[0][1], outcome: 'cancelled', durationMs: expect.any(Number) }],
  ]);
  expect(signal.aborted).toBe(false);
});

it('reports a read the page held, which sent nothing, as cancelled', async () => {
  const held = new Error('held for an earlier refusal');
  const signal = new AbortController().signal;
  await expect(
    observeTraceRead(
      'span_detail',
      signal,
      () => Promise.reject(held),
      (error) => error === held
    )
  ).rejects.toBe(held);
  const other = new Error('refused');
  await expect(
    observeTraceRead(
      'span_detail',
      signal,
      () => Promise.reject(other),
      (error) => error === held
    )
  ).rejects.toBe(other);
  expect(track.mock.calls.map(([name, props]) => [name, props?.outcome])).toEqual([
    [started, undefined],
    [outcome, 'cancelled'],
    [started, undefined],
    [outcome, 'failure'],
  ]);
});

it('reports an unsupported result as failure without changing what the view receives', async () => {
  const result = { result: { kind: 'unsupported', message: 'private result detail' } };
  await expect(
    observeTraceRead('list', new AbortController().signal, () => Promise.resolve(result))
  ).resolves.toBe(result);
  expect(track.mock.calls.slice(1)).toEqual([
    [outcome, { ...track.mock.calls[0][1], outcome: 'failure', durationMs: expect.any(Number) }],
  ]);
});

it('does not let a logger failure change the read', async () => {
  track.mockImplementation(() => {
    throw new Error('logger unavailable');
  });
  const signal = new AbortController().signal;
  await expect(observeTraceRead('list', signal, () => Promise.resolve(success))).resolves.toBe(
    success
  );
  const error = new Error('read failed');
  await expect(observeTraceRead('expansion', signal, () => Promise.reject(error))).rejects.toBe(
    error
  );
  expect(track).toHaveBeenCalledTimes(4);
});
