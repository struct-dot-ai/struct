/**
 * What worker threads measure, added up in shared memory and then into the main thread's metrics:
 * the points must be those one thread would have made of the same calls.
 */
import { once } from 'node:events';
import { Worker } from 'node:worker_threads';

import { afterAll, describe, expect, it } from 'vitest';

import { Encoded, type Entry, metricPointBytes, type PointRecord } from '../../src/observations/runtime/core/codec.js';
import { Core, GAUGE, HISTOGRAM, type MetricAction, metricKey } from '../../src/observations/runtime/core/core.js';
import { FLOAT, INT, STRING } from '../../src/observations/runtime/core/values.js';
import { type Block, WorkerMemory } from '../../src/observations/runtime/worker-memory.js';
import { type Measured, MetricWriter, readMetrics } from '../../src/observations/runtime/worker-metrics.js';
import { type Defined, nothingDefined, RecordReader, RecordWriter } from '../../src/observations/runtime/worker-records.js';
import { BLOCK_BYTES, CONTROL_BYTES, ENDED, MAX_BLOCKS } from '../../src/observations/worker-threads.js';
import { cleanupHarness, compile, configPackage, decodeAll, workerCode } from './runtime-harness.js';

afterAll(cleanupHarness);

const growable = (length: number, maxByteLength: number) => new SharedArrayBuffer(length, { maxByteLength });
const buffers = () => ({ shared: growable(CONTROL_BYTES, CONTROL_BYTES + MAX_BLOCKS * BLOCK_BYTES), config: growable(0, 1 << 20) });

