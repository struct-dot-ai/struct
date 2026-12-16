import { type Clocks, systemClocks } from '../freshness.js';
import { append, execRegExp, saved } from '../primordials.js';

export interface ClockSample { wall: number; mono: number }

export function sample(clocks: Clocks = systemClocks): ClockSample | null {
  try {
    const wall = clocks.wall(), mono = clocks.monotonic();
    if (saved.numberIsSafeInteger(wall) && wall > 0 && saved.numberIsFinite(mono) && mono > 0) return { wall, mono };
  } catch {}
  return null;
}

const ISO = /^(\d{4})-(\d{2})-(\d{2})T(?:[01]\d|2[0-3]):[0-5]\d:[0-5]\d(?:\.\d{1,9})?(?:Z|[+-](?:[01]\d|2[0-3]):[0-5]\d)$/;

function instant(value: unknown): number {
  if (typeof value !== 'string') return NaN;
  const match = execRegExp(ISO, value);
  if (match === null) return NaN;
  const y = saved.Number(match[1]), m = saved.Number(match[2]), d = saved.Number(match[3]);
  const days = m === 2 ? (y % 4 === 0 && (y % 100 !== 0 || y % 400 === 0) ? 29 : 28)
    : m === 4 || m === 6 || m === 9 || m === 11 ? 30 : 31;
  return m >= 1 && m <= 12 && d >= 1 && d <= days ? saved.dateParse(value) : NaN;
}

export class Deadline {
  constructor(private end: ClockSample | null, private last: ClockSample | null) {}

  shorten(to: ClockSample | null): void {
    if (to === null) this.end = null;
    else if (this.end !== null) {
      this.end.wall = saved.min(this.end.wall, to.wall);
      this.end.mono = saved.min(this.end.mono, to.mono);
    }
  }

  cap(other: Deadline): void {
    this.shorten(other.end);
  }

  permits(at: ClockSample | null): boolean {
    if (this.end === null) return false;
    if (at === null || this.last === null || at.wall < this.last.wall || at.mono < this.last.mono ||
        at.wall >= this.end.wall || at.mono >= this.end.mono) {
      this.end = null;
      return false;
    }
    this.last = at;
    return true;
  }
}

export interface Overlay { id: string; revision: number; generation: number; expiresAt: unknown }
interface Owner { revision: number; generation: number; deadline: Deadline }
interface Ended { ids: Record<string, true | undefined>; ring: Record<number, string | undefined>; next: number }
const REMEMBER_ENDED = 100_000;

export class Ready {
  readonly owners = { __proto__: null } as unknown as Record<string, Owner | undefined>;
  private readonly limits: { deadline: Deadline; to: ClockSample | null }[] = [];
  private readonly removed: string[] = [];
  private readonly ended: Ended;

  constructor(readonly scope: string, readonly revision: number, readonly hash: string, previous?: Ready) {
    this.ended = previous?.ended ?? { ids: { __proto__: null } as unknown as Ended['ids'], ring: { __proto__: null } as unknown as Ended['ring'], next: 0 };
  }

  *stage(rows: Overlay[], previous: Ready | undefined, serverNow: unknown, started: ClockSample | null, at: ClockSample | null): Generator<void, string | null, void> {
    if (previous !== undefined && (this.revision < previous.revision || (this.revision === previous.revision && this.hash !== previous.hash))) return 'stale_response';
    const server = instant(serverNow);
    for (let i = 0; i < rows.length; i++) {
      if ((i & 31) === 31) yield;
      const row = rows[i];
      if (this.owners[row.id] !== undefined) return 'invalid_record';
      const prior = previous?.owners[row.id];
      if (prior !== undefined && (prior.generation > row.generation || prior.revision > row.revision)) return 'stale_response';
      const remaining = instant(row.expiresAt) - server - 1;
      const to = started !== null && at !== null && at.wall >= started.wall && at.mono >= started.mono && remaining > 0 &&
        this.ended.ids[row.id] !== true
        ? { wall: started.wall + remaining, mono: started.mono + remaining } : null;
      const deadline = prior !== undefined && prior.generation === row.generation ? prior.deadline : new Deadline(to, at);
      if (prior?.deadline === deadline) append(this.limits, { deadline, to });
      this.owners[row.id] = { revision: row.revision, generation: row.generation, deadline };
    }
    if (previous !== undefined) {
      const keys = saved.keys(previous.owners);
      for (let i = 0; i < keys.length; i++) {
        if ((i & 63) === 63) yield;
        if (this.owners[keys[i]] === undefined) append(this.removed, keys[i]);
      }
    }
    return null;
  }

  publish(): void {
    for (let i = 0; i < this.limits.length; i++) this.limits[i].deadline.shorten(this.limits[i].to);
    for (let i = 0; i < this.removed.length; i++) {
      const id = this.removed[i];
      if (this.ended.ids[id] !== true) {
        const slot = this.ended.next, oldest = this.ended.ring[slot];
        if (oldest !== undefined) delete this.ended.ids[oldest];
        this.ended.ring[slot] = id;
        this.ended.next = (slot + 1) % REMEMBER_ENDED;
        this.ended.ids[id] = true;
      }
    }
    this.limits.length = this.removed.length = 0;
  }
}
