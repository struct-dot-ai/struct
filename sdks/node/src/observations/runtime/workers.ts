/**
 * Capture in worker threads, on the main thread's side. It publishes what workers capture by, and
 * takes what they captured, refused and loaded out of the shared memory into the main thread's
 * core. So one core queues, limits, sends and reports for the whole process.
 */
import type { Threads } from '../worker-threads.js';
import type { Entry, EventRecord, SpanRecord } from './core/codec.js';
import type { Core } from './core/core.js';
import type { Redaction } from './core/redaction.js';
import type { Freshness } from './freshness.js';
import { append, chain, put, saved, SavedSet, toJson } from './primordials.js';
import type { Package } from './runtime.js';
import { type Block, targetHash, WorkerMemory } from './worker-memory.js';
import { type Measured, type MetricTarget, readMetrics } from './worker-metrics.js';
import { nothingDefined, readModule, RecordReader, type RecordTarget, type WorkerModule } from './worker-records.js';

/** Parts of modules kept from worker threads, of up to 256 functions each. */
const MAX_LISTINGS = 20_000;
const encoder = new TextEncoder();

export class Workers implements RecordTarget, MetricTarget {
  private readonly memory: WorkerMemory;
  /** Modules to register with the core. */
  private readonly changed = new SavedSet<string>();
  /** The block the next reading starts with, so that a full queue doesn't always favor the same workers. */
  private first = 0;
  private listings = 0;
  /** Blocks whose worker ended, once `read` took all its messages. */
  private emptied: Block[] = [];
  private everything = false;
  private capturing = false;
  private closed = false;

  /** `onCall`: a worker's block fills up, or a worker ended. */
  constructor(private readonly threads: Threads, private readonly core: Core, private readonly onCall: () => void) {
    this.memory = new WorkerMemory(threads);
    this.memory.resetFaults();
    core.limits = this.memory;
    const ids = saved.keys(threads.modules);
    for (let i = 0; i < ids.length; i++) {
      this.changed.add(ids[i]);
      this.listings += threads.modules[ids[i]]!.length;
    }
    threads.onEnded = onCall;
    this.listen();
  }

  private listen(): void {
    const call = this.memory.called();
    if (call === undefined) return;
    void chain(call, () => {
      if (this.closed) return;
      this.listen();
      this.onCall();
    });
  }

  // ---------------------------------------------------------------------------------------------
  // What workers capture by

  /** Has workers capture by `pkg`, which the core just took. False when it doesn't fit: they capture nothing then. */
  publish(pkg: Package, redaction: Redaction | undefined): boolean {
    const targets: number[] = [];
    this.core.eachTarget((module, symbol) => append(targets, targetHash(module, symbol)));
    const extras = saved.apply(saved.textEncode, encoder, [toJson({ started: pkg.requestStarted, redaction })]) as Uint8Array;
    this.capturing = this.memory.publish({ descriptor: pkg.descriptor, payload: pkg.payload, extras }, targets);
    return this.capturing;
  }

  /** Has workers capture nothing. */
  stop(): void {
    if (!this.capturing) return;
    this.capturing = false;
    this.memory.stop();
  }

  polled(freshness: Freshness): void {
    this.memory.polled(freshness);
  }

  // ---------------------------------------------------------------------------------------------
  // What workers pass on

  /** Takes the messages there are, block by block, while the queue has room, or `everything`. True when none is left. */
  read(everything = false): boolean {
    this.everything = everything;
    this.emptied = [];
    const { memory } = this, { readers } = this.threads;
    const size = memory.size, first = this.first;
    let empty = true;
    for (let i = 0; i < size; i++) {
      const at = (first + i) % size, block = memory.block(at), owner = block.owner;
      if (owner === 0) continue;
      // Asked before reading: all that an ended worker wrote is there.
      const ended = block.ended;
      if (!new RecordReader(block, readers[owner] ??= nothingDefined()).read(this)) {
        if (empty) this.first = at;
        empty = false;
      } else if (ended) append(this.emptied, block);
    }
    return empty;
  }

  /**
   * Adds what workers measured to the core's metrics. After `register`, so the core has those of
   * every function that measured. Then frees the blocks of workers that ended and left nothing.
   */
  readMetrics(): void {
    const { memory, emptied } = this, { readers } = this.threads;
    const size = memory.size;
    for (let i = 0; i < size; i++) if (memory.block(i).owner !== 0) readMetrics(memory.block(i), this);
    this.emptied = [];
    for (let i = 0; i < emptied.length; i++) {
      delete readers[emptied[i].owner];
      emptied[i].free();
    }
  }

  hasRoom(): boolean {
    return this.everything || this.core.hasRoom;
  }

  offer(record: EventRecord | SpanRecord, bytes: number): void {
    this.core.offer(record, bytes);
  }

  lose(entry: Entry | undefined, reason: string, count: number): void {
    this.core.loseWorkers(entry, reason, count);
  }

  refuse(reason: string, count: number, id: Uint8Array | undefined): void {
    this.core.refuseWorkers(reason, count, id);
  }

  measure(measured: Measured): void {
    this.core.measureWorkers(measured);
  }

  module(id: string, part: number, listing: string): void {
    const { modules } = this.threads;
    const known = modules[id] ?? [];
    // A worker sends a module's parts in order.
    if (part > known.length || (part < known.length && known[part] === listing)) return;
    if (part === known.length && ++this.listings > MAX_LISTINGS) return;
    put(known, part, listing);
    modules[id] = known;
    this.changed.add(id);
  }

  /** Registers the modules read since the last call with the core, for what Observations find there. True when there were any. */
  register(): boolean {
    if (this.changed.size === 0) return false;
    const ids = this.changed.items(), modules: ({ id: string } & WorkerModule)[] = [];
    this.changed.clear();
    for (let i = 0; i < ids.length; i++) {
      try {
        append(modules, { id: ids[i], ...readModule(this.threads.modules[ids[i]]!) });
      } catch {
        this.core.refuseWorkers('decode_failed', 1, undefined);
      }
    }
    this.core.registerWorkerModules(modules);
    return true;
  }

  /** Whether any worker loaded a module with guards. */
  get loaded(): boolean {
    return this.listings !== 0;
  }

  /** Errors in the SDK itself, in all workers. */
  get faults(): number {
    return this.memory.faults();
  }

  /** How many workers couldn't capture since the last call. */
  takeUnserved(): number {
    return this.memory.takeUnserved();
  }

  /** The runtime ended. What workers still pass on waits for the next one. */
  close(): void {
    this.stop();
    this.closed = true;
    this.threads.onEnded = undefined;
    // Ends the wait for a call.
    this.memory.callMain();
  }
}
