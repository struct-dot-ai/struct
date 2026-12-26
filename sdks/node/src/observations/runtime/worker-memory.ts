/**
 * Memory the main thread shares with worker threads, so what a worker captures reaches the main
 * thread whatever the worker does next: run one long synchronous job, freeze between two jobs (a
 * job pool parks idle workers in `Atomics.wait`), or be terminated. Neither side waits for the other.
 *
 * One growable `SharedArrayBuffer` holds a control area and up to `MAX_BLOCKS` blocks. A worker
 * claims a block and is the only writer of its messages and counts. The main thread reads them,
 * sets the block's guard slots when something changed, and frees the block once the worker has
 * ended, for the next worker to use. Address space is reserved up front; pages take memory once
 * written. A second buffer holds the configuration the main thread publishes.
 */
import {
  BLOCK_BYTES,
  BLOCK_SLOTS,
  CONTROL_BYTES,
  ENDED,
  freeBlock,
  HEADER_WORDS,
  MAX_BLOCKS,
  OWNER,
  PARENT,
  RING_BYTES,
  type SharedMemory,
  TABLE_BYTES,
} from '../worker-threads.js';
import type { Freshness } from './freshness.js';

/** Counts in a block: how often a worker refused or lost something, by a row it defines. */
export const COUNT_ROWS = 960;
const RING_AT = HEADER_WORDS * 4;
const SLOTS_AT = RING_AT + RING_BYTES;
const TABLES_AT = SLOTS_AT + BLOCK_SLOTS * 4;

/** More of a block's header words. `HEAD` and `TAIL` count bytes read and written, and wrap at 2^32. */
const HEAD = 3;
const TAIL = 4;
const SLOTS = 5;
/** What the worker's open calls hold, by kind. */
const HELD = 6;
/** The table the worker is to add measurements to, and one more than the one it is adding to right now, or 0. */
const TABLE = 10;
const ADDING = 11;
/** How many doubles of each table are in use. */
const USED = 12;
/** How many messages with its modules the worker has for the main thread, written or not. */
const MODULES = 14;
const COUNTS = HEADER_WORDS - COUNT_ROWS;
/** Where a count stops, long before 32 bits run out: the main thread may be too busy to take it for hours. */
const MAX_COUNT = 2 ** 30;

/** What open calls hold that is limited: the calls, their pairs, and bytes of start values and spans. */
export const CALLS = 0;
export const PAIRS = 1;
export const START_BYTES = 2;
export const SPAN_BYTES = 3;

/** How often the main thread looks whether a worker is done with a measurement, which takes it less than a microsecond. */
const LOOKS = 1000;

/** Contained faults before capture turns off for the process. */
export const MAX_FAULTS = 10;

/** The control area's words. The publication being written is `WRITING`; `VERSION` is the last whole one. */
const VERSION = 0;
const WRITING = 1;
const CALL = 2;
const FAULTS = 3;
/** Workers that can't capture: every block was held, or the capture code didn't load. */
const UNSERVED = 4;
/**
 * When the last successful poll was, by the wall clock and the monotonic one: doubles, so two words
 * each. `POLLS` goes up before they are written and again afterwards. So it is odd meanwhile.
 */
const POLLS = 5;
const POLL_TIMES = 6;
/** Where the last two publications are: offset, then the sizes of their targets and three parts. */
const PUBLISHED = 16;
const PUBLISHED_WORDS = 5;

/** A message starts with its kind and its whole length. The kinds of a record's messages are in `worker-records.ts`. */
export const MESSAGE_HEAD_BYTES = 5;
/** The message with some of a module's functions, from `worker-link.ts`. */
export const MODULE = 4;
/** Kept free of records and modules, so what a count means can still be written once they no longer fit. */
export const SPARE_BYTES = 16 * 1024;
/**
 * Shares of a worker's room for messages, and of a table. With more than `FILLING` in use the worker calls
 * the main thread, which reads in steps. With more than `LATE` the main thread came late and may again, so
 * it reads everything: as much again still fits.
 */
export const FILLING = 3 / 8;
export const LATE = 1 / 2;

/** What `publish` wrote, copied out. */
export interface Publication {
  descriptor: Uint8Array;
  /** Empty when nothing is to be captured. */
  payload: Uint8Array;
  extras: Uint8Array;
}

