/**
 * Capture in worker threads, on the main thread's side. It publishes what workers capture by, and
 * takes what they captured, refused and loaded out of the shared memory into the main thread's
 * core. So one core queues, limits, sends and reports for the whole process.
 */
import type { Threads } from '../worker-threads.js';
import type { Drained, Entry, EventRecord, SpanRecord } from './core/codec.js';
import type { Core } from './core/core.js';
import type { Redaction } from './core/redaction.js';
import type { Freshness } from './freshness.js';
import { append, chain, removeAt, saved, SavedSet, startTimer, toJson } from './primordials.js';
import type { Package } from './runtime.js';
import { type Block, FILLING, LATE, targetHash, WorkerMemory } from './worker-memory.js';
import { type Measured, type MetricTarget, readMetrics } from './worker-metrics.js';
import { nothingDefined, readModule, RecordReader, type RecordTarget, type WorkerModule } from './worker-records.js';

/** Parts of modules kept from worker threads, of up to 256 functions each. */
const MAX_LISTINGS = 20_000;
/** How long a worker's call waits while the queue has no room. Otherwise each record would wake the main thread for nothing. */
const FULL_QUEUE_PAUSE_MS = 100;
const encoder = new TextEncoder();

/** How far each block had been written at one moment, and by which thread. */
type Written = { owner: number; end: number }[];

/** What a flush covers, told by what was `drained` before a batch. Everything, until all that workers had passed on is in the queue. */
export interface Coverage {
  covers?: (drained: Drained) => boolean;
}

export class Workers implements RecordTarget, MetricTarget {
  private readonly memory: WorkerMemory;
  /** Modules to register with the core. */
  private readonly changed = new SavedSet<string>();
  /** The block the next reading starts with, so that a full queue doesn't always favor the same workers. */
  private first = 0;
  /** The flushes that wait for room in the queue, in order: what workers had written when each started, and what it covers. */
  private readonly flushes: { written: Written; coverage: Coverage }[] = [];
  private listings = 0;
  /** Blocks whose worker ended, once `read` took all its messages. */
  private emptied: Block[] = [];
  private everything = false;
  /** How many more records, then series, the current reading takes. */
  private left = 0;
  /** How many more blocks' measurements the last tick asked for, and which of them is next. */
  private due = 0;
  private next = 0;
  /** Whether the last reading left something that the queue has room for. */
  more = false;
  private capturing = false;
  private closed = false;

  /** `onCall`: a worker's block fills up, or a worker ended. */
  constructor(private readonly threads: Threads, private readonly core: Core, private readonly onCall: () => void) {
    this.memory = new WorkerMemory(threads);
    this.memory.resetFaults();
    const ids = saved.keys(threads.modules);
    for (let i = 0; i < ids.length; i++) {
      this.changed.add(ids[i]);
      this.listings += saved.keys(threads.modules[ids[i]]!).length;
    }
    threads.onEnded = onCall;
    this.listen();
  }

  private listen(): void {
    const call = this.memory.called();
    if (call === undefined) return;
    void chain(call as Promise<unknown>, () => {
      if (this.core.hasRoom) this.answer();
      else startTimer(() => this.answer(), FULL_QUEUE_PAUSE_MS);
    });
  }

