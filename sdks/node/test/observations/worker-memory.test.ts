/**
 * The memory that worker threads share with the main thread: one block for each worker, which it
 * writes and the main thread reads, and what the main thread publishes for all of them.
 */
import { once } from 'node:events';
import { Worker } from 'node:worker_threads';

import { afterAll, afterEach, expect, it, vi } from 'vitest';

import { Freshness } from '../../src/observations/runtime/freshness.js';
import { Block, CALLS, targetHash, WorkerMemory } from '../../src/observations/runtime/worker-memory.js';
import { BLOCK_BYTES, BLOCK_SLOTS, connectThreads, CONTROL_BYTES, MAX_BLOCKS, OWNER, PARENT, peekThreads, RING_BYTES } from '../../src/observations/worker-threads.js';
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
/** The same memory. Does `meanwhile` just before the `nth` time that its control area is read or written. */
const interrupted = (memory: WorkerMemory, nth: number, meanwhile: () => void) => new Proxy(memory, {
  get(target, name) {
    const value = Reflect.get(target, name);
    if (ArrayBuffer.isView(value) && nth-- === 0) meanwhile();
    return value;
  },
});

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

it('refuses a message that would leave less than the spare room asked for, and then changes nothing', () => {
  const block = memory().claim(1)!, filler = new Uint8Array(RING_BYTES);
  let bytes = 0, sent = 0, queued = Buffer.alloc(0);
  const write = (count: number, spare = 0) => {
    const message = Buffer.alloc(count, ++sent), fits = block.write(message, count, spare);
    if (fits) {
      queued = Buffer.concat([queued, message]);
      bytes += count;
    }
    expect(queued.equals(block.unread())).toBe(true);
    return fits;
  };
  // The words that count bytes change sign after 2 GiB and start over after 4 GiB.
  for (const near of [0, 2 ** 31, 2 ** 32]) {
    for (; bytes < near - 2 * RING_BYTES; bytes += RING_BYTES) {
      block.write(filler, RING_BYTES);
      block.release(RING_BYTES);
    }
    for (let round = 0; round < 10; round++) {
      expect(write(RING_BYTES - block.pending() - 300)).toBe(true);
      expect([write(100, 201), write(300, 1), write(301), write(100, 200), write(200, 1), write(200)]).toEqual([false, false, false, true, false, true]);
      const count = round < 9 ? 100_000 : block.pending();
      block.release(count);
      queued = queued.subarray(count);
    }
  }
});

