/**
 * Event-only Observations whose fields are plain reads: the call reads the values and the
 * trace context, and the core types, copies and queues the event after the call
 * (`Core.settlePending`), within the same task. These tests hold that path to the bounds it
 * documents and to the same records the in-call path makes.
 */
import v8 from 'node:v8';
import vm from 'node:vm';

import { afterAll, describe, expect, it } from 'vitest';

import { Core, MAX_PENDING_CHARS, MAX_PENDING_EVENTS, now } from '../../src/observations/runtime/core/core.js';
import { STRING_LIMIT } from '../../src/observations/runtime/core/values.js';
import { cleanupHarness, compile, configPackage, decodeAll } from './runtime-harness.js';

afterAll(cleanupHarness);

const at = { event: 'enter' };
const capture = {
  text: { read: "args['input']['text']", type: 'string' },
  count: { read: "args['input']['count']", type: 'int' },
  ratio: { read: "args['input']['ratio']", type: 'float' },
  flag: { read: "args['input']['flag']", type: 'bool' },
};
const attributes = { text: { field: 'text' }, count: { field: 'count' }, ratio: { field: 'ratio' }, flag: { field: 'flag' } };

/** A core with two sites: `plain` emits only an event from plain reads, `gated` needs `text`. */
function fixture(deferred: boolean) {
  const target = (symbol: string) => ({ module: 'shop/orders.mjs', symbol });
  const records = compile([
    { observation: 'plain', definition: { target: target('plain'), at, capture, emit: { event: { name: 'plain', attributes } } } },
    { observation: 'gated', definition: { target: target('gated'), at, capture, emit: { event: { name: 'gated', attributes, requires: ['text'] } } } },
  ]);
  const core = new Core(() => null);
  expect(core.configure({ resource: [] })).toBeNull();
  const module = core.registerModule('shop/orders.mjs', {
    sites: ['plain', 'gated'].map(symbol => ({ symbol, params: ['input'], async: false, kind: 'function' })),
  });
  const { payload, ...sizes } = configPackage(records, records.map(record =>
    ({ id: record.observation, definitions: [record.record.artifact.definition_id] })));
  expect(core.init(Buffer.from(JSON.stringify({ format: 'struct-config/1', kind: 'full', scope: { incarnation: 'scope' }, ...sizes })), payload)).toBeNull();
  const references = core.bind(module, 2);
  const waits: number[] = [];
  if (deferred) core.onPending = () => waits.push(core.pending);
  const faults = { count: 0 };
  core.onDeferredFault = () => faults.count++;
  return {
    core,
    waits,
    faults,
    call: (input: unknown, site: 'plain' | 'gated' = 'plain') => core.enter(references[site === 'plain' ? 0 : 1], undefined, [input], now()),
    events: () => {
      const out: [string, unknown][] = [];
      for (let raw = core.drain(); raw !== null; raw = core.drain()) {
        for (const event of decodeAll(raw, records).events) out.push([event.event, event.fields]);
      }
      return out;
    },
  };
}

const longText = 'b'.repeat(STRING_LIMIT + 1);
const inputs: [unknown, 'plain' | 'gated'][] = [
  [{ text: 'ok', count: 1, ratio: 0.5, flag: true }, 'plain'],
  [{ text: '\ud800', count: 2n, ratio: 1, flag: false }, 'plain'],
  [{ text: 3, count: 1.5, ratio: Infinity, flag: 'yes' }, 'plain'],
  [{ text: null, count: 2n ** 70n, ratio: null, flag: null }, 'gated'],
  [{ text: { toString: () => 'never' }, count: '4', ratio: 2n, flag: 0 }, 'plain'],
  [{ text: 'é'.repeat(STRING_LIMIT / 2 + 1) }, 'plain'],
  [{ text: 'kept' }, 'gated'],
  [{ text: longText, count: 7 }, 'plain'],
  [{}, 'plain'],
  [undefined, 'plain'],
];

