import { afterAll, expect, it } from 'vitest';

import { Core, now } from '../../src/observations/runtime/core/core.js';
import { cleanupHarness, compile, configPackage, decodeAll, rawJson, type DecodedBatch } from './runtime-harness.js';

afterAll(cleanupHarness);

const target = { module: 'shop/values.mjs', symbol: 'inspect' };
const at = { event: 'enter' };
const field = (name: string) => ({ field: name });
const text = { read: "args['input']['text']", type: 'string' };
const event = (name: string, requires?: string[]) => ({ name, attributes: { text: field('text') }, requires });
const metric = (name: string, value: unknown, attributes = {}, type = 'counter') => ({ type, name, unit: '1', value, attributes });

function fixture(definitions: Record<string, Record<string, unknown>>, exactNumbers = false, symbols = [target.symbol]) {
  const records = compile(Object.entries(definitions).map(([observation, body]) =>
    ({ observation, definition: { target, ...body } })), exactNumbers);
  const core = new Core(() => null);
  expect(core.configure({ resource: [] })).toBeNull();
  const module = core.registerModule(target.module, { sites: symbols.map(symbol => ({ symbol, params: ['input'], async: true, kind: 'function' })) });
  const { payload, ...sizes } = configPackage(records, records.map(record =>
    ({ id: record.observation, definitions: [record.record.artifact.definition_id] })));
  expect(core.init(Buffer.from(JSON.stringify({ format: 'struct-config/1', kind: 'full', scope: { incarnation: 'scope' }, ...sizes })), payload)).toBeNull();
  const references = core.bind(module, symbols.length);
  expect(Array.from(references).every(Boolean)).toBe(true);
  return {
    core,
    enter: (input?: unknown, site = 0) => core.enter(references[site], undefined, [input], now()),
    end: (token: number) => core.exit(token, 0, undefined, now()),
    drainOne: () => {
      const raw = core.drain();
      if (raw === null) throw new Error('no batch waiting');
      return decodeAll(raw, records);
    },
    drain: () => {
      const batches: DecodedBatch[] = [];
      for (let raw = core.drain(); raw !== null; raw = core.drain()) batches.push(decodeAll(raw, records));
      return { events: batches.flatMap(batch => batch.events), metrics: batches.flatMap(batch => batch.metrics) };
    },
  };
}

it('checks string read state before gates, required output and metric labels', () => {
  const capture = { text, other: { read: "args['input']['other']", type: 'string' } };
  const f = fixture({
    optional: { at, capture, emit: { event: event('optional'), metrics: [metric('count', 1, { label: field('text') })] } },
    required: { at, capture, emit: { event: event('required', ['text']) } },
    unequal: { at, capture, when: { ne: [field('text'), field('other')] }, emit: { event: event('unequal') } },
    equal: { at, capture, when: { eq: [field('text'), field('other')] }, emit: { event: event('equal') } },
  });
  const prefix = '\ufeff' + 'a'.repeat(4089) + '🧮';
  const longer = prefix + 'é';
  for (const [value, other] of [['ok', 'ok'], ['\ud800', 'ok'], [longer, 'ok'], [longer, longer], ['ok', longer], [prefix, longer]]) {
    f.enter({ text: value, other });
  }
  f.core.tick(true);
  const { events, metrics } = f.drain();
  const texts = (name: string) => events.filter(item => item.event === name).map(item => item.fields.text);
  expect(texts('optional')).toEqual([{ string: 'ok' }, { state: 'invalid_string' }, { truncated: prefix },
    { truncated: prefix }, { string: 'ok' }, { string: prefix }]);
  expect(texts('required')).toEqual([{ string: 'ok' }, { string: 'ok' }, { string: prefix }]);
  expect(texts('unequal')).toEqual([{ truncated: prefix }, { string: 'ok' }, { string: prefix }]);
  expect(texts('equal')).toEqual([{ string: 'ok' }]);
  expect(metrics).toMatchObject([
    { metric: 'count', attributes: [{ string: 'ok' }], value: { sum: '2' } },
    { metric: 'count', attributes: [{ string: prefix }], value: { sum: '1' } },
  ]);
});

it('keeps distinct label tuples apart and combines equal integer Number and BigInt labels', () => {
  const capture = {
    text,
    other: { read: "args['input']['other']", type: 'string' },
    number: { read: "args['input']['number']", type: 'int' },
  };
  const f = fixture({ point: { at, capture, emit: { metrics: [metric('tuples', 1, {
    a: field('text'), b: field('other'), n: field('number'),
  })] } } });
  f.enter({ text: 'a\u0001string:b', other: 'c', number: 1 });
  f.enter({ text: 'a', other: 'b\u0001string:c', number: 1 });
  f.enter({ text: 'a', other: 'b\u0001string:c', number: 1n });
  f.core.tick(true);
  expect(f.drain().metrics).toMatchObject([
    { attributes: [{ string: 'a\u0001string:b' }, { string: 'c' }, { int: '1' }], value: { sum: '1' } },
    { attributes: [{ string: 'a' }, { string: 'b\u0001string:c' }, { int: '1' }], value: { sum: '2' } },
  ]);
});

