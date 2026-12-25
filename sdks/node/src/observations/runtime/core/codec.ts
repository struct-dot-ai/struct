/**
 * Format 2 (`SOC2`) batches match the Rust encoder. Each batch has a record header,
 * trailer, definition table, trace table and framed records.
 * The batcher runs this off the guarded calls, using the bounded values prepared by capture.
 */
import { TextEncoder } from 'node:util';

import { append, saved, type SavedSet } from '../primordials.js';
import { BOOL, FLOAT, INT, Issue, LongText, STRING_LIMIT } from './values.js';

const MAGIC = [0x53, 0x4f, 0x43, 0x32];
export const MAX_BATCH_BYTES = 1 << 20;
export const MAX_RECORDS = 4096;
export const MAX_DEFINITIONS = 256;
const MAX_REFUSAL_BYTES = 64 * 1024;
const MAX_TRAILER_BYTES = MAX_REFUSAL_BYTES + 21;
const TRUNCATED = 8;

const KIND_EVENT = 0;
const KIND_SPAN = 1;
const KIND_METRIC = 2;

const encoder = new TextEncoder();
const float = new Float64Array(1);
const floatBytes = new Uint8Array(float.buffer);
const bigWord = new BigUint64Array(1);
const bigBytes = new Uint8Array(bigWord.buffer);
float[0] = 1;
/** Typed arrays use the platform's byte order; the format is little-endian. */
export const LITTLE = floatBytes[7] === 0x3f;

/** A definition-table entry: what was true when its records were captured. */
export interface Entry {
  /** Identifies the entry within a batch: one slot per key. */
  key: string;
  kind: number;
  /** The encoding ID, 32 bytes. */
  id: Uint8Array;
  signature: readonly number[];
  /** Empty for a metric, which several Observations can declare. */
  observationId: string;
  /** Whose records these are. */
  observations: readonly string[];
  overlayId?: string;
  revision: number;
  functionName: string | null;
  filePath: string | null;
  line: number | null;
}

export function addOwners(owners: SavedSet<string>, entry: Entry): void {
  for (let i = 0; i < entry.observations.length; i++) owners.add(entry.observations[i]);
}

/** Values or links a worker thread already wrote as this format writes them. */
export class Encoded {
  constructor(
    readonly bytes: Uint8Array,
    readonly at: number,
    readonly count: number
  ) {}
}

/** How many events and spans have been drained into batches, and how many metric intervals with every point. */
export interface Drained { readonly events: number; readonly intervals: number }
/** How many of a batch's records each definition has, so a lost batch is counted record by record, and what was drained before it. */
export interface BatchContents { readonly records: readonly { readonly entry: Entry; readonly count: number }[]; readonly before: Drained }

export class EventRecord {
  constructor(
    readonly entry: Entry,
    readonly time: number,
    readonly traceId: string | null,
    readonly spanId: string | null,
    readonly flags: number,
    readonly values: readonly unknown[] | Encoded,
    readonly enclosing: SharedSpanIds | null = null
  ) {}
}

export class SharedSpanIds {
  trace: Uint8Array | null = null;
  span: Uint8Array | null = null;
  key = '';

  constructor(
    readonly parentTrace: string | null,
    readonly parentSpan: string | null,
    public flags: number
  ) {}

  assign(bytes: Uint8Array, at: number): void {
    const span = new saved.Uint8Array(8);
    for (let i = 0; i < 8; i++) span[i] = bytes[at + i];
    this.span = span;
    const parentTrace = hexBytes(this.parentTrace, 16);
    if (parentTrace !== null && hexBytes(this.parentSpan, 8) !== null) {
      this.trace = parentTrace;
      this.key = this.parentTrace as string;
      return;
    }
    const trace = new saved.Uint8Array(16);
    const hex = '0123456789abcdef';
    let key = '';
    for (let i = 0; i < 16; i++) {
      const b = bytes[at + 8 + i];
      trace[i] = b;
      key += hex[b >> 4] + hex[b & 15];
    }
    this.trace = trace;
    this.key = key;
    this.flags = SAMPLED;
  }
}

export interface Contribution {
  entry: Entry;
  completion: number;
  values: readonly unknown[];
  links?: SpanLink[];
}