describe('events typed after the call', () => {
  it('records the same events, in call order, as typing them in the call', () => {
    const inCall = fixture(false), after = fixture(true);
    for (const [input, site] of inputs) {
      inCall.call(input, site);
      after.call(input, site);
    }
    expect(inCall.core.pending).toBe(0);
    const expected = inCall.events();
    // The gated call with null text emits nothing.
    expect(expected).toHaveLength(inputs.length - 1);
    expect(after.events()).toEqual(expected);
    expect(after.waits.length).toBeGreaterThan(0);
    expect(after.core.health()).toEqual(inCall.core.health());
  });

  it('waits at most until the end of the task, and anything that reads or changes the queue settles it first', () => {
    const f = fixture(true);
    f.call({ text: 'first' });
    f.call({ text: 'second' });
    expect(f.core.pending).toBe(2);
    expect(f.waits).toEqual([1]);
    f.call({ text: 'third' }, 'gated');
    expect(f.core.pending).toBe(0);
    f.call({ text: 'fourth' });
    expect(f.core.pending).toBe(1);
    f.core.tick(false);
    expect(f.core.pending).toBe(0);
    f.call({ text: 'fifth' });
    expect(f.events().map(([, fields]) => (fields as { text: unknown }).text)).toEqual(
      ['first', 'second', 'third', 'fourth', 'fifth'].map(string => ({ string })));
    expect(f.core.pending).toBe(0);
  });

  it(`types text longer than ${STRING_LIMIT} characters in the call, after the events waiting before it`, () => {
    const f = fixture(true);
    f.call({ text: 'before' });
    f.call({ text: longText });
    expect(f.core.pending).toBe(0);
    expect(f.events().map(([, fields]) => fields)).toMatchObject([
      { text: { string: 'before' } }, { text: { truncated: 'b'.repeat(STRING_LIMIT) } },
    ]);
  });

  it(`keeps at most ${MAX_PENDING_EVENTS} events waiting`, () => {
    const f = fixture(true);
    for (let i = 0; i < MAX_PENDING_EVENTS; i++) f.call({ count: i });
    expect(f.core.pending).toBe(MAX_PENDING_EVENTS);
    f.call({ count: MAX_PENDING_EVENTS });
    expect(f.core.pending).toBe(0);
    const counts = f.events().map(([, fields]) => (fields as { count: { int: string } }).count.int);
    expect(counts).toEqual(Array.from({ length: MAX_PENDING_EVENTS + 1 }, (_, i) => String(i)));
  });

  it(`keeps at most ${MAX_PENDING_CHARS} characters of text waiting`, () => {
    const f = fixture(true);
    const text = (i: number) => String(i).padStart(STRING_LIMIT, '-');
    const most = Math.floor(MAX_PENDING_CHARS / STRING_LIMIT);
    let peak = 0;
    for (let i = 0; i < most * 2 + 5; i++) {
      f.call({ text: text(i) });
      peak = Math.max(peak, f.core.pending);
    }
    expect(peak).toBe(most);
    expect(f.events().map(([, fields]) => (fields as { text: { string: string } }).text.string)).toEqual(
      Array.from({ length: most * 2 + 5 }, (_, i) => text(i)));
  });

  it('drops only the event whose queueing faulted, and reports each fault', () => {
    const f = fixture(true);
    const core = f.core as unknown as { offer: (...args: unknown[]) => void };
    const offer = core.offer;
    let calls = 0;
    core.offer = function (this: unknown, ...args: unknown[]) {
      if (++calls === 2) throw new Error('queue failed');
      return offer.apply(this, args);
    };
    for (const text of ['a', 'b', 'c']) f.call({ text });
    f.core.settlePending();
    expect(f.faults.count).toBe(1);
    core.offer = offer;
    expect(f.events().map(([, fields]) => (fields as { text: { string: string } }).text.string)).toEqual(['a', 'c']);
  });

  it("lets go of the app's sliced text once the waiting events settle", () => {
    v8.setFlagsFromString('--expose-gc');
    const gc = vm.runInNewContext('gc') as () => void;
    const f = fixture(true);
    const size = 32 * 1024 * 1024;
    const heap = () => {
      gc();
      gc();
      return process.memoryUsage().heapUsed;
    };
    const before = heap();
    let parent: string | undefined = ('x'.repeat(size) + Math.random()).slice(0);
    // A slice longer than V8's minimum keeps its parent alive as long as the slice lives.
    f.call({ text: parent.slice(10, 200) });
    parent = undefined;
    expect(f.core.pending).toBe(1);
    expect(heap() - before).toBeGreaterThan(size / 2);
    f.core.settlePending();
    expect(heap() - before).toBeLessThan(size / 4);
    expect(f.events()).toHaveLength(1);
  });
});
