import { afterAll, beforeAll, expect, it } from 'vitest';
import { Core, now } from '../../src/observations/runtime/core/core.js';
import { snapshotRedaction } from '../../src/observations/runtime/core/redaction.js';
import { cleanupHarness, compile, configPackage, decodeAll, type DefinitionRecord } from './runtime-harness.js';

const module = 'privacy/app.mjs';
const target = { module, symbol: 'record' };
const capture = {
  direct: { read: "args['input']['direct']", type: 'string' },
  nested: { read: "args['input']['nested']", type: 'string' },
  safe: { read: "args['input']['safe']", type: 'string' },
};
const fields = {
  password: { field: 'direct' }, 'profile.password': { field: 'nested' },
  alias: { field: 'nested' }, safe: { field: 'safe' },
};
const input = Object.freeze({ direct: 'dummy-direct', nested: 'dummy-nested', safe: 'dummy-control' });
const secondInput = Object.freeze({ direct: 'dummy-direct-two', nested: 'dummy-nested-two', safe: 'dummy-control' });
const counter = { type: 'counter', name: 'privacy.counter', unit: '1', value: 1,
  attributes: { password: { field: 'direct' }, 'profile.password': { field: 'nested' }, safe: { field: 'safe' } } };
const allMaskedCounter = { type: 'counter', name: 'privacy.all_masked', unit: '1', value: 1,
  attributes: { password: { field: 'direct' }, 'profile.password': { field: 'nested' } } };
const staticMetric = { type: 'counter', name: 'privacy.static_metric', unit: '1', value: 1,
  attributes: { password: 'dummy-static-metric' } };
let records: DefinitionRecord[];

beforeAll(() => {
  records = compile([
    { observation: 'main', definition: { target, start: { at: { event: 'enter' }, capture },
      end: { events: ['return', 'unwind'] }, emit: {
        event: { name: 'privacy.event', attributes: fields },
        span: { name: 'privacy.span', kind: 'internal', parent: 'root', attributes: fields },
        metrics: [counter],
      }, on: [{ at: { event: 'return' }, capture: { update: { read: 'result', type: 'string' } },
        emit: { span_update: { target: 'observation', attributes: { 'later.password': { field: 'update' } } } },
      }] } },
    { observation: 'static', definition: { target, at: { event: 'enter' }, capture,
      emit: { event: { name: 'privacy.static', attributes: { password: 'dummy-static' } }, metrics: [counter] } } },
    { observation: 'staticMetric', definition: { target, at: { event: 'enter' }, capture,
      emit: { metrics: [staticMetric] } } },
    { observation: 'link', definition: { target, start: { at: { event: 'enter' }, capture },
      end: { events: ['return', 'unwind'] }, emit: { span: { name: 'privacy.link', kind: 'internal', parent: 'root', links: [{
        context: { trace_id: '10101010101010101010101010101010', span_id: '2020202020202020', trace_flags: 1, remote: false },
        attributes: { password: 'dummy-link' },
      }] } } } },
    { observation: 'fallback', definition: { target, at: { event: 'enter' }, capture,
      emit: { event: { name: 'privacy.fallback', attributes: { safe: { field: 'safe' } } } } } },
    { observation: 'counter', definition: { target, at: { event: 'enter' }, capture, emit: { metrics: [counter] } } },
    { observation: 'allMasked', definition: { target, at: { event: 'enter' }, capture, emit: { metrics: [allMaskedCounter] } } },
  ]);
});
afterAll(cleanupHarness);

