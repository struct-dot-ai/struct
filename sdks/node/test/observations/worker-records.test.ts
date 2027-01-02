/** What a worker thread captures, as messages in the memory it shares with the main thread. */
import { describe, expect, it } from 'vitest';

import {
  type Contribution,
  Encoded,
  encodeBatch,
  type Entry,
  EventRecord,
  SharedSpanIds,
  type SpanLink,
  SpanRecord,
} from '../../src/observations/runtime/core/codec.js';
import { BOOL, FLOAT, INT, LongText, MISSING, REDACTED, STRING } from '../../src/observations/runtime/core/values.js';
import { SPARE_BYTES, WorkerMemory } from '../../src/observations/runtime/worker-memory.js';
import { nothingDefined, RecordReader, type RecordTarget, RecordWriter } from '../../src/observations/runtime/worker-records.js';
import { BLOCK_BYTES, CONTROL_BYTES, MAX_BLOCKS, RING_BYTES } from '../../src/observations/worker-threads.js';

const TRACE = '0123456789abcdef0123456789abcdef';
const SPAN = '0102030405060708';

const memory = () => new WorkerMemory({
  shared: new SharedArrayBuffer(CONTROL_BYTES, { maxByteLength: CONTROL_BYTES + MAX_BLOCKS * BLOCK_BYTES }),
  config: new SharedArrayBuffer(0),
});

function entry(name: string, signature: number[], overlayId?: string): Entry {
  const id = new Uint8Array(32).fill(name.length);
  return {
    key: name, kind: 0, id, signature, observationId: `obs_${name}`, observations: [`obs_${name}`], overlayId,
    revision: 3, functionName: `@acme/app/src/${name}.mjs.run`, filePath: `/srv/${name}.mjs`, line: name.length === 5 ? null : 12,
  };
}

/** Keeps what a reader hands over. */
class Kept implements RecordTarget {
  records: (EventRecord | SpanRecord)[] = [];
  lost: Record<string, number> = {};
  refused: Record<string, number> = {};
  constructor(private readonly room = Infinity) {}
  hasRoom = () => this.records.length < this.room;
  offer = (record: EventRecord | SpanRecord) => void this.records.push(record);
  lose = (from: Entry | undefined, reason: string, count: number) => {
    const key = `${from?.observationId ?? '?'} ${reason}`;
    this.lost[key] = (this.lost[key] ?? 0) + count;
  };
  refuse = (reason: string, count: number, id: Uint8Array | undefined) => {
    const key = `${id?.[0] ?? '-'} ${reason}`;
    this.refused[key] = (this.refused[key] ?? 0) + count;
  };
}

function batch(records: (EventRecord | SpanRecord)[]): Uint8Array {
  const header = { stream: new Uint8Array(16), resource: [], schemaUrl: '' };
  const made = encodeBatch(header, 1, new Uint8Array(16 + 24 * records.length).fill(7), 5n, records, records.length, { reasons: [], counters: [] })!;
  expect(made.taken).toBe(records.length);
  return made.bytes;
}

