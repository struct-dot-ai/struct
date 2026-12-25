/**
 * A worker thread's guarded modules. It tells the main thread which functions the worker loaded,
 * and loads the capture code (`worker-runtime.ts`) with the first call of a function that has an
 * Observation. A worker whose functions have none never loads it.
 *
 * Nothing here runs on a timer or waits for a message: the worker looks at the shared memory when
 * one of its guarded functions runs, and the main thread sets all its guard slots when something
 * changed. So it works in the middle of a long job, and in a pool that freezes its idle workers.
 */
import { threadId } from 'node:worker_threads';

import { loadWorkerRuntime } from '../load-local.js';
import { RING_BYTES, type Threads } from '../worker-threads.js';
import type { GuardSite, ModuleRecord, SkippedSite } from './runtime.js';
import { type Block, MAX_FAULTS, MESSAGE_HEAD_BYTES, MODULE, SPARE_BYTES, targetHash, WorkerMemory } from './worker-memory.js';
import type { WorkerRuntime } from './worker-runtime.js';

/** Functions one message names: a bundled app's file can hold more than a block has room for. */
export const MODULE_PART = 256;
/** Times a worker tries to load the capture code. */
const LOAD_ATTEMPTS = 10;

// Saved here for the reason `worker-memory.ts` gives.
const { apply } = Reflect;
const { isArray } = Array;
const { ceil, max } = Math;
/** Only ever given a string, so no `toJSON` runs. */
const quote = JSON.stringify as (text: string) => string;
const { encode } = TextEncoder.prototype;
const encoder = new TextEncoder();
const { set } = Object.getPrototypeOf(Uint8Array.prototype) as Uint8Array;
const viewLength = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(Uint8Array.prototype), 'length')!.get as (this: Uint8Array) => number;
const Bytes = Uint8Array;

export class WorkerLink {
  readonly memory: WorkerMemory;
  /** The capture code, from the first call that needs it until it failed. */
  runtime: WorkerRuntime | undefined;
  /** Held from the first guarded module on. Undefined for good when no block was free then. */
  private block: Block | undefined;
  private claimed = false;
  /** The modules that registered, in order, and how far the main thread was told of them. */
  private readonly records = { __proto__: null } as unknown as Record<number, ModuleRecord>;
  private count = 0;
  private told = 0;
  private part = 0;
  private readonly byId = { __proto__: null } as unknown as Record<string, ModuleRecord | undefined>;
  private failures = 0;

  constructor(readonly threads: Threads, private readonly thread: number = threadId) {
    this.memory = new WorkerMemory(threads);
  }

  /** A transformed module registers (its header's call). Undefined leaves its guards dormant. */
  module(id: unknown, file: unknown, sites: unknown, skipped: unknown): ModuleRecord | undefined {
    try {
      if (typeof id !== 'string' || !isArray(sites)) return undefined;
      if (!this.claimed) {
        this.claimed = true;
        this.block = this.memory.claim(this.thread, this.threads.parent);
      }
      const block = this.block;
      if (block === undefined) return undefined;
      const module = { id, file: typeof file === 'string' ? file : '', sites: sites as GuardSite[], skipped: isArray(skipped) ? skipped as SkippedSite[] : [] };
      // The same file evaluated again (a cleared CommonJS cache) shares its record. A changed one stays dormant, as on the main thread.
      const known = this.byId[id];
      if (known !== undefined) return listing(known, 0, Infinity) === listing(module, 0, Infinity) ? known : undefined;
      const slots = block.takeSlots(module.sites.length);
      if (slots === undefined) return undefined;
      const record: ModuleRecord = {
        ...module,
        // Shared memory holds numbers only: 1 while the guard is to call `enter`.
        slots: slots as unknown as ModuleRecord['slots'],
        enter: (index, self, args) => this.enter(record, slots, index, self, args),
        exit: (token, kind, value) => this.runtime?.exitCall(record, token, kind, value),
      };
      this.byId[id] = record;
      this.records[this.count++] = record;
      block.announce(max(1, ceil(max(module.sites.length, module.skipped.length) / MODULE_PART)));
      this.tell();
      this.runtime?.add(record);
      return record;
    } catch {
      return undefined;
    }
  }

  /** Hands the capture code every module so far. */
  each(visit: (record: ModuleRecord) => void): void {
    for (let i = 0; i < this.count; i++) visit(this.records[i]);
  }

