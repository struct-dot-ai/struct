/**
 * What a worker thread captures, passed to the main thread through shared memory: the block one
 * worker writes and the main thread reads, and the messages in it.
 */
import { once } from 'node:events';
import { Worker } from 'node:worker_threads';

import { describe, expect, it } from 'vitest';

import {
  type Contribution,
  encodeBatch,
  type Entry,
  EventRecord,
  SharedSpanIds,
  type SpanLink,
  SpanRecord,
} from '../../src/observations/runtime/core/codec.js';
import { BOOL, FLOAT, INT, LongText, MISSING, REDACTED, STRING } from '../../src/observations/runtime/core/values.js';
import { type Block, CALLS, WorkerMemory } from '../../src/observations/runtime/worker-memory.js';
import { RecordReader, type RecordTarget, RecordWriter } from '../../src/observations/runtime/worker-records.js';
import { BLOCK_BYTES, CONTROL_BYTES, MAX_BLOCKS, RING_BYTES } from '../../src/observations/worker-threads.js';

const TRACE = '0123456789abcdef0123456789abcdef';
const SPAN = '0102030405060708';

const growable = (length: number, maxByteLength: number) => new SharedArrayBuffer(length, { maxByteLength });
const buffers = (configBytes = 1 << 20) => ({
  shared: growable(CONTROL_BYTES, CONTROL_BYTES + MAX_BLOCKS * BLOCK_BYTES),
  config: growable(0, configBytes),
});
const memory = () => new WorkerMemory(buffers());
const source = (file: string) => JSON.stringify(new URL(`../../src/observations/runtime/${file}`, import.meta.url).href);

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
  module = () => undefined;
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
    const block = memory().claim(1)!;
    const writer = new RecordWriter(block), reader = new RecordReader(block);
    const first = entry('first', [STRING]), late = entry('late', [STRING]);
    const text = 'x'.repeat(1000), total = 800;
    // Large records, then small ones, so that no space is left but what is kept for counts.
    for (let i = 0; i < total; i++) writer.write(new EventRecord(first, i, null, null, 0, [i < 400 ? text : '']));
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

  it('wait in the block while the main thread has no room, and lose nothing', () => {
    const block = memory().claim(1)!;
    const writer = new RecordWriter(block), reader = new RecordReader(block);
    for (let i = 0; i < 10; i++) writer.write(new EventRecord(entry('work', [INT]), i, null, null, 0, [i]));
    const few = new Kept(4), rest = new Kept();
    expect(reader.read(few)).toBe(false);
    expect(reader.read(rest)).toBe(true);
    expect([...few.records, ...rest.records].map((record) => (record as EventRecord).time)).toEqual([...Array(10).keys()]);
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

  it('still say how many were lost when there is no room to say whose', () => {
    const block = memory().claim(1)!;
    const filler = new Uint8Array(RING_BYTES);
    expect(block.write(filler, RING_BYTES)).toBe(true);
    new RecordWriter(block).write(new EventRecord(entry('work', [INT]), 1, null, null, 0, [1]));
    block.release(RING_BYTES);
    const kept = new Kept();
    new RecordReader(block).read(kept);
    expect(kept.lost).toEqual({ '? queue_full': 1 });
  });
});

