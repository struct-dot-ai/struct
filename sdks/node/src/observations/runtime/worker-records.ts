/**
 * A worker's captured events and spans as messages in its shared block, and the main thread's
 * reading of them. Field values are written once, by the worker, as a batch carries them: the main
 * thread copies those bytes and never decodes a captured value.
 *
 * What the worker can't pass on it counts, by reason and definition, in the block itself. So the
 * main thread learns of every lost record even when the block is full or the worker is terminated.
 * The modules a worker loads (`worker-link.ts`) arrive in the same order.
 */
import { append, saved, utf8, viewLength } from './primordials.js';
import { drawRandom, type MetricAction, type PassOn } from './core/core.js';
import {
  Encoded,
  type EncodedContribution,
  type Entry,
  EventRecord,
  fields,
  hexBytes,
  LITTLE,
  SEED_BYTES,
  SharedSpanIds,
  SpanRecord,
  writeEntry,
  writeLinks,
  Writer,
} from './core/codec.js';
import { RING_BYTES } from '../worker-threads.js';
import { type Block, COUNT_ROWS, FILLING, MESSAGE_HEAD_BYTES, MODULE, SPARE_BYTES } from './worker-memory.js';
import { MetricWriter } from './worker-metrics.js';

const ENTRY = 0;
const ROW = 1;
const EVENT = 2;
const SPAN = 3;

/** Entries a worker names by number. Past them it numbers from 0 again. */
const MAX_ENTRIES = 4096;
/** What the main thread's queue is charged for a record beside its bytes. */
const RECORD_OVERHEAD = 128;

/** An event's parts that aren't always there. */
const IN_TRACE = 1;
const IN_SPAN = 2;

/** A count's row: what it counts, records of an entry or refusals of a definition. */
const LOST = 0;
const REFUSED = 1;
/** The first row needs no definition: what was lost or refused when there was no room to say whose, or why. */
const UNNAMED = 0;

export class RecordWriter implements PassOn {
  private readonly metrics: MetricWriter;
  private readonly out = new Writer(1024);
  private readonly part = new Writer(1024);
  private entries = { __proto__: null } as unknown as Record<string, number | undefined>;
  private entryCount = 0;
  private readonly rows = { __proto__: null } as unknown as Record<string, number | undefined>;
  private rowCount = UNNAMED + 1;

  /** `onFull`: called with each record and measurement while the block is fuller than `FILLING`. */
  constructor(private readonly block: Block, private readonly onFull?: () => void) {
    this.metrics = new MetricWriter(block);
  }

  /** Passes a record on, or counts it as lost. */
  write(record: EventRecord | SpanRecord): void {
    let reason = 'encode_failed';
    try {
      if (record instanceof SpanRecord) this.span(record);
      else this.event(record);
      const sent = this.send(SPARE_BYTES);
      if (this.block.fuller(FILLING)) this.onFull?.();
      if (sent) return;
      reason = this.out.n > RING_BYTES - SPARE_BYTES ? 'record_too_large' : 'queue_full';
    } catch (error) {
      if (error === NO_ROOM) reason = 'queue_full';
    }
    this.lose(record instanceof SpanRecord ? record.contributions[0].entry : record.entry, reason);
  }

  /** Adds a measurement to its series, or counts it as lost. */
  measure(action: MetricAction, amount: number | bigint, fields: readonly unknown[], at: number): void {
    const added = this.metrics.add(action, amount, fields, at);
    if (this.block.fuller(FILLING)) this.onFull?.();
    if (!added) this.lose(action.entry, 'queue_full');
  }

  /** Counts a refusal, of one definition when `id` (and the same in `hex`) names it. */
  refuse(reason: string, count: number, id?: Uint8Array, hex = ''): void {
    const row = this.row(`${hex}/${reason}`, (out) => {
      out.u8(REFUSED);
      out.u8(id === undefined ? 0 : 1);
      if (id !== undefined) out.raw(id, 32);
      out.text(reason);
    });
    this.block.count(row ?? UNNAMED, count);
  }

  private lose(entry: Entry, reason: string): void {
    let row: number | undefined;
    try {
      const index = this.entry(entry);
      row = this.row(`${entry.key}/${reason}`, (out) => {
        out.u8(LOST);
        out.varint(index);
        out.text(reason);
      });
    } catch {
      // No room to name it.
    }
    this.block.count(row ?? UNNAMED, 1);
  }

