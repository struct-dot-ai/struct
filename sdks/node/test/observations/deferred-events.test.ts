/**
 * Event-only point Observations whose fields are plain reads: the call reads the values and the
 * trace context, types everything but text, and the core copies the text and queues the event
 * after the call (`Core.settlePending`), within the same task. These tests hold that path to the
 * bounds it documents and to the records the ordinary in-call path (`run`'s capture) makes.
 */
import v8 from 'node:v8';
import vm from 'node:vm';

import { afterAll, describe, expect, it } from 'vitest';

import { Core, MAX_PENDING_CHARS, MAX_PENDING_EVENTS } from '../../src/observations/runtime/core/core.js';
import { snapshotRedaction } from '../../src/observations/runtime/core/redaction.js';
import { STRING_LIMIT } from '../../src/observations/runtime/core/values.js';
import { cleanupHarness, compile, configPackage, decodeAll, type DecodedEvent, type DefinitionRecord } from './runtime-harness.js';

afterAll(cleanupHarness);

const MODULE = 'shop/orders.mjs';
const SITES = ['plain', 'gated', 'mapped', 'paired'] as const;
type Site = (typeof SITES)[number];
const at = { event: 'enter' };
const capture = {
  text: { read: "args['input']['text']", type: 'string' },
  count: { read: "args['input']['count']", type: 'int' },
  ratio: { read: "args['input']['ratio']", type: 'float' },
  flag: { read: "args['input']['flag']", type: 'bool' },
};
const attributes = { text: { field: 'text' }, count: { field: 'count' }, ratio: { field: 'ratio' }, flag: { field: 'flag' } };
const target = (symbol: string) => ({ module: MODULE, symbol });
const ending = (name: string, event: 'return' | 'unwind') =>
  ({ at: { event }, capture, emit: { event: { name, attributes } } });

function definitions(suffix = '') {
  return [
    { observation: 'plain', definition: { target: target('plain'), at, capture, emit: { event: { name: 'plain' + suffix, attributes } } } },
    { observation: 'plain.copy', definition: { target: target('plain'), at, capture, emit: { event: { name: 'plain.copy' + suffix, attributes: { text: { field: 'text' } } } } } },
    { observation: 'gated', definition: { target: target('gated'), at, capture, emit: { event: { name: 'gated', attributes, requires: ['text'] } } } },
    { observation: 'mapped', definition: { target: target('mapped'), at, capture,
      emit: { event: { name: 'mapped', attributes: { password: { field: 'text' }, flag: { field: 'flag' }, count: { field: 'count' } } } } } },
    { observation: 'paired', definition: { target: target('paired'), start: { at }, end: { events: ['return', 'unwind'] }, on: [
      ending('paired.first', 'return'), ending('paired.second', 'return'), ending('paired.raised', 'unwind'), ending('paired.raised.again', 'unwind'),
    ] } },
  ];
}

interface Options {
  /** The ordinary in-call path, as a reference. */
  reference?: boolean;
  trace?: () => unknown;
}

function fixture(options: Options = {}) {
  let records: DefinitionRecord[] = compile(definitions());
  const core = new Core(options.trace ?? (() => null));
  expect(core.configure({ resource: [], redaction: snapshotRedaction(['password']) })).toBeNull();
  const module = core.registerModule(MODULE, {
    sites: SITES.map(symbol => ({ symbol, params: ['input'], async: false, kind: 'function' })),
  });
  const publish = (next: DefinitionRecord[], incarnation: string) => {
    const { payload, ...sizes } = configPackage(next, next.map(record =>
      ({ id: record.observation, definitions: [record.record.artifact.definition_id] })));
    expect(core.init(Buffer.from(JSON.stringify({ format: 'struct-config/1', kind: 'full', scope: { incarnation }, ...sizes })), payload)).toBeNull();
    return core.bind(module, SITES.length);
  };
  let references = publish(records, 'scope');
  const requests = { count: 0 };
  if (options.reference) (core as unknown as { runDeferred(): boolean }).runDeferred = () => false;
  else core.onPending = () => void requests.count++;
  const faults = { count: 0 };
  core.onDeferredFault = () => void faults.count++;
  let clock = 1_000_000;
  return {
    core,
    requests,
    faults,
    call: (input: unknown, site: Site = 'plain') => {
      const reference = references[SITES.indexOf(site)];
      const token = core.enter(reference, undefined, [input], clock++);
      if (site === 'paired') core.exit(token, 0, undefined, clock++);
      return token;
    },
    raise: (input: unknown) => core.exit(core.enter(references[SITES.indexOf('paired')], undefined, [input], clock++), 1, new Error('declined'), clock++),
    republish: (suffix: string) => {
      const next = compile(definitions(suffix));
      records = [...records, ...next];
      references = publish(next, 'scope-' + suffix);
    },
    events: (): DecodedEvent[] => {
      const out: DecodedEvent[] = [];
      for (let raw = core.drain(); raw !== null; raw = core.drain()) out.push(...decodeAll(raw, records).events);
      return out;
    },
  };
}

