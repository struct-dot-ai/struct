import { afterEach, describe, expect, it, vi } from 'vitest';

/**
 * The monotonic clock's reading at every renewal, in nanoseconds: a whole number of milliseconds.
 * The check compares `monotonicNs / 1e6 - monotonicAt` with the 10 s window. With the real clock,
 * `monotonicAt` is a fractional millisecond count, and `(monotonicAt + 10_000) * 1e6 / 1e6 -
 * monotonicAt` can round to just above 10,000, so a call exactly at the window's edge would expire
 * on some runs. With a whole-millisecond reading every step of that round trip is exact.
 */
const MONOTONIC_NS = 5_000_000_000_000n;

/**
 * The untimed check with the system clocks. Fake timers replace `Date`, and a stub
 * pins `process.hrtime.bigint`, before the runtime's primordials load, so the saved `Date.now`
 * and `hrtime.bigint` the check reads are the test's clocks.
 */
async function systemFreshness(wall: number) {
  vi.resetModules();
  vi.useFakeTimers({ toFake: ['Date'] });
  vi.setSystemTime(wall);
  vi.spyOn(process.hrtime, 'bigint').mockReturnValue(MONOTONIC_NS);
  const module = await import('../../src/observations/runtime/freshness.js');
  const freshness = new module.Freshness();
  expect(freshness.system).toBe(true);
  freshness.renew();
  const mono = freshness.monotonicAt;
  /** An untimed call's exit check, `ms` after the renewal on the monotonic clock. */
  const call = (ms: number) => freshness.untimedFresh((mono + ms) * 1e6);
  // The first call reads the wall clock and starts a full count.
  expect(call(0)).toBe(true);
  return { ...module, freshness, call };
}

describe('untimed freshness with the system clocks', () => {
  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
    vi.resetModules();
  });

  it('lets at most 63 calls capture after a wall-clock jump the monotonic clock did not see', async () => {
    const { freshness, call, WALL_EVERY } = await systemFreshness(100_000);
    expect(WALL_EVERY).toBe(64);
    vi.setSystemTime(110_001);
    for (let i = 1; i <= 63; i++) expect(call(1)).toBe(true);
    expect(call(1)).toBe(false);
    expect(freshness.wallAt).toBeUndefined();
    expect(call(1)).toBe(false);
    freshness.renew();
    expect(call(1)).toBe(true);
  });

  it('lets at most 63 calls capture after the wall clock moves back', async () => {
    const { freshness, call } = await systemFreshness(100_000);
    vi.setSystemTime(99_999);
    for (let i = 1; i <= 63; i++) expect(call(1)).toBe(true);
    expect(call(1)).toBe(false);
    expect(freshness.wallAt).toBeUndefined();
  });

  it('a stalled monotonic clock is caught by the tick before the 64th call', async () => {
    const { freshness, call } = await systemFreshness(100_000);
    vi.setSystemTime(110_001);
    for (let i = 1; i <= 10; i++) expect(call(0)).toBe(true);
    // The 1 s tick reads both clocks.
    expect(freshness.fresh()).toBe(false);
    expect(call(0)).toBe(false);
  });

  it('expires on the next call once the monotonic clock passes the window, whatever the count', async () => {
    const { freshness, call } = await systemFreshness(100_000);
    expect(call(5_000)).toBe(true);
    expect(call(10_000)).toBe(true);
    expect(call(10_001)).toBe(false);
    expect(freshness.wallAt).toBeUndefined();
  });

  it('keeps capturing across wall readings while both clocks stay in the window', async () => {
    const { call } = await systemFreshness(100_000);
    vi.setSystemTime(109_000);
    for (let i = 1; i <= 200; i++) expect(call(9_000)).toBe(true);
  });
});
