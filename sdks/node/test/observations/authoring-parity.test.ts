import { readFileSync } from 'node:fs';
import { afterAll, expect, it } from 'vitest';

import { startObservations } from '../../src/observations/runtime/index.js';
import { RUNTIME_SYMBOL } from '../../src/observations/runtime/runtime.js';
import { cleanupHarness, compile, decodeAll, ENVIRONMENT, fakeApi, SERVICE } from './runtime-harness.js';
import { evaluate, guard } from './transform-harness.js';

const file = 'src/authoring.ts';
const target = { module: '@acme/agent/' + file, symbol: 'run' };

function example(file: string, id: string): Record<string, any> {
  const fixture = new URL(`../../../../contracts/sil/examples/valid/${file}.json`, import.meta.url);
  const document = JSON.parse(readFileSync(fixture, 'utf8')) as {
    observations: { id: string; versions: { definition: Record<string, unknown> }[] }[];
  };
  return { ...document.observations.find(item => item.id === id)!.versions[0].definition, target };
}

async function witness(definitions: unknown[], exercise: (run: (...args: unknown[]) => unknown) => void, source = 'export function run(parent) { return parent; }') {
  const records = compile(definitions.map((definition, i) => ({ observation: `witness.${i}`, definition })));
  const api = await fakeApi();
  let live: ReturnType<typeof startObservations> | undefined;
  try {
    api.serve(records, records.map(({ observation, record }) => ({ id: observation, definitions: [record.artifact.definition_id] })));
    live = startObservations({
      apiKey: 'sk-runtime-test', apiUrl: api.url, endpoint: api.url, service: SERVICE, environment: ENVIRONMENT,
      resource: {}, sdkVersion: '0.0.0-dev.1', logger: () => undefined, env: {},
      intervalMs: 60_000, traceContext: () => ({ traceId: '11'.repeat(16), spanId: '22'.repeat(8), traceFlags: 1 }),
    });
    if (!('runtime' in live)) throw new Error(live.notStarted);
    const { runtime } = live;
    await runtime.ready;
    const { run } = evaluate(guard(source, file).code, file) as {
      run(...args: unknown[]): unknown;
    };
    await runtime.pollNow();
    exercise(run);
    await runtime.forceFlush();
    return {
      batches: api.batches.map(batch => decodeAll(batch, records)),
      health: runtime.coreHealth(),
    };
  } finally {
    if (live && 'runtime' in live) live.runtime.stop();
    delete (globalThis as Record<symbol, unknown>)[RUNTIME_SYMBOL];
    await api.close();
  }
}

afterAll(cleanupHarness);

it('captures typed literals and lowers nested choices from the SIL conformance examples', async () => {
  const literal = example('literal-reads', 'query.count.literal_bool');
  const conditional = example('literal-reads', 'query.count.nested_fallback');
  const named = example('literal-reads', 'query.count.conditional_read');
  const { batches } = await witness([literal, conditional, named], run => {
    const blocked = Object.defineProperty({ total: 40, complete: true }, 'count', {
      get() { throw new Error('a getter is not a read'); },
    });
    run({ count: 42, total: 40, complete: true });
    run({ total: 40, complete: false });
    run({ count: null, total: 40 });
    run({ count: 0, total: 40 });
    run(blocked);
  });
  const events = batches.flatMap(batch => batch.events);
  expect(events.filter(event => event.observation === 'witness.0').map(event => event.fields['query.sampled']))
    .toEqual(Array.from({ length: 5 }, () => ({ bool: true })));
  expect(events.filter(event => event.observation === 'witness.1').map(event => event.fields['query.total']))
    .toEqual([{ int: '42' }, { int: '40' }, { state: 'null' }, { int: '0' }, { state: 'blocked_read' }]);
  expect(events.filter(event => event.observation === 'witness.2').map(event => event.fields['query.total']))
    .toEqual([{ int: '40' }, { int: '0' }, { state: 'missing' }, { state: 'missing' }, { int: '40' }]);
});

it('distinguishes present null, absent paths, and blocked paths without reading getters', async () => {
  const definition = (name: string, when: unknown) => ({
    target, at: { event: 'return' }, when, emit: { event: { name, attributes: {} } },
  });
  const operand = { path: "result['count']" };
  let getters = 0, traps = 0;
  const opaque = new Proxy({}, {
    get() { traps++; throw new Error('not a safe read'); },
    getPrototypeOf() { traps++; throw new Error('not a safe read'); },
    getOwnPropertyDescriptor() { traps++; throw new Error('not a safe read'); },
  });
  const { batches, health } = await witness([
    definition('is.present', { present: operand }),
    definition('is.null', { is_null: operand }),
    definition('is.non.null', { not: { is_null: operand } }),
    definition('is.absent', { not: { present: operand } }),
  ], run => {
    run({ count: null });
    run({ count: 0 });
    run({});
    run({ get count() { getters++; return null; } });
    run({ count: opaque });
  });
  expect(getters).toBe(0);
  expect(traps).toBe(0);
  expect(health?.faults).toBe(0);
  expect(health?.selections.map(selection => selection.outcome)).toEqual(['selected', 'selected', 'selected', 'selected']);
  expect(batches.flatMap(batch => batch.events.map(event => event.event)))
    .toEqual(['is.present', 'is.null', 'is.present', 'is.non.null', 'is.absent']);
});