// Saved here rather than in `primordials.ts`, which loads much more: a worker with nothing to
// capture needs only this file.
const { add, compareExchange, exchange, load, notify, store } = Atomics;
const { waitAsync } = Atomics as { waitAsync?: (words: Int32Array, index: number, value: number) => { value: Promise<unknown> | string } };
const { apply } = Reflect;
const { min } = Math;
const Bytes = Uint8Array, Words = Int32Array, Doubles = Float64Array, Longs = BigInt64Array;
const { set, subarray } = Object.getPrototypeOf(Uint8Array.prototype) as Uint8Array;
const viewLength = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(Uint8Array.prototype), 'length')!.get as (this: Uint8Array) => number;
const sharedLength = Object.getOwnPropertyDescriptor(SharedArrayBuffer.prototype, 'byteLength')!.get as (this: SharedArrayBuffer) => number;
const { grow } = SharedArrayBuffer.prototype as { grow?: (this: SharedArrayBuffer, length: number) => void };
const { charCodeAt } = String.prototype;
const NOTHING = new Uint8Array(0);
/** Two words and their bits: `Atomics` writes all 64 in one step, but only as an integer. */
const pair = new Int32Array(2), bits = new BigInt64Array(pair.buffer);

export class Block {
  private readonly words: Int32Array;
  private readonly ring: Uint8Array;

  constructor(private readonly shared: SharedArrayBuffer, private readonly base: number) {
    this.words = new Words(shared, base, HEADER_WORDS);
    this.ring = new Bytes(shared, base + RING_AT, RING_BYTES);
  }

  /** The thread that holds this block, or 0. */
  get owner(): number {
    return load(this.words, OWNER);
  }

  /** Whether that thread has ended: nothing more is written. */
  get ended(): boolean {
    return load(this.words, ENDED) === 1;
  }

  /** Writes both in one step. `worker-threads.ts` finds the blocks of a worker's own workers by `parent`, also of one terminated right here. */
  claim(thread: number, parent: number): boolean {
    pair[OWNER] = thread;
    pair[PARENT] = parent;
    return compareExchange(new Longs(this.shared, this.base, 1), 0, 0n, bits[0]) === 0n;
  }

  /** Clears the block for its next owner. Only once its worker has ended. */
  free(): void {
    freeBlock(this.shared, this.base);
  }

  // ---------------------------------------------------------------------------------------------
  // The worker's side

  /**
   * Adds one message, unless that would leave less than `spare` bytes free. The main thread sees
   * all of it or, if the worker is terminated meanwhile, nothing.
   */
  write(message: Uint8Array, count: number, spare = 0): boolean {
    const tail = this.words[TAIL];
    if (this.pending() + count + spare > RING_BYTES) return false;
    const at = tail & (RING_BYTES - 1);
    const first = min(count, RING_BYTES - at);
    copy(message, 0, this.ring, at, first);
    copy(message, first, this.ring, 0, count - first);
    store(this.words, TAIL, (tail + count) | 0);
    return true;
  }

  /** Bytes written, up to `end` if given, and not read yet. */
  pending(end = load(this.words, TAIL)): number {
    return (end - load(this.words, HEAD)) | 0;
  }

  /** `count` more guard slots, all set, so each function's first call asks for its Observations. */
  takeSlots(count: number): Int32Array | undefined {
    const used = this.words[SLOTS];
    if (used + count > BLOCK_SLOTS) return undefined;
    const slots = new Words(this.shared, this.base + SLOTS_AT + used * 4, count);
    for (let i = 0; i < count; i++) store(slots, i, 1);
    store(this.words, SLOTS, used + count);
    return slots;
  }

  count(row: number, by: number): void {
    if (load(this.words, COUNTS + row) < MAX_COUNT) add(this.words, COUNTS + row, by);
  }

  /** What the worker's open calls hold of `kind` from now on. Only `WorkerMemory.hold` raises it. Returns what it was. */
  setHeld(kind: number, total: number): number {
    return exchange(this.words, HELD + kind, total);
  }

  held(kind: number): number {
    return load(this.words, HELD + kind);
  }

  /** The worker has `count` more messages with its modules for the main thread, written or not. */
  announce(count: number): void {
    store(this.words, MODULES, this.words[MODULES] + count);
  }

  /** Keeps the main thread from reading a table until `closeTable`. False when it already took that one. */
  openTable(table: number): boolean {
    store(this.words, ADDING, table + 1);
    // The main thread changes tables first and looks for this second, so one of the two sees the other.
    return this.table === table;
  }