/** A contribution a worker thread encoded. */
export interface EncodedContribution {
  entry: Entry;
  completion: number;
  values: Encoded;
  links: Encoded;
}

export interface SpanLink {
  traceId: Uint8Array;
  spanId: Uint8Array;
  flags: number;
  traceState: string;
  attributes: { key: string; type: number; value: unknown }[];
  bytes: number;
}

/**
 * A span as its call left it: the caller's trace context as read (hex, unchecked), or null for a
 * root. When an event names this span, whichever record drains first assigns the shared IDs.
 */
export class SpanRecord {
  constructor(
    readonly traceId: string | null,
    readonly parentSpanId: string | null,
    /** OTLP span flags for its parent: the caller's trace flags and remoteness. */
    readonly flags: number,
    readonly start: number,
    readonly durationNs: number,
    readonly completion: number,
    /** OTLP's status code: 0 unset, 1 ok, 2 error, and an error's message. */
    readonly statusCode: number,
    readonly statusMessage: string,
    readonly contributions: readonly (Contribution | EncodedContribution)[],
    readonly ids: SharedSpanIds | null = null,
    readonly traceState = ''
  ) {}
}

/** A metric point's aggregate: format 2's tag. */
export const INT_SUM = 0;
export const FLOAT_SUM = 1;
export const INT_GAUGE = 2;
export const FLOAT_GAUGE = 3;
export const EXPONENTIAL_HISTOGRAM = 5;
/** A point's series flags. */
export const NEW_SERIES = 1;
export const OVERFLOW_SERIES = 2;

/** A base-2 exponential histogram point: positive buckets only. */
export interface HistogramPoint {
  count: number;
  sum: number;
  min: number;
  max: number;
  zero: number;
  scale: number;
  offset: number;
  counts: readonly number[];
}

export class PointRecord {
  constructor(
    readonly entry: Entry,
    readonly attributes: readonly unknown[] | Encoded,
    readonly time: number,
    /** Monotonic nanoseconds, or null for no start time (a gauge: Unix time 0). */
    readonly start: number | null,
    /** `NEW_SERIES` and `OVERFLOW_SERIES`. */
    readonly series: number,
    readonly aggregate: number,
    /** A sum or a gauge's last value; unused for a histogram. */
    readonly value: number | bigint,
    readonly histogram: HistogramPoint | null
  ) {}
}

export type BatchRecord = EventRecord | SpanRecord | PointRecord;

/** A growable little-endian byte buffer. */
export class Writer {
  bytes: Uint8Array;
  n = 0;
  private cap: number;

  constructor(cap: number) {
    this.bytes = new saved.Uint8Array(cap);
    this.cap = cap;
  }

  reset(): void {
    this.n = 0;
  }

  room(count: number): void {
    if (this.n + count <= this.cap) return;
    let cap = this.cap * 2;
    while (cap < this.n + count) cap *= 2;
    const next = new saved.Uint8Array(cap);
    saved.apply(saved.typedArraySet, next, [this.bytes]);
    this.bytes = next;
    this.cap = cap;
  }

  u8(value: number): void {
    this.room(1);
    this.bytes[this.n++] = value;
  }

  varint(value: number): void {
    this.room(10);
    while (value >= 128) {
      const low = value % 128;
      this.bytes[this.n++] = low | 128;
      value = (value - low) / 128;
    }
    this.bytes[this.n++] = value;
  }

  bigVarint(value: bigint): void {
    this.room(10);
    while (value >= 128n) {
      this.bytes[this.n++] = saved.Number(value & 127n) | 128;
      value >>= 7n;
    }
    this.bytes[this.n++] = saved.Number(value);
  }

  /** A signed integer's zigzag varint: a safe Number exactly, past 2^52 through BigInt. */
  zigzag(value: number | bigint): void {
    if (typeof value === 'number') {
      if (value >= -4503599627370496 && value <= 4503599627370496) {
        this.varint(value >= 0 ? value * 2 : -value * 2 - 1);
        return;
      }
      value = saved.BigInt(value);
    }
    this.bigVarint(value >= 0n ? value * 2n : -value * 2n - 1n);
  }

  raw(bytes: Uint8Array, count: number): void {
    this.rawAt(bytes, 0, count);
  }