describe('the memory workers share with the main thread', () => {
  it('passes every message on once, in order, wherever writes and reads fall', () => {
    const block = memory().claim(1)!;
    let seed = 42, sent = 0, received = 0;
    const next = (below: number) => (seed = (seed * 1103515245 + 12345) & 0x7fffffff) % below;
    const message = (n: number) => new Uint8Array(1 + ((n * 7919) % 3000)).fill(n & 255);
    for (let round = 0; round < 3000; round++) {
      for (let n = next(200); n > 0; n--) {
        const bytes = message(sent);
        if (!block.write(bytes, bytes.length)) break;
        sent++;
      }
      const unread = block.unread();
      let at = 0;
      for (let n = next(200); n > 0 && at < unread.length; n--, received++) {
        const expected = message(received);
        if (!Buffer.from(unread.buffer, at, expected.length).equals(expected)) throw new Error(`message ${received} differs`);
        at += expected.length;
      }
      block.release(at);
    }
    expect(received).toBeGreaterThan(100_000);
    expect(block.pending()).toBe([...Array(sent - received).keys()].reduce((sum, i) => sum + message(received + i).length, 0));
  });

  it('gives an ended worker\'s block to the next worker, empty', () => {
    const shared = memory();
    const [first, second] = [shared.claim(11)!, shared.claim(12)!];
    expect([shared.size, shared.block(0), shared.block(1)]).toEqual([2, first, second]);
    first.write(new Uint8Array(100), 100);
    first.count(5, 3);
    first.hold(CALLS, 7);
    first.takeSlots(10);
    first.free();
    const third = shared.claim(13)!;
    expect(third).toBe(first);
    expect(shared.size).toBe(2);
    expect([third.pending(), third.takeCount(5), third.held(CALLS), second.owner]).toEqual([0, 0, 0, 12]);
    const slots = third.takeSlots(2)!;
    slots.fill(0);
    third.wake();
    expect([...slots]).toEqual([1, 1]);
  });

  it('has a fixed number of blocks', () => {
    const shared = memory();
    const blocks: (Block | undefined)[] = [];
    for (let thread = 1; thread <= MAX_BLOCKS + 1; thread++) blocks.push(shared.claim(thread));
    expect(blocks.filter((block) => block !== undefined)).toHaveLength(MAX_BLOCKS);
    // The worker that got none is counted, once.
    expect([shared.takeUnserved(), shared.takeUnserved()]).toEqual([1, 0]);
    blocks[7]!.free();
    expect(shared.claim(999)).toBe(blocks[7]);
  });

  it('keeps every whole record of a worker terminated while it writes', { timeout: 60_000 }, async () => {
    const both = buffers(), shared = new WorkerMemory(both);
    const worker = new Worker(
      `import { threadId, workerData } from 'node:worker_threads';
       import { WorkerMemory } from ${source('worker-memory.ts')};
       import { RecordWriter } from ${source('worker-records.ts')};
       import { EventRecord } from ${source('core/codec.ts')};
       const writer = new RecordWriter(new WorkerMemory(workerData).claim(threadId));
       for (let i = 0; ; i++) writer.write(new EventRecord(workerData.entry, i, null, null, 0, [i, 'x'.repeat(i % 500)]));`,
      { eval: true, execArgv: ['--import', 'tsx', '--input-type=module'], workerData: { ...both, entry: entry('work', [INT, STRING]) } }
    );
    const failed = once(worker, 'error').then(([error]) => { throw error; });
    const kept = new Kept();
    let reader: RecordReader | undefined;
    const read = () => {
      if (shared.size > 0) (reader ??= new RecordReader(shared.block(0))).read(kept);
    };
    while (kept.records.length < 50_000 && kept.lost['? decode_failed'] === undefined) {
      read();
      await Promise.race([new Promise((resolve) => setImmediate(resolve)), failed]);
    }
    await worker.terminate();
    read();
    expect(kept.lost['? decode_failed']).toBeUndefined();
    const times = kept.records.map((record) => (record as EventRecord).time);
    expect(times.every((time, i) => i === 0 || time > times[i - 1])).toBe(true);
    // Every number missing before the last one kept was counted as lost.
    expect(kept.lost['obs_work queue_full'] ?? 0).toBeGreaterThanOrEqual(times.at(-1)! + 1 - times.length);
    batch(kept.records.slice(-500));
  });

  it('hands a worker whole publications only, however often the main thread replaces them', { timeout: 60_000 }, async () => {
    const both = buffers(1 << 22), shared = new WorkerMemory(both);
    const worker = new Worker(
      `import { parentPort, workerData } from 'node:worker_threads';
       import { WorkerMemory } from ${source('worker-memory.ts')};
       const memory = new WorkerMemory(workerData);
       parentPort.postMessage('reading');
       let whole = 0, torn = 0, replaced = 0;
       for (let version = 0; (version = memory.version()) !== 20_001; ) {
         const read = memory.published(version);
         if (read === undefined) replaced++;
         else if ([read.descriptor, read.payload, read.extras].every((part, i) => part.length === (version * (i + 3)) % 9000 && part.every((byte) => byte === (version & 255)))) whole++;
         else torn++;
       }
       parentPort.postMessage({ whole, torn, replaced });`,
      { eval: true, execArgv: ['--import', 'tsx', '--input-type=module'], workerData: both }
    );
    await once(worker, 'message');
    const part = (version: number, i: number) => new Uint8Array((version * (i + 3)) % 9000).fill(version & 255);
    for (let version = 1; version <= 20_001; version++) {
      expect(shared.publish({ descriptor: part(version, 0), payload: part(version, 1), extras: part(version, 2) }, [version])).toBe(true);
    }
    const [read] = await once(worker, 'message');
    expect(read.torn).toBe(0);
    expect(read.whole).toBeGreaterThan(100);
    expect(shared.targets(20_001, 20_001) && !shared.targets(20_001, 20_000)).toBe(true);
  });

  it('stops capture when a publication doesn\'t fit', () => {
    const shared = new WorkerMemory(buffers(1000));
    const publish = (size: number) => shared.publish({ descriptor: new Uint8Array(1), payload: new Uint8Array(size), extras: new Uint8Array(1) }, []);
    expect(publish(400)).toBe(true);
    expect(shared.published(shared.version())!.payload.length).toBe(400);
    expect(publish(700)).toBe(false);
    expect(shared.published(shared.version())!.payload.length).toBe(0);
    expect(shared.takeUnserved()).toBe(1);
  });
});
