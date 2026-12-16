import { afterAll, expect, it } from 'vitest';
import { Core, type Frame, MAX_INVOCATIONS, now } from '../../src/observations/runtime/core/core.js';
import { cleanupHarness, compile, configPackage, decodeAll, type DecodedBatch } from './runtime-harness.js';

afterAll(cleanupHarness);

const target = { module: 'shop/cart.mjs', symbol: 'checkout' };
const pair = { target, start: { at: { event: 'enter' } }, end: { events: ['return', 'unwind'] } };
const span = { name: 'checkout', kind: 'internal', parent: 'root' };
const traceId = 'abcdef0123456789abcdef0123456789';
const spanId = '1234567890abcdef';
const link = (flags: number) => ({ context: { trace_id: traceId, span_id: spanId, trace_flags: flags, remote: true } });
const field = (name: string) => ({ field: name });

function installed(definition: unknown) {
  const records = compile([{ observation: 'cart', definition }]);
  const core = new Core(() => null);
  expect(core.configure({ resource: [] })).toBeNull();
  const mod = core.registerModule(target.module, { sites: [{ symbol: target.symbol, params: ['input'], async: false, kind: 'function' }] });
  function install(enabled: boolean) {
    const { payload, ...sizes } = configPackage(records, [{ id: 'cart', definitions: [records[0].record.artifact.definition_id], enabled }]);
    expect(core.init(Buffer.from(JSON.stringify({ format: 'struct-config/1', kind: 'full', scope: { incarnation: 'inc_1' }, ...sizes })), payload)).toBeNull();
  }
  install(true);
  const reference = core.bind(mod, 1)[0];
  expect(reference).not.toBe(0);
  return {
    core, enter: (input?: unknown, at = now()) => core.enter(reference, undefined, [input], at),
    end: (token: number, kind = 0, at = now()) => core.exit(token, kind, 7, at),
    refresh: () => install(true),
    disable: () => install(false),
    collect: () => {
      core.tick(true);
      const batches: DecodedBatch[] = [];
      for (let b = core.drain(); b !== null; b = core.drain()) batches.push(decodeAll(b, records));
      return { spans: batches.flatMap(b => b.spans), points: batches.flatMap(b => b.metrics), counts: batches.flatMap(b => b.counters) };
    },
  };
}

it('preserves creation and update links in authored order and refuses only the fifth', () => {
  const links = [link(0), link(2), link(3)];
  const runtime = installed({ ...pair, emit: { span: { ...span, links } }, on: [{
    at: { event: 'return' }, emit: { span_update: { target: 'observation', status: { code: 'ok' }, links: [link(4), link(5)] } },
  }] });
  runtime.end(runtime.enter());
  const { spans, counts } = runtime.collect();
  expect(spans).toHaveLength(1);
  expect(spans[0].status.code).toBe('Ok');
  expect(spans[0].contributions).toHaveLength(2);
  expect(spans[0].links).toEqual([0, 2, 3, 4].map(flags => ({ trace_id: traceId, span_id: spanId, flags: flags | 0x300, trace_state: '', attributes: {} })));
  expect(counts).toMatchObject([{ reason: 'link_limit', count: 1 }]);
});

it('reads captured link context and typed attributes without running application accessors', () => {
  const capture = Object.fromEntries(Object.entries({ trace: 'string', flags: 'int', state: 'string', value: 'float', missing: 'string' })
    .map(([name, type]) => [name, { type, read: "args['input']['" + name + "']" }]));
  const rule = { context: { trace_id: field('trace'), span_id: spanId, trace_flags: field('flags'), tracestate: field('state'), remote: false },
    attributes: { value: field('value'), absent: field('missing'), label: 'ok', pass: true } };
  const runtime = installed({ ...pair, start: { ...pair.start, capture }, emit: { span: { ...span, links: [rule] } } });
  const accepted = { trace: traceId.toUpperCase(), flags: 254, state: 'a=1, 2team@svc=x', value: 1 };
  let calls = 0;
  const trapped = Object.defineProperty({ ...accepted }, 'trace', { get() { calls++; throw new Error('host getter'); } });
  for (const input of [accepted, { ...accepted, trace: '0'.repeat(32) }, { ...accepted, flags: 256 }, { ...accepted, state: 'a=1,a=2' }, {}, trapped]) runtime.end(runtime.enter(input));
  const { spans, counts } = runtime.collect();
  expect(calls).toBe(0);
  expect(spans).toHaveLength(6);
  expect(spans[0].links).toMatchObject([{ trace_id: traceId, span_id: spanId, flags: 0x1fe, trace_state: accepted.state }]);
  expect(Object.keys(spans[0].links[0].attributes).sort()).toEqual(['label', 'pass', 'value']);
  expect(spans[0].links[0].attributes.value).toMatch(/Float.*1/);
  expect(spans.slice(1).map(s => s.links)).toEqual([[], [], [], [], []]);
  expect(counts).toMatchObject([{ reason: 'invalid_link', count: 5 }]);
});

it('credits a paired start measurement before its ending, exactly once even across disable', () => {
  const runtime = installed({ ...pair, start: { ...pair.start, capture: { n: { read: "args['input']", type: 'int' } } },
    emit: { metrics: [{ type: 'counter', name: 'cart.start', unit: '1', value: field('n'), attributes: {} }] } });
  const a = runtime.enter(2), b = runtime.enter(3), c = runtime.enter(5);
  expect(runtime.collect().points.map(p => [p.metric, p.value])).toEqual([['cart.start', { sum: '10' }]]);
  runtime.end(a); runtime.end(b, 1);
  runtime.disable();
  runtime.end(c);
  expect(runtime.collect().points).toEqual([]);
});