  rawAt(bytes: Uint8Array, offset: number, count: number): void {
    this.room(count);
    if (count < 64) {
      for (let i = 0; i < count; i++) this.bytes[this.n + i] = bytes[offset + i];
    } else {
      saved.apply(saved.typedArraySet, this.bytes, [saved.apply(saved.typedArraySubarray, bytes, [offset, offset + count]), this.n]);
    }
    this.n += count;
  }

  /** Starts over, and lets go of a buffer one large batch grew past `limit`. */
  restart(limit: number, cap: number): void {
    this.n = 0;
    if (this.cap <= limit) return;
    this.bytes = new saved.Uint8Array(cap);
    this.cap = cap;
  }

  append(other: Writer): void {
    this.raw(other.bytes, other.n);
  }

  /** The bytes written, in an array of exactly their size, so delivery charges what it holds. */
  finish(): Uint8Array {
    if (this.n === this.cap) return this.bytes;
    return new saved.Uint8Array(saved.apply(saved.typedArraySubarray, this.bytes, [0, this.n]) as Uint8Array);
  }

  f64(value: number): void {
    float[0] = value;
    this.room(8);
    for (let i = 0; i < 8; i++) this.bytes[this.n + i] = floatBytes[LITTLE ? i : 7 - i];
    this.n += 8;
  }

  u64(value: bigint): void {
    bigWord[0] = value;
    this.room(8);
    for (let i = 0; i < 8; i++) this.bytes[this.n + i] = bigBytes[LITTLE ? i : 7 - i];
    this.n += 8;
  }

  /** A trusted string (an ID, a path, a name): its whole UTF-8. */
  text(value: string): void {
    if (value.length < 43) {
      // At most 126 bytes: a one-byte length, then the UTF-8 written in place.
      this.room(1 + value.length * 3);
      const into = saved.apply(saved.typedArraySubarray, this.bytes, [this.n + 1]) as Uint8Array;
      const { written } = saved.apply(saved.textEncodeInto, encoder, [value, into]) as { written: number };
      this.bytes[this.n] = written;
      this.n += 1 + written;
      return;
    }
    const bytes = saved.apply(saved.textEncode, encoder, [value]) as Uint8Array;
    const count = saved.apply(saved.typedArrayLength, bytes, []) as number;
    this.varint(count);
    this.raw(bytes, count);
  }
}

/** The hexadecimal ID's bytes, or null when it isn't `count` bytes of hex or is all zero. */
export function hexBytes(hex: unknown, count: number): Uint8Array | null {
  if (typeof hex !== 'string' || hex.length !== count * 2) return null;
  const out = new saved.Uint8Array(count);
  let nonzero = 0;
  for (let i = 0; i < count; i++) {
    const high = digit(saved.uncurriedCharCodeAt(hex, i * 2));
    const low = digit(saved.uncurriedCharCodeAt(hex, i * 2 + 1));
    if (high < 0 || low < 0) return null;
    out[i] = high * 16 + low;
    nonzero |= out[i];
  }
  return nonzero === 0 ? null : out;
}

function readEventId(hex: unknown, count: number, out: Uint8Array, offset: number): boolean {
  if (typeof hex !== 'string' || hex.length !== count * 2) return false;
  let nonzero = 0;
  for (let i = 0; i < count; i++) {
    const high = digit(saved.uncurriedCharCodeAt(hex, i * 2));
    const low = digit(saved.uncurriedCharCodeAt(hex, i * 2 + 1));
    if (high < 0 || low < 0) return false;
    const byte = high * 16 + low;
    out[offset + i] = byte;
    nonzero |= byte;
  }
  return nonzero !== 0;
}

export function isHexId(hex: string, count: number): boolean {
  const length = count * 2;
  if (hex.length !== length) return false;
  let nonzero = 0;
  for (let i = 0; i < length; i++) {
    const n = digit(saved.uncurriedCharCodeAt(hex, i));
    if (n < 0) return false;
    nonzero |= n;
  }
  return nonzero !== 0;
}

function digit(code: number): number {
  if (code >= 48 && code <= 57) return code - 48;
  if (code >= 97 && code <= 102) return code - 87;
  if (code >= 65 && code <= 70) return code - 55;
  return -1;
}

