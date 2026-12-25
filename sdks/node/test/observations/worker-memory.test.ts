/**
 * The memory that worker threads share with the main thread: one block for each worker, which it
 * writes and the main thread reads, and what the main thread publishes for all of them.
 */
import { once } from 'node:events';
import { Worker } from 'node:worker_threads';

import { afterAll, expect, it } from 'vitest';

import { Freshness } from '../../src/observations/runtime/freshness.js';
import { type Block, CALLS, targetHash, WorkerMemory } from '../../src/observations/runtime/worker-memory.js';
import { BLOCK_BYTES, BLOCK_SLOTS, CONTROL_BYTES, MAX_BLOCKS } from '../../src/observations/worker-threads.js';
import { cleanupHarness, workerCode } from './runtime-harness.js';

afterAll(cleanupHarness);

const growable = (length: number, maxByteLength: number) => new SharedArrayBuffer(length, { maxByteLength });
const buffers = (configBytes = 1 << 20) => ({
  shared: growable(CONTROL_BYTES, CONTROL_BYTES + MAX_BLOCKS * BLOCK_BYTES),
  config: growable(0, configBytes),
});
const memory = () => new WorkerMemory(buffers());
const publication = (payload: number) => ({ descriptor: new Uint8Array(1), payload: new Uint8Array(payload), extras: new Uint8Array(1) });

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

it('keeps every whole message of a worker terminated while it writes, and counts those with no room', { timeout: 60_000 }, async () => {
  const both = buffers(), shared = new WorkerMemory(both);
  const { code, options } = await workerCode(
    `import { threadId, workerData } from 'node:worker_threads';
     import { WorkerMemory } from './worker-memory.js';
     const block = new WorkerMemory(workerData).claim(threadId);
     for (let n = 0; ; n++) {
       const message = Buffer.alloc(8 + (n % 500), n);
       message.writeUInt32LE(n);
       message.writeUInt32LE(message.length, 4);
       if (!block.write(message, message.length)) block.count(0, 1);
     }`
  );
  const worker = new Worker(code, { ...options, workerData: both });
  const failed = once(worker, 'error').then(([error]) => { throw error; });
  const received: number[] = [];
  let lost = 0;
  const read = () => {
    if (shared.size === 0) return;
    const block = shared.block(0), unread = Buffer.from(block.unread().buffer);
    for (let at = 0; at < unread.length; at += unread.readUInt32LE(at + 4)) {
      const n = unread.readUInt32LE(at), body = unread.subarray(at + 8, at + 8 + (n % 500));
      if (unread.readUInt32LE(at + 4) !== 8 + (n % 500) || !body.every((byte) => byte === (n & 255))) throw new Error(`message ${n} is torn`);
      received.push(n);
    }
    block.release(unread.length);
    lost += block.takeCount(0);
  };
  while (received.length < 50_000) {
    read();
    await Promise.race([new Promise((resolve) => setImmediate(resolve)), failed]);
  }
  await worker.terminate();
  read();
  expect(received.every((n, i) => i === 0 || n > received[i - 1])).toBe(true);
  expect(lost).toBeGreaterThanOrEqual(received.at(-1)! + 1 - received.length);
});