  closeTable(): void {
    store(this.words, ADDING, 0);
  }

  /** How many doubles of the open table are in use from now on. They are written already. */
  use(table: number, doubles: number): void {
    store(this.words, USED + table, doubles);
  }

  // ---------------------------------------------------------------------------------------------
  // The main thread's side

  /** Where the worker's messages end now. */
  get written(): number {
    return load(this.words, TAIL);
  }

  /** How many messages with modules the worker had in all, read or not. */
  get modules(): number {
    return load(this.words, MODULES);
  }

  /** A copy of the next `most` messages of those written up to `end`, in order. */
  unread(end = this.written, most = Infinity): Uint8Array {
    const { ring } = this, head = this.words[HEAD], all = this.pending(end);
    let count = 0;
    for (let i = 0; i < most && count < all; i++) {
      let size = 0;
      for (let b = 4; b > 0; b--) size = size * 256 + ring[(head + count + b) & (RING_BYTES - 1)];
      // Past an impossible length, where the next message starts is unknown.
      count = size < MESSAGE_HEAD_BYTES || size > all - count ? all : count + size;
    }
    const out = new Bytes(count);
    const at = head & (RING_BYTES - 1);
    const first = min(count, RING_BYTES - at);
    copy(ring, at, out, 0, first);
    copy(ring, 0, out, first, count - first);
    return out;
  }

  /** Gives the first `count` unread bytes back to the worker. */
  release(count: number): void {
    store(this.words, HEAD, (this.words[HEAD] + count) | 0);
  }

  /** Sets every guard slot, so each function's next call looks at the shared state. */
  wake(): void {
    const used = load(this.words, SLOTS);
    const slots = new Words(this.shared, this.base + SLOTS_AT, used);
    for (let i = 0; i < used; i++) store(slots, i, 1);
  }

  /** A row's count since the last call. */
  takeCount(row: number): number {
    return this.words[COUNTS + row] === 0 ? 0 : exchange(this.words, COUNTS + row, 0);
  }

  /**
   * A table with measurements that the worker no longer adds to, which `clearTable` gives back.
   * Has the worker change tables for it, unless it left one behind before. Undefined when there is
   * nothing, or when the worker was suspended while adding to it: a later call gets that one.
   */
  fullTable(): number | undefined {
    const { words } = this;
    let table = 1 - words[TABLE];
    if (this.used(table) === 0) {
      table = 1 - table;
      if (this.used(table) === 0) return undefined;
      store(words, TABLE, 1 - table);
    }
    for (let i = 0; i < LOOKS; i++) if (load(words, ADDING) !== table + 1) return table;
    return this.ended ? table : undefined;
  }

  used(table: number): number {
    return load(this.words, USED + table);
  }

  clearTable(table: number): void {
    store(this.words, USED + table, 0);
  }

  // ---------------------------------------------------------------------------------------------
  // Both sides

  /** The table the worker is to add to. */
  get table(): number {
    return load(this.words, TABLE);
  }

  /** Whether more than that share of the room for messages, or of that table, is in use. */
  fuller(share: number): boolean {
    return this.pending() > share * (RING_BYTES - SPARE_BYTES) || this.used(this.table) > (share * TABLE_BYTES) / 8;
  }

  doubles(table: number): Float64Array {
    return new Doubles(this.shared, this.base + TABLES_AT + table * TABLE_BYTES, TABLE_BYTES / 8);
  }

  bytes(table: number): Uint8Array {
    return new Bytes(this.shared, this.base + TABLES_AT + table * TABLE_BYTES, TABLE_BYTES);
  }
}

export class WorkerMemory {
  private readonly blocks = { __proto__: null } as unknown as Record<number, Block>;
  private known = 0;
  private readonly shared: SharedArrayBuffer;
  private readonly config: SharedArrayBuffer;
  private readonly control: Int32Array;
  private readonly pollTimes: Float64Array;
  /** What `POLLS` was for the poll `renew` last took over. */
  private polls = 0;

  constructor(memory: SharedMemory) {
    this.shared = memory.shared;
    this.config = memory.config;
    this.control = new Words(this.shared, 0, CONTROL_BYTES / 4);
    this.pollTimes = new Doubles(this.shared, POLL_TIMES * 4, 2);
  }