/** One resource attribute value: a scalar, or an array of one scalar type. */
export type ResourceValue = { tag: number; value: unknown } | { tag: 4; element: number; values: unknown[] };

export interface Header {
  stream: Uint8Array;
  resource: readonly [string, ResourceValue][];
  schemaUrl: string;
}

export interface Trailer {
  /** Reason totals, in name order. */
  reasons: readonly [string, number][];
  /** Per-definition refusal counters, in the order the trailer takes them while they fit. */
  counters: readonly RefusalCounter[];
}

/** One metric instrument's diagnostic: cumulative within its epoch, under a reason of the trailer. */
export interface RefusalCounter {
  id: Uint8Array;
  epoch: number;
  reason: number;
  count: number;
}

function varintBytes(value: number): number {
  let bytes = 1;
  while (value >= 128) {
    value = (value - (value % 128)) / 128;
    bytes++;
  }
  return bytes;
}

function scalar(out: Writer, tag: number, value: unknown): void {
  out.u8(tag);
  bare(out, tag, value);
}

function bare(out: Writer, tag: number, value: unknown): void {
  if (tag === INT) out.zigzag(value as number | bigint);
  else if (tag === FLOAT) out.f64(value as number);
  else if (tag === BOOL) out.u8(value === true ? 1 : 0);
  else out.text(value as string);
}

/** Random bytes a batch takes: its seed, then each span's ID and a root's trace ID. */
export const SEED_BYTES = 16;
export const SPAN_RANDOM_BYTES = 24;
/**
 * OTLP span flags, as Python native sets them: W3C sampled on every Observation span, whatever the
 * caller's sampling; the parent's remoteness known; and the parent remote. A root has the first two.
 */
export const SAMPLED = 0x01;
export const HAS_IS_REMOTE = 0x100;
export const IS_REMOTE = 0x200;

function head(header: Header, sequence: number, seed: Uint8Array, base: bigint): Writer {
  const out = new Writer(256);
  for (let i = 0; i < 4; i++) out.u8(MAGIC[i]);
  out.raw(header.stream, 16);
  out.varint(sequence);
  out.raw(seed, 16);
  out.u64(base);
  out.varint(header.resource.length);
  for (let i = 0; i < header.resource.length; i++) {
    const pair = header.resource[i];
    out.text(pair[0]);
    const value = pair[1];
    if (value.tag === 4) {
      const array = value as { tag: 4; element: number; values: unknown[] };
      out.u8(4);
      out.u8(array.element);
      out.varint(array.values.length);
      for (let j = 0; j < array.values.length; j++) bare(out, array.element, array.values[j]);
    } else {
      scalar(out, value.tag, (value as { value: unknown }).value);
    }
  }
  out.text(header.schemaUrl);
  out.text('struct.capture');
  out.text('');
  out.text('');
  out.varint(0);
  return out;
}

/** Writes the trailer: every reason total, then the counters that fit the refusal section. The number carried. */
function trailer(out: Writer, trailer: Trailer): number {
  out.u8(0);
  const start = out.n;
  out.varint(trailer.reasons.length);
  for (let i = 0; i < trailer.reasons.length; i++) {
    out.text(trailer.reasons[i][0]);
    out.varint(trailer.reasons[i][1]);
  }
  const counters = trailer.counters;
  let used = out.n - start;
  let carried = 0;
  for (; carried < counters.length; carried++) {
    const counter = counters[carried];
    const size = 32 + varintBytes(counter.epoch) + varintBytes(counter.reason) + varintBytes(counter.count);
    if (used + size + varintBytes(carried + 1) > MAX_REFUSAL_BYTES) break;
    used += size;
  }
  out.varint(carried);
  for (let i = 0; i < carried; i++) {
    const counter = counters[i];
    out.raw(counter.id, 32);
    out.varint(counter.epoch);
    out.varint(counter.reason);
    out.varint(counter.count);
  }
  return carried;
}

/** `encodeBatch`'s working buffers, kept between batches; it never runs inside itself. */
const batchEntries = new Writer(1024);
const batchTraces = new Writer(256);
const batchBody = new Writer(256);
const batchFramed = new Writer(64 * 1024);