it('gives an ended worker\'s block to the next worker, empty', () => {
  const shared = memory();
  const [first, second] = [shared.claim(11)!, shared.claim(12)!];
  expect([shared.size, shared.block(0), shared.block(1)]).toEqual([2, first, second]);
  first.write(new Uint8Array(100), 100);
  first.count(5, 3);
  first.hold(CALLS, 7);
  expect(first.takeSlots(BLOCK_SLOTS + 1)).toBeUndefined();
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

it('hands a worker whole publications only, however often the main thread replaces them', { timeout: 60_000 }, async () => {
  const both = buffers(1 << 22), shared = new WorkerMemory(both);
  const { code, options } = await workerCode(
    `import { parentPort, workerData } from 'node:worker_threads';
     import { WorkerMemory } from './worker-memory.js';
     const memory = new WorkerMemory(workerData);
     parentPort.postMessage('reading');
     let whole = 0, torn = 0;
     for (let version = 0; (version = memory.version()) !== 20_001; ) {
       const read = memory.published(version);
       if (read === undefined) continue;
       if ([read.descriptor, read.payload, read.extras].every((part, i) => part.length === (version * (i + 3)) % 9000 && part.every((byte) => byte === (version & 255)))) whole++;
       else torn++;
     }
     parentPort.postMessage({ whole, torn });`
  );
  const worker = new Worker(code, { ...options, workerData: both });
  await once(worker, 'message');
  const part = (version: number, i: number) => new Uint8Array((version * (i + 3)) % 9000).fill(version & 255);
  for (let version = 1; version <= 20_001; version++) {
    expect(shared.publish({ descriptor: part(version, 0), payload: part(version, 1), extras: part(version, 2) }, [])).toBe(true);
  }
  const [read] = await once(worker, 'message');
  expect(read.torn).toBe(0);
  expect(read.whole).toBeGreaterThan(100);
});

it('stops capture when a publication doesn\'t fit', () => {
  const shared = new WorkerMemory(buffers(1000));
  expect(shared.publish(publication(400), [])).toBe(true);
  expect(shared.published(shared.version())!.payload.length).toBe(400);
  expect(shared.publish(publication(700), [])).toBe(false);
  expect(shared.published(shared.version())!.payload.length).toBe(0);
  expect(shared.takeUnserved()).toBe(1);
});

it('wakes every guard with each publication, also one that looked just before it', () => {
  const shared = memory(), slots = shared.claim(1)!.takeSlots(3)!;
  const [work, idle] = ['work', 'idle'].map((symbol) => targetHash('@acme/app/src/work.mjs', symbol));
  shared.publish(publication(1), [work]);
  const version = shared.version();
  expect([shared.targets(version, work), shared.targets(version, idle)]).toEqual([true, false]);
  shared.rest(slots, 0, version);
  shared.rest(slots, 1, version);
  expect([...slots]).toEqual([0, 0, 1]);
  shared.publish(publication(1), [idle]);
  expect([...slots]).toEqual([1, 1, 1]);
  shared.rest(slots, 0, version);
  expect([...slots]).toEqual([1, 1, 1]);
});

it('lets workers together hold half of a limit, and the main thread all that they leave', () => {
  const shared = memory(), [first, second] = [shared.claim(1)!, shared.claim(2)!];
  const allowed = (own?: Block) => {
    let calls = 0;
    while (shared.allows(CALLS, calls + 1, 100, own)) calls++;
    return calls;
  };
  expect([allowed(), allowed(first)]).toEqual([100, 50]);
  second.hold(CALLS, 30);
  expect([allowed(), allowed(first), allowed(second)]).toEqual([70, 20, 50]);
  second.free();
  expect([allowed(), allowed(first)]).toEqual([100, 50]);
});

it('tells workers when configuration was last renewed', () => {
  const shared = memory(), main = new Freshness(), worker = new Freshness();
  expect(shared.renew(worker)).toBe(false);
  main.renew();
  shared.polled(main);
  expect([shared.renew(worker), shared.renew(worker)]).toEqual([true, false]);
  expect(worker.fresh()).toBe(true);
  expect(Math.abs(worker.wallAt! - main.wallAt!)).toBeLessThan(5);
  expect(Math.abs(worker.monotonicAt - main.monotonicAt)).toBeLessThan(5);
});

it('misses no call of a worker, when the main thread first asks for one and then looks', { timeout: 60_000 }, async () => {
  const both = buffers(), shared = new WorkerMemory(both), calls = 20_000, rounds = new Int32Array(new SharedArrayBuffer(8));
  const { code, options } = await workerCode(
    `import { workerData } from 'node:worker_threads';
     import { WorkerMemory } from './worker-memory.js';
     const memory = new WorkerMemory(workerData), { rounds, calls } = workerData;
     for (let round = 1; round <= calls; round++) {
       while (Atomics.load(rounds, 0) !== round);
       for (let wait = (round * 7919) % 3000; wait > 0; wait--) Atomics.load(rounds, 0);
       Atomics.store(rounds, 1, round);
       memory.callMain();
     }`
  );
  const ended = once(new Worker(code, { ...options, workerData: { ...both, rounds, calls } }), 'exit');
  let woken = 0;
  for (let round = 1; round <= calls; round++) {
    Atomics.store(rounds, 0, round);
    for (;;) {
      const call = shared.called();
      if (Atomics.load(rounds, 1) === round) break;
      await call;
      woken++;
    }
  }
  await ended;
  expect(woken).toBeGreaterThan(0);
  // Each call wakes it once at most.
  expect(woken).toBeLessThanOrEqual(calls);
});

it('adds up the errors of all workers', () => {
  const both = buffers(), main = new WorkerMemory(both);
  expect([new WorkerMemory(both).faults(1), new WorkerMemory(both).faults(1), main.faults()]).toEqual([1, 2, 2]);
  main.resetFaults();
  expect(main.faults()).toBe(0);
});
