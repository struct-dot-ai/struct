/**
 * How the main thread and its worker threads find each other, before the app's code runs.
 *
 * The main thread reserves the memory they share and leaves it in the environment data that every
 * worker started later inherits, a worker's own workers included. A worker loads the code that uses
 * it (`runtime/worker-link.ts`) with the first file that has guarded functions. A worker that a
 * library starts for itself runs no such file, so it loads nothing.
 */
import { getEnvironmentData, isMainThread, setEnvironmentData, threadId } from 'node:worker_threads';

import { getObservationsState } from '../global-state.js';
import { SDK_VERSION } from '../version.js';
import { loadWorkerLink } from './load-local.js';
import { observationsSwitchedOff } from './options.js';
import type { TraceContextReader } from './runtime/core/core.js';
import type { Redaction } from './runtime/core/redaction.js';
import type { Defined } from './runtime/worker-records.js';

/** `Symbol.for` key of the guard registry (seam A), as the transform's header reads it. */
const RUNTIME_SYMBOL = Symbol.for('struct.observations.runtime/1');
/** Names the SDK's version: two versions in one app share no memory. */
const KEY = `struct.observations.threads/${SDK_VERSION}`;

/** The layout of the memory: a control area, then up to `MAX_BLOCKS` blocks, one for each worker that has guarded functions. */
export const CONTROL_BYTES = 4096;
export const MAX_BLOCKS = 256;
/** A block: header words, the worker's messages for the main thread, its guard slots, and two tables of what it measured. */
export const HEADER_WORDS = 1024;
export const RING_BYTES = 256 * 1024;
/** Guard slots in a block: as many functions as the main thread guards. */
export const BLOCK_SLOTS = 100_000;
export const TABLE_BYTES = 512 * 1024;
export const BLOCK_BYTES = HEADER_WORDS * 4 + RING_BYTES + BLOCK_SLOTS * 4 + 2 * TABLE_BYTES;
/** What the main thread publishes for workers, twice: they may still read the last one. */
const MAX_CONFIG_BYTES = 64 * 1024 * 1024;

/** A block's first header words: the thread that holds it, or 0, the one that started that thread, and whether it has ended. */
export const OWNER = 0;
export const PARENT = 1;
export const ENDED = 2;

const { load, store } = Atomics;
const { apply } = Reflect;
const { fill } = Int32Array.prototype;
const Words = Int32Array, Longs = BigInt64Array;

/** What `struct.init()` in a worker thread asks for there. */
export interface OwnOptions {
  /** Captures nothing. */
  off: boolean;
  /** Masks these fields too. */
  redaction: Redaction | undefined;
  traceContext: TraceContextReader | undefined;
}

/** The buffers every thread uses, from the main thread. */
export interface SharedMemory {
  /** The control area and the blocks. Grows with the number of workers. */
  shared: SharedArrayBuffer;
  /** What the main thread publishes for workers. Grows with its size. */
  config: SharedArrayBuffer;
}

/** This thread's side of that memory. */
export interface Threads extends SharedMemory {
  /** The thread that started this one. */
  parent: number;
  own?: OwnOptions;
  /** In a worker, has each function look at `own` with its next call. */
  wake?: () => void;
  /** On the main thread, by thread: what each worker's messages have defined so far. It outlives a runtime. */
  readers: Record<number, Defined | undefined>;
  /** On the main thread, by ID and part: the listings of the modules workers loaded. They outlive those workers, and a runtime. */
  modules: Record<string, Record<number, string> | undefined>;
  /** On the main thread, called after a worker ended, while a runtime reads what workers wrote. */
  onEnded?: () => void;
}

/** This thread's side, once `connectThreads` found the memory. */
export function peekThreads(): Threads | undefined {
  return getObservationsState().threads?.[SDK_VERSION] as Threads | undefined;
}

