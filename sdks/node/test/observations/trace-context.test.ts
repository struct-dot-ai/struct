import { context, trace, type SpanContext } from '@opentelemetry/api';
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks';
import { afterAll, beforeAll, expect, it, vi } from 'vitest';

import { StructSDK, type InitOptions } from '../../src/index.js';
import { RUNTIME_SYMBOL, type ObservationsRuntime } from '../../src/observations/runtime/runtime.js';
import { cleanupHarness, compile, decodeAll, ENVIRONMENT, fakeApi, SERVICE } from './runtime-harness.js';
import { evaluate, guard } from './transform-harness.js';

type Read = NonNullable<InitOptions['readObservationTraceContext']>;
type App = {
  point: (value: unknown) => unknown;
  paired: (value: unknown) => unknown;
  authored: (value: unknown) => unknown;
  outer: (value: number, resume: Promise<void>, checkHost: () => void) => Promise<number>;
};
const file = 'src/trace-context.ts';
const module = '@acme/agent/' + file;
const apiEvent = { at: { event: 'return' }, capture: {}, emit: { event: { name: 'witness.paired', severity: 'info', attributes: {} } } };
const host = { traceId: '00AbCdEf'.repeat(4), spanId: '0'.repeat(15) + 'F', traceFlags: 0 };
const otel: SpanContext = { traceId: '12'.repeat(16), spanId: '34'.repeat(8), traceFlags: 1, isRemote: true };
const explicit = { traceId: 'c3'.repeat(16), spanId: 'd4'.repeat(8), traceFlags: 0 };
const business = new Error('business');
let records: ReturnType<typeof compile>;

beforeAll(() => {
  const pair = (symbol: string, parent: unknown) => ({
    observation: symbol,
    definition: {
      target: { module, symbol },
      start: { at: { event: 'enter' }, capture: {} },
      end: { events: ['return', 'unwind'] },
      emit: { span: { name: symbol, kind: 'internal', parent } },
      on: [apiEvent],
    },
  });
  records = compile([
    {
      observation: 'point',
      definition: { ...apiEvent, target: { module, symbol: 'point' }, emit: { event: { ...apiEvent.emit.event, name: 'witness.point' } } },
    },
    {
      observation: 'unwind',
      definition: {
        ...apiEvent, target: { module, symbol: 'point' }, at: { event: 'unwind' },
        emit: { event: { ...apiEvent.emit.event, name: 'witness.unwind' } },
      },
    },
    pair('paired', 'current'),
    pair('authored', { context: { trace_id: explicit.traceId, span_id: explicit.spanId, trace_flags: explicit.traceFlags, remote: true } }),
    pair('outer', 'current'),
    pair('inner', 'current'),
  ]);
}, 30_000);
afterAll(cleanupHarness);

async function capture(
  readOption: Pick<InitOptions, 'readObservationTraceContext'>,
  call: (app: App) => void | Promise<void>,
) {
  const sdk = new StructSDK();
  const api = await fakeApi();
  const manager = new AsyncLocalStorageContextManager().enable();
  expect(context.setGlobalContextManager(manager)).toBe(true);
  try {
    const app = evaluate(guard(`
      export function point(value) { if (value instanceof Error) throw value; return value; }
      export function paired(value) { return value; }
      export function authored(value) { return value; }
      export async function outer(value, resume, checkHost) {
        await resume;
        const result = await inner(value, checkHost);
        checkHost();
        return result;
      }
      async function inner(value, checkHost) {
        await Promise.resolve();
        checkHost();
        return value;
      }
    `, file).code, file) as App;
    api.serve(records, records.map(({ observation, record }) => ({ id: observation, definitions: [record.artifact.definition_id] })));
    sdk.init({
      ingestKey: 'sk-runtime-test', endpoint: api.url, apiUrl: api.url, serviceName: SERVICE, environment: ENVIRONMENT,
      get readObservationTraceContext() { return readOption.readObservationTraceContext; },
    });
    const runtime = (globalThis as Record<symbol, { owner?: ObservationsRuntime }>)[RUNTIME_SYMBOL]?.owner;
    if (runtime === undefined) throw new Error('Observations did not start');
    await runtime.ready;
    await runtime.pollNow();
    expect(runtime.capturingNow).toBe(true);
    const ambient = trace.setSpanContext(context.active(), otel);
    const provider = trace.getTracerProvider();
    await context.with(ambient, async () => {
      await call(app);
      expect(context.active()).toBe(ambient);
      expect(trace.getTracerProvider()).toBe(provider);
      expect(trace.getSpanContext(context.active())).toBe(otel);
    });
    await sdk.flush(1000);
    expect(runtime.coreHealth()?.faults).toBe(0);
    return api.batches.map(batch => decodeAll(batch, records));
  } finally {
    await sdk.shutdown(1000);
    context.disable();
    manager.disable();
    await api.close();
  }
}