  private enter(record: ModuleRecord, slots: Int32Array, index: number, self: unknown, args: unknown[]): number {
    try {
      this.tell();
      const { memory, threads } = this;
      if (this.runtime === undefined) {
        const version = memory.version();
        const off = version === 0 || threads.own?.off === true || memory.faults() >= MAX_FAULTS || this.failures === LOAD_ATTEMPTS;
        const named = off ? false : memory.targets(version, targetHash(record.id, record.sites[index].symbol));
        // Undefined when that publication was replaced meanwhile: the slot stays set, so the next call looks again.
        if (named === undefined) return 0;
        if (!named) {
          memory.rest(slots, index, version);
          return 0;
        }
        this.load();
      }
      return this.runtime === undefined ? 0 : this.runtime.enterCall(record, slots, index, self, args);
    } catch {
      return 0;
    }
  }

  /** Loads the capture code. The function's next call tries again when it can't. */
  private load(): void {
    try {
      this.runtime = loadWorkerRuntime().startWorkerRuntime(this, this.block as Block);
    } catch {
      if (++this.failures === LOAD_ATTEMPTS) this.memory.unserved();
    }
  }

  /** Tells the main thread of the modules it doesn't know of yet, as far as there is room. */
  private tell(): void {
    const block = this.block as Block;
    for (; this.told < this.count; this.told++, this.part = 0) {
      // This worker's struct.init() turned Observations off: what it loads isn't captured.
      if (this.threads.own?.off === true) return;
      const record = this.records[this.told];
      do {
        if (block.pending() > RING_BYTES / 2) return this.memory.callMain();
        const message = moduleMessage(record, this.part), size = apply(viewLength, message, []);
        // One that never fits is left out.
        if (size > RING_BYTES - SPARE_BYTES) block.announce(-1);
        else if (!block.write(message, size, SPARE_BYTES)) return this.memory.callMain();
        this.part += MODULE_PART;
      } while (this.part < record.sites.length || this.part < record.skipped.length);
    }
  }
}

/** The registry's `module()` in a worker thread. */
export function linkWorker(threads: Threads): (id: unknown, file: unknown, sites: unknown, skipped: unknown) => ModuleRecord | undefined {
  const link = new WorkerLink(threads);
  return (id, file, sites, skipped) => link.module(id, file, sites, skipped);
}

/** The module's functions from `from` up to `to`, guarded and not, as `readModule` reads them. */
function listing(module: Pick<ModuleRecord, 'file' | 'sites' | 'skipped'>, from: number, to: number): string {
  let sites = '', skipped = '';
  for (let i = from; i < to && i < module.sites.length; i++) {
    const { symbol, line, params, async, kind } = module.sites[i];
    let names = '';
    for (let p = 0; p < params.length; p++) names += (p === 0 ? '' : ',') + (typeof params[p] === 'string' ? quote(params[p] as string) : 'null');
    sites += `${i === from ? '' : ','}[${quote(symbol)},${typeof line === 'number' ? line : 'null'},[${names}],${async === true},${quote(kind)}]`;
  }
  for (let i = from; i < to && i < module.skipped.length; i++) {
    skipped += `${i === from ? '' : ','}[${quote(module.skipped[i].symbol)},${quote(module.skipped[i].reason)}]`;
  }
  return `[${quote(module.file)},[${sites}],[${skipped}]]`;
}

/** The part's number, the length of the module's ID, the ID and the listing. */
function moduleMessage(record: ModuleRecord, part: number): Uint8Array {
  const id = apply(encode, encoder, [record.id]) as Uint8Array;
  const text = apply(encode, encoder, [listing(record, part, part + MODULE_PART)]) as Uint8Array;
  const idLength = apply(viewLength, id, []), head = MESSAGE_HEAD_BYTES + 8;
  const size = head + idLength + apply(viewLength, text, []);
  const out = new Bytes(size);
  const u32 = (at: number, value: number): void => {
    for (let i = 0; i < 4; i++) out[at + i] = (value >>> (8 * i)) & 255;
  };
  out[0] = MODULE;
  u32(1, size);
  u32(MESSAGE_HEAD_BYTES, part / MODULE_PART);
  u32(MESSAGE_HEAD_BYTES + 4, idLength);
  apply(set, out, [id, head]);
  apply(set, out, [text, head + idLength]);
  return out;
}