  private answer(): void {
    if (this.closed) return;
    this.listen();
    this.onCall();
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

  /** For a flush: has what workers passed on until now read before anything later, and sets what the flush covers then. */
  startFlush(): Coverage {
    const { memory, flushes } = this, size = memory.size, written: Written = [];
    const last = flushes.length === 0 ? undefined : flushes[flushes.length - 1];
    let same = last?.written.length === size;
    for (let i = 0; i < size; i++) {
      const { owner, written: end } = memory.block(i);
      append(written, { owner, end });
      same &&= last!.written[i].owner === owner && last!.written[i].end === end;
    }
    if (same) return last!.coverage;
    const coverage: Coverage = {};
    append(flushes, { written, coverage });
    return coverage;
  }

  /** Whether a worker may run out of room before the main thread comes again, as late as it did this time. */
  get late(): boolean {
    for (let i = 0; i < this.memory.size; i++) if (this.memory.block(i).fuller(LATE)) return true;
    return false;
  }

  /** Takes messages while the queue has room, or `everything`: all that a flush waits for, then about `most` others. */
  read(most: number, everything = false): void {
    this.everything = everything;
    this.left = Infinity;
    this.more = false;
    this.emptied = [];
    const { flushes } = this;
    while (flushes.length > 0) {
      if (!this.readTo(flushes[0].written)) return;
      flushes[0].coverage.covers = this.core.mark();
      removeAt(flushes, 0);
    }
    this.left = most;
    this.more = !this.readTo() && this.core.hasRoom;
  }

  /** Reads block by block, up to `limit` if given. True when nothing of that is left. */
  private readTo(limit?: Written): boolean {
    const { memory } = this, { readers } = this.threads;
    const size = limit === undefined ? memory.size : limit.length, first = this.first;
    let empty = true;
    for (let i = 0; i < size; i++) {
      const at = (first + i) % size, block = memory.block(at), owner = block.owner;
      if (owner === 0 || (limit !== undefined && limit[at].owner !== owner)) continue;
      // Asked before reading: all that an ended worker wrote is there.
      const ended = block.ended;
      if (!new RecordReader(block, readers[owner] ??= nothingDefined()).read(this, limit?.[at].end, this.left)) {
        if (empty) this.first = (at + 1) % size;
        empty = false;
      } else if (ended && limit === undefined) append(this.emptied, block);
    }
    return empty;
  }

  /** Has the next readings go through all that workers measured, not only where little room is left. */
  askMetrics(): void {
    this.due = this.memory.size;
  }

  /**
   * Adds what workers measured to the core's metrics: about `most` series, a whole block's at a time.
   * What a worker measured waits until the core has those metrics. Also frees the blocks of workers
   * that ended and left nothing.
   */
  readMetrics(most: number): void {
    const { memory, emptied } = this, { readers } = this.threads;
    const size = memory.size;
    if (most === Infinity) this.due = size;
    this.left = most;
    this.emptied = [];
    for (let i = 0; i < size; i++) if (memory.block(i).fuller(FILLING) && !this.readBlock(memory.block(i))) return;
    for (let i = 0; i < emptied.length; i++) {
      if (!this.readBlock(emptied[i])) return;
      delete readers[emptied[i].owner];
      emptied[i].free();
    }
    // Goes on where the last reading stopped, so that no block waits for others that fill up again meanwhile.
    for (; this.due > 0; this.due--) {
      if (!this.readBlock(memory.block(this.next))) return;
      this.next = (this.next + 1) % size;
    }
  }

  /** False, for a later reading, when this one took as much as it was to. */
  private readBlock(block: Block): boolean {
    if (this.left <= 0) {
      this.more = true;
      return false;
    }
    if (this.threads.readers[block.owner] !== undefined) readMetrics(block, this);
    return true;
  }

  /**
   * Whether the core has every metric in `measured`, or won't hear of more functions from this worker: it
   * has none left to tell of, or ended before it got to that, or this is the last reading before the app stops.
   */
  knows(block: Block, measured: Readonly<Record<number, Measured>>, count: number): boolean {
    if (this.everything || this.threads.readers[block.owner]!.modules >= block.modules || (block.ended && block.pending() === 0)) return true;
    for (let i = 0; i < count; i++) if (!this.core.hasMetric(measured[i].metric)) return false;
    return true;
  }

  hasRoom(): boolean {
    return this.everything || this.core.hasRoom;
  }

  offer(record: EventRecord | SpanRecord, bytes: number): void {
    this.left--;
    this.core.offer(record, bytes);
  }

  lose(entry: Entry | undefined, reason: string, count: number): void {
    this.core.loseWorkers(entry, reason, count);
  }

  refuse(reason: string, count: number, id: Uint8Array | undefined): void {
    this.core.refuseWorkers(reason, count, id);
  }

  measure(measured: Measured): void {
    this.left--;
    this.core.measureWorkers(measured);
  }

  module(id: string, part: number, listing: string): void {
    const { modules } = this.threads, known = modules[id] ?? ({ __proto__: null } as unknown as Record<number, string>);
    if (known[part] === listing || (known[part] === undefined && ++this.listings > MAX_LISTINGS)) return;
    known[part] = listing;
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