/**
 * Builds a format 2 batch from the first records that fit, in order. `wallBase` converts
 * monotonic nanoseconds to Unix nanoseconds. `random` contains the batch seed, then
 * `SPAN_RANDOM_BYTES` per unshared span, in order. Shared IDs are assigned before encoding.
 */
export function encodeBatch(
  header: Header,
  sequence: number,
  random: Uint8Array,
  wallBase: bigint,
  records: readonly BatchRecord[],
  count: number,
  trailerCounts: Trailer
): { bytes: Uint8Array; taken: number; carried: number } | null {
  if (count === 0) return null;
  const baseRel = saved.round(timeOf(records[0]));
  const baseUnix = wallBase + saved.BigInt(baseRel);
  const top = head(header, sequence, random, baseUnix);
  const entries = batchEntries;
  const traces = batchTraces;
  const body = batchBody;
  const framed = batchFramed;
  entries.restart(16 * 1024, 1024);
  traces.restart(4 * 1024, 256);
  body.restart(16 * 1024, 256);
  framed.restart(256 * 1024, 64 * 1024);
  let eventIds: Uint8Array | undefined;
  const eventIdScratch = (): Uint8Array => (eventIds ??= new saved.Uint8Array(24));
  const slots = { __proto__: null } as unknown as Record<string, number>;
  const traceRefs = { __proto__: null } as unknown as Record<string, number>;
  const added: string[] = [];
  const addedTraces: string[] = [];
  let entryCount = 0;
  let traceCount = 0;
  const slot = (entry: Entry): number => {
    const known = slots[entry.key];
    if (known !== undefined) return known;
    if (entryCount >= MAX_DEFINITIONS) throw FULL;
    writeEntry(entries, entry);
    slots[entry.key] = entryCount;
    append(added, entry.key);
    return entryCount++;
  };
  const traceRef = (key: string, bytes: Uint8Array, offset: number): number => {
    const known = traceRefs[key];
    if (known !== undefined) return known;
    traces.rawAt(bytes, offset, 16);
    traceRefs[key] = ++traceCount;
    append(addedTraces, key);
    return traceCount;
  };
  let taken = 0;
  let spans = 0;
  const limit = count < MAX_RECORDS ? count : MAX_RECORDS;
  for (; taken < limit; taken++) {
    const record = records[taken];
    const entriesBefore = entries.n;
    const entryCountBefore = entryCount;
    const tracesBefore = traces.n;
    const traceCountBefore = traceCount;
    const addedFrom = added.length;
    const addedTracesFrom = addedTraces.length;
    body.reset();
    let kind: number;
    try {
      kind = writeRecord(body, record, slot, traceRef, baseRel, baseUnix, random, SEED_BYTES + spans * SPAN_RANDOM_BYTES, taken, eventIdScratch);
    } catch (error) {
      for (let i = addedFrom; i < added.length; i++) delete slots[added[i]];
      for (let i = addedTracesFrom; i < addedTraces.length; i++) delete traceRefs[addedTraces[i]];
      entries.n = entriesBefore;
      entryCount = entryCountBefore;
      traces.n = tracesBefore;
      traceCount = traceCountBefore;
      if (error === FULL || taken > 0) break;
      // The first record can never be encoded: the caller drops it.
      return { bytes: new saved.Uint8Array(0), taken: 1, carried: 0 };
    }
    const size = top.n + MAX_TRAILER_BYTES + 3 + entries.n + 3 + traces.n + 3 + framed.n + 1 + 3 + body.n;
    if (size > MAX_BATCH_BYTES) {
      for (let i = addedFrom; i < added.length; i++) delete slots[added[i]];
      for (let i = addedTracesFrom; i < addedTraces.length; i++) delete traceRefs[addedTraces[i]];
      entries.n = entriesBefore;
      entryCount = entryCountBefore;
      traces.n = tracesBefore;
      traceCount = traceCountBefore;
      if (taken === 0) return { bytes: new saved.Uint8Array(0), taken: 1, carried: 0 };
      break;
    }
    if (record instanceof SpanRecord && record.ids === null) spans++;
    framed.u8(kind);
    framed.varint(body.n);
    framed.append(body);
  }
  const out = new Writer(top.n + entries.n + traces.n + framed.n + 64);
  out.append(top);
  const carried = trailer(out, trailerCounts);
  out.varint(entryCount);
  out.append(entries);
  out.varint(traceCount);
  out.append(traces);
  out.varint(taken);
  out.append(framed);
  return { bytes: out.finish(), taken, carried };
}