it('stops a count before it runs over, for a main thread that is busy for hours', () => {
  const block = memory().claim(1)!;
  for (let i = 0; i < 5; i++) block.count(0, 2 ** 29);
  expect([block.takeCount(0), block.takeCount(0)]).toEqual([2 ** 30, 0]);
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

it('is reserved once, and not where the environment turns Observations off', () => {
  vi.stubEnv('STRUCT_OBSERVATIONS', 'off');
  connectThreads();
  expect(peekThreads()).toBeUndefined();
  vi.unstubAllEnvs();
  connectThreads();
  const threads = peekThreads();
  connectThreads();
  expect(threads).toBeDefined();
  expect(peekThreads()).toBe(threads);
});

it('frees the blocks of a terminated worker and of those it had started', { timeout: 60_000 }, async () => {
  connectThreads();
  const { shared, config } = peekThreads()!, memory = new WorkerMemory({ shared, config });
  const { code, options } = await workerCode(
    `import { parentPort, threadId, Worker, workerData } from 'node:worker_threads';
     import { WorkerMemory } from './worker-memory.js';
     const { code, options, parent, more } = workerData;
     new WorkerMemory(workerData).claim(threadId, parent);
     if (more === 0) parentPort.postMessage('all have a block');
     else new Worker(code, { ...options, workerData: { ...workerData, parent: threadId, more: more - 1 } }).on('message', (message) => parentPort.postMessage(message));`
  );
  const worker = new Worker(code, { ...options, workerData: { shared, config, code, options, parent: 0, more: 2 } });
  started.push(worker);
  await once(worker, 'message');
  const owners = () => [0, 1, 2, 3].slice(0, memory.size).map((i) => memory.block(i).owner);
  expect(owners()).toEqual([1, 2, 3].map(() => expect.any(Number)));
  expect(owners()).not.toContain(0);
  await worker.terminate();
  expect(owners()).toEqual([0, 0, 0]);
});

it('says who started the thread that holds a block from the moment it does', { timeout: 60_000 }, async () => {
  const both = buffers(), shared = new WorkerMemory(both), block = shared.claim(1)!, parents = new Set<number>();
  const start = await threads(
    `import { threadId, workerData } from 'node:worker_threads';
     import { WorkerMemory } from './worker-memory.js';
     for (const block = new WorkerMemory(workerData).block(0); ; ) block.claim(threadId, 7);`
  );
  await once(start(both), 'online');
  block.free();
  const words = new Int32Array(both.shared, CONTROL_BYTES), end = performance.now() + 30_000;
  for (let i = 0; i < 100_000; i++) {
    while (Atomics.load(words, OWNER) === 0) if (performance.now() > end) throw new Error('no worker claims it');
    parents.add(Atomics.load(words, PARENT));
    block.free();
  }
  expect([...parents]).toEqual([7]);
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
  const many = Array(1000).fill(8);
  // Before it reads where the targets start, how many there are, or whether the publication was replaced.
  for (let nth = 0; nth < 3; nth++) {
    const both = buffers(), shared = new WorkerMemory(both), worker = new WorkerMemory(both);
    const publish = (...all: number[][]) => all.forEach((targets) => shared.publish(publication(1), targets));
    publish(many, [7]);
    expect(interrupted(worker, nth, () => publish([], many)).targets(2, 7)).toBeUndefined();
    expect([worker.targets(4, 8), worker.targets(4, 7)]).toEqual([true, false]);
  }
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

it('lets a worker hold less at once, and never takes back what another one got meanwhile', () => {
  const shared = memory(), [a, b, c] = [1, 2, 3].map((thread) => shared.claim(thread)!);
  expect(shared.hold(a, CALLS, 50, 100)).toBe(true);
  // The first has just written that it holds nothing. The second gets all of that, and the third writes what it wants.
  vi.spyOn(a, 'setHeld').mockImplementationOnce((kind, total) => {
    const before = Block.prototype.setHeld.call(a, kind, total);
    expect(shared.hold(b, CALLS, 50, 100)).toBe(true);
    c.setHeld(CALLS, 1);
    return before;
  });
  expect(shared.hold(a, CALLS, 0, 100)).toBe(true);
  expect([a, b].map((block) => block.held(CALLS))).toEqual([0, 50]);
});

/** Two clocks that the test sets, one of which can fail. */
function testClocks() {
  const time = { wall: 0, monotonic: 0, failing: '' };
  const read = (name: 'wall' | 'monotonic') => () => {
    if (time.failing === name) throw new Error('no clock');
    return time[name];
  };
  const at = (wall: number, monotonic: number, failing = '') => Object.assign(time, { wall: 1.76e12 + wall, monotonic: 1e10 + monotonic, failing });
  const clocks = { wall: read('wall'), monotonic: read('monotonic') };
  const both = buffers(), shared = new WorkerMemory(both), main = new Freshness(clocks), memory = new WorkerMemory(both), worker = new Freshness(clocks);
  const poll = (ms: number, failing = '', through = shared) => {
    at(ms, ms, failing);
    main.renew();
    through.polled(main);
  };
  /** Whether the main thread captures, and whether the worker takes over a poll. */
  const take = () => [main.fresh(), memory.renew(worker)];
  /** The same, and then whether the worker captures. */
  const look = () => [...take(), worker.fresh()];
  return { at, poll, take, look, shared, memory, worker };
}

it('lets configuration go stale in a worker when it does on the main thread, by either clock', () => {
  const { at, poll, take, look } = testClocks(), weeks = 2 ** 32;
  expect(look()).toEqual([false, false, false]);
  // When the worker first looks after the poll, and when it looks again. Both threads capture then, or neither does.
  for (const [first, captures, second, still] of [
    [[4000, 4000], true, [10_000, 10_000], true],
    [[4000, 4000], true, [10_001, 10_001], false],
    [[4000, 4000], true, [10_001, 4000], false],
    [[4000, 4000], true, [4000, 10_001], false],
    // The wall clock goes back: to before the poll, or not that far.
    [[4000, 4000], true, [-1, 4001], false],
    [[4000, 4000], true, [3999, 4001], false],
    // It went back, or weeks passed by either clock, before the worker first looks.
    [[-1, 1], false, [1, 2], false],
    [[weeks + 5000, weeks + 5000], false, [weeks + 5001, weeks + 5001], false],
    [[weeks + 5000, 5000], false, [weeks + 5001, 5001], false],
    [[5000, weeks + 5000], false, [5001, weeks + 5001], false],
  ] as const) {
    poll(0);
    at(...first);
    expect(look()).toEqual([captures, true, captures]);
    at(...second);
    expect(look()).toEqual([still, false, still]);
    // It went back too, and without a poll nothing starts again.
    at(3000, 3000);
    expect(look()).toEqual([false, false, false]);
  }
  // It goes back after the worker took the poll over, before its first call.
  poll(0);
  at(4000, 4000);
  expect(take()).toEqual([true, true]);
  at(3999, 4001);
  expect(look()).toEqual([false, false, false]);
});

it('leaves configuration stale in a worker when a clock fails, until the next poll', () => {
  const { at, poll, look } = testClocks();
  for (const failing of ['wall', 'monotonic']) {
    // As the main thread polls: the worker keeps to the poll before.
    poll(0);
    expect(look()).toEqual([true, true, true]);
    poll(9000, failing);
    at(9000, 9000);
    expect(look()).toEqual([false, false, true]);
    at(10_001, 10_001);
    expect(look()).toEqual([false, false, false]);
    // As the worker takes a poll over.
    poll(20_000);
    at(20_000, 20_000, failing);
    expect(look()).toEqual([false, true, false]);
    at(20_000, 20_000);
    expect(look()).toEqual([false, false, false]);
    poll(20_000);
    expect(look()).toEqual([true, true, true]);
  }
});

it('takes each poll over once and whole, wherever the next comes in between, so none starts expired configuration again', () => {
  const polls = [0, 1000, 2000].map((ms) => [1.76e12 + ms, 1e10 + ms]);
  // The worker is interrupted as it takes the second poll over, or the main thread as it shares the third one.
  for (const who of ['worker', 'main thread']) {
    let nth = 0;
    for (; ; nth++) {
      const { at, poll, look, shared, memory, worker } = testClocks(), taken = vi.spyOn(worker, 'renewAt');
      let between = false;
      poll(0);
      memory.renew(worker);
      poll(1000);
      if (who === 'worker') interrupted(memory, nth, () => { between = true; poll(2000); }).renew(worker);
      else poll(2000, '', interrupted(shared, nth, () => { between = true; memory.renew(worker); }));
      if (!between) break;
      // It captures by the poll that it has. Its next call takes the third one over if this one didn't.
      at(2001, 2001);
      expect(worker.fresh()).toBe(true);
      if (worker.wallAt !== polls[2][0]) memory.renew(worker);
      // The wall clock goes back.
      at(2000, 2002);
      for (let call = 0; call < 3; call++) expect([worker.fresh(), memory.renew(worker)]).toEqual([false, false]);
      expect([polls, [polls[0], polls[2]]]).toContainEqual(taken.mock.calls);
      poll(3000);
      expect(look()).toEqual([true, true, true]);
    }
    expect(nth).toBeGreaterThan(3);
  }
});

it('is woken by a worker\'s call although another worker was terminated during its own', async () => {
  const both = buffers(), shared = new WorkerMemory(both), other = memory();
  other.callMain();
  const word = (Reflect.get(other, 'control') as Int32Array).indexOf(1), called = shared.called();
  // That one got as far as saying that it calls. It woke nobody.
  Atomics.store(Reflect.get(shared, 'control') as Int32Array, word, 1);
  new WorkerMemory(both).callMain();
  expect(await Promise.race([called, new Promise((resolve) => setTimeout(resolve, 2000, 'asleep'))])).toBe('ok');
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