it.each([0, 1])('uses the configured local context with flags %i without touching active OpenTelemetry', async (flags) => {
  const snapshot = Object.freeze({ ...host, traceFlags: flags, isRemote: true });
  const read = vi.fn(() => snapshot);
  const decoded = await capture({ readObservationTraceContext: read }, ({ point, paired }) => {
    expect(read).not.toHaveBeenCalled();
    expect(point(7)).toBe(7);
    expect(paired(8)).toBe(8);
  });
  expect(read).toHaveBeenCalledTimes(3);
  const events = decoded.flatMap(batch => batch.events);
  const [span] = decoded.flatMap(batch => batch.spans);
  expect(events).toHaveLength(2);
  const lineage = { trace_id: host.traceId.toLowerCase(), span_id: host.spanId.toLowerCase(), flags };
  expect(span).toMatchObject({ trace_id: lineage.trace_id, parent_span_id: lineage.span_id, flags: 257 });
  expect(events[0]).toMatchObject({ observation: 'point', ...lineage, enclosing_span_id: null });
  expect(events[1]).toMatchObject({ observation: 'paired', ...lineage, enclosing_span_id: span!.span_id });
});

it('treats a missing, bad or throwing configured reader as no host context and preserves explicit SIL parents', async () => {
  const onAccess = vi.fn(() => { throw new Error('snapshot accessor or trap'); });
  const bad = [
    undefined,
    null,
    { ...host, traceId: '0'.repeat(32) },
    { ...host, spanId: '0'.repeat(16) },
    { ...host, traceId: host.traceId.slice(1) },
    { ...host, spanId: host.spanId + '1' },
    { ...host, traceId: host.traceId.slice(0, -1) + '\\n' },
    { ...host, spanId: 'f'.repeat(15) + 'z' },
    { ...host, spanId: 'f'.repeat(15) + 'Ａ' },
    { ...host, traceFlags: -1 },
    { ...host, traceFlags: 256 },
    { ...host, traceFlags: 0.5 },
    { ...host, traceFlags: Number.NaN },
    Object.create(host),
    Object.defineProperty({ ...host }, 'traceId', { get: onAccess }),
    new Proxy(host, { get: onAccess, getOwnPropertyDescriptor: onAccess, getPrototypeOf: onAccess }),
    Promise.resolve(host),
  ];
  let snapshot: unknown;
  let fail = false;
  let reads = 0;
  const read = () => {
    reads++;
    if (fail) throw new Error('read failed');
    return snapshot as ReturnType<Read>;
  };
  const decoded = await capture({ readObservationTraceContext: read }, ({ point, paired, authored }) => {
    for (snapshot of bad) {
      expect(point(7)).toBe(7);
      expect(paired(8)).toBe(8);
    }
    fail = true;
    expect(point(9)).toBe(9);
    expect(paired(10)).toBe(10);
    expect(authored(11)).toBe(11);
    const readsBeforeUnwind = reads;
    try {
      point(business);
      throw new Error('expected a business exception');
    } catch (err) {
      expect(err).toBe(business);
    }
    expect(reads).toBe(readsBeforeUnwind + 1);
  });
  expect(onAccess).not.toHaveBeenCalled();
  const events = decoded.flatMap(batch => batch.events);
  const spans = decoded.flatMap(batch => batch.spans);
  const byId = new Map(spans.map(span => [span.span_id, span]));
  expect(events).toHaveLength(2 * (bad.length + 1) + 2);
  expect(spans).toHaveLength(bad.length + 2);
  for (const event of events) {
    if (event.observation === 'point' || event.observation === 'unwind') {
      expect(event).toMatchObject({ trace_id: null, span_id: null, flags: null, enclosing_span_id: null });
      continue;
    }
    const span = byId.get(event.enclosing_span_id!);
    expect(span).toMatchObject(event.observation === 'authored'
      ? { trace_id: explicit.traceId, parent_span_id: explicit.spanId, flags: 769 }
      : { parent_span_id: null, flags: 257 });
    expect(event).toMatchObject({ trace_id: span!.trace_id, span_id: span!.span_id, flags: 1 });
    expect(event.trace_id).not.toBe(otel.traceId);
  }
});