/** Events as both cores record them: definition IDs and the wall-clock base differ per core. */
function comparable(events: DecodedEvent[]): unknown[] {
  const first = events.length === 0 ? 0n : BigInt((events[0] as unknown as { time_unix_nano: string }).time_unix_nano);
  return events.map(event => {
    const { definition: _definition, time_unix_nano: time, ...rest } = event as unknown as Record<string, unknown>;
    return { ...rest, at: String(BigInt(time as string) - first) };
  });
}

const texts = (events: DecodedEvent[], name = 'plain') =>
  events.filter(event => event.event === name).map(event => event.fields.text);

const longText = 'b'.repeat(STRING_LIMIT + 1);
const inputs: [unknown, Site][] = [
  [{ text: 'ok', count: 1, ratio: 0.5, flag: true }, 'plain'],
  [{ text: '\ud800', count: 2n, ratio: 1, flag: false }, 'mapped'],
  [{ text: 3, count: 1.5, ratio: Infinity, flag: 'yes' }, 'plain'],
  [{ text: null, count: 2n ** 70n, ratio: null, flag: null }, 'gated'],
  [{ text: { toString: () => 'never' }, count: '4', ratio: 2n, flag: 0 }, 'plain'],
  [{ text: 'é'.repeat(STRING_LIMIT / 2 + 1) }, 'mapped'],
  [{ text: 'kept' }, 'gated'],
  [{ text: 'pair', count: 5 }, 'paired'],
  [{ text: longText, count: 7 }, 'plain'],
  [{ text: () => 'never', ratio: -0 }, 'plain'],
  [{}, 'plain'],
  [undefined, 'mapped'],
];