  private row(key: string, define: (out: Writer) => void): number | undefined {
    const known = this.rows[key];
    if (known !== undefined || this.rowCount === COUNT_ROWS) return known;
    define(this.begin(ROW));
    if (!this.send()) return undefined;
    return (this.rows[key] = this.rowCount++);
  }

  /** The number the main thread knows `entry` by. Throws when there is no room to tell it. */
  private entry(entry: Entry): number {
    const known = this.entries[entry.key];
    if (known !== undefined) return known;
    if (this.entryCount === MAX_ENTRIES) {
      this.entries = { __proto__: null } as unknown as Record<string, number | undefined>;
      this.entryCount = 0;
    }
    this.begin(ENTRY);
    this.out.varint(this.entryCount);
    this.out.text(entry.key);
    writeEntry(this.out, entry);
    if (!this.send()) throw NO_ROOM;
    return (this.entries[entry.key] = this.entryCount++);
  }

  private event(record: EventRecord): void {
    const entry = this.entry(record.entry);
    const enclosing = record.enclosing;
    const out = this.begin(EVENT);
    out.varint(entry);
    out.f64(record.time);
    out.u8((record.traceId === null ? 0 : IN_TRACE) | (enclosing === null ? 0 : IN_SPAN));
    if (record.traceId !== null) {
      out.text(record.traceId);
      out.text(record.spanId as string);
      out.u8(record.flags & 0xff);
    }
    if (enclosing !== null) this.ids(enclosing);
    fields(out, record.entry.signature, record.values, true);
  }

  private span(record: SpanRecord): void {
    const entries = { __proto__: null } as unknown as Record<number, number>, { length } = record.contributions;
    for (let i = 0; i < length; i++) entries[i] = this.entry(record.contributions[i].entry);
    const out = this.begin(SPAN);
    out.text(record.traceId ?? '');
    out.text(record.parentSpanId ?? '');
    out.varint(record.flags);
    out.f64(record.start);
    out.f64(record.durationNs);
    out.u8(record.completion);
    out.u8(record.statusCode);
    out.text(record.statusMessage);
    out.text(record.traceState);
    // Without an event that names it, the batch gives the span its ID.
    const named = record.ids !== null && record.ids.span !== null;
    out.u8(named ? 1 : 0);
    if (named) this.ids(record.ids as SharedSpanIds);
    out.varint(length);
    const part = this.part;
    for (let i = 0; i < length; i++) {
      const contribution = record.contributions[i];
      out.varint(entries[i]);
      out.u8(contribution.completion);
      part.restart(16 * 1024, 1024);
      writeLinks(part, contribution.links);
      out.varint(part.n);
      out.append(part);
      part.reset();
      fields(part, contribution.entry.signature, contribution.values, true);
      out.varint(part.n);
      out.append(part);
    }
  }

  /** A span's own IDs, drawn when its first event leaves: its other events and the span carry the same. */
  private ids(ids: SharedSpanIds): void {
    if (ids.span === null) {
      ids.assign(drawRandom(1) as Uint8Array, SEED_BYTES);
    }
    this.out.text(ids.key);
    this.out.raw(ids.span as Uint8Array, 8);
    this.out.varint(ids.flags);
  }

  private begin(kind: number): Writer {
    const out = this.out;
    out.restart(64 * 1024, 1024);
    out.u8(kind);
    // The length, filled in by `send`.
    for (let i = 0; i < 4; i++) out.u8(0);
    return out;
  }

  private send(spare = 0): boolean {
    const { bytes, n } = this.out;
    for (let i = 0; i < 4; i++) bytes[1 + i] = (n >>> (8 * i)) & 255;
    return this.block.write(bytes, n, spare);
  }
}

const NO_ROOM = { noRoom: true };
const UNREADABLE = { unreadable: true };

/** A module a worker loaded: its functions, guarded and not. */
export interface WorkerModule {
  file: string;
  sites: { symbol: string; line: number | null; params: (string | null)[]; async: boolean; kind: string }[];
  unguarded: { symbol: string; reason: string }[];
}
type ModuleText = [file: string, sites: [string, number | null, (string | null)[], boolean, string][], skipped: [string, string][]];