function run(patterns: unknown, offers: string[][], calls: unknown[] = [input]) {
  const core = new Core(() => null);
  const policy = snapshotRedaction(patterns);
  if (Array.isArray(patterns) && !Object.getOwnPropertyDescriptor(patterns, '0')?.get) {
    if (patterns.length) patterns[0] = 'not-a-match';
  }
  expect(core.configure({ resource: [], redaction: policy })).toBeNull();
  const mod = core.registerModule(module, { sites: [{ symbol: 'record', params: ['input'], kind: 'function' }] });
  const pkg = configPackage(records, offers.map((defs, index) => ({ id: 'id-' + index, definitions: defs.map(name =>
    records.find(record => record.observation === name)!.record.artifact.definition_id) })));
  expect(core.init(Buffer.from(JSON.stringify({ ...pkg, payload: undefined, format: 'struct-config/1', kind: 'full',
    scope: { incarnation: 'test' } })), pkg.payload)).toBeNull();
  for (const call of calls) {
    core.exit(core.enter(core.bind(mod, 1)[0], undefined, [call], now()), 0, 'dummy-update', now());
  }
  core.tick(true);
  const batches = [], bytes = [];
  for (let frame = core.drain(); frame !== null; frame = core.drain()) {
    bytes.push(Buffer.from(frame));
    batches.push(decodeAll(frame, records));
  }
  return { events: batches.flatMap(b => b.events), spans: batches.flatMap(b => b.spans), metrics: batches.flatMap(b => b.metrics),
    selected: core.health().selections, bytes: Buffer.concat(bytes) };
}

it.each([{ patterns: undefined }, { patterns: [] }, { patterns: [' PASSWORD ', '*.Pa?sword'] }])(
  'masks matched event, span, and metric output slots and snapshots the startup list (%j)', ({ patterns }) => {
    const enabled = (patterns?.length ?? 0) > 0;
    const { events, spans, metrics, bytes } = run(patterns, [['main']]);
    const field = (value: string) => enabled ? { state: 'redacted' } : { string: value };
    const expected = { password: field(input.direct), 'profile.password': field(input.nested),
      alias: { string: input.nested }, safe: { string: input.safe } };
    expect(events.map(e => e.fields)).toEqual([expected]);
    expect(spans.flatMap(s => s.contributions.map(c => c.fields))).toEqual([expected, { 'later.password': field('dummy-update') }]);
    expect(metrics).toMatchObject([{ metric: 'privacy.counter', value: { sum: '1' },
      attributes: [field(input.direct), field(input.nested), { string: input.safe }] }]);
    expect(bytes.includes(Buffer.from('dummy-update'))).toBe(!enabled);
    expect(bytes.includes(Buffer.from('dummy-direct'))).toBe(!enabled);
    expect(input).toEqual({ direct: 'dummy-direct', nested: 'dummy-nested', safe: 'dummy-control' });
  }
);

it('merges metric series across distinct masked label values and ignores unreadable masked fields', () => {
  const missingSecret = Object.freeze({ safe: 'dummy-control' });
  const otherSafe = Object.freeze({ direct: 'dummy-direct-three', nested: 'dummy-nested-three', safe: 'other-control' });
  const { metrics, bytes } = run(
    ['PASSWORD', '*.Pa?sword'],
    [['counter'], ['allMasked']],
    [input, secondInput, missingSecret, otherSafe],
  );
  const partial = metrics.filter(m => m.metric === 'privacy.counter');
  expect(partial).toHaveLength(2);
  expect(partial).toEqual(expect.arrayContaining([
    expect.objectContaining({
      value: { sum: '3' },
      attributes: [{ state: 'redacted' }, { state: 'redacted' }, { string: 'dummy-control' }],
    }),
    expect.objectContaining({
      value: { sum: '1' },
      attributes: [{ state: 'redacted' }, { state: 'redacted' }, { string: 'other-control' }],
    }),
  ]));
  const allMasked = metrics.filter(m => m.metric === 'privacy.all_masked');
  expect(allMasked).toMatchObject([{
    value: { sum: '4' },
    attributes: [{ state: 'redacted' }, { state: 'redacted' }],
  }]);
  expect(bytes.includes(Buffer.from('dummy-direct'))).toBe(false);
  expect(bytes.includes(Buffer.from('dummy-nested'))).toBe(false);
});