  /** A block for `thread`, which `parent` started: one an ended worker gave back, or a new one. Undefined, and counted, when all are held. */
  claim(thread: number, parent = 0): Block | undefined {
    for (let i = 0; i < MAX_BLOCKS && reach(this.shared, CONTROL_BYTES + (i + 1) * BLOCK_BYTES); i++) {
      const block = this.block(i);
      if (block.claim(thread, parent)) return block;
    }
    this.unserved();
    return undefined;
  }

  /** Counts a worker that can't capture. */
  unserved(): void {
    add(this.control, UNSERVED, 1);
  }

  /** How many workers couldn't since the last call. */
  takeUnserved(): number {
    return exchange(this.control, UNSERVED, 0);
  }

  /** How many blocks there are, held or not. */
  get size(): number {
    return (apply(sharedLength, this.shared, []) - CONTROL_BYTES) / BLOCK_BYTES;
  }

  block(index: number): Block {
    for (; this.known <= index; this.known++) this.blocks[this.known] = new Block(this.shared, CONTROL_BYTES + this.known * BLOCK_BYTES);
    return this.blocks[index];
  }

  /**
   * Lets the open calls of the worker that has `own` hold `total` of `kind`. False, and nothing
   * changes, when that is more than before and all workers together would then hold more than half of
   * `limit`, the main thread's own. Neither side counts what the other holds, so all threads hold at
   * most one and a half times it.
   *
   * A worker writes what it wants before it adds up what all of them hold. So of several that want
   * the last of it at the same moment, the last to write sees all others. One that finds too much
   * takes its part back: at the limit, two may both be refused. One that wants less than before gets
   * that at once. It couldn't take its part back, as another worker may have got it meanwhile.
   */
  hold(own: Block, kind: number, total: number, limit: number): boolean {
    const before = own.setHeld(kind, total);
    if (total <= before) return true;
    const size = this.size;
    let all = 0;
    for (let i = 0; i < size; i++) all += this.block(i).held(kind);
    if (all <= limit / 2) return true;
    own.setHeld(kind, before);
    return false;
  }

  // ---------------------------------------------------------------------------------------------
  // Configuration

  /** The last whole publication's number: 0 before the first. */
  version(): number {
    return load(this.control, VERSION);
  }

  /**
   * Publishes what workers capture by, and has each function ask for it at its next call. An empty
   * payload stops capture. `targets` are the `targetHash` of every function it names. False when
   * there is no room for it, which stops capture and counts as a worker that can't.
   */
  publish(publication: Publication, targets: readonly number[]): boolean {
    const { control } = this;
    const version = this.version() + 1;
    const last = slotOf(version - 1), slot = slotOf(version);
    const parts = [publication.descriptor, publication.payload, publication.extras];
    const hashBytes = targets.length * 4;
    let size = hashBytes;
    for (let i = 0; i < 3; i++) size += apply(viewLength, parts[i], []);
    // Beside the last one, which a worker may be reading.
    let at = control[last];
    if (size <= at) at = 0;
    else {
      for (let i = 1; i < PUBLISHED_WORDS; i++) at += control[last + i];
      at = (at + 3) & ~3;
    }
    if (!reach(this.config, at + size)) {
      this.unserved();
      this.stop();
      return false;
    }
    // Read-modify-writes, here, in `replaced` and for polls: on ARM too, no part of the copying passes them.
    exchange(control, WRITING, version);
    control[slot] = at;
    control[slot + 1] = hashBytes;
    const hashes = new Words(this.config, at, targets.length);
    for (let i = 0; i < targets.length; i++) hashes[i] = targets[i];
    at += hashBytes;
    for (let i = 0; i < 3; i++) {
      const count = apply(viewLength, parts[i], []);
      copy(parts[i], 0, new Bytes(this.config, at, count), 0, count);
      control[slot + 2 + i] = count;
      at += count;
    }
    store(control, VERSION, version);
    const blocks = this.size;
    for (let i = 0; i < blocks; i++) this.block(i).wake();
    return true;
  }

  /** Publishes that nothing is to be captured. */
  stop(): void {
    this.publish({ descriptor: NOTHING, payload: NOTHING, extras: NOTHING }, []);
  }

  /** Lets a function's guard sleep until something later than `version` is published. */
  rest(slots: Int32Array, index: number, version: number): void {
    store(slots, index, 0);
    // It may have been, and set the slot, just before.
    if (this.version() !== version) store(slots, index, 1);
  }