/** What the main thread does with what a worker passed on. */
export interface RecordTarget {
  /** Whether the queue takes another record. What it can't take yet stays in the worker's block. */
  hasRoom(): boolean;
  offer(record: EventRecord | SpanRecord, bytes: number): void;
  /** Counts lost records of an entry, or of none that is known. */
  lose(entry: Entry | undefined, reason: string, count: number): void;
  refuse(reason: string, count: number, id: Uint8Array | undefined): void;
  /** Takes one part of a module's listing, for `readModule`. */
  module(id: string, part: number, listing: string): void;
}

/** What a worker's messages so far have defined: later ones, and its counts, refer to it by number. */
export interface Defined {
  entries: Record<number, Entry | undefined>;
  rows: ((target: RecordTarget, count: number) => void)[];
  /** How many messages with modules were read. */
  modules: number;
}

export function nothingDefined(): Defined {
  return {
    entries: { __proto__: null } as unknown as Defined['entries'],
    rows: [(target, count) => target.lose(undefined, 'queue_full', count)],
    modules: 0,
  };
}

export class RecordReader {
  constructor(readonly block: Block, private readonly defined = nothingDefined()) {}

  /**
   * Takes about the next `most` messages of those the worker wrote up to `end`, in order, while `target`
   * has room. True when none of those up to `end` is left. A message that can't be read is counted as
   * `decode_failed`; past one with an impossible length, where the next starts is unknown, so the rest
   * goes with it.
   */
  read(target: RecordTarget, end = this.block.written, most = Infinity): boolean {
    const { rows } = this.defined;
    const from = new Reader(this.block.unread(end, most));
    const length = viewLength(from.bytes);
    let at = 0;
    while (at < length && target.hasRoom()) {
      let next = length;
      try {
        from.at = at;
        from.end = length;
        const kind = from.u8(), size = from.u32();
        if (size < MESSAGE_HEAD_BYTES || size > length - at) throw UNREADABLE;
        from.end = next = at + size;
        this.message(from, kind, size + RECORD_OVERHEAD, target);
      } catch {
        target.lose(undefined, 'decode_failed', 1);
      }
      at = next;
    }
    this.block.release(at);
    for (let row = 0; row < rows.length; row++) {
      const count = this.block.takeCount(row);
      if (count !== 0) rows[row](target, count);
    }
    return this.block.pending(end) === 0;
  }

  private message(from: Reader, kind: number, charge: number, target: RecordTarget): void {
    const { entries, rows } = this.defined;
    if (kind === ENTRY) {
      const index = from.varint();
      entries[index] = from.entry();
    } else if (kind === ROW) {
      if (from.u8() === LOST) {
        const entry = this.entry(from), reason = from.text();
        append(rows, (to, count) => to.lose(entry, reason, count));
      } else {
        const id = from.u8() === 1 ? from.raw(32) : undefined, reason = from.text();
        append(rows, (to, count) => to.refuse(reason, count, id));
      }
    } else if (kind === EVENT) {
      target.offer(this.event(from), charge);
    } else if (kind === SPAN) {
      target.offer(this.span(from), charge);
    } else if (kind === MODULE) {
      this.defined.modules++;
      const part = from.u32(), id = from.text(from.u32());
      target.module(id, part, from.text(from.end - from.at));
    } else {
      throw UNREADABLE;
    }
  }

  private entry(from: Reader): Entry {
    const entry = this.defined.entries[from.varint()];
    if (entry === undefined) throw UNREADABLE;
    return entry;
  }

  private event(from: Reader): EventRecord {
    const entry = this.entry(from);
    const time = from.f64();
    const parts = from.u8();
    const inTrace = (parts & IN_TRACE) !== 0;
    const traceId = inTrace ? from.text() : null;
    const spanId = inTrace ? from.text() : null;
    const flags = inTrace ? from.u8() : 0;
    const enclosing = (parts & IN_SPAN) !== 0 ? from.ids() : null;
    return new EventRecord(entry, time, traceId, spanId, flags, from.encoded(from.end - from.at), enclosing);
  }

