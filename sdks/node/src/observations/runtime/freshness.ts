/**
 * Serverless freshness: configuration counts as fresh for 10 s
 * after the last successful poll (a `304` too). Timers don't run while an instance is frozen, so
 * it is checked against two clocks and expires when either shows more than 10 s, or at once when
 * the wall clock moved backwards. Once expired, capture stays off until a poll succeeds.
 */
import { saved } from './primordials.js';

/** Proposed in the record; qualification may tune it. Five poll intervals. */
export const FRESHNESS_MS = 10_000;
/** A call's exit within this of its fresh enter ages that check's wall reading instead of reading again. */
export const REUSE_NS = 1e9;
/**
 * An untimed call reads the wall clock once in this many calls: after a wall-clock
 * jump or a pause that stops the monotonic clock, at most `WALL_EVERY - 1` calls capture before
 * one reads it, unless the 1 s tick reads it first.
 */
export const WALL_EVERY = 64;

export interface Clocks {
  /** Wall-clock milliseconds since the epoch. */
  wall(): number;
  /** Monotonic milliseconds. */
  monotonic(): number;
}

const hrtimeBigint = saved.hrtimeBigint;
const dateNow = saved.dateNow;

export const systemClocks: Clocks = {
  wall: () => dateNow(),
  /** The core's `now()` clock, in milliseconds. */
  monotonic: () => saved.Number(hrtimeBigint()) / 1e6,
};

export class Freshness {
  wallAt: number | undefined;
  /** The latest wall time seen since the last renewal: a reading below it is a rollback. */
  wallSeen = 0;
  monotonicAt = 0;
  /** Untimed calls left before the next wall reading. */
  wallCountdown = 0;
  /** True with the system clocks, the only ones a guard's own check reads in place. */
  readonly system: boolean;

  constructor(
    private readonly clocks: Clocks = systemClocks,
    readonly windowMs: number = FRESHNESS_MS
  ) {
    this.system = clocks === systemClocks;
  }

  /** A poll succeeded now. A clock that throws leaves configuration expired. */
  renew(): void {
    try {
      const wall = this.clocks.wall();
      this.monotonicAt = this.clocks.monotonic();
      this.wallAt = wall;
      this.wallSeen = wall;
    } catch {
      this.wallAt = undefined;
    }
  }

  /** A poll succeeded on another thread, at these milliseconds of the same clocks, which wrap at 2^32. */
  renewAt(wallAt: number, monotonicAt: number): void {
    try {
      const wall = this.clocks.wall(), monotonic = this.clocks.monotonic();
      this.wallAt = this.wallSeen = wall - (((wall | 0) - wallAt) | 0);
      // Without the fraction of a millisecond that the poll's time lost too: never later than it was.
      this.monotonicAt = saved.floor(monotonic) - (((monotonic | 0) - monotonicAt) | 0);
    } catch {
      this.wallAt = undefined;
    }
  }

  expire(): void {
    this.wallAt = undefined;
  }

  /**
   * With the system clocks, an untimed call's check at its exit: the monotonic reading the call
   * takes for its record decides the window, so a blocked event loop or a frozen process still
   * stops capture on time. The wall clock, which also covers a pause that stops the monotonic
   * clock and a rollback, is read every `WALL_EVERY` calls and on the runtime's 1 s tick.
   */
  untimedFresh(monotonicNs: number): boolean {
    if (this.wallAt === undefined) return false;
    if (!(monotonicNs / 1e6 - this.monotonicAt <= this.windowMs)) {
      this.wallAt = undefined;
      return false;
    }
    if (--this.wallCountdown > 0) return true;
    this.wallCountdown = WALL_EVERY;
    return this.fresh(monotonicNs);
  }

  /**
   * Whether configuration is still fresh; expires it when it isn't. Never throws: a clock that
   * throws counts as stale. Age is measured from the renewal; a wall reading below any reading
   * since then is a rollback. With the system clocks, `monotonicNs` is the caller's reading of the
   * same monotonic clock (the core's `now()`), so a guarded call reads it once. `enteredNs` is
   * when the exiting call entered, after a full check: within `REUSE_NS` of it, the latest wall
   * reading aged by the call's own monotonic time stands in for a second wall read.
   */
  fresh(monotonicNs?: number, enteredNs?: number): boolean {
    const wallAt = this.wallAt;
    if (wallAt === undefined) return false;
    try {
      const system = monotonicNs !== undefined && this.system;
      const monotonic = system ? (monotonicNs as number) / 1e6 : this.clocks.monotonic();
      if (!(monotonic - this.monotonicAt <= this.windowMs)) {
        this.wallAt = undefined;
        return false;
      }
      if (system && enteredNs !== undefined) {
        const elapsed = (monotonicNs as number) - enteredNs;
        if (elapsed >= 0 && elapsed < REUSE_NS && this.wallSeen + elapsed / 1e6 - wallAt <= this.windowMs) return true;
      }
      const wall = system ? dateNow() : this.clocks.wall();
      if (!(wall >= this.wallSeen) || wall - wallAt > this.windowMs) {
        this.wallAt = undefined;
        return false;
      }
      this.wallSeen = wall;
      return true;
    } catch {
      this.wallAt = undefined;
      return false;
    }
  }
}