/** Repeatable random numbers from 0 to 1. */
function randomFrom(seed: number): () => number {
  return () => {
    seed = (seed + 0x6d2b79f5) | 0;
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

const target = { module: 'metrics/work.mjs', symbol: 'visit' };
const capture = {
  n: { read: "args['n']", type: 'int' }, x: { read: "args['x']", type: 'float' },
  label: { read: "args['label']", type: 'string' }, flag: { read: "args['flag']", type: 'bool' },
};
const metric = (type: string, name: string, value: unknown, ...attributes: string[]) =>
  ({ type, name, unit: '1', value, attributes: Object.fromEntries(attributes.map((field) => [`work.${field}`, { field }])) });
const records = compile([
  {
    observation: 'obs_values',
    definition: {
      target, at: { event: 'enter' }, capture,
      emit: {
        metrics: [
          metric('counter', 'work.calls', 1, 'label'), metric('counter', 'work.bytes', { field: 'n' }),
          metric('up_down_counter', 'work.open', { field: 'n' }, 'flag'), metric('up_down_counter', 'work.balance', { field: 'x' }),
          metric('gauge', 'work.last', { field: 'x' }, 'label'), metric('gauge', 'work.latest', { field: 'n' }),
          metric('histogram', 'work.size', { field: 'x' }), metric('histogram', 'work.sizes', { field: 'n' }, 'label', 'flag'),
        ],
      },
    },
  },
  {
    observation: 'obs_timed',
    definition: {
      target, start: { at: { event: 'enter' } }, end: { events: ['return', 'unwind'] },
      on: ['return', 'unwind'].map((event) => ({
        at: { event }, capture: { took: { read: 'duration_s', type: 'float' } },
        emit: { metrics: [metric('counter', `work.${event}`, 1), metric('histogram', `work.${event}.duration`, { field: 'took' })] },
      })),
    },
  },
]);

/** A core that captures by both Observations. */
function capturing(passOn?: RecordWriter, redaction?: string[]) {
  const core = new Core(() => null);
  core.passOn = passOn;
  expect(core.configure({ resource: [], redaction })).toBeNull();
  const site = { symbol: target.symbol, params: ['n', 'x', 'label', 'flag'], async: false, kind: 'function' };
  const module = core.registerModule(target.module, { sites: [site] });
  const { payload, ...size } = configPackage(records, records.map(({ observation, record }) => ({ id: observation, definitions: [record.artifact.definition_id] })));
  expect(core.init(Buffer.from(JSON.stringify({ format: 'struct-config/1', kind: 'full', scope: { incarnation: 'r' }, ...size })), payload)).toBeNull();
  const enter = (args: unknown[], at: number) => core.enter(core.bind(module, 1)[0], undefined, args, at);
  return {
    core, enter,
    call(args: unknown[], at: number, took: number, thrown = false) {
      core.exit(enter(args, at), thrown ? 1 : 0, undefined, at + took);
    },
    /** The interval's points: a histogram with its buckets, sums as far as the order of adding doesn't show, and times counted back from the end. */
    points(at: number): Record<string, any> {
      core.tick(true, at);
      const made = [...(Reflect.get(core, 'points') as PointRecord[])];
      const points: Record<string, any> = {};
      for (let raw = core.drain(); raw !== null; raw = core.drain()) {
        for (const { metric, time_ns, start_ns, value, ...rest } of decodeAll(raw, records).metrics as any[]) {
          const key = `${metric} ${JSON.stringify(rest.attributes)}`;
          expect(points[key]).toBeUndefined();
          if (typeof value.sum === 'number') value.sum = Number(value.sum.toPrecision(12));
          const { sum, ...buckets } = made.shift()!.histogram ?? {};
          points[key] = { ...rest, value, buckets, lasted: start_ns === '0' ? null : Math.round(Number(BigInt(time_ns) - BigInt(start_ns)) / 1000) };
        }
      }
      return points;
    },
  };
}

const readers = new Map<Block, Defined>();

/** A worker thread's core in this thread, and the reading of what it measured. */
function worker(memory: WorkerMemory, thread: number, redaction?: string[]) {
  const block = memory.claim(thread)!;
  return { block, ...capturing(new RecordWriter(block), redaction) };
}
function take(main: Core, block: Block): void {
  const target = {
    hasRoom: () => true, knows: () => true, offer: () => undefined, module: () => undefined,
    lose: (entry: Entry | undefined, reason: string, count: number) => main.loseWorkers(entry, reason, count),
    refuse: (reason: string, count: number, id: Uint8Array | undefined) => main.refuseWorkers(reason, count, id),
    measure: (measured: Measured) => main.measureWorkers(measured),
  };
  readers.set(block, readers.get(block) ?? nothingDefined());
  new RecordReader(block, readers.get(block)).read(target);
  readMetrics(block, target);
}

/** A metric with an attribute of each type. */
function action(kind: number, signature: number[], float: boolean): MetricAction {
  const entry: Entry = {
    key: 'k', kind: 2, id: new Uint8Array(32).fill(signature.length), signature, observationId: '', observations: ['obs'],
    revision: 0, functionName: null, filePath: null, line: null,
  };
  const key = String(signature.length).repeat(64), attributes = signature.map((_, i) => i);
  return { instrument: null, key, entry, kind, float, attributes, masked: null } as unknown as MetricAction;
}

describe('metrics from worker threads', () => {
  it('make the points one thread would have made of the same calls', () => {
    const random = randomFrom(7);
    const memory = new WorkerMemory(buffers());
    const one = capturing(), main = capturing();
    const threads = [main, worker(memory, 1), worker(memory, 2), worker(memory, 3)];
    const readAll = () => { for (let i = 0; i < 3; i++) take(main.core, memory.block(i)); };
    let at = 1_000_000_000, seen = 0;
    for (let interval = 0; interval < 14; interval++) {
      // Nothing is measured for long enough that both forget what was idle.
      const calls = interval > 1 && interval < 13 ? 0 : 400;
      for (let i = 0; i < calls; i++) {
        at += 1000 + Math.floor(random() * 1_000_000);
        const n = Math.floor((random() - 0.1) * 10 ** Math.floor(random() * 12)), x = Math.floor(random() * 4) === 0 ? 0 : Math.floor(random() * 1e6) / 1024;
        const args = [n, x, ['GET', 'PUT', 'naïve – 東京', ''][Math.floor(random() * 4)], random() < 0.5];
        const took = Math.floor(random() * 5_000_000), thrown = random() < 0.1;
        one.call(args, at, took, thrown);
        threads[Math.floor(random() * threads.length)].call(args, at, took, thrown);
        if (random() < 0.02) readAll();
      }
      at += 10_000_000;
      readAll();
      const expected = one.points(at), points = main.points(at);
      expect(points).toEqual(expected);
      seen += Object.keys(points).length;
    }
    expect(seen).toBeGreaterThan(100);
    expect(main.core.health().refused).toEqual(one.core.health().refused);
    // A counter doesn't go down, in no thread.
    expect(main.core.health().refused.invalid_measurement).toBeGreaterThan(0);
    // Attributes that a worker wrote take their own bytes in a batch.
    expect(metricPointBytes([STRING], 0, new Encoded(new Uint8Array(9), 2, 7)) - metricPointBytes([], 0)).toBe(7);
  });

  it('keep a gauge at its latest value, whichever thread is read last', () => {
    const memory = new WorkerMemory(buffers());
    const main = capturing(), threads = [worker(memory, 1), worker(memory, 2)];
    const latest = (at: number) => main.points(at)['work.latest []']?.value;
    threads[0].call([1, 0, '', true], 3000, 0);
    threads[1].call([2, 0, '', true], 2000, 0);
    main.call([3, 0, '', true], 1000, 0);
    for (const { block } of threads) take(main.core, block);
    expect(latest(4000)).toEqual({ gauge: '1' });
    threads[1].call([4, 0, '', true], 5000, 0);
    main.call([5, 0, '', true], 6000, 0);
    take(main.core, threads[1].block);
    expect(latest(7000)).toEqual({ gauge: '5' });
    threads[0].call([2n ** 62n + 1n, 0, '', true], 8000, 0);
    take(main.core, threads[0].block);
    expect(latest(9000)).toEqual({ gauge: '4611686018427387905' });
    // Values from before that one don't count as series of the next interval.
    for (let i = 0; i <= 2000; i++) {
      threads[1].call([6, 0, '', true], 7000, 0);
      take(main.core, threads[1].block);
      if (i === 0) expect(latest(9500)).toEqual({ gauge: '4611686018427387905' });
    }
    main.call([7, 0, '', true], 10_000, 0);
    expect(latest(11_000)).toEqual({ gauge: '7' });
  });

  it('add integers exactly, and as one thread does once they leave 64 bits', () => {
    const memory = new WorkerMemory(buffers());
    const one = capturing(), main = capturing(), other = worker(memory, 1);
    const amounts = [2 ** 53 - 1, 2, 2n ** 60n + 1n, 2n ** 60n, 3, -(2n ** 61n) - 1n, 7n];
    for (const [i, n] of amounts.entries()) for (const thread of [one, other]) thread.call([n, 0, '', true], 1000 + i, 0);
    take(main.core, other.block);
    const points = main.points(5000);
    expect(points).toEqual(one.points(5000));
    expect(points['work.open [{"bool":true}]'].value).toEqual({ sum: String(amounts.reduce((sum: bigint, n) => sum + BigInt(n), 0n)) });
    for (const thread of [one, other]) for (let i = 0; i < 9; i++) thread.call([2n ** 62n, 0, '', true], 6000 + i, 0);
    take(main.core, other.block);
    expect(main.points(9000)).toEqual(one.points(9000));
    expect(main.core.health().refused).toEqual(one.core.health().refused);
    expect(main.core.health().refused.integer_overflow).toBeGreaterThan(0);
    // Added up as doubles, these two make 1.
    for (const n of [1 - 2 ** 53, 2n ** 53n + 1n]) other.call([n, 0, '', false], 10_000, 0);
    take(main.core, other.block);
    expect(main.points(11_000)['work.open [{"bool":false}]'].value).toEqual({ sum: '2' });
    // Small ones take one place in the table together, whatever their type.
    for (let i = 0; i < 4000; i++) other.call([BigInt(i % 2), 0, '', true], 12_000 + i, 0);
    take(main.core, other.block);
    expect(main.core.health().refused.queue_full).toBeUndefined();
  });

  it('mask what the worker masks, in series of their own', () => {
    const memory = new WorkerMemory(buffers());
    const main = capturing(), byLabel = worker(memory, 1, ['work.label']), byFlag = worker(memory, 2, ['work.flag']);
    const open = worker(memory, 3);
    for (const [i, thread] of [main, open, byLabel, byFlag].entries()) thread.call([1, 1, 'secret', true], 1000 + i, 0);
    for (const { block } of [open, byLabel, byFlag]) take(main.core, block);
    const points = main.points(5000);
    const sizes = Object.entries(points).filter(([key]) => key.startsWith('work.sizes')).map(([key, { value }]) => [key, value.count]);
    expect(sizes).toEqual([
      ['work.sizes [{"bool":true},{"string":"secret"}]', 2],
      ['work.sizes [{"bool":true},{"state":"redacted"}]', 1],
      ['work.sizes [{"state":"redacted"},{"string":"secret"}]', 1],
    ]);
    expect(metricKey(['a', 'a'], [0], [false, true])).not.toBe(metricKey(['a', 'a'], [1], [true, false]));
  });

  it('go into the series for all beyond the limit, and are counted there one by one', () => {
    const main = capturing(), other = worker(new WorkerMemory(buffers()), 1);
    for (let i = 0; i < 2000; i++) main.call([1, 1, `label-${i}`, true], 1000 + i, 0);
    for (let i = 0; i < 3; i++) other.call([1, 1, 'one more', true], 4000 + i, 0);
    take(main.core, other.block);
    // Three metrics have a label.
    expect(main.core.health().refused).toEqual({ series_limit: 3 * 3 });
  });

  it('include a call that ends once its Observation has changed', async () => {
    const main = capturing(), other = worker(new WorkerMemory(buffers()), 1);
    const serve = async (revision: number) => {
      const { payload, ...size } = configPackage(records, records.map(({ observation, record }) => ({ id: observation, revision, definitions: [record.artifact.definition_id] })));
      const scope = { tenantId: 't', service: 's', environment: 'e', incarnation: 'r' };
      const plan = await other.core.preparePackage(Buffer.from(JSON.stringify({ format: 'struct-config/1', kind: 'full', scope, result: { revision }, ...size })), payload, () => true, null);
      expect(typeof plan === 'string' ? plan : other.core.publishPrepared(plan)).toBe(true);
    };
    await serve(1);
    const open = other.enter([1, 1, 'a', true], 1000);
    await serve(2);
    other.core.exit(open, 0, undefined, 3000);
    take(main.core, other.block);
    expect(main.points(5000)['work.return []']?.value).toEqual({ sum: '1' });
  });

  it('are counted by Observation once a table has no room for another series, and fit again once read', () => {
    let called = 0;
    const block = new WorkerMemory(buffers()).claim(1)!, writer = new RecordWriter(block, () => called++);
    const main = capturing(), other = capturing(writer);
    const sent = 3000;
    for (let i = 0; i < sent; i++) other.call([1, 1, `label-${i}`, true], 1000 + i, 0);
    expect(called).toBeGreaterThan(0);
    take(main.core, block);
    const points = Object.entries(main.points(10_000)).filter(([key]) => key.startsWith('work.calls'));
    const kept = points.reduce((sum, [, { value }]) => sum + Number(value.sum), 0);
    expect(kept).toBeGreaterThan(100);
    const { queue_full: lost } = main.core.health().refused;
    expect(lost).toBeGreaterThan(sent - kept);
    expect(main.core.takeLosses().queue_full?.items()).toEqual(['obs_values']);
    other.call([1, 1, 'after', true], 20_000, 0);
    take(main.core, block);
    expect(main.points(30_000)['work.calls [{"string":"after"}]'].value).toEqual({ sum: '1' });
    expect(main.core.health().refused.queue_full).toBe(lost);
  });

  it('are counted when the main thread has no instrument for them', () => {
    const block = new WorkerMemory(buffers()).claim(1)!, other = capturing(new RecordWriter(block));
    for (let i = 0; i < 3; i++) other.call([1, 1, 'a', true], 1000 + i, 0);
    const main = new Core(() => null);
    main.configure({ resource: [] });
    take(main, block);
    expect(main.health().refused).toEqual({ metric_unregistered: 3 * 10 });
  });

  it('are never added twice when an error ends the reading', () => {
    const block = new WorkerMemory(buffers()).claim(1)!, writer = new MetricWriter(block), read: string[] = [];
    for (const job of ['a', 'b', 'c']) writer.add(action(0, [STRING], false), 1, [job], 1000);
    const target = { knows: () => true, measure: ({ key }: Measured) => { if (read.push(key) === 2) throw new Error('out of stack'); }, refuse: () => undefined };
    expect(() => readMetrics(block, target)).toThrow('out of stack');
    readMetrics(block, target);
    expect(read).toEqual(['s1:a', 's1:b']);
  });

  it('wait until the main thread knows them, also those that the worker adds as that looks', () => {
    const block = new WorkerMemory(buffers()).claim(1)!, writer = new MetricWriter(block), read: string[] = [];
    let known = 0, jobs = 0;
    const next = () => writer.add(action(0, [STRING], false), 1, ['job ' + ++jobs], 1000);
    // Whenever the main thread knows all, the worker adds the next one.
    const knows = (_: Block, measured: Readonly<Record<number, Measured>>) => Object.values(measured).every(({ key }) => Number(key.at(-1)) <= known) && next();
    const target = { knows, measure: ({ key }: Measured) => read.push(key), refuse: () => undefined };
    next();
    for (; known <= 3; known++) {
      readMetrics(block, target);
      expect(read).toEqual(['s5:job 1', 's5:job 2', 's5:job 3'].slice(0, known));
    }
  });

  it('arrive once, wherever the main thread reads in between and the worker goes on, is terminated or fails', () => {
    const calls = action(0, [STRING], false), refuse = (reason: string) => { throw new Error(reason); };
    for (const then of ['goes on', 'is terminated', 'fails']) for (let nth = 0, there = true; there; nth++) {
      const both = buffers(), main = new WorkerMemory(both).claim(1)!;
      const read: Record<string, number> = { a: 0, b: 0 }, sure: Record<string, number> = { a: 0, b: 0 };
      const target = { knows: () => true, refuse, measure: ({ key, value }: Measured) => (read[key.slice(3)] += value as number) };
      let left = nth, stopped = false, tried = 0;
      there = false;
      const watched = <T extends object>(watching: T): T => new Proxy(watching, {
        get(from, name, self) {
          const memory = Reflect.get(from, name, self);
          if (!ArrayBuffer.isView(memory)) return memory;
          if (left-- === 0) {
            there = true;
            if (then !== 'fails') readMetrics(main, target);
            stopped = then === 'is terminated';
            if (then !== 'goes on') throw new Error(then);
          }
          // Nothing that a terminated worker still writes arrives.
          return stopped ? (memory as Int32Array).slice() : memory;
        },
      });
      const writer = new MetricWriter(watched(new WorkerMemory(both).block(0)));
      for (const tables of ['doubles', 'bytes']) Reflect.set(writer, tables, watched(Reflect.get(writer, tables)));
      for (const job of ['a', 'b', 'a', 'b', 'a']) if (!stopped) {
        tried++;
        try { writer.add(calls, 1, [job], 1); sure[job]++; } catch { /* What `then` says. */ }
      }
      Atomics.store(new Int32Array(both.shared, CONTROL_BYTES), ENDED, 1);
      readMetrics(main, target);
      expect(Object.keys(read)).toEqual(['a', 'b']);
      if (sure.a + sure.b === tried) expect(read).toEqual(sure);
      // The one it was at may have arrived too.
      else for (const job in sure) expect([sure[job], tried - sure[job === 'a' ? 'b' : 'a']]).toContain(read[job]);
    }
    const block = new WorkerMemory(buffers()).claim(1)!, writer = new MetricWriter(block), next = () => writer.add(calls, 1, ['a'], 1);
    let read = 0;
    next();
    // A worker that never pauses doesn't keep the main thread reading.
    readMetrics(block, { knows: () => true, refuse, measure: () => { if (++read < 10) next(); } });
    expect(read).toBe(1);
  });

  it('miss nothing while the worker measures, and are whole when it is terminated', { timeout: 60_000 }, async () => {
    const both = buffers(), shared = new WorkerMemory(both);
    const done = new Int32Array(new SharedArrayBuffer(4));
    const { code, options } = await workerCode(
      `import { threadId, workerData } from 'node:worker_threads';
       import { WorkerMemory } from './worker-memory.js';
       import { RecordWriter } from './worker-records.js';
       const { count, size, last, done } = workerData;
       const writer = new RecordWriter(new WorkerMemory(workerData).claim(threadId));
       for (let i = 1; ; i++) {
         writer.measure(count, 1, ['job-' + i % 7], i);
         writer.measure(size, 1.5 ** (i % 900 - 450), [], i);
         writer.measure(last, i, [i % 3, i % 2 / 2], i);
         Atomics.store(done, 0, i);
       }`
    );
    const actions = { count: action(0, [STRING], false), size: action(HISTOGRAM, [], true), last: action(GAUGE, [INT, FLOAT], false) };
    const thread = new Worker(code, { ...options, workerData: { ...both, done, ...actions } });
    const failed = once(thread, 'error').then(([error]) => { throw error; });
    let calls = 0, sizes = 0, latest = 0, reads = 0;
    const keys = new Set<string>();
    const read = () => {
      if (shared.size === 0) return;
      reads++;
      readMetrics(shared.block(0), {
        knows: () => true,
        measure({ count, first, last, value, histogram, key }: Measured) {
          expect(first).toBeLessThanOrEqual(last);
          keys.add(key);
          if (histogram === null && key.startsWith('s')) calls += value as number;
          else if (histogram === null) latest = Math.max(latest, value as number);
          else {
            sizes += count;
            expect(histogram.zero + histogram.counts.subarray(0, histogram.length).reduce((sum, bucket) => sum + bucket, 0)).toBe(count);
          }
        },
        refuse: (reason) => { throw new Error(reason); },
      });
    };
    while (Atomics.load(done, 0) < 300_000) {
      read();
      await Promise.race([new Promise((resolve) => setImmediate(resolve)), failed]);
    }
    await thread.terminate();
    const block = shared.block(0);
    Atomics.store(new Int32Array(both.shared, CONTROL_BYTES), ENDED, 1);
    expect(block.ended).toBe(true);
    read();
    const last = Atomics.load(done, 0);
    for (const total of [calls, sizes, latest]) expect([last, last + 1]).toContain(total);
    expect(keys.size).toBe(7 + 1 + 6);
    expect(reads).toBeGreaterThan(100);
  });
});