  private span(from: Reader): SpanRecord {
    const traceId = from.text(), parentSpanId = from.text();
    const flags = from.varint();
    const start = from.f64(), duration = from.f64();
    const completion = from.u8(), status = from.u8();
    const message = from.text(), traceState = from.text();
    const ids = from.u8() === 1 ? from.ids() : null;
    const count = from.varint(), contributions = [this.contribution(from)];
    for (let i = 1; i < count; i++) append(contributions, this.contribution(from));
    return new SpanRecord(traceId, parentSpanId, flags, start, duration, completion, status, message, contributions, ids, traceState);
  }

  private contribution(from: Reader): EncodedContribution {
    const entry = this.entry(from), completion = from.u8();
    const links = from.encoded(from.varint()), values = from.encoded(from.varint());
    return { entry, completion, values, links };
  }
}

/** The module whose functions `worker-link.ts` listed in these parts, of which some may be missing yet. */
export function readModule(listings: Record<number, string>): WorkerModule {
  const module: WorkerModule = { file: '', sites: [], unguarded: [] }, parts = saved.keys(listings);
  for (let l = 0; l < parts.length; l++) {
    const listing = saved.parseJson(listings[+parts[l]]) as ModuleText;
    const sites = listing[1], skipped = listing[2];
    module.file = listing[0];
    for (let i = 0; i < sites.length; i++) {
      append(module.sites, { symbol: sites[i][0], line: sites[i][1], params: sites[i][2], async: sites[i][3], kind: sites[i][4] });
    }
    for (let i = 0; i < skipped.length; i++) append(module.unguarded, { symbol: skipped[i][0], reason: skipped[i][1] });
  }
  return module;
}

const float = new Float64Array(1);
const floatBytes = new Uint8Array(float.buffer);

/** Reads what `Writer` writes. Throws at `end`, so no loop over a damaged message runs on. */
class Reader {
  at = 0;
  end = 0;

  constructor(readonly bytes: Uint8Array) {}

  /** Passes `count` bytes and says where they start. */
  private take(count: number): number {
    const at = this.at;
    if (!(count <= this.end - at)) throw UNREADABLE;
    this.at = at + count;
    return at;
  }

  u8(): number {
    return this.bytes[this.take(1)];
  }

  u32(): number {
    const { bytes } = this, at = this.take(4);
    return (bytes[at] | (bytes[at + 1] << 8) | (bytes[at + 2] << 16) | (bytes[at + 3] << 24)) >>> 0;
  }

  varint(): number {
    let value = 0;
    for (let scale = 1; ; scale *= 128) {
      const byte = this.u8();
      value += (byte & 127) * scale;
      if (byte < 128) return value;
    }
  }

  f64(): number {
    const at = this.take(8);
    for (let i = 0; i < 8; i++) floatBytes[LITTLE ? i : 7 - i] = this.bytes[at + i];
    return float[0];
  }

  /** A copy, so what outlives this read doesn't keep all of it. */
  raw(count: number): Uint8Array {
    const at = this.take(count), out = new saved.Uint8Array(count);
    for (let i = 0; i < count; i++) out[i] = this.bytes[at + i];
    return out;
  }

  text(count = this.varint()): string {
    const at = this.take(count);
    return count === 0 ? '' : utf8(saved.apply(saved.typedArraySubarray, this.bytes, [at, at + count]) as Uint8Array);
  }

  encoded(count: number): Encoded {
    return new Encoded(this.bytes, this.take(count), count);
  }

  ids(): SharedSpanIds {
    const key = this.text();
    const span = this.raw(8);
    const ids = new SharedSpanIds(null, null, this.varint());
    ids.key = key;
    ids.trace = hexBytes(key, 16);
    ids.span = span;
    return ids;
  }

  /** What `writeEntry` wrote, after the entry's key. */
  entry(): Entry {
    const key = this.text();
    const id = this.raw(32);
    const kind = this.u8();
    const signature: number[] = [];
    for (let left = this.varint(); left > 0; left--) append(signature, this.u8());
    const observationId = this.text();
    const overlayId = this.u8() === 1 ? this.text() : undefined;
    const revision = this.varint();
    const has = this.u8();
    return {
      key, kind, id, signature, observationId, observations: observationId === '' ? [] : [observationId], overlayId, revision,
      functionName: (has & 1) !== 0 ? this.text() : null,
      filePath: (has & 2) !== 0 ? this.text() : null,
      line: (has & 4) !== 0 ? this.varint() : null,
    };
  }
}