  /** Whether publication `version` names a function with this hash, or undefined when a later one has begun to replace it. */
  targets(version: number, hash: number): boolean | undefined {
    const slot = slotOf(version), from = this.control[slot] / 4, to = from + this.control[slot + 1] / 4;
    // Over the whole buffer: a later publication's offset with this one's size may reach past its end.
    const words = new Words(this.config);
    let named = false;
    for (let i = from; i < to && !named; i++) named = words[i] === hash;
    return this.replaced(version) ? undefined : named;
  }

  /** A copy of publication `version`, or undefined when a later one has begun to replace it. */
  published(version: number): Publication | undefined {
    const { control } = this;
    const slot = slotOf(version);
    let at = control[slot] + control[slot + 1];
    const part = (index: number): Uint8Array => {
      const count = control[slot + 2 + index], start = at;
      at += count;
      if (at > apply(sharedLength, this.config, [])) return NOTHING;
      const out = new Bytes(count);
      copy(new Bytes(this.config, start, count), 0, out, 0, count);
      return out;
    };
    const out = { descriptor: part(0), payload: part(1), extras: part(2) };
    return this.replaced(version) ? undefined : out;
  }

  /** Whether a later publication has begun to replace `version`, so what was read of it until now may be a mix. */
  private replaced(version: number): boolean {
    return add(this.control, WRITING, 0) - version >= 2;
  }

  /** A poll succeeded when `freshness` was renewed. Tells no worker when a clock failed then. */
  polled(freshness: Freshness): void {
    if (freshness.wallAt === undefined) return;
    add(this.control, POLLS, 1);
    this.pollTimes[0] = freshness.wallAt;
    this.pollTimes[1] = freshness.monotonicAt;
    add(this.control, POLLS, 1);
  }

  /**
   * Renews a worker's `freshness` when a poll succeeded since the last call. True when one did, which
   * may be too long ago by now. If the main thread writes the next one's times meanwhile, this changes
   * nothing, and the next call takes them over. So no poll counts twice: it could otherwise start
   * configuration again that had expired after it.
   */
  renew(freshness: Freshness): boolean {
    const polls = load(this.control, POLLS);
    if (polls === this.polls || (polls & 1) === 1) return false;
    const wallAt = this.pollTimes[0], monotonicAt = this.pollTimes[1];
    if (add(this.control, POLLS, 0) !== polls) return false;
    this.polls = polls;
    freshness.renewAt(wallAt, monotonicAt);
    return true;
  }

  /** Adds `by` errors in the SDK itself. How many workers have had since `resetFaults`. */
  faults(by = 0): number {
    return add(this.control, FAULTS, by) + by;
  }

  resetFaults(): void {
    store(this.control, FAULTS, 0);
  }

  // ---------------------------------------------------------------------------------------------
  // Asking the main thread to read

  /** Notifies each time. If only the first call did, a worker terminated right before that would silence all others. */
  callMain(): void {
    store(this.control, CALL, 1);
    notify(this.control, CALL);
  }

  /**
   * Settles once a worker calls: a promise, or a string when one just did. It never keeps the
   * process running. Undefined where Node can't wait for it.
   */
  called(): Promise<unknown> | string | undefined {
    if (waitAsync === undefined) return undefined;
    store(this.control, CALL, 0);
    return waitAsync(this.control, CALL, 0).value;
  }
}

/** Identifies a function to workers that hold no configuration yet. Two may share a hash. */
export function targetHash(module: string, symbol: string): number {
  let hash = 0;
  const text = `${module}\u0000${symbol}`;
  for (let i = 0; i < text.length; i++) hash = (hash * 31 + (apply(charCodeAt, text, [i]) as number)) | 0;
  return hash;
}

function slotOf(version: number): number {
  return PUBLISHED + (version & 1) * PUBLISHED_WORDS;
}

/** Grows the memory to `end` bytes. Another thread may do it first. */
function reach(memory: SharedArrayBuffer, end: number): boolean {
  if (apply(sharedLength, memory, []) >= end) return true;
  try {
    apply(grow as (length: number) => void, memory, [end]);
  } catch {
    return apply(sharedLength, memory, []) >= end;
  }
  return true;
}

function copy(from: Uint8Array, start: number, to: Uint8Array, at: number, count: number): void {
  if (count < 64) {
    for (let i = 0; i < count; i++) to[at + i] = from[start + i];
  } else {
    apply(set, to, [apply(subarray, from, [start, start + count]), at]);
  }
}