it('resolves forward capture references and stops on the first unavailable predicate', async () => {
  const fixture = example('literal-reads', 'query.count.conditional_read');
  const branch = (test: unknown) => ({
    read: { if: test, then: { literal: 1 }, else: { literal: 0 } }, type: 'int',
  });
  const blocked = { present: { path: 'result.opaque' } };
  const flag = { eq: [{ field: 'z_flag' }, true] };
  fixture.capture = {
    a_and: branch({ and: [flag, blocked] }),
    a_or: branch({ or: [blocked, flag] }),
    z_flag: { read: 'result.flag', type: 'bool' },
  };
  fixture.emit.event.attributes = { 'test.and': { field: 'a_and' }, 'test.or': { field: 'a_or' } };
  const { batches } = await witness([fixture], run => {
    run({ flag: false, get opaque() { throw new Error('not a safe read'); } });
    run({ flag: true, get opaque() { throw new Error('not a safe read'); } });
  });
  expect(batches.flatMap(batch => batch.events.map(event => event.fields))).toEqual([
    { 'test.and': { int: '0' }, 'test.or': { state: 'blocked_read' } },
    { 'test.and': { state: 'blocked_read' }, 'test.or': { state: 'blocked_read' } },
  ]);
});

it('uses an authored parent instead of the host and refuses an invalid parent without losing sibling output', async () => {
  const fixture = example('explicit-parent', 'job.trace');
  fixture.start.capture.state = { read: "args['parent']['state']", type: 'string' };
  fixture.emit.span.parent.context.tracestate = { field: 'state' };
  fixture.emit.event = { name: 'still.started', attributes: {} };
  const traceId = '33'.repeat(16), spanId = '44'.repeat(8);
  const lastKept = 'a=' + 'a'.repeat(253) + ',b=' + 'b'.repeat(254);
  const { batches, health } = await witness([fixture], run => {
    run({ trace_id: traceId, span_id: spanId, trace_flags: 0, state: 'example=demo' });
    run({ trace_id: traceId, span_id: spanId, trace_flags: 0x81, state: lastKept });
    run({ trace_id: traceId, span_id: spanId, trace_flags: 1n, state: lastKept + 'b' });
    run({ trace_id: traceId, span_id: '00'.repeat(8), trace_flags: 1, state: 'example=demo' });
    run({ trace_id: traceId, span_id: spanId, trace_flags: 1, state: 'not-valid' });
    run({ trace_id: traceId, span_id: spanId, trace_flags: 256, state: '' });
    run({ trace_id: traceId, span_id: spanId, trace_flags: 1 });
  });
  expect(batches.flatMap(batch => batch.spans)).toMatchObject(['example=demo', lastKept, ''].map(trace_state => ({
    trace_id: traceId, parent_span_id: spanId, flags: 0x301, trace_state, links: [],
  })));
  const events = batches.flatMap(batch => batch.events);
  expect(events.map(event => event.event)).toEqual(Array.from({ length: 7 }, () => 'still.started'));
  expect(events.map(event => event.enclosing_span_id !== null)).toEqual([true, true, true, false, false, false, false]);
  expect(health).toMatchObject({ refused: { invalid_parent: 4 }, faults: 0, open_frames: 0, open_spans: 0 });
});

it('reads list positions from the SIL conformance example, and keeps a quoted position a key', async () => {
  const definition = example('integer_index', 'query.first');
  const { batches } = await witness([definition], run => {
    run({ 0: 'zero' }, [{ id: 7 }]);
    run(new Map([['0', 'mapped']]), []);
    run({}, new Uint8Array([1]));
    run({}, Array.from({ length: 1, 0: { id: 9 } }));
  }, 'export function run(labels, rows) { return rows; }');
  const events = batches.flatMap(batch => batch.events);
  expect(events.map(event => [event.fields['query.first'], event.fields['query.label']])).toEqual([
    [{ int: '7' }, { string: 'zero' }],
    [{ state: 'missing' }, { string: 'mapped' }],
    [{ state: 'type_mismatch' }, { state: 'missing' }],
    [{ int: '9' }, { state: 'missing' }],
  ]);
});