const FULL = { full: true };

export function metricFrameBase(header: Header): number {
  return head(header, saved.Number.MAX_SAFE_INTEGER, new saved.Uint8Array(SEED_BYTES), 0n).n + MAX_TRAILER_BYTES + 9;
}

export function metricEntryBytes(entry: Entry): number {
  const out = new Writer(128);
  writeEntry(out, entry);
  return out.n;
}

export function metricPointBytes(signature: readonly number[], buckets: number, attributes?: readonly unknown[] | Encoded): number {
  let bytes = 2 + 10 + 10 + 1 + 1 + 1 + 4;
  if (attributes instanceof Encoded) bytes += attributes.count;
  else for (let i = 0; i < signature.length; i++) {
    const value = attributes?.[i];
    bytes += value instanceof Issue ? 1 : signature[i] === INT ? 11 : signature[i] === FLOAT ? 9 : signature[i] === BOOL ? 2 :
      3 + (typeof value === 'string' ? saved.min(STRING_LIMIT, value.length * 3) : STRING_LIMIT);
  }
  return bytes + (buckets === 0 ? 10 : 88 + 10 * buckets);
}

function timeOf(record: BatchRecord): number {
  return record instanceof SpanRecord ? record.start : record.time;
}

export function writeEntry(out: Writer, entry: Entry): void {
  out.raw(entry.id, 32);
  out.u8(entry.kind);
  out.varint(entry.signature.length);
  for (let i = 0; i < entry.signature.length; i++) out.u8(entry.signature[i]);
  out.text(entry.observationId);
  if (entry.overlayId === undefined) out.u8(0);
  else {
    out.u8(1);
    out.text(entry.overlayId);
  }
  out.varint(entry.revision);
  out.u8((entry.functionName !== null ? 1 : 0) | (entry.filePath !== null ? 2 : 0) | (entry.line !== null ? 4 : 0));
  if (entry.functionName !== null) out.text(entry.functionName);
  if (entry.filePath !== null) out.text(entry.filePath);
  if (entry.line !== null) out.varint(entry.line);
}