it('retains the OpenTelemetry default and its remote parent flags when no reader is configured', async () => {
  const decoded = await capture({}, ({ point, paired }) => {
    expect(point(7)).toBe(7);
    expect(paired(8)).toBe(8);
  });
  expect(decoded.flatMap(batch => batch.events)).toMatchObject([
    { observation: 'point', trace_id: otel.traceId, span_id: otel.spanId, flags: 1 },
    { observation: 'paired', trace_id: otel.traceId, span_id: otel.spanId, flags: 1 },
  ]);
  expect(decoded.flatMap(batch => batch.spans)).toMatchObject([
    { trace_id: otel.traceId, parent_span_id: otel.spanId, flags: 769 },
  ]);
});

it('keeps nested async Observations as siblings under their own request span', async () => {
  const reqB = { traceId: '56'.repeat(16), spanId: '78'.repeat(8), traceFlags: 1 };
  const { promise, resolve } = Promise.withResolvers<void>();
  const decoded = await capture({}, async ({ outer }) => {
    const before = context.active();
    const a = outer(1, promise, () => expect(context.active()).toBe(before));
    const bContext = trace.setSpanContext(before, reqB);
    const b = context.with(bContext, () =>
      outer(2, Promise.resolve(), () => expect(context.active()).toBe(bContext))
    );
    try {
      expect(await b).toBe(2);
    } finally {
      resolve();
    }
    expect(await a).toBe(1);
  });
  const spans = decoded.flatMap(batch => batch.spans);
  const events = decoded.flatMap(batch => batch.events);
  expect(spans).toHaveLength(4);
  expect(events).toHaveLength(4);
  for (const parent of [otel, reqB]) {
    const siblings = spans.filter(span => span.trace_id === parent.traceId);
    const paired = events.filter(event => event.trace_id === parent.traceId);
    expect(paired.map(event => event.observation).sort()).toEqual(['inner', 'outer']);
    expect(paired.map(event => event.enclosing_span_id).sort()).toEqual(siblings.map(span => span.span_id).sort());
    expect(siblings.map(span => span.parent_span_id)).toEqual([parent.spanId, parent.spanId]);
    expect(paired.map(event => event.span_id)).toEqual([parent.spanId, parent.spanId]);
  }
});

it('keeps an invalid reader option authoritative without invoking an async function or a Proxy', async () => {
  const called = vi.fn();
  const asyncReader = (async () => {
    called();
    throw new Error('must not run');
  }) as unknown as Read;
  const proxyReader = new Proxy(() => host, { apply: called });
  for (const options of [
    { readObservationTraceContext: asyncReader },
    { readObservationTraceContext: proxyReader },
    { readObservationTraceContext: null as unknown as Read },
    { get readObservationTraceContext(): Read { throw new Error('configuration getter'); } },
  ]) {
    const decoded = await capture(options, ({ point }) => expect(point(1)).toBe(1));
    expect(decoded.flatMap(batch => batch.events)).toMatchObject([
      { observation: 'point', trace_id: null, span_id: null, flags: null },
    ]);
  }
  expect(called).not.toHaveBeenCalled();
});