it('refuses matching static event, static metric, or link attributes, and keeps fallback and masked metrics', () => {
  const { events, spans, metrics, selected, bytes } = run(['PASSWORD'], [['static', 'fallback'], ['staticMetric'], ['link'], ['counter']]);
  expect(events.map(e => e.event)).toEqual(['privacy.fallback']);
  expect(spans).toEqual([]);
  expect(metrics).toMatchObject([{
    metric: 'privacy.counter',
    value: { sum: '1' },
    attributes: [{ state: 'redacted' }, { string: input.nested }, { string: input.safe }],
  }]);
  expect(selected.map(s => s.unbound)).toEqual([null, 'redaction_unenforceable', 'redaction_unenforceable', null]);
  expect(
    bytes.includes(Buffer.from('dummy-static')) ||
    bytes.includes(Buffer.from('dummy-static-metric')) ||
    bytes.includes(Buffer.from('dummy-link')) ||
    bytes.includes(Buffer.from('dummy-direct'))
  ).toBe(false);
});

it.each([['code.*'], ['struct.capture.*']].map(patterns => ({ patterns })))(
  'refuses offers carrying matched capture metadata while keeping separate metrics (%j)', ({ patterns }) => {
    const { events, spans, metrics, selected, bytes } = run(patterns, [['main'], ['counter']]);
    expect(events).toEqual([]);
    expect(spans).toEqual([]);
    expect(metrics).toHaveLength(1);
    expect(selected.map(s => s.unbound)).toEqual(['redaction_unenforceable', null]);
    expect(bytes.includes(Buffer.from('dummy-update'))).toBe(false);
  }
);

it.each([['[p]assword'], ['pass\\word'], ['pássword'], new Array(33).fill('x')].map(patterns => ({ patterns })))(
  'refuses all offers including metrics when the startup pattern list is unsupported (%j)', ({ patterns }) => {
    const { events, spans, metrics, selected, bytes } = run(patterns, [['main'], ['counter']]);
    expect(events).toEqual([]);
    expect(spans).toEqual([]);
    expect(metrics).toEqual([]);
    expect(selected.map(s => s.unbound)).toEqual(['redaction_unenforceable', 'redaction_unenforceable']);
    expect(bytes.includes(Buffer.from('dummy-update'))).toBe(false);
  }
);

it('keeps full-length all-missing attribute slots on the overflow series when >2,000 distinct safe values arrive with a masked label', () => {
  const calls = Array.from({ length: 2005 }, (_, i) => ({
    direct: `overflow-secret-${i}`,
    nested: `overflow-nested-${i}`,
    safe: `safe-${i}`,
  }));
  const { metrics, bytes } = run(['PASSWORD', '*.Pa?sword'], [['counter']], calls);
  const overflow = metrics.filter(m => m.overflow === true);
  expect(overflow).toHaveLength(1);
  expect(overflow[0]).toMatchObject({
    metric: 'privacy.counter',
    value: { sum: '5' },
    attributes: [{ state: 'missing' }, { state: 'missing' }, { state: 'missing' }],
  });
  const regular = metrics.filter(m => !m.overflow);
  expect(regular).toHaveLength(2000);
  expect(regular[0].attributes).toEqual([
    { state: 'redacted' },
    { state: 'redacted' },
    { string: expect.stringMatching(/^safe-/) },
  ]);
  expect(bytes.includes(Buffer.from('overflow-secret-'))).toBe(false);
  expect(bytes.includes(Buffer.from('overflow-nested-'))).toBe(false);
});

it('never calls accessors or Proxy traps on the startup pattern list', () => {
  let reads = 0;
  const pattern = Object.defineProperty(['password'], 0, { get() { reads++; return 'password'; } });
  const proxy = new Proxy(['password'], { get() { reads++; return 'password'; } });
  expect(snapshotRedaction(pattern)).toBeNull();
  expect(snapshotRedaction(proxy)).toBeNull();
  expect(reads).toBe(0);
});