function writeRecord(
  out: Writer,
  record: BatchRecord,
  slot: (entry: Entry) => number,
  traceRef: (key: string, bytes: Uint8Array, offset: number) => number,
  baseRel: number,
  baseUnix: bigint,
  random: Uint8Array,
  ids: number,
  index: number,
  eventIdScratch: () => Uint8Array
): number {
  if (record instanceof EventRecord) {
    out.varint(slot(record.entry));
    out.zigzag(saved.round(record.time) - baseRel);
    const scratch = record.traceId === null ? null : eventIdScratch();
    const host = scratch !== null && readEventId(record.traceId, 16, scratch, 0) && readEventId(record.spanId, 8, scratch, 16);
    const enclosing = record.enclosing;
    if (host) {
      out.varint(traceRef(record.traceId as string, scratch, 0));
      out.rawAt(scratch, 16, 8);
      out.u8(record.flags & 0xff);
    } else if (enclosing !== null) {
      out.varint(traceRef(enclosing.key, enclosing.trace as Uint8Array, 0));
      out.raw(enclosing.span as Uint8Array, 8);
      out.u8(enclosing.flags & 0xff);
    } else {
      out.u8(0);
    }
    if (enclosing === null) {
      out.u8(0);
    } else {
      out.u8(1);
      out.raw(enclosing.span as Uint8Array, 8);
    }
    fields(out, record.entry.signature, record.values, true);
    return KIND_EVENT;
  }
  if (record instanceof SpanRecord) {
    const trace = record.traceId === null ? null : hexBytes(record.traceId, 16);
    const parent = trace === null ? null : hexBytes(record.parentSpanId, 8);
    if (record.ids === null) {
      if (trace === null || parent === null) out.varint(traceRef('\u0000' + index, random, ids + 8));
      else out.varint(traceRef(record.traceId as string, trace, 0));
      out.rawAt(random, ids, 8);
    } else {
      out.varint(traceRef(record.ids.key, record.ids.trace as Uint8Array, 0));
      out.raw(record.ids.span as Uint8Array, 8);
    }
    if (trace === null || parent === null) {
      out.u8(0);
    } else {
      out.u8(1);
      out.raw(parent, 8);
    }
    out.varint(trace === null || parent === null ? SAMPLED | HAS_IS_REMOTE : record.flags);
    if (record.traceState === '') out.varint(0);
    else out.text(record.traceState);
    out.zigzag(saved.round(record.start) - baseRel);
    out.varint(saved.round(record.durationNs));
    out.u8(record.statusCode);
    out.text(record.statusMessage);
    out.u8(record.completion);
    writeLinks(out, record.contributions[0].links);
    out.varint(record.contributions.length);
    for (let i = 0; i < record.contributions.length; i++) {
      const contribution = record.contributions[i];
      out.varint(slot(contribution.entry));
      out.u8(contribution.completion);
      fields(out, contribution.entry.signature, contribution.values, true);
    }
    return KIND_SPAN;
  }
  out.varint(slot(record.entry));
  fields(out, record.entry.signature, record.attributes, false);
  out.zigzag(saved.round(record.time) - baseRel);
  if (record.start === null) out.zigzag(-baseUnix);
  else out.zigzag(saved.round(record.start) - baseRel);
  out.varint(0);
  out.u8(record.series);
  out.u8(record.aggregate);
  const histogram = record.histogram;
  if (histogram !== null) {
    out.varint(histogram.count);
    out.f64(histogram.sum);
    out.u8(3);
    out.f64(histogram.min);
    out.f64(histogram.max);
    out.varint(histogram.zero);
    out.zigzag(histogram.scale);
    out.zigzag(histogram.offset);
    out.varint(histogram.counts.length);
    for (let i = 0; i < histogram.counts.length; i++) out.varint(histogram.counts[i]);
    // No negative buckets.
    out.zigzag(0);
    out.varint(0);
  } else if (record.aggregate === INT_SUM || record.aggregate === INT_GAUGE) {
    out.zigzag(record.value);
  } else {
    out.f64(record.value as number);
  }
  return KIND_METRIC;
}

export function writeLinks(out: Writer, links: readonly SpanLink[] | Encoded | undefined): void {
  if (links instanceof Encoded) {
    out.rawAt(links.bytes, links.at, links.count);
    return;
  }
  out.varint(links?.length ?? 0);
  if (links === undefined) return;
  for (let l = 0; l < links.length; l++) {
    const link = links[l];
    out.raw(link.traceId, 16);
    out.raw(link.spanId, 8);
    out.text(link.traceState);
    out.varint(link.flags);
    out.varint(link.attributes.length);
    for (let a = 0; a < link.attributes.length; a++) {
      const attr = link.attributes[a];
      out.text(attr.key);
      scalar(out, attr.type, attr.value);
    }
  }
}

/** One state and value per signature entry; a value not of its entry's type is `type_mismatch`. */
export function fields(out: Writer, signature: readonly number[], values: readonly unknown[] | Encoded, cut: boolean): void {
  if (values instanceof Encoded) {
    out.rawAt(values.bytes, values.at, values.count);
    return;
  }
  for (let i = 0; i < signature.length; i++) {
    const value = values[i];
    if (value instanceof Issue) {
      if (cut && value instanceof LongText) {
        out.u8(TRUNCATED);
        out.text(value.prefix);
      } else out.u8(value.state);
      continue;
    }
    switch (signature[i]) {
      case INT:
        if (typeof value === 'number' || typeof value === 'bigint') {
          out.u8(0);
          out.zigzag(value);
          continue;
        }
        break;
      case FLOAT:
        if (typeof value === 'number') {
          out.u8(0);
          out.f64(value);
          continue;
        }
        break;
      case BOOL:
        if (typeof value === 'boolean') {
          out.u8(0);
          out.u8(value ? 1 : 0);
          continue;
        }
        break;
      default:
        if (typeof value === 'string') {
          out.u8(0);
          out.text(value);
          continue;
        }
    }
    out.u8(3);
  }
}