describe('events typed after the call', () => {
  it('records the same events, in call order, as the in-call path', () => {
    const contexts = [
      null,
      { traceId: '0af7651916cd43dd8448eb211c80319c', spanId: 'b7ad6b7169203331', traceFlags: 1 },
      { traceId: '1af7651916cd43dd8448eb211c80319c', spanId: 'c7ad6b7169203331', traceFlags: 0 },
    ];
    let active: unknown = null;
    const reference = fixture({ reference: true, trace: () => active }), after = fixture({ trace: () => active });
    const used = new Set<number>();
    for (let round = 0; round < 3; round++) {
      for (let i = 0; i < inputs.length; i++) {
        const [input, site] = inputs[i];
        const context = (round + i) % 3;
        used.add(context);
        active = contexts[context];
        reference.call(input, site);
        after.call(input, site);
      }
    }
    expect(used).toEqual(new Set([0, 1, 2]));
    // Both valid contexts wait together, and the active context is gone before they settle.
    expect(after.core.pending).toBeGreaterThan(0);
    active = null;
    reference.raise({ text: 'raised' });
    after.raise({ text: 'raised' });
    expect(reference.core.pending).toBe(0);
    const expected = reference.events();
    expect(expected.length).toBeGreaterThan(inputs.length * 3);
    expect(new Set(expected.map(event => `${event.trace_id}/${event.span_id}/${event.flags}`))).toEqual(new Set([
      'null/null/null', '0af7651916cd43dd8448eb211c80319c/b7ad6b7169203331/1', '1af7651916cd43dd8448eb211c80319c/c7ad6b7169203331/0',
    ]));
    expect(comparable(after.events())).toEqual(comparable(expected));
    expect(after.requests.count).toBeGreaterThan(0);
    expect(after.core.health()).toEqual(reference.core.health());
  });

  it('refuses the same events when the queue fills, then recovers after a drain', () => {
    const reference = fixture({ reference: true }), after = fixture();
    const text = (i: number) => String(i).padStart(STRING_LIMIT - 8, '-');
    // About 4 KiB a record: past the 4 MiB queue with nothing drained.
    for (let i = 0; i < 1500; i++) {
      reference.call({ text: text(i), count: i });
      after.call({ text: text(i), count: i });
    }
    const refusedBefore = reference.core.health();
    expect(JSON.stringify(refusedBefore)).toContain('queue_full');
    expect(after.core.health()).toEqual(refusedBefore);
    expect(comparable(after.events())).toEqual(comparable(reference.events()));
    reference.call({ text: 'after' });
    after.call({ text: 'after' });
    expect(texts(after.events())).toEqual(texts(reference.events()));
    expect(after.core.health()).toEqual(reference.core.health());
  });

  it('runs every ending of a pair in the call', () => {
    const f = fixture();
    f.call({ text: 'one', count: 1 }, 'paired');
    expect(f.core.pending).toBe(0);
    f.raise({ text: 'two' });
    expect(f.core.pending).toBe(0);
    expect(f.events().map(event => [event.event, event.fields.text])).toEqual([
      ['paired.first', { string: 'one' }], ['paired.second', { string: 'one' }],
      ['paired.raised', { string: 'two' }], ['paired.raised.again', { string: 'two' }],
    ]);
  });

  it('waits at most until the end of the task, and anything that reads or changes the queue settles it first', () => {
    const f = fixture();
    f.call({ text: 'first' });
    f.call({ text: 'second' });
    expect(f.core.pending).toBe(4);
    f.call({ text: 'third' }, 'gated');
    expect(f.core.pending).toBe(0);
    f.call({ text: 'fourth' });
    expect(f.core.pending).toBe(2);
    f.core.tick(false);
    expect(f.core.pending).toBe(0);
    f.call({ text: 'fifth' });
    expect(texts(f.events())).toEqual(['first', 'second', 'fourth', 'fifth'].map(string => ({ string })));
    expect(f.core.pending).toBe(0);
  });

  it('asks for one settlement at a time, however often other captures settle the waiting events', () => {
    const f = fixture();
    for (let i = 0; i < 10_000; i++) {
      f.call({ text: 'plain ' + i });
      f.call({ text: 'gated ' + i }, 'gated');
    }
    expect(f.requests.count).toBe(1);
    f.call({ text: 'last' });
    expect(f.core.pending).toBe(2);
    f.core.settleScheduled();
    expect(f.core.pending).toBe(0);
    f.call({ text: 'next' });
    expect(f.requests.count).toBe(2);
    expect(texts(f.events()).length).toBe(10_002);
  });

  it('settles waiting events before a new configuration is published', () => {
    const f = fixture();
    f.call({ text: 'old' });
    expect(f.core.pending).toBe(2);
    f.republish('.v2');
    expect(f.core.pending).toBe(0);
    f.call({ text: 'new' });
    expect(f.events().map(event => [event.event, event.fields.text])).toEqual([
      ['plain', { string: 'old' }], ['plain.copy', { string: 'old' }],
      ['plain.v2', { string: 'new' }], ['plain.copy.v2', { string: 'new' }],
    ]);
  });

  it(`types text longer than ${STRING_LIMIT} characters in the call, after the events waiting before it`, () => {
    const f = fixture();
    f.call({ text: 'before' });
    f.call({ text: longText });
    expect(f.core.pending).toBe(0);
    expect(texts(f.events())).toEqual([{ string: 'before' }, { truncated: 'b'.repeat(STRING_LIMIT) }]);
  });

  it(`keeps at most ${MAX_PENDING_EVENTS} events waiting`, () => {
    const f = fixture();
    // Two events a call.
    for (let i = 0; i < MAX_PENDING_EVENTS / 2; i++) f.call({ count: i });
    expect(f.core.pending).toBe(MAX_PENDING_EVENTS);
    f.call({ count: MAX_PENDING_EVENTS / 2 });
    // Each Observation runs on its own: the first one's event found no room and settled every
    // waiting event before it in the call; the second one's waits again.
    expect(f.core.pending).toBe(1);
    const counts = f.events().filter(event => event.event === 'plain').map(event => (event.fields.count as { int: string }).int);
    expect(counts).toEqual(Array.from({ length: MAX_PENDING_EVENTS / 2 + 1 }, (_, i) => String(i)));
  });

  it(`keeps at most ${MAX_PENDING_CHARS} characters of text waiting`, () => {
    const f = fixture();
    const text = (i: number) => String(i).padStart(STRING_LIMIT, '-');
    const most = Math.floor(MAX_PENDING_CHARS / STRING_LIMIT);
    let peak = 0;
    for (let i = 0; i < most + 5; i++) {
      f.call({ text: text(i) });
      peak = Math.max(peak, f.core.pending);
    }
    expect(peak).toBe(most);
    expect(texts(f.events()).map(field => (field as { string: string }).string)).toEqual(
      Array.from({ length: most + 5 }, (_, i) => text(i)));
  });

  it("drops only the rule whose queueing faulted, and reports each fault", () => {
    const f = fixture();
    const core = f.core as unknown as { offer: (...args: unknown[]) => void };
    const offer = core.offer;
    let calls = 0;
    core.offer = function (this: unknown, ...args: unknown[]) {
      if (++calls === 3) throw new Error('queue failed');
      return offer.apply(this, args);
    };
    for (const text of ['a', 'b', 'c']) f.call({ text });
    f.core.settlePending();
    expect(f.faults.count).toBe(1);
    core.offer = offer;
    expect(f.events().map(event => [event.event, event.fields.text])).toEqual([
      ['plain', { string: 'a' }], ['plain.copy', { string: 'a' }], ['plain.copy', { string: 'b' }],
      ['plain', { string: 'c' }], ['plain.copy', { string: 'c' }],
    ]);
  });

  describe('what waiting events keep reachable', () => {
    v8.setFlagsFromString('--expose-gc');
    const gc = vm.runInNewContext('gc') as () => void;
    const heap = () => {
      gc();
      gc();
      return process.memoryUsage().heapUsed;
    };
    const size = 32 * 1024 * 1024;

    it("lets go of the app's sliced text once the waiting events settle", () => {
      const f = fixture();
      const before = heap();
      let parent: string | undefined = ('x'.repeat(size) + Math.random()).slice(0);
      // A slice longer than V8's minimum keeps its parent alive as long as the slice lives.
      f.call({ text: parent.slice(10, 200) });
      parent = undefined;
      expect(f.core.pending).toBe(2);
      expect(heap() - before).toBeGreaterThan(size / 2);
      f.core.settlePending();
      expect(heap() - before).toBeLessThan(size / 4);
      expect(f.events()).toHaveLength(2);
    });

    it('keeps no app object, function or out-of-range BigInt a field read, only its field state', async () => {
      const f = fixture();
      const capture = (): WeakRef<object> => {
        const graph = { payload: new Array(size / 8).fill(0) };
        f.call({ text: graph, count: () => graph, ratio: 2n ** 80n, flag: graph });
        return new WeakRef(graph);
      };
      const graph = capture();
      expect(f.core.pending).toBe(2);
      // A WeakRef keeps its target until the job that made it ends; the waiting events stay.
      await new Promise(resolve => setImmediate(resolve));
      expect(f.core.pending).toBe(2);
      gc();
      gc();
      expect(graph.deref()).toBeUndefined();
      f.core.settlePending();
      expect(f.events().filter(event => event.event === 'plain').map(event => event.fields)).toEqual([
        { text: { state: 'type_mismatch' }, count: { state: 'type_mismatch' }, ratio: { state: 'type_mismatch' }, flag: { state: 'type_mismatch' } },
      ]);
    });
  });
});