it('keeps no pair storage for return-only bindings and owns sparse pairs per call', () => {
  const records = compile([
    ...Array.from({ length: 16 }, (_, i) => ({
      observation: `return-${i}`, definition: { target, at: { event: 'return' }, emit: { event: { name: `return.${i}` } } },
    })),
    { observation: 'cart', definition: { ...pair, emit: { span } } },
  ]);
  const core = new Core(() => null);
  expect(core.configure({ resource: [] })).toBeNull();
  const module = core.registerModule(target.module, { sites: [{ symbol: target.symbol, params: [], async: false, kind: 'function' }] });
  const frames = (core as unknown as { frames: Record<number, Frame | undefined> }).frames;
  function install(selected: typeof records) {
    const { payload, ...sizes } = configPackage(records, selected.map(record =>
      ({ id: record.observation, definitions: [record.record.artifact.definition_id] })));
    expect(core.init(Buffer.from(JSON.stringify({ format: 'struct-config/1', kind: 'full', scope: { incarnation: 'inc_1' }, ...sizes })), payload)).toBeNull();
    return core.bind(module, 1)[0];
  }
  function drain() {
    const batches: DecodedBatch[] = [];
    for (let batch = core.drain(); batch !== null; batch = core.drain()) batches.push(decodeAll(batch, records));
    return batches;
  }
  for (const count of [2, 16, 4, 11]) {
    const reference = install(records.slice(0, count));
    const token = core.enter(reference, undefined, [], now());
    const frame = Object.values(frames).find(Boolean);
    expect(frame?.bound).toHaveLength(count);
    expect(frame?.pairs).toBeNull();
    core.exit(token, 0, 7, now());
    expect(drain().flatMap(batch => batch.events)).toHaveLength(count);
  }
  expect(install([])).toBe(0);
  const reference = install(records);
  const tokens = [core.enter(reference, undefined, [], now()), core.enter(reference, undefined, [], now())];
  const [first, second] = Object.values(frames).filter(Boolean);
  expect(first?.pairs).not.toBe(second?.pairs);
  expect(Object.keys(first?.pairs ?? {})).toHaveLength(1);
  expect(Object.keys(second?.pairs ?? {})).toHaveLength(1);
  for (const token of tokens) core.exit(token, 0, 7, now());
  const spans = drain().flatMap(batch => batch.spans);
  expect(spans).toHaveLength(2);
  expect(new Set(spans.map(span => span.span_id)).size).toBe(2);
  expect(core.openPairs).toBe(0);
});

it('keeps an update and earlier links when a new link exceeds the span byte budget', () => {
  const attributes = Object.fromEntries(Array.from({ length: 17 }, (_, i) => ['item' + i, field('text')]));
  const runtime = installed({ ...pair, emit: { span: { ...span, links: [link(1)] } }, on: [{
    at: { event: 'return' }, capture: { text: { read: "args['input']", type: 'string' } },
    emit: { span_update: { target: 'observation', status: { code: 'ok' }, links: [{ ...link(8), attributes }] } },
  }] });
  runtime.end(runtime.enter('x'.repeat(4096)));
  const { spans, counts } = runtime.collect();
  expect(spans[0].contributions).toHaveLength(2);
  expect(spans[0].status.code).toBe('Ok');
  expect(spans[0].links.map(l => l.flags)).toEqual([0x301]);
  expect(counts).toMatchObject([{ reason: 'record_too_large', count: 1 }]);
});

it('refuses oversized updates on a span without links without dropping the start', () => {
  const attributes = Object.fromEntries(Array.from({ length: 17 }, (_, i) => ['item' + i, field('text')]));
  const f = installed({ ...pair, emit: { span }, on: [{
    at: { event: 'return' }, capture: { text: { read: "args['input']", type: 'string' } },
    emit: { span_update: { target: 'observation', status: { code: 'ok' }, attributes } },
  }] });
  f.end(f.enter('x'.repeat(4096)));
  const { spans, counts } = f.collect();
  expect(spans).toHaveLength(1);
  expect(spans[0].contributions).toHaveLength(1);
  expect(spans[0].status.code).not.toBe('Ok');
  expect(counts).toMatchObject([{ reason: 'record_too_large', count: 1 }]);
});

it('ages baseline spans once, restores paired capacity, and keeps late settlements away from new calls', () => {
  const f = installed({ ...pair, emit: { span } });
  const start = now();
  const hour = 3_600_000_000_000;
  const tokens = Array.from({ length: MAX_INVOCATIONS }, () => f.enter(undefined, start));
  for (const token of tokens) f.core.withhold(token);
  expect(tokens.every(Boolean)).toBe(true);
  expect(f.enter(undefined, start)).toBe(0);
  f.refresh();
  f.core.tick(false, start + hour);
  expect(f.core.openPairs).toBe(MAX_INVOCATIONS);
  f.core.tick(false, start + hour + 1);
  expect(f.core.openPairs).toBe(0);
  const fresh = f.enter(undefined, start + hour + 2);
  expect(fresh).not.toBe(0);
  for (const token of tokens) f.end(token, 0, start + hour + 3);
  expect(f.core.openPairs).toBe(1);
  f.end(fresh, 0, start + hour + 4);
  const { spans } = f.collect();
  expect(spans).toHaveLength(MAX_INVOCATIONS + 1);
  expect(spans.filter(span => span.completion === 'Expired')).toHaveLength(MAX_INVOCATIONS);
  expect(spans.at(-1)?.completion).toBe('Ended');
  expect(new Set(spans.map(span => span.span_id)).size).toBe(spans.length);
  expect(f.collect().spans).toEqual([]);
  expect(f.core.health()).toMatchObject({ open_frames: 0, open_spans: 0 });
});