it('keeps the SIL compiler numeric token in ordinary and timed measurements', () => {
  const exact = rawJson('9007199254740993');
  const f = fixture({ point: { at, emit: { metrics: [
    metric('exact', exact), metric('float', rawJson('1.0')), metric('minimum', rawJson('-9223372036854775808'), {}, 'gauge'),
  ] } } }, true);
  f.enter();
  f.core.tick(true);
  expect(f.drain().metrics.map(point => [point.metric, point.value])).toEqual([
    ['exact', { sum: '9007199254740993' }], ['float', { sum: 1 }], ['minimum', { gauge: '-9223372036854775808' }],
  ]);

  const timed = fixture({ pair: { start: { at }, end: { events: ['return', 'unwind'] }, on: [
    { at: { event: 'return' }, capture: { elapsed: { read: 'duration_s', type: 'float' } },
      emit: { metrics: [metric('exact.timed', exact), metric('elapsed', field('elapsed'))] } },
  ] } }, true);
  for (let i = 0; i < 2; i++) timed.end(timed.enter());
  timed.core.tick(true);
  expect(timed.drain().metrics).toContainEqual(expect.objectContaining({
    metric: 'exact.timed', value: { sum: '18014398509481986' },
  }));
});

it('keeps overflowed integer sums floating through interval and cumulative cancellation', () => {
  const maximum = (1n << 63n) - 1n;
  const rounded = 2 ** 53;
  const point = { at, capture: { units: { read: "args['input']", type: 'int' } },
    emit: { metrics: [metric('net', field('units'), {}, 'up_down_counter')] } };
  const sameInterval = fixture({
    point,
    timed: { target: { ...target, symbol: 'timed' }, start: { at }, end: { events: ['return', 'unwind'] }, on: [
      { at: { event: 'return' }, capture: { elapsed: { read: 'duration_s', type: 'float' } },
        emit: { metrics: [metric('net', 1, {}, 'up_down_counter'), metric('elapsed', field('elapsed'))] } },
    ] },
  }, false, [target.symbol, 'timed']);
  for (const n of [maximum, 1n, -maximum, BigInt(rounded)]) sameInterval.enter(n);
  sameInterval.end(sameInterval.enter(undefined, 1));
  sameInterval.core.tick(true);
  expect(sameInterval.drain().metrics.find(row => row.metric === 'net')?.value).toEqual({ sum: rounded });

  const cumulative = fixture({ point });
  for (const [input, expected] of [[maximum, String(maximum)], [1n, Number(maximum + 1n)],
    [-maximum, 0], [BigInt(rounded) + 1n, rounded]] as const) {
    cumulative.enter(input);
    cumulative.core.tick(true);
    expect(cumulative.drain().metrics.map(row => row.value)).toEqual([{ sum: expected }]);
  }
});

it('starts a new delta interval with an integer sum after overflow', () => {
  const f = fixture({ point: { at, capture: { units: { read: "args['input']", type: 'int' } },
    emit: { metrics: [metric('delta', field('units'))] } } });
  f.enter((1n << 63n) - 1n);
  f.enter(1n);
  f.core.tick(true);
  expect(f.drain().metrics[0]?.value).toEqual({ sum: 2 ** 63 });
  f.enter(7n);
  f.core.tick(true);
  expect(f.drain().metrics[0]?.value).toEqual({ sum: '7' });
});

it('charges retained event bytes exactly across partial drains and refuses excess paired start values', () => {
  const first = fixture({ point: { at, capture: { text }, emit: { event: event('queued') } } });
  const long = 'a'.repeat(4 * 1024 + 1);
  for (let i = 0; i < 1100; i++) first.enter({ text: i % 2 === 0 ? long : 'small' });
  const before = first.core.health().admitted;
  expect(before).toBe(1100);
  const drained = first.drainOne().events;
  const released = drained.reduce((bytes, event) => bytes + 36 + Buffer.byteLength(
    (event.fields.text.truncated ?? event.fields.text.string) as string), 0);
  for (let i = 0; i < 1100; i++) first.enter({ text: long });
  const accepted = Math.floor(((4 << 20) - 550 * (36 + 4096 + 36 + 5) + released) / (36 + 4096));
  expect(first.core.health()).toMatchObject({ admitted: before + accepted, refused: { queue_full: 1100 - accepted } });
  expect(first.drain().events).toHaveLength(before + accepted - drained.length);
  first.enter({ text: long });
  expect(first.drain().events).toHaveLength(1);

  const capture = { text, other: { read: "args['input']['other']", type: 'string' } };
  const pair = fixture({ held: { start: { at, capture }, end: { events: ['return', 'unwind'] },
    emit: { event: event('started') } } });
  const tokens: number[] = [];
  for (let i = 0; i < 600; i++) {
    const token = pair.enter({ text: long, other: long });
    if (token !== 0) {
      tokens.push(token);
      pair.core.withhold(token);
    }
  }
  expect(tokens).toHaveLength(510);
  expect(pair.core.health().refused.invocation_limit).toBe(90);
  expect(pair.drain().events).toHaveLength(tokens.length);
  pair.end(tokens[0]);
  const reused = pair.enter({ text: long, other: long });
  expect(reused).not.toBe(0);
  for (const token of tokens.slice(1)) pair.end(token);
  pair.end(reused);
  expect(pair.drain().events).toHaveLength(1);
  expect(pair.core.openPairs).toBe(0);
});