/** Shares memory with every worker started from now on. Never throws: without it, only the main thread captures. */
export function connectThreads(): void {
  try {
    const versions = (getObservationsState().threads ??= Object.create(null) as Record<string, unknown>);
    if (versions[SDK_VERSION] !== undefined || observationsSwitchedOff(process.env.STRUCT_OBSERVATIONS)) return;
    const threads = isMainThread ? reserve() : inherited();
    if (threads === undefined) return;
    process.on('worker', (worker) => {
      const thread = worker.threadId;
      worker.once('exit', () => ended(threads, thread));
    });
    setEnvironmentData(KEY, { shared: threads.shared, config: threads.config, thread: threadId });
    versions[SDK_VERSION] = threads;
    if (!isMainThread) installRegistry(threads);
  } catch {
    // Guards in worker threads stay dormant.
  }
}

/** Address space only: pages take memory once written. */
function reserve(): Threads {
  const Growable = SharedArrayBuffer as new (length: number, options: { maxByteLength: number }) => SharedArrayBuffer;
  return connected(
    new Growable(CONTROL_BYTES, { maxByteLength: CONTROL_BYTES + MAX_BLOCKS * BLOCK_BYTES }),
    new Growable(0, { maxByteLength: MAX_CONFIG_BYTES }),
    0
  );
}

function inherited(): Threads | undefined {
  const data = getEnvironmentData(KEY) as { shared: SharedArrayBuffer; config: SharedArrayBuffer; thread: number } | undefined;
  return data === undefined ? undefined : connected(data.shared, data.config, data.thread);
}

function connected(shared: SharedArrayBuffer, config: SharedArrayBuffer, parent: number): Threads {
  return { shared, config, parent, readers: Object.create(null), modules: Object.create(null) };
}

/** The guard registry of a worker thread, whose first module loads the rest. */
function installRegistry(threads: Threads): void {
  const holder = globalThis as unknown as Record<symbol, Record<string, unknown> | undefined>;
  const registry: Record<string, unknown> = (holder[RUNTIME_SYMBOL] ??= { v: 2, modules: [], skipped: Object.create(null) });
  if (typeof registry.module === 'function') return;
  let register: ((id: unknown, file: unknown, sites: unknown, skipped: unknown) => unknown) | undefined;
  registry.module = (id: unknown, file: unknown, sites: unknown, skipped: unknown) =>
    (register ??= loadWorkerLink().linkWorker(threads))(id, file, sites, skipped);
}

/** Marks the block of a thread that ended, and those of the workers it had started: they ended with it. */
function ended(threads: Threads, thread: number): void {
  try {
    const { shared, readers } = threads;
    const blocks: Int32Array[] = [];
    for (let at = CONTROL_BYTES; at + BLOCK_BYTES <= shared.byteLength; at += BLOCK_BYTES) {
      blocks[blocks.length] = new Words(shared, at, HEADER_WORDS);
    }
    const gone = [thread];
    for (let g = 0; g < gone.length; g++) {
      for (let b = 0; b < blocks.length; b++) {
        const owner = load(blocks[b], OWNER);
        if (owner === 0 || load(blocks[b], ENDED) === 1 || (owner !== gone[g] && load(blocks[b], PARENT) !== gone[g])) continue;
        store(blocks[b], ENDED, 1);
        if (owner !== gone[g]) gone[gone.length] = owner;
      }
    }
    if (threads.onEnded !== undefined) threads.onEnded();
    else if (isMainThread) {
      // No runtime reads them, so their blocks go to the next workers as they are.
      for (let b = 0; b < blocks.length; b++) {
        if (load(blocks[b], ENDED) !== 1) continue;
        delete readers[load(blocks[b], OWNER)];
        freeBlock(shared, CONTROL_BYTES + b * BLOCK_BYTES);
      }
    }
  } catch {
    // The blocks stay held.
  }
}

/** Clears a block's header for its next owner. Only once its worker has ended, on the main thread. */
export function freeBlock(shared: SharedArrayBuffer, at: number): void {
  apply(fill, new Words(shared, at, HEADER_WORDS), [0, PARENT + 1]);
  // The first two last, and at once, as the next owner writes them.
  store(new Longs(shared, at, 1), 0, 0n);
}
