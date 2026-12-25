/**
 * The layout of the memory the main thread shares with worker threads: a control area, then up to
 * `MAX_BLOCKS` blocks, one for each worker that has guarded functions. Apart from the code that uses
 * it (`runtime/worker-memory.ts`), so that a thread can find the memory without loading that.
 */
export const CONTROL_BYTES = 4096;
export const MAX_BLOCKS = 256;
/** A block: header words, the worker's messages for the main thread, its guard slots, and two tables of what it measured. */
export const HEADER_WORDS = 1024;
export const RING_BYTES = 256 * 1024;
/** Guard slots in a block: as many functions as the main thread guards. */
export const BLOCK_SLOTS = 100_000;
export const TABLE_BYTES = 512 * 1024;
export const BLOCK_BYTES = HEADER_WORDS * 4 + RING_BYTES + BLOCK_SLOTS * 4 + 2 * TABLE_BYTES;

/** Two of a block's header words: the thread that holds it, or 0, and whether that one has ended. */
export const OWNER = 0;
export const ENDED = 12;

const { store } = Atomics;
const { apply } = Reflect;
const { fill } = Int32Array.prototype;

/** The buffers every thread uses, from the main thread. */
export interface SharedMemory {
  /** The control area and the blocks. Grows with the number of workers. */
  shared: SharedArrayBuffer;
  /** What the main thread publishes for workers. Grows with its size. */
  config: SharedArrayBuffer;
}

/** Clears a block's header for its next owner. Only once its worker has ended, on the main thread. */
export function freeBlock(block: Int32Array): void {
  apply(fill, block, [0, OWNER + 1]);
  store(block, OWNER, 0);
}
