/**
 * Memory the main thread shares with worker threads, so what a worker captures reaches the main
 * thread whatever the worker does next: run one long synchronous job, freeze between two jobs (a
 * job pool parks idle workers in `Atomics.wait`), or be terminated. Neither side waits for the other.
 *
 * One growable `SharedArrayBuffer` holds a control area and up to `MAX_BLOCKS` blocks. A worker
 * claims a block and is the only writer of its records, guard slots and counts. The main thread
 * reads the records, sets the slots, and frees the block once the worker has ended, for the next
 * worker to use. Address space is reserved up front; pages take memory once written.
 */
import { append, saved } from './primordials.js';

const CONTROL_BYTES = 4096;
/** Worker threads that can capture at once. */
export const MAX_BLOCKS = 256;
/** A worker's records waiting for the main thread to read them. A power of two. */
export const RING_BYTES = 256 * 1024;
/** Guard slots in a block: as many functions as one process guards. */
export const BLOCK_SLOTS = 100_000;

const HEADER_WORDS = 1024;
/** Counts in a block: how often a worker refused or lost something, by a row it defines. */
export const COUNT_ROWS = 960;
const RING_AT = HEADER_WORDS * 4;
const SLOTS_AT = RING_AT + RING_BYTES;
export const BLOCK_BYTES = SLOTS_AT + BLOCK_SLOTS * 4;

/** A block's header words. `HEAD` and `TAIL` count bytes read and written, and wrap at 2^32. */
const OWNER = 0;
const HEAD = 1;
const TAIL = 2;
const SLOTS = 3;
const COUNTS = HEADER_WORDS - COUNT_ROWS;

export class Block {
  private readonly words: Int32Array;
  private readonly ring: Uint8Array;

  constructor(private readonly shared: SharedArrayBuffer, private readonly base: number) {
    this.words = new saved.Int32Array(shared, base, HEADER_WORDS);
    this.ring = new saved.Uint8Array(shared, base + RING_AT, RING_BYTES);
  }

  /** The thread that holds this block, or 0. */
  get owner(): number {
    return saved.atomicsLoad(this.words, OWNER);
  }

  claim(thread: number): boolean {
    return saved.atomicsCompareExchange(this.words, OWNER, 0, thread) === 0;
  }

  /** Clears the block for its next owner. Only once its worker has ended. */
  free(): void {
    for (let i = OWNER + 1; i < HEADER_WORDS; i++) this.words[i] = 0;
    saved.atomicsStore(this.words, OWNER, 0);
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
    const first = saved.min(count, RING_BYTES - at);
    copy(message, 0, this.ring, at, first);
    copy(message, first, this.ring, 0, count - first);
    saved.atomicsStore(this.words, TAIL, (tail + count) | 0);
    return true;
  }

  /** Bytes written and not read yet. */
  pending(): number {
    return (saved.atomicsLoad(this.words, TAIL) - saved.atomicsLoad(this.words, HEAD)) | 0;
  }

  /** `count` more guard slots, all set, so each function's first call asks for its Observations. */
  takeSlots(count: number): Int32Array | undefined {
    const used = this.words[SLOTS];
    if (used + count > BLOCK_SLOTS) return undefined;
    const slots = new saved.Int32Array(this.shared, this.base + SLOTS_AT + used * 4, count);
    for (let i = 0; i < count; i++) saved.atomicsStore(slots, i, 1);
    saved.atomicsStore(this.words, SLOTS, used + count);
    return slots;
  }

  count(row: number, by: number): void {
    saved.atomicsAdd(this.words, COUNTS + row, by);
  }

  // ---------------------------------------------------------------------------------------------
  // The main thread's side

  /** A copy of everything written and not read yet: whole messages, in order. */
  unread(): Uint8Array {
    const head = this.words[HEAD];
    const count = this.pending();
    const out = new saved.Uint8Array(count);
    const at = head & (RING_BYTES - 1);
    const first = saved.min(count, RING_BYTES - at);
    copy(this.ring, at, out, 0, first);
    copy(this.ring, 0, out, first, count - first);
    return out;
  }

  /** Gives the first `count` unread bytes back to the worker. */
  release(count: number): void {
    saved.atomicsStore(this.words, HEAD, (this.words[HEAD] + count) | 0);
  }

  /** Sets every guard slot, so the worker looks at the shared state at its next guarded call. */
  wake(): void {
    const used = saved.atomicsLoad(this.words, SLOTS);
    const slots = new saved.Int32Array(this.shared, this.base + SLOTS_AT, used);
    for (let i = 0; i < used; i++) saved.atomicsStore(slots, i, 1);
  }

  /** A row's count since the last call. */
  takeCount(row: number): number {
    return this.words[COUNTS + row] === 0 ? 0 : saved.atomicsExchange(this.words, COUNTS + row, 0);
  }
}

export class WorkerMemory {
  private readonly known: Block[] = [];

  constructor(readonly shared: SharedArrayBuffer) {}

  /** The memory, or undefined where this process can't reserve it. */
  static reserve(): SharedArrayBuffer | undefined {
    if (saved.sharedGrow === undefined) return undefined;
    try {
      return new (saved.SharedArrayBuffer as new (length: number, options: { maxByteLength: number }) => SharedArrayBuffer)(
        CONTROL_BYTES,
        { maxByteLength: CONTROL_BYTES + MAX_BLOCKS * BLOCK_BYTES }
      );
    } catch {
      return undefined;
    }
  }

  /** A block for `thread`: one an ended worker gave back, or a new one. Undefined when all are held. */
  claim(thread: number): Block | undefined {
    for (let i = 0; i < MAX_BLOCKS; i++) {
      if (!this.reach(i)) return undefined;
      const block = this.block(i);
      if (block.claim(thread)) return block;
    }
    return undefined;
  }

  /** Every block a worker holds. */
  held(): Block[] {
    const out: Block[] = [];
    const length = saved.apply(saved.sharedLength, this.shared, []) as number;
    for (let i = 0; CONTROL_BYTES + (i + 1) * BLOCK_BYTES <= length; i++) {
      const block = this.block(i);
      if (block.owner !== 0) append(out, block);
    }
    return out;
  }

  private block(index: number): Block {
    for (let i = this.known.length; i <= index; i++) append(this.known, new Block(this.shared, CONTROL_BYTES + i * BLOCK_BYTES));
    return this.known[index];
  }

  /** Grows the memory to hold block `index`. Another thread may do it first. */
  private reach(index: number): boolean {
    const end = CONTROL_BYTES + (index + 1) * BLOCK_BYTES;
    const long = (): boolean => (saved.apply(saved.sharedLength, this.shared, []) as number) >= end;
    if (long()) return true;
    try {
      saved.apply(saved.sharedGrow as (length: number) => void, this.shared, [end]);
    } catch {
      return long();
    }
    return true;
  }
}

function copy(from: Uint8Array, start: number, to: Uint8Array, at: number, count: number): void {
  if (count < 64) {
    for (let i = 0; i < count; i++) to[at + i] = from[start + i];
  } else {
    saved.apply(saved.typedArraySet, to, [saved.apply(saved.typedArraySubarray, from, [start, start + count]), at]);
  }
}