describe('records from a worker thread', () => {
  it('make the batch the main thread would have made from the same records', () => {
    const work = entry('work', [INT, INT, FLOAT, BOOL, STRING, STRING, STRING]);
    const other = entry('other', [STRING], 'ovl_1');
    const values = [7, -(2n ** 60n), 0.1, true, 'naïve – 東京 😀', MISSING, new LongText('x'.repeat(4096))];
    const link: SpanLink = {
      traceId: new Uint8Array(16).fill(1), spanId: new Uint8Array(8).fill(2), flags: 0x101, traceState: 'a=b', bytes: 0,
      attributes: [{ key: 'job', type: STRING, value: 'resize' }, { key: 'n', type: INT, value: 3 }],
    };
    const own = new SharedSpanIds(null, null, 0), inRequest = new SharedSpanIds(TRACE, SPAN, 1);
    const contributions: Contribution[] = [
      { entry: work, completion: 0, values, links: [link, { ...link, attributes: [] }] },
      { entry: other, completion: 1, values: [REDACTED] },
    ];
    const records = [
      new EventRecord(work, 1_000_000_123, null, null, 0, values),
      new EventRecord(other, 1_000_000_456, TRACE, SPAN, 0x1ff, ['a']),
      new EventRecord(other, 1_000_000_789, TRACE.toUpperCase(), SPAN, 1, [12]),
      new EventRecord(work, 1_000_001_000, 'not an ID at all', 'ζ', 1, values, own),
      new EventRecord(other, 1_000_001_100, TRACE, SPAN, 1, ['b'], inRequest),
      new SpanRecord(null, null, 0x101, 1_000_000_900, 2_500, 0, 0, '', [contributions[1]], own),
      new SpanRecord(TRACE, SPAN, 0x301, 1_000_001_050, 9_007_199_254_740, 2, 2, 'échec', contributions, inRequest, 'vendor=1'),
      new SpanRecord(TRACE, SPAN, 0x101, 1_000_002_000, 1, 0, 1, '', contributions),
    ];
    const block = memory().claim(1)!;
    const writer = new RecordWriter(block);
    for (const record of records) writer.write(record);
    const kept = new Kept();
    expect(new RecordReader(block).read(kept)).toBe(true);
    expect(kept.records.map((record) => record.constructor.name)).toEqual(records.map((record) => record.constructor.name));
    expect(Buffer.from(batch(kept.records)).equals(Buffer.from(batch(records)))).toBe(true);
    expect(kept.lost).toEqual({});
  });

  it('are counted by Observation and reason when they no longer fit, and fit again once read', () => {
    let called = 0;
    const block = memory().claim(1)!;
    const writer = new RecordWriter(block, () => called++), reader = new RecordReader(block);
    const first = entry('first', [STRING]), late = entry('late', [STRING]);
    const text = 'x'.repeat(1000), total = 800;
    // Large records, then small ones, so that no space is left but what is kept for counts.
    for (let i = 0; i < total; i++) {
      writer.write(new EventRecord(first, i, null, null, 0, [i < 400 ? text : '']));
      expect(called > 0).toBe(block.pending() > RING_BYTES / 2);
    }
    // Seen for the first time with the block full: still named.
    writer.write(new EventRecord(late, 0, null, null, 0, [text]));
    writer.write(new EventRecord(entry('huge', Array(80).fill(STRING)), 0, null, null, 0, Array(80).fill('x'.repeat(4096))));
    writer.refuse('invocation_limit', 2);
    writer.refuse('no_open_span', 1, first.id, 'first');
    const kept = new Kept();
    expect(reader.read(kept)).toBe(true);
    const lost = kept.lost['obs_first queue_full'];
    const times = kept.records.map((record) => (record as EventRecord).time);
    expect(times.filter((time) => time >= 400).length).toBeGreaterThan(0);
    expect(times).toEqual([...times].sort((a, b) => a - b));
    expect([times.length > 200, times.length + lost]).toEqual([true, total]);
    expect(kept.lost).toEqual({ 'obs_first queue_full': lost, 'obs_late queue_full': 1, 'obs_huge record_too_large': 1 });
    expect(kept.refused).toEqual({ '- invocation_limit': 2, '5 no_open_span': 1 });
    writer.write(new EventRecord(late, 1, null, null, 0, [text]));
    const next = new Kept();
    reader.read(next);
    expect(next.records).toHaveLength(1);
    expect([next.lost, next.refused]).toEqual([{}, {}]);
  });

  it('count only rejected records when notifying the main thread throws', () => {
    const block = memory().claim(1)!, reader = new RecordReader(block);
    let calls = 0, expected = 0;
    const writer = new RecordWriter(block, () => {
      calls++;
      throw new Error('notification failed');
    });
    const work = entry('work', [STRING]), values = ['x'.repeat(1024)];
    for (let i = 0; i < 300; i++) {
      writer.write(new EventRecord(work, i, null, null, 0, values));
      if (block.pending() > RING_BYTES / 2) expected++;
    }
    const kept = new Kept();
    expect(reader.read(kept)).toBe(true);
    expect(kept.records.length).toBeGreaterThan(128);
    expect(kept.records.length).toBeLessThan(300);
    expect(kept.records.map(r => (r as EventRecord).time)).toEqual([...kept.records.keys()]);
    expect(kept.lost).toEqual({ 'obs_work queue_full': 300 - kept.records.length });
    expect(calls).toBe(expected);
    writer.write(new EventRecord(work, 300, null, null, 0, values));
    const next = new Kept();
    expect(reader.read(next)).toBe(true);
    expect(next.records.map(r => (r as EventRecord).time)).toEqual([300]);
    expect(next.lost).toEqual({});
    expect(calls).toBe(expected);
  });

  it('wait in the block while the main thread has no room, and lose nothing', () => {
    const block = memory().claim(1)!;
    const writer = new RecordWriter(block), reader = new RecordReader(block);
    for (let i = 0; i < 10; i++) writer.write(new EventRecord(entry('work', [INT]), i, null, null, 0, [i]));
    const few = new Kept(4), rest = new Kept();
    expect(reader.read(few)).toBe(false);
    expect(reader.read(rest)).toBe(true);
    expect([...few.records, ...rest.records].map((record) => (record as EventRecord).time)).toEqual([...Array(10).keys()]);
  });

  it('name the right Observation after a worker used up its 4,096 numbers and started over', () => {
    const block = memory().claim(1)!, defined = nothingDefined(), kept = new Kept();
    const writer = new RecordWriter(block), reader = new RecordReader(block, defined);
    const names = [...Array(5000).keys(), 0, 4999].map((i) => `work ${i}`);
    for (const name of names) {
      writer.write(new EventRecord(entry(name, [INT]), 1, null, null, 0, [1]));
      reader.read(kept);
    }
    expect(kept.records.map((record) => (record as EventRecord).entry.key)).toEqual(names);
    expect(Object.keys(defined.entries)).toHaveLength(4096);
  });

  it('keep all contributions of a span in one set of definition numbers', () => {
    const block = memory().claim(1)!, writer = new RecordWriter(block), reader = new RecordReader(block);
    const first = entry('first', [INT]), next = entry('next', [STRING]);
    const discard = new Kept();
    for (let i = 0; i < 4096; i++) {
      writer.write(new EventRecord(i === 0 ? first : entry(`other ${i}`, [INT]), i, null, null, 0, [i]));
      if (i % 256 === 255) reader.read(discard);
    }
    expect(discard.records).toHaveLength(4096);
    const full = new Uint8Array(RING_BYTES - SPARE_BYTES);
    expect(block.write(full, full.length)).toBe(true);
    writer.write(new EventRecord(entry('other 1', [INT]), 2, null, null, 0, [3]));
    block.release(full.length);
    reader.read(discard);
    expect(discard.lost).toEqual({ 'obs_other 1 queue_full': 1 });
    const span = new SpanRecord(null, null, 0, 1, 2, 0, 0, '', [
      { entry: first, completion: 0, values: [1] },
      { entry: next, completion: 0, values: ['two'] },
    ]);
    writer.write(span);
    const kept = new Kept();
    reader.read(kept);
    expect((kept.records[0] as SpanRecord).contributions.map(c => c.entry.key)).toEqual(['first', 'next']);
    expect(batch(kept.records)).toEqual(batch([span]));
    block.count(1, 2);
    reader.read(kept);
    expect(kept.lost).toEqual({ 'obs_other 1 queue_full': 2 });
  });

  it('keep only the bytes of queued records across partial reads', () => {
    const block = memory().claim(1)!, writer = new RecordWriter(block), reader = new RecordReader(block);
    const work = entry('work', [INT]);
    for (let i = 0; i < 100; i++) {
      writer.write(new EventRecord(work, i, null, null, 0, [i]));
      writer.write(new SpanRecord(null, null, 0, i, 2, 0, 0, '', [{ entry: work, completion: 0, values: [i] }]));
    }
    const buffers = new Set<ArrayBufferLike>();
    const written = block.pending();
    for (let i = 0; i < 200; i++) {
      const kept = new Kept(1);
      reader.read(kept);
      const record = kept.records[0];
      const fields = record instanceof EventRecord ? [record.values] : [record.contributions[0].values, record.contributions[0].links];
      for (const field of fields) {
        expect(field).toBeInstanceOf(Encoded);
        buffers.add((field as Encoded).bytes.buffer);
      }
    }
    expect([...buffers].reduce((n, buffer) => n + buffer.byteLength, 0)).toBeLessThanOrEqual(written);
  });

  it('are counted when they can\'t be read, and the rest still arrive', () => {
    const block = memory().claim(1)!;
    const writer = new RecordWriter(block), reader = new RecordReader(block);
    const work = entry('work', [INT]), other = entry('other', [INT]);
    const event = (from: Entry, i: number) => new EventRecord(from, i, null, null, 0, [i]);
    // A kind and a length, then the same byte throughout. 255 never ends a number.
    const damaged = (kind: number, length: number, byte: number) => new Uint8Array(100).fill(byte).fill(0, 0, 5).fill(kind, 0, 1).fill(length, 1, 2);
    writer.write(event(work, 1));
    for (let kind = 0; kind < 5; kind++) block.write(damaged(kind, 100, 255), 100);
    block.write(damaged(5, 100, 0), 100);
    writer.write(event(work, 2));
    block.write(damaged(2, 0, 0), 100);
    writer.write(event(other, 3));
    const kept = new Kept();
    expect(reader.read(kept)).toBe(true);
    // Without a length, what followed the damage went with it, the other record's definition too.
    writer.write(event(work, 4));
    writer.write(event(other, 5));
    expect(reader.read(kept)).toBe(true);
    expect(kept.records.map((record) => (record as EventRecord).time)).toEqual([1, 2, 4]);
    expect(kept.lost).toEqual({ '? decode_failed': 8 });
  });

  it('still say how many were lost or refused when there is no room to say whose, or why', () => {
    const block = memory().claim(1)!, writer = new RecordWriter(block), work = entry('work', [INT]), kept = new Kept();
    expect(block.write(new Uint8Array(RING_BYTES), RING_BYTES)).toBe(true);
    writer.write(new EventRecord(work, 1, null, null, 0, [1]));
    writer.refuse('invocation_limit', 2);
    writer.refuse('no_open_span', 3, work.id, 'work');
    block.release(RING_BYTES);
    writer.refuse('invocation_limit', 4);
    writer.write(new EventRecord(work, 2, null, null, 0, [2]));
    new RecordReader(block).read(kept);
    expect([kept.lost, kept.refused]).toEqual([{ '? queue_full': 6 }, { '- invocation_limit': 4 }]);
    expect(kept.records.map((record) => (record as EventRecord).time)).toEqual([2]);
  });
});
