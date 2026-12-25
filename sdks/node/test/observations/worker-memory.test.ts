/**
 * The memory that worker threads share with the main thread: one block for each worker, which it
 * writes and the main thread reads, and what the main thread publishes for all of them.
 */
import { once } from 'node:events';
import { Worker } from 'node:worker_threads';

import { afterAll, afterEach, expect, it, vi } from 'vitest';

import { Freshness } from '../../src/observations/runtime/freshness.js';
import { Block, CALLS, targetHash, WorkerMemory } from '../../src/observations/runtime/worker-memory.js';
import { BLOCK_BYTES, BLOCK_SLOTS, CONTROL_BYTES, MAX_BLOCKS } from '../../src/observations/worker-threads.js';
import { cleanupHarness, workerCode } from './runtime-harness.js';

const started: Worker[] = [];
afterEach(async () => { await Promise.all(started.splice(0).map((worker) => worker.terminate())); });
afterAll(cleanupHarness);

/** Starts worker threads that run this code, for as long as the test runs at most. */
async function threads(contents: string): Promise<(workerData: object) => Worker> {
  const { code, options } = await workerCode(contents);
  return (workerData) => {
    const worker = new Worker(code, { ...options, workerData });
    started.push(worker);
    return worker;
  };
}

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
  const start = await threads(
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
  const worker = start(both);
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

it('gives every worker empty blocks of its own when many claim at once, also those ended workers had', { timeout: 60_000 }, async () => {
  const round = new Int32Array(new SharedArrayBuffer(4));
  const start = await threads(
    `import { parentPort, threadId, workerData } from 'node:worker_threads';
     import { BLOCK_SLOTS } from '../worker-threads.js';
     import { CALLS, WorkerMemory } from './worker-memory.js';
     const memory = new WorkerMemory(workerData), { round, last } = workerData, message = new Uint8Array(1000).fill(threadId), blocks = [];
     parentPort.postMessage('ready');
     while (Atomics.load(round, 0) === last);
     for (let block; (block = memory.claim(threadId)); ) blocks.push(block);
     const { size } = memory;
     for (let i = 0; i < 20_000; i++) memory.faults(1);
     const clean = blocks.every((block) => block.pending() + block.held(CALLS) + block.takeCount(0) === 0);
     const slots = [blocks[0]?.takeSlots(BLOCK_SLOTS + 1), blocks[0]?.takeSlots(BLOCK_SLOTS)?.length];
     for (const block of blocks) memory.hold(block, CALLS, 1, 1e6);
     parentPort.postMessage({ claimed: blocks.length, size, clean, slots });
     for (;;) for (const block of blocks) if (!block.write(message, 1000)) block.count(0, 1);`
  );
  for (let last = 0, both = buffers(); last < 6; last++) {
    if (last % 2 === 0) both = buffers();
    const shared = new WorkerMemory(both), workers = Array.from({ length: 4 }, () => start({ ...both, round, last }));
    const ids = workers.map((worker) => worker.threadId), next = () => Promise.all(workers.map((worker) => once(worker, 'message')));
    await next();
    const claimed = next();
    Atomics.add(round, 0, 1);
    const found = (await claimed).map(([message]) => message);
    const blocks = Array.from({ length: MAX_BLOCKS }, (_, i) => shared.block(i));
    // Each took blocks until all were held, and no two took the same one.
    expect(found.map(({ size }) => size)).toEqual(ids.map(() => MAX_BLOCKS));
    expect(found.map(({ claimed }) => claimed)).toEqual(ids.map((id) => blocks.filter((block) => block.owner === id).length));
    expect(found.reduce((sum, { claimed }) => sum + claimed, 0)).toBe(MAX_BLOCKS);
    expect(found.every(({ claimed, clean, slots }) => clean && (claimed === 0 || slots[1] === BLOCK_SLOTS) && slots[0] === undefined)).toBe(true);
    expect([shared.takeUnserved(), shared.faults()]).toEqual([4, 80_000]);
    shared.resetFaults();
    expect(shared.faults()).toBe(0);
    await Promise.all(workers.map((worker) => worker.terminate()));
    for (const block of blocks) {
      const unread = block.unread();
      expect([unread.length % 1000, unread.findIndex((byte) => byte !== (block.owner & 255))]).toEqual([0, -1]);
      block.free();
    }
  }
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
  const start = await threads(
    `import { parentPort, workerData } from 'node:worker_threads';
     import { WorkerMemory } from './worker-memory.js';
     const memory = new WorkerMemory(workerData);
     parentPort.postMessage('reading');
     let whole = 0, torn = 0;
     for (let version = 0; (version = memory.version()) !== 20_001; ) {
       const read = memory.published(version);
       // The last of its targets, and one that no publication has.
       if (version !== 0 && (memory.targets(version, version) === false || memory.targets(version, -1) === true)) torn++;
       if (read === undefined) continue;
       if ([read.descriptor, read.payload, read.extras].every((part, i) => part.length === (version * (i + 3)) % 9000 && part.every((byte) => byte === (version & 255)))) whole++;
       else torn++;
     }
     parentPort.postMessage({ whole, torn });`
  );
  const worker = start(both);
  await once(worker, 'message');
  const part = (version: number, i: number) => new Uint8Array((version * (i + 3)) % 9000).fill(version & 255);
  for (let version = 1; version <= 20_001; version++) {
    const targets = Array((version * 7) % 3000).fill(0).concat(version);
    expect(shared.publish({ descriptor: part(version, 0), payload: part(version, 1), extras: part(version, 2) }, targets)).toBe(true);
  }
  const [read] = await once(worker, 'message');
  expect(read.torn).toBe(0);
  expect(read.whole).toBeGreaterThan(100);
});

it('gives no answer from a publication that is replaced while a worker looks', () => {
  const both = buffers(), shared = new WorkerMemory(both), worker = new WorkerMemory(both), many = Array(1000).fill(8);
  for (const targets of [many, [7]]) shared.publish(publication(1), targets);
  const control = Reflect.get(worker, 'control') as Int32Array;
  // Pauses it once it knows where the targets start: how many there are is then another publication's.
  Reflect.set(worker, 'control', new Proxy(control, {
    get(words, index) {
      const word = Reflect.get(words, index);
      Reflect.set(worker, 'control', control);
      for (const targets of [[], many]) shared.publish(publication(1), targets);
      return word;
    },
  }));
  expect(worker.targets(2, 7)).toBeUndefined();
  expect([worker.targets(4, 8), worker.targets(4, 7)]).toEqual([true, false]);
});

it('stops capture when a publication doesn\'t fit, until one does', () => {
  const shared = new WorkerMemory(buffers(1000));
  expect(shared.publish(publication(400), [])).toBe(true);
  expect(shared.published(shared.version())!.payload.length).toBe(400);
  expect(shared.publish(publication(700), [])).toBe(false);
  expect(shared.published(shared.version())!.payload.length).toBe(0);
  expect(shared.publish(publication(500), [])).toBe(true);
  expect(shared.published(shared.version())!.payload.length).toBe(500);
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

it('never lets workers together hold more than half of a limit, wherever another one comes in between', () => {
  for (let at = 0, between = true; between; at++) {
    const both = buffers(), [one, other] = [new WorkerMemory(both), new WorkerMemory(both)], [a, b] = [one.claim(1)!, other.claim(2)!];
    expect([other.hold(b, CALLS, 51, 100), other.hold(b, CALLS, 49, 100)]).toEqual([false, true]);
    // Both want the last one. The second does all of its own part before one of the first's reads or writes.
    let steps = 0, second: boolean | undefined;
    for (const name of ['held', 'setHeld'] as const) {
      const step = Block.prototype[name] as (...args: number[]) => number;
      vi.spyOn(Block.prototype, name).mockImplementation(function (this: Block, ...args: number[]) {
        if (steps++ === at) second = other.hold(b, CALLS, 50, 100);
        return step.apply(this, args);
      });
    }
    const first = one.hold(a, CALLS, 1, 100);
    vi.restoreAllMocks();
    between = second !== undefined;
    expect([first, second ?? false].filter(Boolean)).toHaveLength(1);
    expect(a.held(CALLS) + b.held(CALLS)).toBe(50);
    b.free();
    expect([one.hold(a, CALLS, 51, 100), one.hold(a, CALLS, 50, 100)]).toEqual([false, true]);
  }
});

it('lets configuration go stale in a worker when it does on the main thread, by either clock', () => {
  // Soon after the poll, both pass the largest number of milliseconds that 32 bits with a sign hold.
  const start = { wall: 410 * 2 ** 32 + 2 ** 31 - 3, monotonic: 2 ** 31 - 5 }, time = { ...start };
  const clocks = { wall: () => time.wall, monotonic: () => time.monotonic };
  const both = buffers(), main = new Freshness(clocks), shared = new WorkerMemory(both);
  /** Whether each side still captures once the clocks have moved on, when the worker first looked 4 s after the poll. */
  const after = (wall: number, monotonic: number) => {
    const worker = new Freshness(clocks), memory = new WorkerMemory(both);
    const at = (w: number, m: number) => Object.assign(time, { wall: start.wall + w, monotonic: start.monotonic + m });
    at(0, 0);
    main.renew();
    shared.polled(main);
    at(4000, 4000);
    expect([memory.renew(worker), memory.renew(worker)]).toEqual([true, false]);
    at(wall, monotonic);
    return [main.fresh(), worker.fresh()];
  };
  expect(new WorkerMemory(both).renew(new Freshness(clocks))).toBe(false);
  expect(after(10_000, 10_000)).toEqual([true, true]);
  for (const [wall, monotonic] of [[10_001, 10_001], [10_001, 4000], [4000, 10_001], [-1, 4001]]) expect(after(wall, monotonic)).toEqual([false, false]);
  expect(after(4001, 4001)).toEqual([true, true]);
});

it('misses no call of a worker, when the main thread first asks for one and then looks', { timeout: 60_000 }, async () => {
  const both = buffers(), shared = new WorkerMemory(both), block = shared.claim(1)!, calls = 20_000, round = new Int32Array(new SharedArrayBuffer(4));
  const start = await threads(
    `import { workerData } from 'node:worker_threads';
     import { WorkerMemory } from './worker-memory.js';
     const memory = new WorkerMemory(workerData), { round, calls } = workerData;
     for (let n = 1; n <= calls; n++) {
       while (Atomics.load(round, 0) !== n);
       for (let wait = (n * 7919) % 3000; wait > 0; wait--) Atomics.load(round, 0);
       memory.block(0).write(new Uint8Array(8), 8);
       memory.callMain();
     }`
  );
  const ended = once(start({ ...both, round, calls }), 'exit');
  let woken = 0;
  for (let n = 1; n <= calls; n++) {
    Atomics.store(round, 0, n);
    for (;;) {
      const call = shared.called();
      if (block.pending() > 0) break;
      await call;
      woken++;
    }
    block.release(8);
  }
  await ended;
  expect(woken).toBeGreaterThan(0);
  // Each call wakes it once at most.
  expect(woken).toBeLessThanOrEqual(calls);
});
