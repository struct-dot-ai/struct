/**
 * The Observations runtime end to end: a module transformed by the guard
 * transform, the JS capture core, configuration from a local fake of Struct's API made
 * with the real SIL compiler, and batches delivered to a local fake ingest and read back with the
 * codec.
 */
import { spawn } from 'node:child_process';

import { context, trace, TraceFlags } from '@opentelemetry/api';
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks';
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from 'vitest';

import { startObservations } from '../../src/observations/runtime/index.js';
import { nodeHttp } from '../../src/observations/runtime/http.js';
import { RUNTIME_SYMBOL, type ObservationsRuntime } from '../../src/observations/runtime/runtime.js';
import { Core, type Bound } from '../../src/observations/runtime/core/core.js';
import { Health, processStreamId } from '../../src/observations/runtime/health.js';
import { registerUnguardedModule } from '../../src/observations/transform/webpack-loader.js';
import { clearUnchangedFiles, recordUnchangedFile } from '../../src/observations/transform/unchanged-files.js';
import {
  evaluate,
  evaluateScript,
  guard,
  SUPERCLASS_COLLISION,
  WORKER_COLLISION,
} from './transform-harness.js';
import {
  cleanupHarness,
  compile,
  decode,
  decodeAll,
  ENVIRONMENT,
  fakeApi,
  healthLogger,
  manualClocks,
  SERVICE,
  type DecodedEvent,
  type DefinitionRecord,
  type EmittedHealth,
  type FakeApi,
} from './runtime-harness.js';

const MODULE = '@acme/agent/src/planner.ts';

const PLANNER = `
export class Planner {
  name: string;
  constructor(name: string) {
    this.name = name;
  }
  run(limit: number, options: any) {
    if (limit < 0) throw new TypeError("bad plan");
    return { total: limit * 2 };
  }
}

export async function fetchPlan(mode: string, n: number): Promise<unknown> {
  if (mode === "plain") return n;
  if (mode === "promise") return Promise.resolve(n);
  if (mode === "reject") return Promise.reject((globalThis as any).__rejection);
  if (mode === "object") return Promise.resolve({ n });
  if (mode === "thenable") return { then(resolve: (v: number) => void) { (globalThis as any).__thenCalls++; resolve(n); } };
  if (mode === "subclass") { class Sub extends Promise<number> {} return Sub.resolve(n); }
  if (mode === "deferred") return (globalThis as any).__deferred;
  if (mode === "never") return new Promise(() => {});
  if (mode === "awaited") return await (globalThis as any).__gates[n];
  await null;
  throw new RangeError("late");
}

export function* numbers() { yield 1; }

export const twin = { go() { return 1 }, go() { return 2 } };
`;

function event(name: string, fields: Record<string, string>, severity = 'info'): Record<string, unknown> {
  const attributes: Record<string, unknown> = {};
  for (const [attribute, field] of Object.entries(fields)) attributes[attribute] = { field };
  return { event: { name, severity, attributes } };
}

const LATE = `
export function late(n: number) {
  return { total: n * 3 };
}
`;

const DEFINITIONS = [
  {
    observation: 'obs_worker_run',
    definition: {
      target: { module: '@acme/agent/lib/worker.js', symbol: 'Worker.prototype.run' },
      at: { event: 'enter' },
      capture: {},
      emit: event('worker.run', {}),
    },
  },
  {
    observation: 'obs_worker_exported_run',
    definition: {
      target: { module: '@acme/agent/lib/worker.js', symbol: 'default.prototype.run' },
      at: { event: 'enter' },
      capture: {},
      emit: event('worker.exported.run', {}),
    },
  },
  {
    observation: 'link_fence',
    definition: {
      target: { module: MODULE, symbol: 'fetchPlan' },
      start: { at: { event: 'enter' } },
      end: { events: ['return', 'unwind'] },
      emit: { span: { name: 'held', kind: 'internal', parent: 'root' } },
      on: [{ at: { event: 'return' }, capture: { flags: { read: 'result', type: 'int' } },
        emit: { span_update: { target: 'observation', links: [{ context: {
          trace_id: '10101010101010101010101010101010', span_id: '2020202020202020', trace_flags: { field: 'flags' }, remote: false,
        } }] } },
      }],
    },
  },
  {
    observation: 'obs_late_return',
    definition: {
      target: { module: '@acme/agent/src/late.ts', symbol: 'late' },
      at: { event: 'return' },
      capture: { total: { read: "result['total']", type: 'int' } },
      emit: event('late.result', { 'late.total': 'total' }),
    },
  },
  {
    observation: 'obs_late_count',
    definition: {
      target: { module: '@acme/agent/src/late.ts', symbol: 'late' },
      at: { event: 'return' },
      capture: {},
      emit: { metrics: [{ type: 'counter', name: 'late.calls', unit: '{call}', value: 1, attributes: {} }] },
    },
  },
  {
    observation: 'obs_late_mix',
    definition: {
      target: { module: '@acme/agent/src/late.ts', symbol: 'late' },
      at: { event: 'return' },
      when: { present: { path: 'result.amount' } },
      capture: { amount: { read: "result['amount']", type: 'int' }, category: { read: "result['category']", type: 'string' } },
      emit: {
        ...event('late.mix', { 'late.amount': 'amount', 'late.category': 'category' }),
        metrics: [
          { type: 'counter', name: 'late.amount', unit: '1', value: { field: 'amount' }, attributes: { category: { field: 'category' } } },
          { type: 'histogram', name: 'late.size', unit: '1', value: { field: 'amount' }, attributes: {} },
          { type: 'up_down_counter', name: 'late.open', unit: '1', value: 1, attributes: {},
            when: { not: { is_null: { path: 'result.category' } } } },
        ],
      },
    },
  },
  {
    observation: 'obs_late_const',
    definition: {
      target: { module: '@acme/agent/src/late.ts', symbol: 'late' },
      at: { event: 'return' },
      capture: {},
      emit: { metrics: [
        { type: 'histogram', name: 'late.const.size', unit: '1', value: 2, attributes: {} },
        { type: 'gauge', name: 'late.const.last', unit: '1', value: 3, attributes: {} },
        { type: 'up_down_counter', name: 'late.const.open', unit: '1', value: -1, attributes: {} },
      ] },
    },
  },
  {
    observation: 'obs_run_enter',
    definition: {
      target: { module: MODULE, symbol: 'Planner.prototype.run' },
      at: { event: 'enter' },
      capture: {
        limit: { read: "args['limit']", type: 'int' },
        mode: { read: "args['options']['mode']", type: 'string' },
        tag: { read: "args['options']['tags']['primary']", type: 'string' },
        owner: { read: "args['this'].name", type: 'string' },
        secret: { read: "args['options']['secret']", type: 'string' },
        proxied: { read: "args['options']['proxied']['x']", type: 'string' },
        coerced: { read: "args['options']['coerced']", type: 'string' },
      },
      emit: event('planner.run.started', {
        'planner.limit': 'limit',
        'planner.mode': 'mode',
        'planner.tag': 'tag',
        'planner.owner': 'owner',
        'planner.secret': 'secret',
        'planner.proxied': 'proxied',
        'planner.coerced': 'coerced',
      }),
    },
  },
  {
    observation: 'obs_run_span',
    definition: {
      target: { module: MODULE, symbol: 'Planner.prototype.run' },
      start: { at: { event: 'enter' }, capture: { limit: { read: "args['limit']", type: 'int' } } },
      end: { events: ['return', 'unwind'] },
      emit: { span: { name: 'planner.run', kind: 'internal', parent: 'current', attributes: { 'planner.limit': { field: 'limit' } } } },
      on: [
        {
          at: { event: 'return' },
          capture: { took: { read: 'duration_s', type: 'float' } },
          emit: {
            metrics: [
              { type: 'counter', name: 'planner.run.calls', unit: '{call}', value: 1, attributes: {} },
              { type: 'histogram', name: 'planner.run.duration', unit: 's', value: { field: 'took' }, attributes: {} },
            ],
          },
        },
      ],
    },
  },
  {
    observation: 'obs_awaited_pair',
    definition: {
      target: { module: MODULE, symbol: 'fetchPlan' },
      start: { at: { event: 'enter' }, capture: { n: { read: "args['n']", type: 'int' } } },
      end: { events: ['return', 'unwind'] },
      emit: {
        span: { name: 'fetch', kind: 'internal', parent: 'current', attributes: {} },
        ...event('fetch.started', { n: 'n' }),
      },
      on: [{ at: { event: 'return' }, capture: { v: { read: 'result', type: 'int' } }, emit: event('fetch.returned', { v: 'v' }) }],
    },
  },
  {
    observation: 'obs_run_updates',
    definition: {
      target: { module: MODULE, symbol: 'Planner.prototype.run' },
      start: { at: { event: 'enter' }, capture: { limit: { read: "args['limit']", type: 'int' } } },
      end: { events: ['return', 'unwind'] },
      emit: {
        span: { name: 'planner.run', kind: 'internal', parent: 'current', attributes: { 'planner.limit': { field: 'limit' } } },
        ...event('planner.run.started', { 'planner.limit': 'limit' }),
      },
      on: [
        {
          at: { event: 'return' },
          capture: { total: { read: "result['total']", type: 'int' }, mode: { read: "args['options']['mode']", type: 'string' } },
          emit: {
            span_update: { target: 'observation', name: { field: 'mode' }, attributes: { 'planner.total': { field: 'total' }, 'planner.asked': { field: 'limit' }, 'planner.done': true } },
          },
        },
        {
          at: { event: 'unwind' },
          capture: { message: { read: 'exception.message', type: 'string' } },
          emit: {
            span_update: { target: 'observation', name: 'planner.failed', status: { code: 'error', description: { field: 'message' } } },
          },
        },
      ],
    },
  },
  {
    observation: 'obs_run_current',
    definition: {
      target: { module: MODULE, symbol: 'Planner.prototype.run' },
      at: { event: 'return' },
      capture: { total: { read: "result['total']", type: 'int' } },
      emit: {
        ...event('planner.run.priced', { 'planner.total': 'total' }),
        span_update: { target: 'current', attributes: { 'planner.total': { field: 'total' } } },
      },
    },
  },
  {
    observation: 'obs_run_timed',
    definition: {
      target: { module: MODULE, symbol: 'Planner.prototype.run' },
      start: { at: { event: 'enter' }, capture: {} },
      end: { events: ['return', 'unwind'] },
      on: [
        {
          at: { event: 'return' },
          capture: { took: { read: 'duration_s', type: 'float' }, took_ns: { read: 'duration_ns', type: 'int' } },
          emit: {
            metrics: [
              { type: 'counter', name: 'planner.timed.calls', unit: '{call}', value: 1, attributes: {} },
              { type: 'histogram', name: 'planner.timed.duration', unit: 's', value: { field: 'took' }, attributes: {} },
              { type: 'counter', name: 'planner.timed.ns', unit: 'ns', value: { field: 'took_ns' }, attributes: {} },
            ],
          },
        },
        {
          at: { event: 'unwind' },
          capture: {},
          emit: { metrics: [{ type: 'counter', name: 'planner.timed.failed', unit: '{call}', value: 1, attributes: {} }] },
        },
      ],
    },
  },
  {
    observation: 'obs_two_sums',
    definition: {
      target: { module: MODULE, symbol: 'Planner.prototype.run' },
      start: { at: { event: 'enter' }, capture: {} },
      end: { events: ['return', 'unwind'] },
      on: [{
        at: { event: 'return' },
        capture: { elapsed: { read: 'duration_s', type: 'float' } },
        emit: { metrics: [
          { type: 'counter', name: 'timed.seconds', unit: 's', value: { field: 'elapsed' }, attributes: {} },
          { type: 'counter', name: 'timed.units', unit: '1', value: 3_000_000_000_000_001, attributes: {} },
        ] },
      }],
    },
  },
  {
    observation: 'obs_run_metrics',
    definition: {
      target: { module: MODULE, symbol: 'Planner.prototype.run' },
      at: { event: 'return' },
      capture: {
        limit: { read: "args['limit']", type: 'int' },
        mode: { read: "args['options']['mode']", type: 'string' },
        big: { read: "args['options']['big']", type: 'int' },
      },
      emit: {
        metrics: [
          { type: 'counter', name: 'planner.run.limit', unit: '1', value: { field: 'limit' }, attributes: { 'planner.mode': { field: 'mode' } } },
          { type: 'up_down_counter', name: 'planner.run.open', unit: '1', value: { field: 'limit' }, attributes: {} },
          { type: 'gauge', name: 'planner.run.last', unit: '1', value: { field: 'limit' }, attributes: {} },
          { type: 'counter', name: 'planner.run.big', unit: '1', value: { field: 'big' }, attributes: {} },
        ],
      },
    },
  },
  {
    observation: 'obs_run_return',
    definition: {
      target: { module: MODULE, symbol: 'Planner.prototype.run' },
      at: { event: 'return' },
      capture: { total: { read: "result['total']", type: 'int' }, limit: { read: "args['limit']", type: 'int' } },
      emit: event('planner.run.result', { 'planner.total': 'total', 'planner.limit': 'limit' }),
    },
  },
  {
    observation: 'obs_run_unwind',
    definition: {
      target: { module: MODULE, symbol: 'Planner.prototype.run' },
      at: { event: 'unwind' },
      capture: {
        type: { read: 'exception.type', type: 'string' },
        message: { read: 'exception.message', type: 'string' },
        stack: { read: 'exception.stacktrace', type: 'string' },
        cancelled: { read: 'exception.is_cancellation', type: 'bool' },
      },
      emit: event(
        'planner.run.failed',
        { 'error.type': 'type', 'error.message': 'message', 'error.stack': 'stack', 'error.cancelled': 'cancelled' },
        'error'
      ),
    },
  },
  {
    observation: 'obs_fetch_return',
    definition: {
      target: { module: MODULE, symbol: 'fetchPlan' },
      at: { event: 'return' },
      capture: { value: { read: 'result', type: 'int' }, mode: { read: "args['mode']", type: 'string' } },
      emit: event('plan.fetch.result', { 'plan.value': 'value', 'plan.mode': 'mode' }),
    },
  },
  {
    observation: 'obs_fetch_unwind',
    definition: {
      target: { module: MODULE, symbol: 'fetchPlan' },
      at: { event: 'unwind' },
      capture: { type: { read: 'exception.type', type: 'string' }, message: { read: 'exception.message', type: 'string' } },
      emit: event('plan.fetch.failed', { 'error.type': 'type', 'error.message': 'message' }, 'error'),
    },
  },
  {
    observation: 'obs_fetch_pair',
    definition: {
      target: { module: MODULE, symbol: 'fetchPlan' },
      start: {
        at: { event: 'enter' },
        capture: { n: { read: "args['n']", type: 'int' } },
      },
      end: { events: ['return', 'unwind'] },
      on: [
        {
          at: { event: 'return' },
          capture: { value: { read: 'result', type: 'int' }, kept: { read: "start['n']", type: 'int' } },
          emit: event('plan.pair.finished', { 'plan.value': 'value', 'plan.n': 'kept' }),
        },
      ],
    },
  },
  {
    observation: 'obs_pending',
    definition: {
      target: { module: '@acme/agent/src/not-loaded.ts', symbol: 'run' },
      at: { event: 'enter' },
      capture: { x: { read: "args['x']", type: 'int' } },
      emit: event('pending.enter', { 'pending.x': 'x' }),
    },
  },
  {
    observation: 'obs_generator',
    definition: {
      target: { module: MODULE, symbol: 'numbers' },
      at: { event: 'enter' },
      capture: { x: { read: "args['x']", type: 'int' } },
      emit: event('numbers.enter', { 'numbers.x': 'x' }),
    },
  },
  {
    observation: 'obs_ambiguous',
    definition: {
      target: { module: MODULE, symbol: 'twin.go' },
      at: { event: 'enter' },
      capture: { x: { read: "args['x']", type: 'int' } },
      emit: event('twin.enter', { 'twin.x': 'x' }),
    },
  },  {
    observation: 'obs_second_return',
    definition: {
      target: { module: '@acme/agent/src/second.ts', symbol: 'second' },
      at: { event: 'return' },
      capture: { value: { read: 'result', type: 'int' } },
      emit: event('second.result', { 'second.value': 'value' }),
    },
  },
  {
    observation: 'obs_gen_return',
    definition: {
      target: { module: '@acme/agent/src/gen.ts', symbol: 'gen' },
      at: { event: 'return' },
      capture: { n: { read: "args['n']", type: 'int' } },
      emit: event('gen.result', { 'gen.n': 'n' }),
    },
  },
];

const SECOND = `export function second(n: number): number {
  return n + 1;
}
`;

const GENERATOR_ONLY = `export function* gen(n: number) {
  yield n;
}
`;

let records: DefinitionRecord[];
let api: FakeApi;
let runtime: ObservationsRuntime | undefined;
const contextManager = new AsyncLocalStorageContextManager();

function definitionId(observation: string): string {
  const found = records.find((record) => record.observation === observation);
  if (!found) throw new Error(`no record for ${observation}`);
  return found.record.artifact.definition_id;
}

function serve(observations: string[], enabled: (id: string) => boolean = () => true): void {
  api.serve(
    records,
    observations.map((id) => ({ id, definitions: [definitionId(id)], enabled: enabled(id) }))
  );
}

function loadPlanner(): Record<string, any> {
  return evaluate(guard(PLANNER, 'src/planner.ts').code, 'src/planner.ts');
}

async function start(extra: Partial<Parameters<typeof startObservations>[0]> = {}): Promise<{
  runtime: ObservationsRuntime;
  health: ReturnType<typeof healthLogger>;
}> {
  const health = healthLogger();
  const started = startObservations({
    apiKey: 'sk-runtime-test',
    apiUrl: api.url,
    endpoint: api.url,
    service: SERVICE,
    environment: ENVIRONMENT,
    resource: { 'service.name': SERVICE },
    sdkVersion: '0.0.0-dev.1',
    logger: () => health.logger,
    env: {},
    random: () => 0.5,
    intervalMs: 60_000,
    ...extra,
  });
  if (!('runtime' in started)) throw new Error(`not started: ${started.notStarted}`);
  runtime = started.runtime;
  await runtime.ready;
  return { runtime: started.runtime, health };
}

/** Makes the next runtimes' core refuse its configuration, as a core that can't start. */
function failConfigure(): { restore(): void } {
  const configure = Core.prototype.configure;
  Core.prototype.configure = () => 'invalid_options';
  return { restore: () => void (Core.prototype.configure = configure) };
}

async function delivered(): Promise<DecodedEvent[]> {
  await runtime!.forceFlush();
  const events = api.batches.flatMap((batch) => decode(batch, records));
  api.batches.length = 0;
  return events;
}

beforeAll(async () => {
  records = compile(DEFINITIONS);
  api = await fakeApi();
  context.setGlobalContextManager(contextManager.enable());
}, 300_000);

afterAll(async () => {
  context.disable();
  try {
    await api.close();
  } finally {
    cleanupHarness();
  }
});

afterEach(() => {
  Health.resetSharedForTests();
  runtime?.stop();
  runtime = undefined;
  delete (globalThis as Record<symbol, unknown>)[RUNTIME_SYMBOL];
  api.requests.length = 0;
  api.batches.length = 0;
  api.failWith(null);
  api.fault(null);
  api.stripEtag(false);
  clearUnchangedFiles();
});

describe('Observations runtime', () => {
  // This fixture fills 1,000 registration slots before exercising refusal and recovery.
  it('names refused metric registration without unbinding eligible outputs and recovers only after the missing slots register', async () => {
    const group = (id: string, names: string[], marker?: string) => ({
      observation: id,
      definition: {
        target: { module: MODULE, symbol: 'Planner.prototype.run' },
        at: { event: 'return' },
        emit: {
          metrics: names.map((name) => ({ type: 'counter', name, unit: '1', value: 1, attributes: {} })),
          ...(marker === undefined ? {} : event(marker, {})),
        },
      },
    });
    const names = (offset: number, count = 8) => Array.from({ length: count }, (_, i) => `registration.${offset + i}`);
    const full = Array.from({ length: 125 }, (_, i) => group(`baseline-${i}`, names(i * 8)));
    const successor = 'observation_preview.fixture.1.probe';
    const removed = 'observation_preview.fixture.1.removed';
    const healthy = 'registration.0';
    const missing = ['registration.preview.first', 'registration.preview.second'];
    const fixture = [...records, ...compile([
      ...full, group('smaller', names(992, 7)),
      group(successor, [healthy, ...missing], 'still.bound'),
      group(removed, ['registration.preview.removed']),
    ])];
    const tell = (ids: string[]) => api.serve(fixture, ids.map((id) => ({
      id, definitions: [fixture.find((r) => r.observation === id)!.record.artifact.definition_id],
    })));
    const base = full.map((item) => item.observation);
    const { Planner } = loadPlanner();
    tell([...base, successor, removed, 'obs_pending']);
    const { runtime, health } = await start();
    await runtime.pollNow();
    const selected = runtime.coreHealth()!;
    expect(selected.selections.find((s) => s.observation === successor)).toMatchObject({ outcome: 'selected', unbound: null });
    expect(selected.refused.metric_unregistered).toBeGreaterThan(0);
    runtime.prepareFlush();
    const registration = (id: string) => health.records.filter((r) => r.observationId === id && r.code === 'metric_unregistered');
    const refusal = registration(successor)[0];
    expect(registration(successor)).toEqual([expect.objectContaining({ reason: 'installation_failed', streamId: processStreamId() })]);
    expect(registration(removed).map((r) => r.reason)).toEqual(['installation_failed']);
    expect(health.records).toContainEqual(expect.objectContaining({ observationId: 'obs_pending', reason: 'target_pending' }));

    const call = () => expect(new Planner('pressure').run(2, {})).toEqual({ total: 4 });
    const cut = async () => {
      await runtime.forceFlush();
      runtime.prepareFlush();
      const decoded = api.batches.splice(0).map((batch) => decodeAll(batch, fixture));
      return { metrics: decoded.flatMap((batch) => batch.metrics).map((point) => point.metric),
        events: decoded.flatMap((batch) => batch.events).map((record) => record.event) };
    };
    tell([...base.slice(0, -1), 'smaller', successor, 'obs_pending']);
    await runtime.pollNow();
    call();
    const refused = await cut();
    expect(refused.events).toEqual(['still.bound']);
    expect(refused.metrics).toContain(healthy);
    expect(refused.metrics.filter((name) => missing.includes(name))).toEqual([]);
    expect(registration(successor)).toEqual([refusal]);
    expect(registration(removed).map((r) => r.reason)).toEqual(['installation_failed', 'stopped']);

    tell([...base.slice(0, -2), 'smaller', successor, 'obs_pending']);
    await runtime.pollNow();
    call();
    expect((await cut()).metrics.filter((name) => missing.includes(name))).toEqual([missing[0]]);
    call();
    expect((await cut()).metrics.filter((name) => missing.includes(name))).toEqual(missing);
    expect(registration(successor)).toEqual([refusal, { ...refusal, reason: 'recovered' }]);
    expect(health.records.filter((r) => r.observationId === 'obs_pending').map((r) => r.reason)).toEqual(['target_pending']);
  }, 30_000);

  it('uses one opaque process ID on the compact resource across refreshes and runtime starts', async () => {
    const configure = vi.spyOn(Core.prototype, 'configure');
    const resource = Object.freeze({ 'service.name': SERVICE });
    try {
      serve([]);
      const first = (await start({ resource })).runtime;
      await first.pollNow();
      await first.forceFlush();
      serve([]);
      await first.pollNow();
      first.stop();
      const second = (await start({ resource })).runtime;
      await second.pollNow();
      const id = processStreamId();
      expect(id).toMatch(/^[0-9a-f]{32}$/);
      expect(configure.mock.calls.map(([options]) => options.resource)).toEqual([
        [['service.name', SERVICE], ['service.instance.id', id]],
        [['service.name', SERVICE], ['service.instance.id', id]],
      ]);
      expect(resource).toEqual({ 'service.name': SERVICE });
    } finally {
      configure.mockRestore();
    }
  });

  it.each(['app-supplied', '', 123])('preserves a valid explicit compact resource ID, or fills an invalid one (%j)', async (instanceId) => {
    const configure = vi.spyOn(Core.prototype, 'configure');
    try {
      serve([]);
      await start({ resource: Object.freeze({ 'service.instance.id': instanceId }) });
      const expected = typeof instanceId === 'string' && instanceId ? instanceId : processStreamId();
      expect(configure.mock.calls[0]?.[0].resource).toEqual([['service.instance.id', expected]]);
    } finally {
      configure.mockRestore();
    }
  });

  it.each(['live', 'expired'] as const)('fails closed on a refused slot replacing %s bindings, then retries the same package', async (state) => {
    serve([]);
    const time = manualClocks();
    const { Planner } = loadPlanner();
    const { runtime } = await start({ clocks: time.clocks });
    await runtime.pollNow();
    if (state === 'expired') {
      time.wall += 10_001;
      runtime.tickNow();
      expect(runtime.capturingNow).toBe(false);
    }
    const late = runtime.module('@acme/agent/src/late.ts', 'late.ts', [{ symbol: 'late', line: 1, params: ['n'], async: false, kind: 'function' }], [])!;
    const original = Object.getOwnPropertyDescriptor(late.slots, '0')!;
    Object.defineProperty(late.slots, '0', {
      configurable: true,
      get: () => 0,
      set(value) { if (value) throw new Error('write refused'); },
    });
    serve(['obs_run_enter', 'obs_late_return']);
    try {
      await runtime.pollNow();
      new Planner('a').run(1, {});
      expect((await delivered()).map(e => e.observation)).toEqual([]);
      expect(runtime.capturingNow).toBe(false);
    } finally {
      Object.defineProperty(late.slots, '0', original);
    }
    await runtime.pollNow();
    new Planner('a').run(2, {});
    expect((await delivered()).map(e => e.observation)).toEqual(['obs_run_enter']);
  });
  it.each(['edit', 'expire', 'quiesce'] as const)('a prepared replacement cannot bypass a later %s fence', async (action) => {
    serve(['obs_run_enter']);
    const { Planner } = loadPlanner();
    const time = manualClocks();
    const { runtime } = await start({ clocks: time.clocks });
    await runtime.pollNow();
    const planner = new Planner('a');
    let prepared!: () => void, release!: () => void;
    const ready = new Promise<void>(resolve => { prepared = resolve; });
    const gate = new Promise<void>(resolve => { release = resolve; });
    const prepare = Core.prototype.preparePackage;
    const paused = vi.spyOn(Core.prototype, 'preparePackage').mockImplementationOnce(async function (this: Core, ...args) {
      const plan = await prepare.apply(this, args);
      prepared();
      await gate;
      return plan;
    });
    try {
      serve(['obs_run_return']);
      const poll = runtime.pollNow();
      await ready;
      expect(planner.run(4, {})).toEqual({ total: 8 });
      expect((await delivered()).map(e => e.observation)).toEqual(['obs_run_enter']);
      if (action === 'expire') time.wall += 10_001;
      if (action === 'quiesce') runtime.quiesce();
      release();
      await poll;
      expect(planner.run(5, {})).toEqual({ total: 10 });
      expect((await delivered()).map(e => e.observation)).toEqual(action === 'edit' ? ['obs_run_return'] : []);
      if (action === 'expire') {
        await runtime.pollNow();
        planner.run(6, {});
        expect((await delivered()).map(e => e.observation)).toEqual(['obs_run_return']);
      }
    } finally {
      release();
      paused.mockRestore();
    }
  });
  it('keeps an Observation on a class bound when a class assigned to module.exports reuses its name', async () => {
    serve(['obs_worker_run', 'obs_worker_exported_run']);
    const worker = evaluateScript(guard(WORKER_COLLISION, 'lib/worker.js').code, 'lib/worker.js');
    const { runtime } = await start();
    await runtime.pollNow();
    expect(runtime.capturingNow).toBe(true);
    expect(worker.callInternal()).toBe('internal');
    expect(new worker().run()).toBe('exported');
    expect((await delivered()).map((e) => e.event)).toEqual(['worker.run', 'worker.exported.run']);
  });

  it('keeps an Observation on a superclass bound when the class assigned to module.exports reuses its name', async () => {
    serve(['obs_worker_run', 'obs_worker_exported_run']);
    const worker = evaluateScript(guard(SUPERCLASS_COLLISION, 'lib/worker.js').code, 'lib/worker.js');
    const { runtime } = await start();
    await runtime.pollNow();
    expect(runtime.capturingNow).toBe(true);
    expect(new worker().run()).toBe('exported base');
    expect((await delivered()).map((e) => e.event)).toEqual(['worker.exported.run', 'worker.run']);
  });

  it('captures a guarded method at enter, return and unwind, and delivers batches the codec reads', async () => {
    serve(['obs_run_enter', 'obs_run_return', 'obs_run_unwind']);
    // Loaded before the runtime starts: its record waits in the lazy registry.
    const { Planner } = loadPlanner();
    const apiKey = 'sk-v1.t_demo123.k1.ICEiIyQlJicoKSorLC0uLzAxMjM0NTY3ODk6Ozw9Pj8.hha7aRkVrxhpz4hF0Vl4x4GlEeixWrGj9eDfZrlEKB8';
    const { runtime } = await start({ apiKey });
    await runtime.pollNow();
    expect(runtime.capturingNow).toBe(true);

    const touched = { getter: 0, trap: 0, coercion: 0 };
    const coerce = {
      toString() {
        touched.coercion++;
        return 'x';
      },
      valueOf() {
        touched.coercion++;
        return 1;
      },
      [Symbol.toPrimitive]() {
        touched.coercion++;
        return 'x';
      },
    };
    const options = {
      mode: 'fast',
      tags: new Map([['primary', 'blue']]),
      get secret() {
        touched.getter++;
        return 'never';
      },
      proxied: new Proxy(
        { x: 'hidden' },
        {
          get() {
            touched.trap++;
            return 'trap';
          },
          getOwnPropertyDescriptor() {
            touched.trap++;
            return undefined;
          },
        }
      ),
      coerced: coerce,
    };
    const planner = new Planner('alpha');
    const span = trace.setSpanContext(context.active(), {
      traceId: '0af7651916cd43dd8448eb211c80319c',
      spanId: 'b7ad6b7169203331',
      traceFlags: TraceFlags.SAMPLED,
    });
    expect(context.with(span, () => planner.run(25, options))).toEqual({ total: 50 });
    expect(() => planner.run(-1, options)).toThrow(TypeError);
    expect(touched).toEqual({ getter: 0, trap: 0, coercion: 0 });

    const events = await delivered();
    expect(events.map((e) => e.event)).toEqual([
      'planner.run.started',
      'planner.run.result',
      'planner.run.started',
      'planner.run.failed',
    ]);
    const [started, result, , failed] = events;
    expect(started.trace_id).toBe('0af7651916cd43dd8448eb211c80319c');
    expect(started.span_id).toBe('b7ad6b7169203331');
    expect(started.fields).toEqual({
      'planner.limit': { int: '25' },
      'planner.mode': { string: 'fast' },
      'planner.tag': { string: 'blue' },
      'planner.owner': { string: 'alpha' },
      'planner.secret': { state: 'blocked_read' },
      'planner.proxied': { state: 'blocked_read' },
      'planner.coerced': { state: 'type_mismatch' },
    });
    expect(result.fields).toEqual({ 'planner.total': { int: '50' }, 'planner.limit': { int: '25' } });
    expect(events[2].trace_id).toBeNull();
    expect(failed.fields['error.type']).toEqual({ string: 'TypeError' });
    expect(failed.fields['error.message']).toEqual({ string: 'bad plan' });
    expect(failed.fields['error.cancelled']).toEqual({ bool: false });
    // V8 keeps `stack` as an accessor: Struct never calls it.
    expect(failed.fields['error.stack']).toEqual({ state: 'blocked_read' });
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });

    // The identity and delivery headers.
    const config = api.requests.find((r) => r.path === '/api/observations/runtime/config')!;
    const artifact = api.requests.find((r) => r.path.startsWith('/api/observations/runtime/artifacts/'))!;
    for (const read of [config, artifact]) {
      expect(read.headers.authorization).toBe(`Bearer ${apiKey}`);
      expect(read.headers['x-struct-ingest-key']).toBeUndefined();
    }
    expect(config.headers['x-struct-client']).toBe('struct-sdk-node/0.0.0-dev.1');
    expect(config.headers['x-struct-native']).toBe('struct-observation-js/0.0.0-dev.1; module=0.0.0-dev.1');
    expect(String(config.headers['x-struct-capabilities']).split(' ')).toEqual(
      expect.arrayContaining(['config:struct-config/1', 'artifact:sil-definition/1', 'native:node-js', 'remote-disable', 'read:index-step'])
    );
    const batch = api.requests.find((r) => r.path === '/v1/observations/batches')!;
    expect(batch.headers['content-encoding']).toBe('gzip');
    expect(batch.headers['content-type']).toBe('application/octet-stream');
    expect(batch.headers['x-struct-ingest-key']).toBe(apiKey);
    expect(batch.headers.authorization).toBeUndefined();

    // The next poll names the held artifact and its validator, and gets a 304.
    api.requests.length = 0;
    await runtime.pollNow();
    const again = api.requests.find((r) => r.path === '/api/observations/runtime/config')!;
    expect(again.headers['x-struct-base-artifact']).toMatch(/^art_/);
    expect(again.headers['if-none-match']).toMatch(/^W\//);
    expect(api.requests.some((r) => r.path.startsWith('/api/observations/runtime/artifacts/'))).toBe(false);
    expect(runtime.capturingNow).toBe(true);
  });

  it('works out async endings without running app code or changing what the app sees', async () => {
    serve(['obs_fetch_return', 'obs_fetch_unwind']);
    const { runtime } = await start();
    // Loaded after the runtime started: it registers through `module()`.
    const { fetchPlan } = loadPlanner();
    await runtime.pollNow();
    const globals = globalThis as any;
    globals.__thenCalls = 0;
    const rejection = new TypeError('nope');
    globals.__rejection = rejection;
    const unhandled: unknown[] = [];
    const onUnhandled = (reason: unknown): void => {
      unhandled.push(reason);
    };
    process.on('unhandledRejection', onUnhandled);
    try {
      expect(await fetchPlan('plain', 1)).toBe(1);
      expect(await fetchPlan('promise', 2)).toBe(2);
      await expect(fetchPlan('reject', 3)).rejects.toBe(rejection);
      expect(await fetchPlan('object', 4)).toEqual({ n: 4 });
      expect(await fetchPlan('thenable', 5)).toBe(5);
      expect(globals.__thenCalls).toBe(1);
      expect(await fetchPlan('subclass', 6)).toBe(6);
      await expect(fetchPlan('late', 7)).rejects.toThrow(RangeError);
      await new Promise((resolve) => setImmediate(resolve));
    } finally {
      process.off('unhandledRejection', onUnhandled);
    }
    expect(unhandled).toEqual([]);

    const events = await delivered();
    const summary = events.map((e) =>
      e.event === 'plan.fetch.result'
        ? [e.fields['plan.mode'].string ?? e.fields['plan.mode'].state, e.fields['plan.value']]
        : ['failed', e.fields['error.type'], e.fields['error.message']]
    );
    // An ending that waits on a returned promise keeps no arguments: they read as blocked.
    expect(summary).toEqual([
      ['plain', { int: '1' }],
      ['blocked_read', { int: '2' }],
      ['failed', { string: 'TypeError' }, { string: 'nope' }],
      // A fulfillment with an object isn't final: the implicit promise adopts it again.
      ['blocked_read', { state: 'blocked_read' }],
      ['thenable', { state: 'blocked_read' }],
      ['subclass', { state: 'blocked_read' }],
      ['failed', { string: 'RangeError' }, { string: 'late' }],
    ]);
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
  });

  it('keeps undefined and absent operands missing on plain promise fulfillment and rejection', async () => {
    const file = 'src/missing-promise.ts';
    const source = `
      export async function strict(first, second, promise, absent) { return promise; }
      export const arrow = async (first, second, promise, absent) => { return promise; };
    `;
    const capture = {
      explicit: { read: "args['first']", type: 'string' },
      present: { read: "args['second']", type: 'string' },
      absent: { read: "args['absent']", type: 'string' },
    };
    const authored = ['strict', 'arrow'].flatMap(symbol => ['return', 'unwind'].map(phase => ({
      observation: `${symbol}_${phase}`,
      definition: { target: { module: '@acme/agent/' + file, symbol }, at: { event: phase },
        capture: { ...capture, ...(symbol === 'strict' ? { receiver: { read: "args['this']", type: 'string' } } : {}) },
        emit: event(`promise.${symbol}.${phase}`, { explicit: 'explicit', present: 'present', absent: 'absent',
          ...(symbol === 'strict' ? { receiver: 'receiver' } : {}) }) },
    })));
    const compiled = compile(authored);
    api.serve(compiled, compiled.map(item => ({ id: item.observation, definitions: [item.record.artifact.definition_id] })));
    const { runtime } = await start();
    const handlers = evaluate(guard(source, file).code, file);
    await runtime.pollNow();
    const failure = new Error('original rejection');
    for (const symbol of ['strict', 'arrow']) {
      const receiver = symbol === 'strict' ? undefined : 'ignored receiver';
      expect(await handlers[symbol].call(receiver, undefined, 'defined', Promise.resolve(7))).toBe(7);
      await expect(handlers[symbol].call(receiver, undefined, 'defined', Promise.reject(failure))).rejects.toBe(failure);
    }
    await runtime.forceFlush();
    const events = api.batches.flatMap(batch => decode(batch, compiled));
    expect(events.map(item => item.event)).toEqual(['promise.strict.return', 'promise.strict.unwind',
      'promise.arrow.return', 'promise.arrow.unwind']);
    for (const item of events) expect(item.fields).toEqual({
      explicit: { state: 'missing' }, present: { state: 'blocked_read' }, absent: { state: 'missing' },
      ...(item.event.startsWith('promise.strict.') ? { receiver: { state: 'missing' } } : {}),
    });
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
  });

  it('reads list positions, and skips a definition needing a capability or step shape it lacks for the next version', async () => {
    const file = 'src/positions.ts';
    const source = `
      export function rows(kind) {
        if (kind === 'typed') return new Uint16Array([3, 4]);
        return [{ id: 42 }, , 'x'];
      }
    `;
    const target = { module: '@acme/agent/' + file, symbol: 'rows' };
    const definition = (name: string, capture: Record<string, unknown>) => ({
      target, at: { event: 'return' }, capture,
      emit: event(name, Object.fromEntries(Object.keys(capture).map(field => [field, field]))),
    });
    const compiled = compile([
      { observation: 'positions', definition: definition('rows.positions', {
        first: { read: 'result[0].id', type: 'int' }, second: { read: 'result[1]', type: 'int' }, keyed: { read: "result['0']", type: 'int' },
      }) },
      { observation: 'future', definition: definition('rows.future', { first: { read: 'result[0]', type: 'int' } }) },
      { observation: 'negative', definition: definition('rows.negative', { first: { read: 'result[0]', type: 'int' } }) },
      { observation: 'text_index', definition: definition('rows.text_index', { first: { read: 'result[0]', type: 'int' } }) },
      { observation: 'args_index', definition: definition('rows.args_index', { kind: { read: "args['kind']", type: 'string' } }) },
      { observation: 'fallback', definition: definition('rows.fallback', { kind: { read: "args['kind']", type: 'string' } }) },
    ]);
    const artifact = (observation: string) => compiled.find(item => item.observation === observation)!.record.artifact as unknown as {
      requirements: Record<string, unknown>; definition: { capture: Record<string, { read: { steps: unknown[] } }> };
    };
    expect(artifact('positions').requirements.capabilities).toEqual(['read:index-step']);
    expect(artifact('positions').definition.capture.first.read).toEqual({ root: 'result', steps: [['index', 0], ['stored', 'id']] });
    expect(artifact('positions').definition.capture.keyed.read).toEqual({ root: 'result', steps: [['key', '0']] });
    expect(artifact('fallback').requirements.capabilities).toBeUndefined();
    artifact('future').requirements.capabilities = ['read:index-step', 'read:future-step'];
    artifact('negative').definition.capture.first.read.steps = [['index', -1]];
    artifact('text_index').definition.capture.first.read.steps = [['index', '0']];
    artifact('args_index').definition.capture.kind.read.steps = [['index', 0]];
    const fallback = artifact('fallback') as unknown as { definition_id: string };
    const offers = (id: string) => ({ id, definitions: [(artifact(id) as unknown as { definition_id: string }).definition_id, fallback.definition_id] });
    api.serve(compiled, [
      { id: 'positions', definitions: [(artifact('positions') as unknown as { definition_id: string }).definition_id] },
      offers('future'), offers('negative'), offers('text_index'), offers('args_index'),
    ]);
    const { runtime, health } = await start();
    const { rows } = evaluate(guard(source, file).code, file);
    await runtime.pollNow();
    rows('plain');
    rows('typed');
    await runtime.forceFlush();
    const events = api.batches.flatMap(batch => decode(batch, compiled));
    const positions = events.filter(item => item.event === 'rows.positions').map(item => item.fields);
    expect(positions).toEqual([
      { first: { int: '42' }, second: { state: 'missing' }, keyed: { state: 'type_mismatch' } },
      { first: { state: 'type_mismatch' }, second: { int: '4' }, keyed: { int: '3' } },
    ]);
    // Each Observation whose newer definition this release can't run falls back to the older one.
    expect(events.filter(item => item.event === 'rows.fallback')).toHaveLength(8);
    expect(events.some(item => ['rows.future', 'rows.negative', 'rows.text_index', 'rows.args_index'].includes(item.event))).toBe(false);
    runtime.tickNow();
    expect(health.records.filter(record => record.key.startsWith('binding:'))).toEqual([]);
  });

  it('reports nothing for a pending async ending whose Observation was withdrawn meanwhile', async () => {
    serve(['obs_fetch_return']);
    const { runtime, health } = await start();
    const { fetchPlan } = loadPlanner();
    await runtime.pollNow();
    let resolve!: (value: number) => void;
    (globalThis as any).__deferred = new Promise<number>((r) => {
      resolve = r;
    });
    const pending = fetchPlan('deferred', 0);
    // The client policy withdraws this SDK: capture stops and every binding goes.
    api.disable();
    await runtime.pollNow();
    expect(runtime.capturingNow).toBe(false);
    resolve(9);
    expect(await pending).toBe(9);
    expect(await fetchPlan('plain', 1)).toBe(1);
    runtime.tickNow();
    expect(health.records.some((r) => r.key === 'client_policy' && r.reason === 'stopped')).toBe(true);
    // Re-enabled by the next full package.
    serve(['obs_fetch_return']);
    await runtime.pollNow();
    expect(runtime.capturingNow).toBe(true);
    expect(await fetchPlan('plain', 2)).toBe(2);
    const events = await delivered();
    expect(events.map((e) => e.fields['plan.value'])).toEqual([{ int: '2' }]);
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
  });

  it('stops capturing when configuration goes stale, on either clock or a wall-clock rollback, until a poll succeeds', async () => {
    serve(['obs_run_return']);
    const time = manualClocks();
    const { runtime } = await start({ clocks: time.clocks });
    const { Planner } = loadPlanner();
    const planner = new Planner('a');
    await runtime.pollNow();
    const step = async (label: string, advance: () => void): Promise<number> => {
      advance();
      planner.run(1, {});
      const events = await delivered();
      return events.length + (label ? 0 : 0);
    };
    expect(await step('fresh', () => undefined)).toBe(1);
    expect(await step('wall +9s', () => (time.wall += 9_000))).toBe(1);
    expect(await step('wall past 10s', () => (time.wall += 1_001))).toBe(0);
    expect(runtime.capturingNow).toBe(false);
    // A resumed instance captures nothing until a refresh succeeds.
    expect(await step('still expired', () => (time.wall -= 5_000))).toBe(0);
    await runtime.pollNow();
    expect(await step('renewed', () => undefined)).toBe(1);
    expect(await step('monotonic past 10s', () => (time.monotonic += 10_001))).toBe(0);
    await runtime.pollNow();
    expect(await step('renewed', () => undefined)).toBe(1);
    expect(await step('wall rollback', () => (time.wall -= 1))).toBe(0);
    // A failed poll renews nothing.
    api.failWith(503);
    await runtime.pollNow();
    expect(await step('failed poll', () => undefined)).toBe(0);
    api.failWith(null);
    await runtime.pollNow();
    expect(await step('recovered', () => undefined)).toBe(1);
  });

  it('honors the off switches and a remote stop', async () => {
    const base = {
      apiKey: 'sk-runtime-test',
      apiUrl: api.url,
      endpoint: api.url,
      service: SERVICE,
      environment: ENVIRONMENT,
      resource: {},
      sdkVersion: '0.0.0-dev.1',
      logger: () => undefined,
    };
    expect(startObservations({ ...base, env: { STRUCT_OBSERVATIONS: 'off' } })).toEqual({ notStarted: 'disabled' });
    expect(startObservations({ ...base, env: {}, observations: false })).toEqual({ notStarted: 'disabled' });
    expect(startObservations({ ...base, env: {}, apiKey: 'pk-ingest' })).toEqual({ notStarted: 'ingest_only_key' });
    expect(startObservations({ ...base, env: {}, apiUrl: undefined, endpoint: 'https://collector.acme.test' })).toEqual({
      notStarted: 'no_api_url',
    });
    expect(api.requests).toEqual([]);

    // A stopped Observation captures nothing; the others carry on.
    serve(['obs_run_enter', 'obs_run_return'], (id) => id !== 'obs_run_enter');
    const { runtime, health } = await start();
    const { Planner } = loadPlanner();
    await runtime.pollNow();
    new Planner('a').run(3, {});
    const events = await delivered();
    expect(events.map((e) => e.event)).toEqual(['planner.run.result']);
    runtime.tickNow();
    expect(health.records).toContainEqual(
      expect.objectContaining({ key: 'binding:obs_run_enter', reason: 'stopped', observationId: 'obs_run_enter' })
    );
  });

  it('reports binding, transform and capacity conditions as health records with one stream ID', async () => {
    serve(['obs_pending', 'obs_generator', 'obs_ambiguous', 'obs_run_enter', 'obs_fetch_return']);
    recordUnchangedFile('/app/src/broken.ts', 'parse_error', 'Unexpected token');
    // Room for one guarded function only: the rest of the module stays unguarded.
    const { runtime, health } = await start({ maxGuardedSites: 1 });
    loadPlanner();
    await runtime.pollNow();
    runtime.tickNow();
    const byKey = new Map(health.records.map((r) => [r.key, r]));
    expect(byKey.get('binding:obs_pending')).toMatchObject({ code: 'pending_import', reason: 'target_pending' });
    expect(byKey.get('binding:obs_generator')).toMatchObject({ code: 'unsupported_capability', reason: 'incompatible' });
    expect(byKey.get('binding:obs_ambiguous')).toMatchObject({ code: 'operation_ambiguous', reason: 'incompatible' });
    // `Planner.prototype.run`, the module's first guarded function, fits the cap of one;
    // `fetchPlan` is past it.
    expect(byKey.has('binding:obs_run_enter')).toBe(false);
    expect(byKey.get('binding:obs_fetch_return')).toMatchObject({ code: 'unsupported_capability' });
    expect(byKey.get('process:guard_cap')).toMatchObject({ code: 'guard_cap_exceeded', reason: 'capacity_rejected', observationId: '' });
    expect(byKey.get('transform:/app/src/broken.ts')).toMatchObject({ code: 'parse_error', reason: 'installation_failed' });
    expect(new Set(health.records.map((r) => r.streamId)).size).toBe(1);
  });

  it('captures a span under the active trace and its metric points', async () => {
    serve(['obs_run_span']);
    const { runtime, health } = await start();
    const { Planner } = loadPlanner();
    await runtime.pollNow();
    const traceId = '4bf92f3577b34da6a3ce929d0e0e4736';
    const spanId = '00f067aa0ba902b7';
    const active = trace.setSpanContext(context.active(), { traceId, spanId, traceFlags: TraceFlags.SAMPLED });
    expect(context.with(active, () => new Planner('a').run(21, {}))).toEqual({ total: 42 });
    expect(() => new Planner('a').run(-1, {})).toThrow(new TypeError('bad plan'));
    await runtime.forceFlush();
    runtime.tickNow();
    const decoded = api.batches.map((batch) => decodeAll(batch, records));
    api.batches.length = 0;
    const spans = decoded.flatMap((batch) => batch.spans);
    const metrics = decoded.flatMap((batch) => batch.metrics);
    expect(health.records.filter((r) => r.key.startsWith('binding:'))).toEqual([]);
    expect(spans).toMatchObject([
      { trace_id: traceId, parent_span_id: spanId, completion: 'Ended' },
      { parent_span_id: null, completion: 'Ended' },
    ]);
    expect(spans[1].trace_id).not.toBe(traceId);
    expect(metrics.map((m) => m.metric).sort()).toEqual(['planner.run.calls', 'planner.run.duration']);
  });

  it("gives a span its caller's trace flags and remoteness, as Python native does", async () => {
    serve(['obs_run_span']);
    const { runtime } = await start();
    const { Planner } = loadPlanner();
    await runtime.pollNow();
    const traceId = '4bf92f3577b34da6a3ce929d0e0e4736';
    const spanId = '00f067aa0ba902b7';
    const remote = trace.setSpanContext(context.active(), { traceId, spanId, traceFlags: TraceFlags.SAMPLED, isRemote: true });
    const local = trace.setSpanContext(context.active(), { traceId, spanId, traceFlags: TraceFlags.NONE });
    context.with(remote, () => new Planner('a').run(21, {}));
    context.with(local, () => new Planner('a').run(21, {}));
    new Planner('a').run(21, {});
    await runtime.forceFlush();
    const spans = api.batches.flatMap((batch) => decodeAll(batch, records).spans);
    api.batches.length = 0;
    // OTLP span flags: the caller's trace flags in the low byte with sampled always set, 0x100
    // when the parent's remoteness is known, 0x200 when it is remote. A root is known, not remote.
    expect(spans.map((s) => [s.parent_span_id, s.flags])).toEqual([
      [spanId, 0x301],
      [spanId, 0x101],
      [null, 0x101],
    ]);
  });

  it("updates a pair's own span from its end rules, which name its start values, and emits its start events, as Python native does", async () => {
    serve(['obs_run_updates']);
    const { runtime } = await start();
    const { Planner } = loadPlanner();
    await runtime.pollNow();
    new Planner('a').run(5, { mode: 'fast' });
    expect(() => new Planner('a').run(-1, {})).toThrow(new TypeError('bad plan'));
    await runtime.forceFlush();
    const decoded = api.batches.map((batch) => decodeAll(batch, records));
    api.batches.length = 0;
    expect(decoded.flatMap((batch) => batch.events).map((e) => [e.event, e.fields])).toEqual([
      ['planner.run.started', { 'planner.limit': { int: '5' } }],
      ['planner.run.started', { 'planner.limit': { int: '-1' } }],
    ]);
    const spans = decoded.flatMap((batch) => batch.spans);
    expect(spans.map((s) => [s.status, s.contributions.map((c) => c.fields)])).toEqual([
      [{ code: 'Unset', message: '' }, [{ 'planner.limit': { int: '5' } }, { 'struct.span.name': { string: 'fast' }, 'planner.total': { int: '10' }, 'planner.asked': { int: '5' } }]],
      [{ code: 'Error', message: 'bad plan' }, [{ 'planner.limit': { int: '-1' } }, {}]],
    ]);
    expect(decoded.flatMap((batch) => batch.counters)).toEqual([]);
  });

  it('counts a span update aimed at the current span as no_open_span, and still emits the event', async () => {
    serve(['obs_run_current']);
    const { runtime } = await start();
    const { Planner } = loadPlanner();
    await runtime.pollNow();
    const traceId = '4bf92f3577b34da6a3ce929d0e0e4736';
    const spanId = '00f067aa0ba902b7';
    const active = trace.setSpanContext(context.active(), { traceId, spanId, traceFlags: TraceFlags.SAMPLED });
    context.with(active, () => new Planner('a').run(3, {}));
    new Planner('a').run(4, {});
    await runtime.forceFlush();
    const decoded = api.batches.map((batch) => decodeAll(batch, records));
    api.batches.length = 0;
    expect(decoded.flatMap((batch) => batch.events).map((e) => [e.event, e.span_id, e.fields])).toEqual([
      ['planner.run.priced', spanId, { 'planner.total': { int: '6' } }],
      ['planner.run.priced', null, { 'planner.total': { int: '8' } }],
    ]);
    expect(decoded.flatMap((batch) => batch.spans)).toEqual([]);
    const counters = decoded.flatMap((batch) => batch.counters);
    expect(counters).toMatchObject([{ epoch: 1, reason: 'no_open_span', count: 2 }]);
  });

  it('a duration-metrics pair takes the specialized path and measures as the generic one does', async () => {
    const exitFast = vi.spyOn(Core.prototype, 'exitTimed');
    type Point = { metric: string; overflow: boolean; value: Record<string, unknown> };
    const shape = (points: Point[]) =>
      points
        .map((p) => {
          const value = { ...p.value };
          for (const key of ['sum', 'min', 'max', 'scale', 'positive']) if (key in value) value[key] = typeof value[key];
          if (p.metric === 'planner.timed.ns') value.sum = typeof p.value.sum;
          return [p.metric, p.overflow, value];
        })
        .sort((a, b) => String(a[0]).localeCompare(String(b[0])));
    const runs: { points: Point[]; fast: number }[] = [];
    for (const observations of [['obs_run_timed'], ['obs_run_timed', 'obs_run_enter']]) {
      serve(observations);
      exitFast.mockClear();
      const { runtime } = await start();
      const { Planner } = loadPlanner();
      await runtime.pollNow();
      for (let i = 0; i < 5; i++) new Planner('a').run(i, {});
      for (let i = 0; i < 2; i++) expect(() => new Planner('a').run(-1, {})).toThrow(new TypeError('bad plan'));
      await runtime.forceFlush();
      runtime.tickNow();
      await runtime.forceFlush();
      const points = api.batches.flatMap((batch) => decodeAll(batch, records).metrics) as Point[];
      api.batches.length = 0;
      runs.push({ points: points.filter((p) => p.metric.startsWith('planner.timed.')), fast: exitFast.mock.calls.length });
      runtime.stop();
    }
    exitFast.mockRestore();
    // Alone on its site the pair is specialized; beside another binding it runs the generic interpreter.
    expect(runs.map((r) => r.fast)).toEqual([7, 0]);
    expect(shape(runs[0].points)).toEqual(shape(runs[1].points));
    const calls = runs[0].points.find((p) => p.metric === 'planner.timed.calls');
    const failed = runs[0].points.find((p) => p.metric === 'planner.timed.failed');
    const duration = runs[0].points.find((p) => p.metric === 'planner.timed.duration');
    expect([calls?.value.sum, failed?.value.sum, duration?.value.count]).toEqual(['5', '2', 5]);
  });

  it('matches the generic pair across interval resets and a sum beyond the safe integer range', async () => {
    for (const selection of [['obs_two_sums'], ['obs_two_sums', 'obs_run_enter']]) {
      serve(selection);
      const { runtime } = await start();
      const { Planner } = loadPlanner();
      await runtime.pollNow();
      for (const count of [5, 2]) {
        const planner = new Planner('a');
        for (let i = 0; i < count; i++) planner.run(i, {});
        expect(() => planner.run(-1, {})).toThrow(TypeError);
        await runtime.forceFlush();
        const points = api.batches.flatMap((batch) => decodeAll(batch, records).metrics) as
          { metric: string; value: { sum: number | string } }[];
        expect(points.find((p) => p.metric === 'timed.units')?.value.sum).toBe(String(BigInt(count) * 3_000_000_000_000_001n));
        expect(points.find((p) => p.metric === 'timed.seconds')?.value.sum).toBeGreaterThan(0);
        api.batches.length = 0;
      }
      runtime.stop();
    }
  });

  it('keeps the fast timed binding open count balanced on return', async () => {
    serve(['obs_run_timed']);
    const started = await start();
    await started.runtime.pollNow();
    const { Planner } = loadPlanner();
    const core = Reflect.get(started.runtime, 'core') as Core;
    const terminals = Reflect.get(core, 'terminalBound') as Record<string, Bound | undefined>;
    const binding = Object.values(terminals).find((value) => value?.fast);
    expect(binding?.open).toBe(0);
    expect(new Planner('timed').run(4, {})).toEqual({ total: 8 });
    expect(core.openPairs).toBe(0);
    expect(binding?.open).toBe(0);
  });

  it('does not let a finished timed call end a later or nested call', async () => {
    serve(['obs_run_timed']);
    const { runtime } = await start();
    const record = runtime.module(MODULE, 'planner.ts', [{
      symbol: 'Planner.prototype.run', line: 1, column: 0, params: ['limit', 'options'], async: false, kind: 'method',
    }], [])!;
    await runtime.pollNow();
    const enter = () => record.enter!(0, undefined, []);
    const first = enter();
    expect(first).not.toBe(0);
    record.exit!(first, 0, undefined);
    const next = enter(), inner = enter();
    record.exit!(first, 1, undefined);
    expect(runtime.openTokens().sort()).toEqual([next, inner].sort());
    record.exit!(inner, 0, undefined);
    record.exit!(next, 1, undefined);
    expect(runtime.openTokens()).toEqual([]);
    await runtime.forceFlush();
    const points = api.batches.flatMap((b) => decodeAll(b, records).metrics) as { metric: string; value: { sum?: string } }[];
    expect(points.find((p) => p.metric === 'planner.timed.calls')?.value.sum).toBe('2');
    expect(points.find((p) => p.metric === 'planner.timed.failed')?.value.sum).toBe('1');
  });

  it('folds metric points across intervals as the Python SDK does', async () => {
    serve(['obs_run_metrics']);
    const { runtime } = await start();
    const { Planner } = loadPlanner();
    await runtime.pollNow();
    type Point = { metric: string; attributes: unknown[]; start_ns: string; time_ns: string; overflow: boolean; value: Record<string, unknown> };
    const interval = async (calls: [number, Record<string, unknown>][]) => {
      for (const [limit, options] of calls) new Planner('a').run(limit, options);
      await runtime.forceFlush();
      const metrics = api.batches.flatMap((batch) => decodeAll(batch, records).metrics) as Point[];
      api.batches.length = 0;
      return metrics;
    };
    const of = (points: Point[], metric: string, mode?: string) =>
      points.filter((p) => p.metric === metric && (mode === undefined || JSON.stringify(p.attributes) === JSON.stringify([{ string: mode }])));
    const one = (points: Point[], metric: string, mode?: string) => {
      const found = of(points, metric, mode);
      expect(found).toHaveLength(1);
      return found[0];
    };

    // Delta counters start at their first measurement; the cumulative up-down counter starts there
    // too; a gauge has no start.
    const first = await interval([[5, { mode: 'a' }], [7, { mode: 'a' }], [3, { mode: 'b' }]]);
    const a1 = one(first, 'planner.run.limit', 'a');
    expect(a1.value).toEqual({ sum: '12' });
    expect(one(first, 'planner.run.limit', 'b').value).toEqual({ sum: '3' });
    expect(BigInt(a1.start_ns) < BigInt(a1.time_ns)).toBe(true);
    const open = one(first, 'planner.run.open');
    expect(open).toMatchObject({ value: { sum: '15' }, start_ns: a1.start_ns });
    expect(one(first, 'planner.run.last')).toMatchObject({ value: { gauge: '3' }, start_ns: '0' });
    expect(of(first, 'planner.run.big')).toEqual([]);

    // An interval without measurements sends no delta point; the cumulative ones carry over.
    const second = await interval([]);
    expect(of(second, 'planner.run.limit')).toEqual([]);
    expect(one(second, 'planner.run.open')).toMatchObject({ value: { sum: '15' }, start_ns: open.start_ns });
    expect(one(second, 'planner.run.last').value).toEqual({ gauge: '3' });
    expect(BigInt(one(second, 'planner.run.open').time_ns) > BigInt(a1.time_ns)).toBe(true);

    // A remembered delta series starts at the previous collection.
    const third = await interval([[1, { mode: 'a' }]]);
    const a3 = one(third, 'planner.run.limit', 'a');
    expect(a3).toMatchObject({ value: { sum: '1' }, start_ns: one(second, 'planner.run.open').time_ns });
    expect(one(third, 'planner.run.open')).toMatchObject({ value: { sum: '16' }, start_ns: open.start_ns });
    expect(one(third, 'planner.run.last').value).toEqual({ gauge: '1' });

    // An int sum past 64 bits is the float of the exact sum, as Python sends it.
    const fourth = await interval([[0, { mode: 'c', big: 2n ** 62n }], [0, { mode: 'c', big: 2n ** 62n }]]);
    expect(one(fourth, 'planner.run.big').value).toEqual({ sum: 2 ** 63 });

    // Ten intervals without a measurement forget a series: the cumulative one is carried nine
    // times, and a returning series starts again at its new first measurement.
    let carried = 0;
    let last: Point[] = fourth;
    for (let i = 0; i < 10; i++) {
      last = await interval([]);
      carried += of(last, 'planner.run.open').length;
    }
    expect(carried).toBe(9);
    expect(last).toEqual([]);
    const returned = await interval([[2, { mode: 'a' }]]);
    const previous = one(fourth, 'planner.run.open').time_ns;
    const a4 = one(returned, 'planner.run.limit', 'a');
    expect(a4.value).toEqual({ sum: '2' });
    expect(BigInt(a4.start_ns) > BigInt(previous)).toBe(true);
    expect(one(returned, 'planner.run.open')).toMatchObject({ value: { sum: '2' }, start_ns: a4.start_ns });
  });

  it('keeps delta series past the series memory under their own attributes', async () => {
    serve(['obs_run_metrics']);
    const { runtime } = await start();
    const { Planner } = loadPlanner();
    await runtime.pollNow();
    const flush = async () => {
      await runtime.forceFlush();
      const metrics = api.batches.flatMap((batch) => decodeAll(batch, records).metrics) as { metric: string; attributes: unknown[]; overflow: boolean; value: unknown }[];
      api.batches.length = 0;
      return metrics.filter((p) => p.metric === 'planner.run.limit');
    };
    for (let i = 0; i <= 2000; i++) new Planner('a').run(1, { mode: 'm' + String(i) });
    const full = await flush();
    expect(full).toHaveLength(2001);
    expect(full.filter((p) => p.overflow)).toMatchObject([{ attributes: [{ state: 'missing' }], value: { sum: '1' } }]);
    new Planner('a').run(4, { mode: 'new' });
    new Planner('a').run(5, { mode: 'm0' });
    const next = await flush();
    expect(next.map((p) => [p.attributes, p.overflow, p.value])).toEqual(
      expect.arrayContaining([
        [[{ string: 'new' }], false, { sum: '4' }],
        [[{ string: 'm0' }], false, { sum: '5' }],
      ])
    );
    expect(next).toHaveLength(2);
  });

  it('counts the refused measurements in the trailer, as Python native does', async () => {
    serve(['obs_run_metrics']);
    const { runtime } = await start();
    const { Planner } = loadPlanner();
    await runtime.pollNow();
    const flush = async () => {
      await runtime.forceFlush();
      const decoded = api.batches.map((batch) => decodeAll(batch, records));
      api.batches.length = 0;
      return decoded;
    };
    new Planner('a').run(0, { mode: 'a', big: 2 });
    const big = (await flush()).flatMap((batch) => batch.metrics as { metric: string; encoding_id: string }[]).find((p) => p.metric === 'planner.run.big');
    expect(big).toBeDefined();
    new Planner('a').run(0, { mode: 'a', big: -3 });
    new Planner('a').run(0, { mode: 'a', big: -4 });
    const first = (await flush()).flatMap((batch) => batch.counters);
    expect(first).toEqual([{ encoding_id: big?.encoding_id, epoch: 1, reason: 'invalid_measurement', count: 2 }]);
    new Planner('a').run(0, { mode: 'a', big: -1 });
    const second = (await flush()).flatMap((batch) => batch.counters);
    expect(second).toEqual([{ encoding_id: big?.encoding_id, epoch: 1, reason: 'invalid_measurement', count: 3 }]);
  });

  it('reports a process with no transform active', async () => {
    serve(['obs_run_enter']);
    const { runtime, health } = await start();
    await runtime.pollNow();
    runtime.tickNow();
    expect(health.records).toContainEqual(
      expect.objectContaining({ key: 'process:transform', code: 'no_transform_active', observationId: '' })
    );
  });

  it('reports no transform active only when no load-time hook is installed', async () => {
    const key = Symbol.for('struct.observations.load-hook/1');
    (globalThis as Record<symbol, unknown>)[key] = { installed: true, nodeVersion: 'v24.13.1', include: [], exclude: [] };
    try {
      serve(['obs_run_enter']);
      const { runtime, health } = await start();
      await runtime.pollNow();
      runtime.tickNow();
      expect(health.records.filter((r) => r.key === 'process:transform')).toEqual([]);
    } finally {
      delete (globalThis as Record<symbol, unknown>)[key];
    }
  });

  it('reports a definition whose loaded module the transform left unguarded as unsupported, not pending', async () => {
    // What the load-time hook registers for a sloppy-mode file: no sites, every function skipped.
    registerUnguardedModule(MODULE, '/app/src/planner.js', [
      { symbol: 'Planner.prototype.run', reason: 'unsupported_capability', detail: 'sloppy_mode', line: 2, column: 2 },
    ]);
    serve(['obs_run_return']);
    const { runtime, health } = await start();
    await runtime.pollNow();
    runtime.tickNow();
    expect(health.records).toContainEqual(
      expect.objectContaining({
        key: 'binding:obs_run_return',
        code: 'unsupported_capability',
        reason: 'incompatible',
        observationId: 'obs_run_return',
      })
    );
    expect(health.records.some((r) => r.code === 'pending_import')).toBe(false);
    expect(health.records.filter((r) => r.key === 'process:transform')).toEqual([]);
  });

  it('reports a selected definition the core could not bind because its records carry no encodings', async () => {
    api.serve(
      records.map((entry) => {
        const { encodings: _dropped, ...record } = entry.record;
        return { ...entry, record } as unknown as typeof entry;
      }),
      [{ id: 'obs_run_return', definitions: [definitionId('obs_run_return')], enabled: true }]
    );
    const { Planner } = loadPlanner();
    const { runtime, health } = await start();
    await runtime.pollNow();
    runtime.tickNow();
    expect(health.records).toContainEqual(
      expect.objectContaining({
        key: 'binding:obs_run_return',
        code: 'encoding_missing',
        reason: 'incompatible',
        observationId: 'obs_run_return',
      })
    );
    new Planner('a').run(2, {});
    expect(await delivered()).toEqual([]);
  });

  it('tries a valid second offer when the first cannot bind its encoding', async () => {
    const first = definitionId('obs_run_enter');
    const second = definitionId('obs_run_return');
    api.serve(records.map((entry) => entry.record.artifact.definition_id !== first
      ? entry
      : { ...entry, record: { ...entry.record, encodings: [] } }),
    [{ id: 'observed', definitions: [first, second] }]);
    const { Planner } = loadPlanner();
    const { runtime, health } = await start();
    await runtime.pollNow();
    runtime.tickNow();
    expect(runtime.coreHealth()?.selections[0]).toMatchObject({
      outcome: 'selected', unbound: null,
      candidates: [{ state: 'incompatible', code: 'encoding_missing' }, { state: 'selected' }],
    });
    expect(health.records.some(record => record.key === 'binding:observed')).toBe(false);
    new Planner('a').run(2, {});
    expect((await delivered()).map(event => event.event)).toEqual(['planner.run.result']);
  });

  it("reports the load-time entry's refusal as the reason no transform is active", async () => {
    const key = Symbol.for('struct.observations.load-hook/1');
    (globalThis as Record<symbol, unknown>)[key] = {
      installed: false,
      reason: 'unsupported_node',
      nodeVersion: 'v22.15.0',
      message: 'Node 22 has no load-time transform',
    };
    try {
      serve(['obs_run_enter']);
      const { runtime, health } = await start();
      await runtime.pollNow();
      runtime.tickNow();
      expect(health.records).toContainEqual(
        expect.objectContaining({ key: 'process:transform', code: 'unsupported_node', reason: 'incompatible' })
      );
    } finally {
      delete (globalThis as Record<symbol, unknown>)[key];
    }
  });

  it('starts from struct.init() with a runtime key, flushes with struct.flush(), and stops at shutdown', async () => {
    const { StructSDK } = await import('../../src/core.js');
    const { registeredRoleForTests } = await import('../../src/flush.js');
    const sdk = new StructSDK();
    sdk.init({ ingestKey: 'sk-runtime-test', endpoint: api.url, apiUrl: api.url, serviceName: SERVICE, environment: ENVIRONMENT });
    const started = (sdk as unknown as { _observations?: ObservationsRuntime })._observations;
    expect(started).toBeDefined();
    runtime = started;
    expect(registeredRoleForTests(started!)).toBe('observations');
    await started!.ready;
    await started!.pollNow();
    // The capture core ships in the SDK: the client polls with its native identity.
    const config = api.requests.find((r) => r.path === '/api/observations/runtime/config')!;
    expect(config.headers['x-struct-native']).toMatch(/^struct-observation-js\/[^;]+; module=[^;]+$/);
    expect(String(config.headers['x-struct-capabilities'])).toContain('native:node-js');
    await sdk.flush(500);
    await sdk.shutdown(500);
    expect(registeredRoleForTests(started!)).toBeUndefined();
    expect((globalThis as Record<symbol, { owner?: unknown }>)[RUNTIME_SYMBOL]?.owner).toBeUndefined();

    // A pk- ingest key never polls.
    const ingestOnly = new StructSDK();
    ingestOnly.init({ ingestKey: 'pk-test', endpoint: api.url, apiUrl: api.url, serviceName: SERVICE, environment: ENVIRONMENT });
    expect((ingestOnly as unknown as { _observations?: unknown })._observations).toBeUndefined();
    await ingestOnly.shutdown(500);
  });

  it('keeps polling, without capture, while the config route fails, and recovers', async () => {
    serve(['obs_run_return']);
    api.failWith(503);
    const { runtime, health } = await start();
    const { Planner } = loadPlanner();
    await runtime.pollNow();
    expect(runtime.capturingNow).toBe(false);
    runtime.tickNow();
    expect(health.records).toContainEqual(
      expect.objectContaining({ key: 'configuration', reason: 'configuration_unavailable' })
    );
    api.failWith(null);
    await runtime.pollNow();
    new Planner('a').run(2, {});
    expect((await delivered()).length).toBe(1);
  });
});

describe('Observations runtime: result-only synchronous returns', () => {
  const loadLate = (): ((body: () => unknown) => unknown) =>
    evaluate(guard('export function late(body: () => unknown) { return body(); }', 'src/late.ts').code, 'src/late.ts')
      .late as (body: () => unknown) => unknown;

  it('charges the same call cap without holding inputs or opening a core frame', async () => {
    serve(['obs_late_return', 'obs_run_return']);
    const { runtime } = await start({ maxOpenCalls: 1 });
    const late = loadLate();
    const { Planner } = loadPlanner();
    const planner = new Planner('a');
    await runtime.pollNow();
    const value = { total: 42 };
    const traceId = '4bf92f3577b34da6a3ce929d0e0e4736';
    const spanId = '00f067aa0ba902b7';
    const active = trace.setSpanContext(context.active(), { traceId, spanId, traceFlags: TraceFlags.SAMPLED });
    const result = context.with(active, () =>
      late(() => {
        expect(runtime.retained()).toEqual({ invocations: 1, frames: 0 });
        expect(planner.run(5, {})).toEqual({ total: 10 });
        expect(late(() => 8)).toBe(8);
        expect(runtime.retained()).toEqual({ invocations: 1, frames: 0 });
        return value;
      })
    );
    expect(result).toBe(value);
    expect(() => late(() => { throw new Error('app throw'); })).toThrow('app throw');
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
    expect(await delivered()).toMatchObject([{ event: 'late.result', trace_id: traceId, span_id: spanId, fields: {
      'late.total': { int: '42' },
    } }]);
  });

  it('counts a return counter without an entry frame, as the generic path counts it', async () => {
    type Point = { metric: string; value: Record<string, unknown> };
    const runs: { held: unknown; sum: unknown }[] = [];
    for (const selection of [['obs_late_count'], ['obs_late_count', 'obs_late_return']]) {
      serve(selection);
      const { runtime } = await start();
      const late = loadLate();
      await runtime.pollNow();
      let held: unknown;
      for (let i = 0; i < 5; i++) {
        const value = { total: i };
        expect(late(() => {
          held = runtime.retained();
          return value;
        })).toBe(value);
      }
      expect(() => late(() => { throw new Error('app throw'); })).toThrow('app throw');
      expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
      await runtime.forceFlush();
      runtime.tickNow();
      await runtime.forceFlush();
      const points = api.batches.flatMap((batch) => decodeAll(batch, records).metrics) as Point[];
      api.batches.length = 0;
      runs.push({ held, sum: points.find((p) => p.metric === 'late.calls')?.value.sum });
      runtime.stop();
    }
    // Alone on its site the counter takes the terminal admission; beside an event binding it keeps a frame.
    expect(runs).toEqual([{ held: { invocations: 1, frames: 0 }, sum: '5' }, { held: { invocations: 1, frames: 1 }, sum: '5' }]);
  });

  it.each([['obs_late_mix'], ['obs_late_const']])('records %s on the terminal path as the general path records it', async (id) => {
    let trapped = 0;
    const getter = Object.defineProperty({ category: 'a' }, 'amount', { enumerable: true, get: () => { trapped++; return 9; } });
    const proxy = new Proxy({ amount: 7, category: 'a' }, {
      get: () => { trapped++; return 7; },
      getOwnPropertyDescriptor: () => { trapped++; return undefined; },
    });
    const inputs: unknown[] = [
      { amount: 4, category: 'a' }, { amount: 2, category: 'b' }, { amount: 5, category: 'a' },
      { category: 'a' }, { amount: 1, category: null }, getter, proxy, 3,
    ];
    const runs: unknown[] = [];
    // Alone on its site the binding takes the terminal admission; beside a sibling it keeps the general path.
    for (const selection of [[id], [id, 'obs_late_return']]) {
      serve(selection);
      const { runtime } = await start();
      const late = loadLate();
      await runtime.pollNow();
      let held: unknown;
      for (const value of inputs) {
        expect(late(() => {
          held = runtime.retained();
          return value;
        })).toBe(value);
      }
      expect(() => late(() => { throw new Error('app throw'); })).toThrow('app throw');
      expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
      await runtime.forceFlush();
      runtime.tickNow();
      await runtime.forceFlush();
      const decoded = api.batches.map((batch) => decodeAll(batch, records));
      api.batches.length = 0;
      const sorted = (rows: unknown[]) => rows.map((row) => JSON.stringify(row)).sort();
      runs.push({
        frames: (held as { frames: number }).frames,
        metrics: sorted(decoded.flatMap((d) => d.metrics as { metric: string; value: unknown; attributes: unknown }[])
          .filter((p) => p.metric.startsWith('late.'))
          .map(({ metric, value, attributes }) => ({ metric, value, attributes }))),
        events: sorted(decoded.flatMap((d) => d.events as { event: string; fields: unknown }[])
          .filter((e) => e.event === 'late.mix').map(({ fields }) => fields)),
      });
      runtime.stop();
    }
    expect(trapped).toBe(0);
    expect(runs[0]).toMatchObject({ frames: 0 });
    expect(runs[1]).toMatchObject({ frames: 1 });
    expect({ ...(runs[0] as object), frames: null }).toEqual({ ...(runs[1] as object), frames: null });
    expect((runs[0] as { metrics: unknown[] }).metrics.length).toBeGreaterThan(0);
  });

  it('keeps its record queue bounded while the queue never empties', async () => {
    serve(['obs_late_return']);
    const { runtime } = await start();
    const late = loadLate();
    await runtime.pollNow();
    const core = Reflect.get(runtime, 'core') as Core;
    Reflect.set(core, 'batchRecords', 100);
    let next = 0;
    const call = () => late(() => ({ total: next++ }));
    for (let i = 0; i < 200; i++) call();
    const drained: number[] = [];
    let largest = 0;
    for (let round = 0; round < 120; round++) {
      for (let i = 0; i < 100; i++) call();
      const bytes = core.drain();
      expect(bytes).not.toBeNull();
      if (round % 20 === 0) drained.push(...(decodeAll(bytes!, records).events as { fields: { 'late.total': { int: string } } }[]).map((e) => Number(e.fields['late.total'].int)));
      const slots = Object.keys(Reflect.get(core, 'queue') as object).length;
      if (slots > largest) largest = slots;
    }
    const head = Reflect.get(core, 'queueHead') as number;
    const tail = Reflect.get(core, 'queueTail') as number;
    expect(tail - head).toBe(200);
    expect(largest).toBeLessThanOrEqual(4096 + 300);
    const charges = Reflect.get(core, 'queueCharges') as Record<number, number>;
    let charged = 0;
    for (let i = head; i < tail; i++) charged += charges[i];
    expect(Reflect.get(core, 'queueBytes')).toBe(charged);
    // First in, first out across every compaction.
    for (let i = 1; i < drained.length; i++) expect(drained[i]).toBeGreaterThan(drained[i - 1]);
    runtime.stop();
  });

  it('does not make terminal reads after expiry, and a successful poll admits new calls', async () => {
    serve(['obs_late_return']);
    const time = manualClocks();
    let reads = 0;
    const { runtime } = await start({ clocks: time.clocks, traceContext: () => { reads++; return null; } });
    const late = loadLate();
    await runtime.pollNow();
    const value = { total: 9 };
    expect(late(() => {
      time.monotonic += 10_001;
      return value;
    })).toBe(value);
    expect(runtime.capturingNow).toBe(false);
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
    expect(reads).toBe(0);
    expect(await delivered()).toEqual([]);
    await runtime.pollNow();
    expect(late(() => value)).toBe(value);
    expect(reads).toBe(1);
    expect(await delivered()).toMatchObject([{ event: 'late.result', fields: { 'late.total': { int: '9' } } }]);
  });

  it('contains ten core faults at the terminal boundary', async () => {
    serve(['obs_late_return']);
    const { runtime, health } = await start();
    const late = loadLate();
    await runtime.pollNow();
    const value = { total: 29 };
    const core = (runtime as unknown as { core: Core }).core;
    let failures = 0;
    core.terminal = () => {
      failures++;
      throw new Error('terminal failed');
    };
    for (let i = 0; i < 10; i++) {
      expect(runtime.capturingNow).toBe(true);
      expect(late(() => value)).toBe(value);
      expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
    }
    expect(runtime.capturingNow).toBe(false);
    expect(late(() => value)).toBe(value);
    expect(failures).toBe(10);
    expect(await delivered()).toEqual([]);
    expect(health.records.filter((r) => r.key === 'process:core')).toEqual([
      expect.objectContaining({ code: 'repeated_faults', reason: 'installation_failed' }),
    ]);
  });

  it('defers a flush from terminal trace lookup and stops new capture', async () => {
    serve(['obs_late_return']);
    let beginShutdown: (() => void) | undefined;
    let traces = 0;
    const { runtime, health } = await start({ traceContext: () => {
      traces++;
      const begin = beginShutdown;
      beginShutdown = undefined;
      begin?.();
      return null;
    } });
    const late = loadLate();
    await runtime.pollNow();
    late(() => ({ total: 2 }));
    const result = { total: 4 };
    const during = { total: 7 };
    let flushed: Promise<void> | undefined;
    beginShutdown = () => {
      expect(late(() => during)).toBe(during);
      runtime.quiesce();
      flushed = runtime.forceFlush();
    };
    expect(late(() => result)).toBe(result);
    expect(flushed).toBeDefined();
    await flushed;
    expect(late(() => ({ total: 8 }))).toEqual({ total: 8 });
    expect(traces).toBe(2);
    expect(runtime.capturingNow).toBe(false);
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
    const events = api.batches.flatMap((batch) => decode(batch, records));
    expect(events.map((event) => event.fields['late.total'])).toEqual([{ int: '2' }, { int: '4' }]);
    expect(health.records.some((r) => r.key === 'process:core')).toBe(false);
  });
});

/** Gates the `awaited` mode waits on: `open(n)` makes one, `release(n, value)` resolves it. */
function gates(): { open(n: number): void; release(n: number, value: unknown): void; fail(n: number, reason: unknown): void } {
  const holder = globalThis as any;
  holder.__gates = {};
  const resolvers = new Map<number, [(value: unknown) => void, (reason: unknown) => void]>();
  return {
    open(n) {
      holder.__gates[n] = new Promise((resolve, reject) => resolvers.set(n, [resolve, reject]));
    },
    release(n, value) {
      resolvers.get(n)?.[0](value);
    },
    fail(n, reason) {
      resolvers.get(n)?.[1](reason);
    },
  };
}

describe('Observations runtime: open calls', () => {
  it('keeps the same enclosing span on paired events across drains, using it as parent only without valid caller IDs', async () => {
    const parent = { traceId: '4bf92f3577b34da6a3ce929d0e0e4736', spanId: '00f067aa0ba902b7', traceFlags: 0, isRemote: true };
    const other = { traceId: '993641780ba84bc1acc246d8de311158', spanId: '138e3862bf851242', traceFlags: 1, isRemote: false };
    let current: typeof parent | null = null;
    serve(['obs_awaited_pair']);
    const { runtime } = await start({ traceContext: () => current });
    const { fetchPlan } = loadPlanner();
    await runtime.pollNow();
    const gate = gates();
    for (const [before, after] of [[null, null], [parent, null], [parent, other], [{ ...parent, spanId: '0000000000000000' }, null]]) {
      current = before;
      gate.open(7);
      const p = fetchPlan('awaited', 7);
      await runtime.forceFlush();
      const first = api.batches.flatMap((b) => decodeAll(b, records).events);
      expect(first.map((e) => e.event)).toEqual(['fetch.started']);
      expect(api.batches.flatMap((b) => decodeAll(b, records).spans)).toHaveLength(0);
      api.batches.length = 0;
      current = after;
      gate.release(7, 42);
      expect(await p).toBe(42);
      await runtime.forceFlush();
      const last = api.batches.map((b) => decodeAll(b, records));
      const spans = last.flatMap((b) => b.spans);
      const end = last.flatMap((b) => b.events);
      expect(spans).toHaveLength(1);
      expect(end.map((e) => [e.event, e.fields.v])).toEqual([['fetch.returned', { int: '42' }]]);
      const span = spans[0];
      expect(span.span_id).toMatch(/^[a-f0-9]{16}$/);
      expect(span.parent_span_id).toBe(before === parent ? parent.spanId : null);
      for (const [e, caller] of [[first[0], before === parent ? before : null], [end[0], after]] as const) {
        expect([e.trace_id, e.span_id, e.flags, e.enclosing_span_id]).toEqual([
          caller?.traceId ?? span.trace_id, caller?.spanId ?? span.span_id, caller?.traceFlags ?? 1, span.span_id,
        ]);
      }
      api.batches.length = 0;
    }
  });

  it('a call suspended across a runtime restart never ends a later runtime\'s call', async () => {
    serve(['obs_fetch_return']);
    const gate = gates();
    const first = await start();
    const { fetchPlan } = loadPlanner();
    await first.runtime.pollNow();
    gate.open(1);
    gate.open(2);
    const a = fetchPlan('awaited', 1);
    first.runtime.stop();
    const second = await start();
    await second.runtime.pollNow();
    const b = fetchPlan('awaited', 2);
    // A ends first, then B: each gets its own result, and only B's binding captures.
    gate.release(1, 10);
    expect(await a).toBe(10);
    gate.release(2, 20);
    expect(await b).toBe(20);
    const events = await delivered();
    expect(events.map((e) => e.fields['plan.value'])).toEqual([{ int: '20' }]);
    expect(second.runtime.retained()).toEqual({ invocations: 0, frames: 0 });
  });

  it('caps the calls open at once, before holding any value; refused calls run as written', async () => {
    serve(['obs_fetch_return']);
    const gate = gates();
    const { runtime } = await start({ maxOpenCalls: 3 });
    const { fetchPlan } = loadPlanner();
    await runtime.pollNow();
    const calls: Promise<unknown>[] = [];
    for (let n = 1; n <= 5; n++) {
      gate.open(n);
      calls.push(fetchPlan('awaited', n));
    }
    expect(runtime.retained()).toEqual({ invocations: 3, frames: 3 });
    for (let n = 1; n <= 5; n++) gate.release(n, n * 100);
    expect(await Promise.all(calls)).toEqual([100, 200, 300, 400, 500]);
    const events = await delivered();
    expect(events.map((e) => e.fields['plan.value'])).toEqual([{ int: '100' }, { int: '200' }, { int: '300' }]);
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
  });

  it.each(['withdraw', 'expire'] as const)('fences linked span updates on %s and captures a later authorized call', async fence => {
    serve(['link_fence']);
    const time = manualClocks(), gate = gates();
    const { runtime } = await start({ clocks: time.clocks });
    const { fetchPlan } = loadPlanner();
    await runtime.pollNow();
    gate.open(1);
    const held = fetchPlan('awaited', 1);
    if (fence === 'withdraw') {
      api.disable();
      await runtime.pollNow();
    } else time.wall += 10_001;
    gate.release(1, 254);
    expect(await held).toBe(254);
    await runtime.forceFlush();
    expect(api.batches.flatMap(b => decodeAll(b, records).spans)).toEqual([]);
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
    serve(['link_fence']);
    await runtime.pollNow();
    expect(await fetchPlan('plain', 7)).toBe(7);
    await runtime.forceFlush();
    const spans = api.batches.flatMap(b => decodeAll(b, records).spans);
    expect(spans).toHaveLength(1);
    expect(spans[0].links.map(l => l.flags)).toEqual([0x107]);
  });

  it('a call open when configuration expires makes no terminal reads, and releases everything', async () => {
    serve(['obs_fetch_return', 'obs_fetch_unwind']);
    const gate = gates();
    const time = manualClocks();
    const { runtime } = await start({ clocks: time.clocks });
    const { fetchPlan } = loadPlanner();
    await runtime.pollNow();
    let resolveDeferred!: (value: number) => void;
    (globalThis as any).__deferred = new Promise<number>((resolve) => {
      resolveDeferred = resolve;
    });
    gate.open(1);
    gate.open(2);
    const fulfilled = fetchPlan('awaited', 1);
    const rejected = fetchPlan('awaited', 2);
    const reaction = fetchPlan('deferred', 3);
    expect(runtime.retained().frames).toBe(3);
    // Stale: no poll succeeded for over 10 s.
    time.wall += 10_001;
    gate.release(1, 11);
    gate.fail(2, new RangeError('stale'));
    resolveDeferred(33);
    expect(await fulfilled).toBe(11);
    await expect(rejected).rejects.toThrow(RangeError);
    expect(await reaction).toBe(33);
    await new Promise((resolve) => setImmediate(resolve));
    expect(await delivered()).toEqual([]);
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
    // After a refresh, the same configuration captures again.
    await runtime.pollNow();
    expect(await fetchPlan('plain', 4)).toBe(4);
    expect((await delivered()).map((e) => e.fields['plan.value'])).toEqual([{ int: '4' }]);
  });

  it('fences a suspended pair before a late 304 renews it without an intervening call', async () => {
    serve(['obs_fetch_pair']);
    const time = manualClocks();
    const { runtime } = await start({ clocks: time.clocks });
    const { fetchPlan } = loadPlanner();
    const gate = gates();
    await runtime.pollNow();
    gate.open(1);
    const previous = fetchPlan('awaited', 1);
    time.wall += 10_001;
    await runtime.pollNow();
    gate.release(1, 7);
    expect(await previous).toBe(7);
    expect(await delivered()).toEqual([]);
    gate.open(2);
    const live = fetchPlan('awaited', 2);
    gate.release(2, 9);
    expect(await live).toBe(9);
    expect((await delivered()).map(e => e.fields['plan.value'])).toEqual([{ int: '9' }]);
  });

  it('a pair open when the client policy withdraws makes no terminal reads and frees its slot', async () => {
    serve(['obs_fetch_pair']);
    const gate = gates();
    const { runtime } = await start();
    const { fetchPlan } = loadPlanner();
    await runtime.pollNow();
    gate.open(1);
    const open = fetchPlan('awaited', 1);
    expect(runtime.retained().frames).toBe(1);
    api.disable();
    await runtime.pollNow();
    gate.release(1, 7);
    expect(await open).toBe(7);
    expect(await delivered()).toEqual([]);
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
    // Re-enabled, the pair captures again.
    serve(['obs_fetch_pair']);
    await runtime.pollNow();
    gate.open(2);
    const again = fetchPlan('awaited', 2);
    gate.release(2, 8);
    expect(await again).toBe(8);
    const events = await delivered();
    expect(events.map((e) => [e.event, e.fields['plan.value'], e.fields['plan.n']])).toEqual([
      ['plan.pair.finished', { int: '8' }, { int: '2' }],
    ]);
  });
});

describe('Observations runtime: lazy registry', () => {
  it('adopts a version 2 registry whose records are held through WeakRefs, and hands them back the same way', async () => {
    serve(['obs_run_return']);
    const { Planner } = loadPlanner();
    // The header made the registry: version 2, records held through WeakRefs.
    const registry = (globalThis as Record<symbol, { v: number; modules: unknown[] }>)[RUNTIME_SYMBOL];
    expect(registry.v).toBe(2);
    expect(registry.modules.length).toBeGreaterThan(0);
    expect(registry.modules.every((entry) => entry instanceof WeakRef)).toBe(true);
    const first = await start();
    await first.runtime.pollNow();
    new Planner('a').run(2, {});
    expect((await delivered()).map((e) => e.event)).toEqual(['planner.run.result']);
    first.runtime.stop();
    expect(registry.modules.every((entry) => entry instanceof WeakRef)).toBe(true);
    // A later runtime adopts them again.
    const second = await start();
    await second.runtime.pollNow();
    new Planner('b').run(3, {});
    expect((await delivered()).map((e) => e.fields['planner.total'])).toEqual([{ int: '6' }]);
  });

  it('adopts WeakRef entries without running a WeakRef[Symbol.hasInstance] the app adds after load', async () => {
    serve(['obs_run_return']);
    const { Planner } = loadPlanner();
    const registry = (globalThis as Record<symbol, { modules: unknown[] }>)[RUNTIME_SYMBOL];
    expect(registry.modules.some((entry) => entry instanceof WeakRef)).toBe(true);
    let calls = 0;
    Object.defineProperty(WeakRef, Symbol.hasInstance, {
      configurable: true,
      writable: true,
      value: () => {
        calls++;
        throw new Error('replaced WeakRef[Symbol.hasInstance]');
      },
    });
    let started: Awaited<ReturnType<typeof start>> | undefined;
    try {
      started = await start();
      await started.runtime.pollNow();
    } finally {
      delete (WeakRef as unknown as Record<symbol, unknown>)[Symbol.hasInstance];
    }
    expect(calls).toBe(0);
    // The adopted module binds and captures, with its result unchanged.
    expect(new Planner('a').run(2, {})).toEqual({ total: 4 });
    expect((await delivered()).map((e) => e.fields['planner.total'])).toEqual([{ int: '4' }]);
    started!.runtime.stop();
  });

  it('creates a registry in the header\'s shape, with no function, for modules that load after the runtime stops', async () => {
    delete (globalThis as Record<symbol, unknown>)[RUNTIME_SYMBOL];
    const { runtime } = await start();
    runtime.stop();
    const registry = (globalThis as Record<symbol, Record<string, unknown>>)[RUNTIME_SYMBOL];
    expect(registry.v).toBe(2);
    expect(Array.isArray(registry.modules)).toBe(true);
    expect(Object.getPrototypeOf(registry.skipped)).toBeNull();
    expect(Object.values(registry).some((value) => typeof value === 'function')).toBe(false);
  });

  it('registers a module known only from the skipped map, so its skip reason reaches the core', async () => {
    serve(['obs_run_return']);
    const registry = (globalThis as Record<symbol, Record<string, unknown>>)[RUNTIME_SYMBOL] ?? {
      v: 2,
      modules: [],
    };
    (globalThis as Record<symbol, unknown>)[RUNTIME_SYMBOL] = registry;
    registry.skipped = {
      __proto__: null,
      'acme.only_skipped': {
        id: 'acme.only_skipped',
        file: '/app/only_skipped.ts',
        skipped: [{ symbol: 'legacy', reason: 'unsupported_capability' }],
      },
    };
    const { runtime } = await start();
    const records = (runtime as unknown as { modules: { id: string; sites: unknown[]; skipped: unknown[] }[] }).modules;
    const record = records.find((entry) => entry.id === 'acme.only_skipped');
    expect(record?.sites).toEqual([]);
    expect(record?.skipped).toEqual([{ symbol: 'legacy', reason: 'unsupported_capability' }]);
  });
});

describe('Observations runtime: shutdown', () => {
  it('stops capture and polling before waiting for delivery, and ends the runtime at the deadline', async () => {
    const { StructSDK } = await import('../../src/core.js');
    const sdk = new StructSDK();
    sdk.init({ ingestKey: 'sk-runtime-test', endpoint: api.url, apiUrl: api.url, serviceName: SERVICE, environment: ENVIRONMENT });
    const started = (sdk as unknown as { _observations?: ObservationsRuntime })._observations!;
    runtime = started;
    await started.ready;
    // A delivery that never finishes.
    started.forceFlush = () => new Promise<void>(() => undefined);
    const shutdown = sdk.shutdown(100);
    expect(started.quiescedNow).toBe(true);
    expect(started.capturingNow).toBe(false);
    await shutdown;
    expect(started.stoppedNow).toBe(true);
  });
});

describe('Observations runtime: ownership and startup', () => {
  it('stop closes the frames of calls and returned promises still open, and their later endings change nothing', async () => {
    serve(['obs_fetch_return']);
    const gate = gates();
    const { runtime } = await start();
    const { fetchPlan } = loadPlanner();
    await runtime.pollNow();
    gate.open(1);
    const suspended = fetchPlan('awaited', 1);
    let fulfil!: (value: unknown) => void;
    (globalThis as any).__deferred = new Promise((resolve) => (fulfil = resolve));
    const returned = fetchPlan('deferred', 2);
    expect(runtime.retained().frames).toBeGreaterThan(0);
    runtime.stop();
    // Nothing is held once the runtime stops, before either call ends.
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
    gate.release(1, 10);
    fulfil(20);
    expect(await suspended).toBe(10);
    expect(await returned).toBe(20);
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
  });

  it('a call suspended across a restart through a second entry-module import never ends the new runtime\'s call', async () => {
    serve(['obs_fetch_return']);
    const gate = gates();
    const first = await start();
    const { fetchPlan } = loadPlanner();
    await first.runtime.pollNow();
    gate.open(1);
    gate.open(2);
    const a = fetchPlan('awaited', 1);
    first.runtime.stop();
    // A second entry-module import shares runtime.js; packed edge checks cover ESM/CommonJS handoff.
    const copy = (await import('../../src/observations/runtime/index.js?copy=other')) as typeof import('../../src/observations/runtime/index.js');
    const health = healthLogger();
    const started = copy.startObservations({
      apiKey: 'sk-runtime-test',
      apiUrl: api.url,
      endpoint: api.url,
      service: SERVICE,
      environment: ENVIRONMENT,
      resource: {},
      sdkVersion: '0.0.0-dev.1',
      logger: () => health.logger,
      env: {},
      intervalMs: 60_000,
    });
    if (!('runtime' in started)) throw new Error(started.notStarted);
    const other = started.runtime as unknown as ObservationsRuntime;
    try {
      await other.ready;
      await other.pollNow();
      const b = fetchPlan('awaited', 2);
      gate.release(1, 10);
      expect(await a).toBe(10);
      gate.release(2, 20);
      expect(await b).toBe(20);
      await other.forceFlush();
      const events = api.batches.flatMap((batch) => decode(batch, records));
      api.batches.length = 0;
      expect(events.map((e) => e.fields['plan.value'])).toEqual([{ int: '20' }]);
      expect(other.retained()).toEqual({ invocations: 0, frames: 0 });
    } finally {
      other.stop();
    }
  });

  it('a core that fails to start, with a logger that throws, still polls and never rejects', async () => {
    serve(['obs_run_return']);
    const unhandled: unknown[] = [];
    const listen = (reason: unknown): void => {
      unhandled.push(reason);
    };
    process.on('unhandledRejection', listen);
    const configure = failConfigure();
    try {
      const { runtime } = await start({
        log: () => {
          throw new Error('console.warn replaced by the app');
        },
      });
      await runtime.ready;
      await runtime.pollNow();
      await new Promise((resolve) => setImmediate(resolve));
    } finally {
      configure.restore();
      process.off('unhandledRejection', listen);
    }
    expect(unhandled).toEqual([]);
    const config = api.requests.find((r) => r.path === '/api/observations/runtime/config')!;
    expect(config.headers['x-struct-native']).toBeUndefined();
  });

  it('a second StructSDK gets no runtime, and shutting it down leaves the first one\'s running', async () => {
    const { StructSDK } = await import('../../src/core.js');
    const { registeredRoleForTests } = await import('../../src/flush.js');
    const owner = new StructSDK();
    owner.init({ ingestKey: 'sk-runtime-test', endpoint: api.url, apiUrl: api.url, serviceName: SERVICE, environment: ENVIRONMENT });
    const second = new StructSDK();
    second.init({ ingestKey: 'sk-other', endpoint: api.url, apiUrl: api.url, serviceName: 'other', environment: ENVIRONMENT });
    const running = (owner as unknown as { _observations?: ObservationsRuntime })._observations!;
    runtime = running;
    expect((second as unknown as { _observations?: unknown })._observations).toBeUndefined();
    await second.shutdown(200);
    expect(running.stoppedNow).toBe(false);
    expect(registeredRoleForTests(running)).toBe('observations');
    await owner.shutdown(200);
    expect(running.stoppedNow).toBe(true);
  });

  it('shutdown that begins while the core compiles starts no polling and no capture', async () => {
    serve(['obs_run_return']);
    const health = healthLogger();
    const started = startObservations({
      apiKey: 'sk-runtime-test',
      apiUrl: api.url,
      endpoint: api.url,
      service: SERVICE,
      environment: ENVIRONMENT,
      resource: {},
      sdkVersion: '0.0.0-dev.1',
      logger: () => health.logger,
      env: {},
      random: () => 0,
      intervalMs: 20,
    });
    if (!('runtime' in started)) throw new Error(started.notStarted);
    runtime = started.runtime;
    started.runtime.quiesce();
    await started.runtime.ready;
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(api.requests.filter((r) => r.path === '/api/observations/runtime/config')).toEqual([]);
    expect(started.runtime.capturingNow).toBe(false);
  });
});

describe('Observations runtime: calls open across a change', () => {
  it('calls open when shutdown begins capture nothing more, and release everything', async () => {
    serve(['obs_fetch_return', 'obs_fetch_unwind']);
    const gate = gates();
    const { runtime } = await start();
    const { fetchPlan } = loadPlanner();
    await runtime.pollNow();
    let resolveDeferred!: (value: number) => void;
    (globalThis as any).__deferred = new Promise<number>((resolve) => {
      resolveDeferred = resolve;
    });
    gate.open(1);
    gate.open(2);
    const fulfilled = fetchPlan('awaited', 1);
    const rejected = fetchPlan('awaited', 2);
    const settled = fetchPlan('deferred', 3);
    runtime.quiesce();
    gate.release(1, 11);
    gate.fail(2, new RangeError('late'));
    resolveDeferred(33);
    expect(await fulfilled).toBe(11);
    await expect(rejected).rejects.toThrow(RangeError);
    expect(await settled).toBe(33);
    await new Promise((resolve) => setImmediate(resolve));
    expect(await delivered()).toEqual([]);
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
  });

  it('a call open across expiry and renewal reports nothing for the restored binding', async () => {
    serve(['obs_fetch_return', 'obs_fetch_pair']);
    const gate = gates();
    const time = manualClocks();
    const { runtime } = await start({ clocks: time.clocks });
    const { fetchPlan } = loadPlanner();
    await runtime.pollNow();
    gate.open(1);
    gate.open(2);
    const fulfilled = fetchPlan('awaited', 1);
    const rejected = fetchPlan('awaited', 2);
    time.wall += 10_001;
    runtime.tickNow(); // Expired: every binding goes.
    await runtime.pollNow(); // Renewed before the calls end: the same configuration again.
    gate.release(1, 5);
    gate.fail(2, new RangeError('after renewal'));
    expect(await fulfilled).toBe(5);
    await expect(rejected).rejects.toThrow(RangeError);
    expect(await delivered()).toEqual([]);
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
    // A call entered after the renewal captures.
    expect(await fetchPlan('plain', 6)).toBe(6);
    const events = await delivered();
    expect(events.map((e) => e.event).sort()).toEqual(['plan.fetch.result', 'plan.pair.finished']);
  });

  it('a pair open across withdrawal and re-enable reports nothing for it', async () => {
    serve(['obs_fetch_pair']);
    const gate = gates();
    const { runtime } = await start();
    const { fetchPlan } = loadPlanner();
    await runtime.pollNow();
    gate.open(1);
    const open = fetchPlan('awaited', 1);
    api.disable();
    await runtime.pollNow();
    serve(['obs_fetch_pair']);
    await runtime.pollNow();
    gate.release(1, 9);
    expect(await open).toBe(9);
    expect(await delivered()).toEqual([]);
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
  });
});

describe('Observations runtime: configuration failures', () => {
  const shortDeadlines: typeof nodeHttp = (request) => nodeHttp({ ...request, timeoutMs: Math.min(request.timeoutMs, 300) });

  it.each(['wrong_scope', 'damaged', 'short', 'oversized', 'stall'] as const)(
    'keeps the held configuration through a %s answer, fails closed once stale, and recovers',
    async (kind) => {
      serve(['obs_run_return']);
      const time = manualClocks();
      const { runtime, health } = await start({ clocks: time.clocks, send: shortDeadlines });
      const { Planner } = loadPlanner();
      await runtime.pollNow();
      const planner = new Planner('a');
      if (kind === 'damaged' || kind === 'short') serve(['obs_run_return']); // a new artifact
      api.fault(kind);
      await runtime.pollNow();
      // The held configuration stays in force while fresh: nothing half-applied.
      planner.run(1, {});
      expect((await delivered()).map((e) => e.event)).toEqual(['planner.run.result']);
      runtime.tickNow();
      expect(health.records).toContainEqual(expect.objectContaining({ key: 'configuration' }));
      expect(await api.openConnections()).toBe(0);
      // Stale after 10 s: capture stops.
      time.wall += 10_001;
      planner.run(2, {});
      expect(await delivered()).toEqual([]);
      // A valid answer brings it back.
      api.fault(null);
      await runtime.pollNow();
      planner.run(3, {});
      expect((await delivered()).map((e) => e.fields['planner.total'])).toEqual([{ int: '6' }]);
    }
  );
});

describe('Observations runtime: review round three', () => {
  it('a clock that throws after a call entered still releases the call, and the app sees its value', async () => {
    serve(['obs_fetch_return', 'obs_fetch_pair']);
    const gate = gates();
    let broken = false;
    let wall = 1_000_000;
    const clocks = {
      wall: () => {
        if (broken) throw new Error('performance.now replaced');
        return wall;
      },
      monotonic: () => {
        if (broken) throw new Error('performance.now replaced');
        return wall;
      },
    };
    const { runtime } = await start({ clocks });
    const { fetchPlan } = loadPlanner();
    await runtime.pollNow();
    let resolveDeferred!: (value: number) => void;
    (globalThis as any).__deferred = new Promise<number>((resolve) => {
      resolveDeferred = resolve;
    });
    gate.open(1);
    gate.open(2);
    const fulfilled = fetchPlan('awaited', 1);
    const rejected = fetchPlan('awaited', 2);
    const settled = fetchPlan('deferred', 3);
    broken = true;
    gate.release(1, 11);
    gate.fail(2, new RangeError('late'));
    resolveDeferred(33);
    expect(await fulfilled).toBe(11);
    await expect(rejected).rejects.toThrow(RangeError);
    expect(await settled).toBe(33);
    await new Promise((resolve) => setImmediate(resolve));
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
    // Capture stays off while the clock can't be read.
    expect(await fetchPlan('plain', 4)).toBe(4);
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
    wall += 1;
    broken = false;
  });

  it('expires on a wall clock moved back between checks, even above the renewal time', async () => {
    const { Freshness } = await import('../../src/observations/runtime/freshness.js');
    let wall = 100_000;
    let mono = 0;
    const freshness = new Freshness({ wall: () => wall, monotonic: () => mono });
    freshness.renew();
    wall = 106_000;
    mono = 6_000;
    expect(freshness.fresh()).toBe(true);
    wall = 105_000;
    expect(freshness.fresh()).toBe(false);
    wall = 106_500;
    expect(freshness.fresh()).toBe(false);
    freshness.renew();
    expect(freshness.fresh()).toBe(true);
  });

  it('keeps one record per module ID across reloads, and a changed reload stays dormant', async () => {
    serve(['obs_run_return']);
    const { runtime, health } = await start();
    await runtime.pollNow();
    const registry = (globalThis as Record<symbol, { module: (...args: unknown[]) => { slots: number[] } | undefined }>)[
      RUNTIME_SYMBOL
    ];
    const sites = [{ symbol: 'reloadable', line: 1, column: 0, params: ['n'], async: false, kind: 'function' }];
    const first = registry.module('@acme/agent/src/reloadable.cjs', '/app/src/reloadable.cjs', sites, []);
    for (let i = 0; i < 50; i++) {
      // A cleared require cache: the same file loads again.
      expect(registry.module('@acme/agent/src/reloadable.cjs', '/app/src/reloadable.cjs', sites, [])).toBe(first);
    }
    const changed = [{ ...sites[0], line: 2 }];
    expect(registry.module('@acme/agent/src/reloadable.cjs', '/app/src/reloadable.cjs', changed, [])).toBeUndefined();
    const records = (runtime as unknown as { modules: unknown[] }).modules;
    expect(records.filter((record) => (record as { id: string }).id === '@acme/agent/src/reloadable.cjs')).toHaveLength(1);
    // The distinct configured target still binds and captures.
    const { Planner } = loadPlanner();
    new Planner('a').run(2, {});
    expect((await delivered()).map((e) => e.event)).toEqual(['planner.run.result']);
    runtime.tickNow();
    expect(health.records).toContainEqual(
      expect.objectContaining({ key: 'transform:/app/src/reloadable.cjs', code: 'duplicate_module' })
    );
  });

  it('a successful start after a core failure ends the shared core condition', async () => {
    serve(['obs_run_return']);
    const configure = failConfigure();
    const failed = await start().finally(() => configure.restore());
    await failed.runtime.pollNow();
    failed.runtime.tickNow();
    expect(failed.health.records).toContainEqual(expect.objectContaining({ key: 'process:core', reason: 'installation_failed' }));
    failed.runtime.stop();
    const { runtime, health } = await start();
    await runtime.pollNow();
    runtime.tickNow();
    const core = health.records.filter((r) => r.key === 'process:core');
    expect(core.at(-1)).toMatchObject({ reason: 'recovered' });
  });

  it('a restart where every adopted site fits ends the shared guard-cap condition', async () => {
    serve(['obs_run_return']);
    loadPlanner();
    const capped = await start({ maxGuardedSites: 1 });
    await capped.runtime.pollNow();
    capped.runtime.tickNow();
    expect(capped.health.records).toContainEqual(
      expect.objectContaining({ key: 'process:guard_cap', code: 'guard_cap_exceeded' })
    );
    capped.runtime.stop();
    const { runtime, health } = await start();
    await runtime.pollNow();
    runtime.tickNow();
    expect(health.records.filter((r) => r.key === 'process:guard_cap').at(-1)).toMatchObject({ reason: 'recovered' });
  });

  it('tries a corrected descriptor for the same artifact again, and keeps refusing an unchanged one', async () => {
    serve(['obs_run_return']);
    api.fault('decoded_size');
    const { runtime } = await start();
    await runtime.pollNow();
    expect(runtime.capturingNow).toBe(false);
    const artifactRequests = (): number => api.requests.filter((r) => r.path.startsWith('/api/observations/runtime/artifacts/')).length;
    const before = artifactRequests();
    await runtime.pollNow();
    expect(artifactRequests()).toBe(before);
    api.fault(null);
    await runtime.pollNow();
    expect(runtime.capturingNow).toBe(true);
  });
});

describe('Observations runtime: a core that stops, through real boundaries', () => {
  const lastConfig = () => [...api.requests].reverse().find((r) => r.path === '/api/observations/runtime/config')!;

  async function activated() {
    serve(['obs_run_return', 'obs_fetch_return']);
    const logs: string[] = [];
    const { runtime, health } = await start({ log: (message: string) => logs.push(message) });
    const { Planner, fetchPlan } = loadPlanner();
    await runtime.pollNow();
    await runtime.pollNow(); // A 304: the client now holds an ETag and a base artifact.
    expect(lastConfig().headers['if-none-match']).toBeDefined();
    expect(lastConfig().headers['x-struct-base-artifact']).toBeDefined();
    expect(lastConfig().headers['x-struct-native']).toBeDefined();
    return { runtime, health, logs, Planner, fetchPlan };
  }

  function expectStopped(runtime: ObservationsRuntime, health: ReturnType<typeof healthLogger>, logs: string[], code: string): void {
    expect(runtime.capturingNow).toBe(false);
    const registry = (globalThis as Record<symbol, { owner?: { modules: { slots: number[] }[] } }>)[RUNTIME_SYMBOL];
    expect(registry.owner!.modules.flatMap((record) => record.slots).every((slot) => slot === 0)).toBe(true);
    runtime.tickNow();
    expect(health.records.filter((r) => r.key === 'process:core')).toEqual([
      expect.objectContaining({ code, reason: 'installation_failed' }),
    ]);
    expect(logs.filter((line) => line.includes('capture core stopped'))).toHaveLength(1);
  }

  it('ten contained faults in the core turn capture off once, and the client drops its native identity', async () => {
    const { runtime, health, logs, Planner, fetchPlan } = await activated();
    const unhandled: unknown[] = [];
    const listen = (reason: unknown): void => {
      unhandled.push(reason);
    };
    process.on('unhandledRejection', listen);
    try {
      const gate = gates();
      gate.open(1);
      // Open before any fault: it entered with capture on.
      const open = fetchPlan('awaited', 1);
      const core = (runtime as unknown as { core: Core }).core;
      const enter = core.enter.bind(core);
      const poison = { poison: true };
      core.enter = (ref, self, args, at) => {
        if (args[1] === poison) throw new Error('core refused');
        return enter(ref, self, args, at);
      };
      const planner = new Planner('a');
      for (let i = 0; i < 9; i++) expect(planner.run(3, poison)).toEqual({ total: 6 });
      expect(runtime.capturingNow).toBe(true);
      // A call that throws, with capture still on, keeps its exception.
      expect(() => planner.run(-1, {})).toThrow(new TypeError('bad plan'));
      expect(planner.run(3, poison)).toEqual({ total: 6 });
      expectStopped(runtime, health, logs, 'repeated_faults');
      // The call open across the stop ends with its own value.
      gate.release(1, 7);
      expect(await open).toBe(7);
      // Calls and ticks don't start capture again.
      for (let i = 0; i < 5; i++) expect(planner.run(2, {})).toEqual({ total: 4 });
      runtime.tickNow();
      await runtime.pollNow();
      expect(runtime.capturingNow).toBe(false);
      const after = lastConfig().headers;
      expect(after['x-struct-native']).toBeUndefined();
      expect(after['x-struct-capabilities'] ?? '').not.toContain('native:node-js');
      expect(after['if-none-match']).toBeUndefined();
      expect(after['x-struct-base-artifact']).toBeUndefined();
      await new Promise((resolve) => setImmediate(resolve));
    } finally {
      process.off('unhandledRejection', listen);
    }
    expect(unhandled).toEqual([]);
  });

});

describe('Observations runtime: review round four', () => {
  it('starts only on the Node lines Observations support', async () => {
    for (const nodeVersion of ['20.19.0', '18.20.4', '23.1.0', '25.0.0', '22.14.0', 'v22.14.9']) {
      const started = startObservations({
        apiKey: 'sk-runtime-test',
        apiUrl: api.url,
        endpoint: api.url,
        service: SERVICE,
        environment: ENVIRONMENT,
        resource: {},
        sdkVersion: '0.0.0-dev.1',
        logger: () => healthLogger().logger,
        env: {},
        nodeVersion,
      });
      expect(started).toEqual({ notStarted: 'unsupported_node' });
    }
    expect(api.requests).toEqual([]);
    // The record's first qualified 22 release starts.
    const { observationsNodeSupported } = await import('../../src/observations/runtime/index.js');
    expect(['22.15.0', 'v22.23.5', '24.0.0', '26.1.0'].map(observationsNodeSupported)).toEqual([true, true, true, true]);
  });

  it('a registry that cannot be installed leaves nothing running, and a later start works', async () => {
    serve(['obs_run_return']);
    const holder = globalThis as Record<symbol, unknown>;
    for (const locked of [
      Object.freeze({ v: 2, modules: [], skipped: { __proto__: null } }),
      Object.defineProperty({ v: 2, modules: [], skipped: { __proto__: null } }, 'module', { value: undefined, configurable: false }),
    ]) {
      holder[RUNTIME_SYMBOL] = locked;
      const started = startObservations({
        apiKey: 'sk-runtime-test',
        apiUrl: api.url,
        endpoint: api.url,
        service: SERVICE,
        environment: ENVIRONMENT,
        resource: {},
        sdkVersion: '0.0.0-dev.1',
        logger: () => healthLogger().logger,
        env: {},
        intervalMs: 20,
      });
      expect(started).toEqual({ notStarted: 'not_started' });
      expect((locked as { owner?: unknown }).owner).toBeUndefined();
      await new Promise((resolve) => setTimeout(resolve, 100));
      expect(api.requests.filter((r) => r.path === '/api/observations/runtime/config')).toEqual([]);
    }
    delete holder[RUNTIME_SYMBOL];
    const { runtime } = await start();
    await runtime.pollNow();
    expect(runtime.capturingNow).toBe(true);
  });

  it('a module evaluated twice before the runtime starts captures through both copies, with one registration', async () => {
    serve(['obs_run_return']);
    const first = loadPlanner();
    const second = loadPlanner(); // A cleared require cache: the same module evaluated again.
    const { runtime } = await start();
    await runtime.pollNow();
    new first.Planner('a').run(2, {});
    new second.Planner('b').run(3, {});
    const totals = (await delivered()).map((e) => e.fields['planner.total']);
    expect(totals).toEqual([{ int: '4' }, { int: '6' }]);
    expect((runtime as unknown as { modules: { id: string }[] }).modules.filter((r) => r.id === MODULE)).toHaveLength(1);
    runtime.stop();
    const records = (globalThis as Record<symbol, { modules: unknown[] }>)[RUNTIME_SYMBOL].modules
      .map((entry) => (entry instanceof WeakRef ? entry.deref() : entry) as { id: string; slots: number[] } | undefined)
      .filter((record) => record?.id === MODULE);
    expect(records).toHaveLength(2);
    expect(records.flatMap((record) => record!.slots).every((slot) => slot === 0)).toBe(true);
  });

  it('reloading the same file across 60 restarts, and 500 times within one runtime, keeps aliases bounded, and the surviving copies keep capturing', async () => {
    serve(['obs_run_return']);
    const src = new URL('../../src/observations/', import.meta.url).pathname;
    const script = `
      import vm from 'node:vm';
      import ts from 'typescript';
      import { readFileSync } from 'node:fs';
      const { transform } = await import(${JSON.stringify(src + 'transform/transform.ts')});
      const { startObservations } = await import(${JSON.stringify(src + 'runtime/index.ts')});
      const guarded = transform(process.env.RUN_SOURCE, { filename: 'src/planner.ts', packageName: '@acme/agent', pathInPackage: 'src/planner.ts' }).code;
      const js = ts.transpileModule(guarded, { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 } }).outputText;
      // The same file evaluated again, as after clearing the require cache.
      const load = () => {
        const module = { exports: {} };
        vm.runInThisContext('(function (exports, module) {' + js + '\\n})', { filename: 'src/planner.ts' })(module.exports, module);
        return module.exports;
      };
      const options = {
        apiKey: 'sk-runtime-test', apiUrl: process.env.RUN_API, endpoint: process.env.RUN_API,
        service: ${JSON.stringify(SERVICE)}, environment: ${JSON.stringify(ENVIRONMENT)}, resource: {}, sdkVersion: '0.0.0-dev.1',
        env: {}, intervalMs: 3_600_000,
      };
      const collect = async () => {
        await new Promise((resolve) => setTimeout(resolve, 0));
        globalThis.gc();
        await new Promise((resolve) => setTimeout(resolve, 0));
        globalThis.gc();
      };
      // The runtime's requests never hold the process: hold it while the test awaits them.
      const hold = setInterval(() => {}, 1000);
      // Binds the package, calls the kept copy and the current one, and delivers their captures.
      const capture = async (runtime, calls) => {
        await runtime.ready;
        await runtime.pollNow();
        const results = calls.map(([copy, limit]) => new copy.Planner('a').run(limit, {}));
        await runtime.forceFlush();
        return results;
      };
      // The first copy is the runtime's kept record for this file; the app keeps using it.
      const canonical = load();
      // An older copy the app keeps too: an alias, held weakly.
      let kept = load();
      let current = load();
      let runtime;
      const samples = [];
      for (let cycle = 1; cycle <= 60; cycle++) {
        // Shutdown, the same file again, and a new runtime, with no event-loop turn in between.
        runtime?.stop();
        current = load();
        runtime = startObservations(options).runtime;
        if (cycle % 20 === 0) {
          await collect();
          const entries = runtime.aliasEntries().flat();
          const live = entries.filter((entry) => (entry instanceof WeakRef ? entry.deref() : entry) !== undefined).length;
          // Stopping prunes what was collected: what it hands back to the lazy registry is all
          // the module metadata that outlives this runtime.
          runtime.stop();
          const handedBack = globalThis[Symbol.for('struct.observations.runtime/1')].modules.length;
          samples.push({ cycle, live, handedBack, weak: entries.every((entry) => entry instanceof WeakRef) });
        }
      }
      // After the restarts and a collection, both surviving copies capture through one runtime.
      runtime = startObservations(options).runtime;
      const afterRestarts = await capture(runtime, [[kept, 2], [current, 3]]);
      // Hot reloads within one runtime, with no stop: 500 more evaluations of the same file.
      const inRuntime = [];
      for (let reload = 1; reload <= 500; reload++) {
        current = load();
        if (reload % 100 === 0) {
          await collect();
          // Reloads share the kept record and add no aliases.
          current = load();
          inRuntime.push({ reload, entries: runtime.aliasEntries().flat().length });
        }
      }
      // The new current copy and the kept one still capture, without a restart.
      const afterReloads = [];
      for (const [copy, limit] of [[kept, 4], [current, 5]]) afterReloads.push(new copy.Planner('a').run(limit, {}));
      await runtime.forceFlush();
      // Releasing the kept older copy: once collected, its alias is gone too.
      const liveAliases = () => runtime.aliasEntries().flat().filter((entry) => (entry instanceof WeakRef ? entry.deref() : entry) !== undefined).length;
      await collect();
      const beforeRelease = liveAliases();
      kept = undefined;
      await collect();
      const afterRelease = liveAliases();
      const lastCapture = new current.Planner('a').run(6, {});
      await runtime.forceFlush();
      // Stopped: nothing captures.
      runtime.stop();
      const afterStop = new current.Planner('a').run(7, {});
      clearInterval(hold);
      const canonicalResult = new canonical.Planner('a').run(1, {});
      console.log('RESULT ' + JSON.stringify({ samples, inRuntime, afterRestarts, afterReloads, beforeRelease, afterRelease, lastCapture, afterStop, canonicalResult }));
    `;
    const child = await new Promise<{ status: number | null; stdout: string; stderr: string }>((resolve) => {
      const proc = spawn(process.execPath, ['--expose-gc', '--import', 'tsx', '--input-type=module', '-e', script], {
        cwd: new URL('../..', import.meta.url).pathname,
        // tsx's shared transform cache can hand a parallel child a half-written entry.
        env: { ...process.env, TSX_DISABLE_CACHE: '1', RUN_SOURCE: PLANNER, RUN_API: api.url },
      });
      let stdout = '';
      let stderr = '';
      proc.stdout.on('data', (chunk: Buffer) => (stdout += chunk.toString()));
      proc.stderr.on('data', (chunk: Buffer) => (stderr += chunk.toString()));
      proc.on('close', (status) => resolve({ status, stdout, stderr }));
    });
    expect(child.status, child.stderr).toBe(0);
    const result = JSON.parse(/^RESULT (.*)$/m.exec(child.stdout)![1]) as {
      samples: { cycle: number; live: number; handedBack: number; weak: boolean }[];
      inRuntime: { reload: number; entries: number }[];
      afterRestarts: unknown[];
      afterReloads: unknown[];
      beforeRelease: number;
      afterRelease: number;
      lastCapture: unknown;
      canonicalResult: unknown;
      afterStop: unknown;
    };
    // Every alias is held weakly, and only copies still referenced stay: the first copy (the
    // runtime's kept record), the retained older one and the current one. Collected
    // copies leave only empty weak references until the next slot write or stop prunes them.
    for (const sample of result.samples) {
      expect(sample.weak, JSON.stringify(sample)).toBe(true);
      expect(sample.live, JSON.stringify(sample)).toBeLessThanOrEqual(2);
      expect(sample.handedBack, JSON.stringify(sample)).toBeLessThanOrEqual(3);
    }
    // Within one runtime, a reload shares the kept record (it adds no alias), so the list holds only
    // the aliases adopted at start, however many reloads come after.
    expect(result.inRuntime).toHaveLength(5);
    for (const sample of result.inRuntime) expect(sample.entries, JSON.stringify(result.inRuntime)).toBeLessThanOrEqual(3);
    // Results unchanged throughout; once the kept copy is released, its alias goes too.
    expect(result.afterRestarts).toEqual([{ total: 4 }, { total: 6 }]);
    expect(result.afterReloads).toEqual([{ total: 8 }, { total: 10 }]);
    // At start this runtime adopted the retained older copy and the previous current one as
    // aliases; the reloads after shared the kept record, and once collected only the retained
    // copy's alias is live. Releasing it leaves none.
    expect(result.beforeRelease).toBe(1);
    expect(result.afterRelease).toBe(0);
    expect(result.canonicalResult).toEqual({ total: 2 });
    expect(result.lastCapture).toEqual({ total: 12 });
    expect(result.afterStop).toEqual({ total: 14 });
    // Exactly the calls made while bound were captured, through the kept copy and the current
    // ones alike, and nothing after stop.
    const totals = api.batches.flatMap((batch) => decode(batch, records)).map((e) => e.fields['planner.total']);
    api.batches.length = 0;
    expect(totals).toEqual([{ int: '4' }, { int: '6' }, { int: '8' }, { int: '10' }, { int: '12' }]);
  }, 180_000);

  it('a flush sends the health conditions reported since the last tick', async () => {
    serve(['obs_run_return']);
    api.failWith(503);
    const { runtime, health } = await start();
    await runtime.pollNow();
    expect(health.records.filter((r) => r.key === 'configuration')).toEqual([]);
    await runtime.forceFlush();
    expect(health.records).toContainEqual(expect.objectContaining({ key: 'configuration', reason: 'configuration_unavailable' }));
  });

  it('a configuration retry that succeeds before the next tick still sends the failure, then the recovery', async () => {
    serve(['obs_run_return']);
    api.failWith(503);
    const { runtime, health } = await start();
    await runtime.pollNow();
    api.failWith(null);
    await runtime.pollNow();
    expect(health.records.filter((r) => r.key === 'configuration')).toEqual([]);
    await runtime.forceFlush();
    expect(health.records.filter((r) => r.key === 'configuration').map((r) => r.reason)).toEqual([
      'configuration_unavailable',
      'recovered',
    ]);
  });
});

describe('Observations runtime: an unhandled rejection, original and guarded', () => {
  // Each run is its own Node process: the original module, or the same module guarded by the
  // transform the load hook and the build step apply, with a runtime bound to the local API.
  const src = new URL('../../src/observations/', import.meta.url).pathname;
  const script = `
    import vm from 'node:vm';
    import ts from 'typescript';
    import { readFileSync } from 'node:fs';
    const { transform } = await import(${JSON.stringify(src + 'transform/transform.ts')});
    const { startObservations } = await import(${JSON.stringify(src + 'runtime/index.ts')});
    const [mode, listen, hooks] = [process.env.RUN_MODE, process.env.RUN_LISTEN === '1', process.env.RUN_HOOKS === '1'];
    if (hooks) {
      (await import('node:async_hooks')).createHook({ init() {} }).enable();
      (await import('node:v8')).promiseHooks?.onInit(() => {});
    }
    let source = process.env.RUN_SOURCE;
    let runtime;
    if (mode === 'guarded') {
      source = transform(source, { filename: 'src/planner.ts', packageName: '@acme/agent', pathInPackage: 'src/planner.ts' }).code;
    }
    const js = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 } }).outputText;
    const module = { exports: {} };
    vm.runInThisContext('(function (exports, module) {' + js + '\\n})', { filename: 'src/planner.ts' })(module.exports, module);
    if (mode === 'guarded') {
      // The runtime's requests never hold the process: hold it while the setup awaits them.
      const hold = setInterval(() => {}, 1000);
      const started = startObservations({
        apiKey: 'sk-runtime-test', apiUrl: process.env.RUN_API, endpoint: process.env.RUN_API,
        service: ${JSON.stringify(SERVICE)}, environment: ${JSON.stringify(ENVIRONMENT)}, resource: {},
        sdkVersion: '0.0.0-dev.1', env: {}, intervalMs: 60_000,
      });
      runtime = started.runtime;
      await runtime.ready;
      await runtime.pollNow();
      clearInterval(hold);
    }
    const rejection = new RangeError('boom');
    globalThis.__rejection = rejection;
    let returned;
    const seen = [];
    if (listen) process.on('unhandledRejection', (reason, promise) => seen.push({ sameReason: reason === rejection, samePromise: promise === returned }));
    returned = module.exports.fetchPlan('reject', 1);
    setTimeout(async () => {
      if (runtime) await runtime.forceFlush();
      console.log('RESULT ' + JSON.stringify(seen));
      runtime?.stop();
    }, 300);

  `;

  function runChild(mode: 'original' | 'guarded', unhandled: 'warn' | 'throw', listen: boolean, hooks: boolean) {
    return new Promise<{ status: number | null; stdout: string; stderr: string }>((resolve) => {
      const child = spawn(
        process.execPath,
        [`--unhandled-rejections=${unhandled}`, '--import', 'tsx', '--input-type=module', '-e', script],
        {
          cwd: new URL('../..', import.meta.url).pathname,
          env: {
            ...process.env,
            // tsx's shared transform cache can hand a parallel child a half-written entry.
            TSX_DISABLE_CACHE: '1',
            RUN_MODE: mode,
            RUN_LISTEN: listen ? '1' : '0',
            RUN_HOOKS: hooks ? '1' : '0',
            RUN_SOURCE: PLANNER,
            RUN_API: api.url,

          },
        }
      );
      let stdout = '';
      let stderr = '';
      child.stdout.on('data', (chunk: Buffer) => (stdout += chunk.toString()));
      child.stderr.on('data', (chunk: Buffer) => (stderr += chunk.toString()));
      child.on('close', (status) => resolve({ status, stdout, stderr }));
    });
  }

  const firstError = (stderr: string): string | undefined => /^(\w*Error): .*$/m.exec(stderr)?.[0];

  it.each([false, true])(
    'reports the original reason for the outer promise, ends the process the same way, and captures the unwind (async hooks %s)',
    async (hooks) => {
      serve(['obs_fetch_unwind']);
      for (const listen of [true, false]) {
        for (const unhandled of ['warn', 'throw'] as const) {
          const original = await runChild('original', unhandled, listen, hooks);
          api.batches.length = 0;
          const guarded = await runChild('guarded', unhandled, listen, hooks);
          const label = `${unhandled}, listener ${listen}`;
          expect(guarded.status, label).toBe(original.status);
          expect(firstError(guarded.stderr), label).toBe(firstError(original.stderr));
          if (listen) {
            // The listener sees one rejection: the original reason, for the promise the call returned.
            expect(original.stdout, label).toContain('RESULT [{"sameReason":true,"samePromise":true}]');
            expect(guarded.stdout, label).toContain('RESULT [{"sameReason":true,"samePromise":true}]');
          }
          if (guarded.status === 0) {
            const events = api.batches.flatMap((batch) => decode(batch, records));
            expect(events.map((e) => [e.event, e.fields['error.message']]), label).toEqual([
              ['plan.fetch.failed', { string: 'boom' }],
            ]);
          }
        }
      }
    },
    120_000
  );
});

describe('Observations runtime: review round five', () => {
  it('a start that fails after installing (a frozen lazy list) leaves nothing running, and a later start works', async () => {
    serve(['obs_run_return']);
    const { Planner } = loadPlanner();
    const holder = globalThis as Record<symbol, { modules: unknown[]; owner?: unknown; module?: unknown }>;
    const registry = holder[RUNTIME_SYMBOL];
    const lazy = registry.modules;
    registry.modules = Object.freeze([...lazy]);
    const started = startObservations({
      apiKey: 'sk-runtime-test',
      apiUrl: api.url,
      endpoint: api.url,
      service: SERVICE,
      environment: ENVIRONMENT,
      resource: {},
      sdkVersion: '0.0.0-dev.1',
      logger: () => healthLogger().logger,
      env: {},
      intervalMs: 20,
    });
    expect(started).toEqual({ notStarted: 'not_started' });
    expect(registry.owner).toBeUndefined();
    expect(registry.module).toBeUndefined();
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(api.requests.filter((r) => r.path === '/api/observations/runtime/config')).toEqual([]);
    // The lazy records are kept, untouched, for the next start.
    expect(registry.modules).toHaveLength(lazy.length);
    registry.modules = [...registry.modules];
    const { runtime } = await start();
    await runtime.pollNow();
    new Planner('a').run(2, {});
    expect((await delivered()).map((e) => e.event)).toEqual(['planner.run.result']);
  });

  it('a reload whose skipped functions changed stays dormant and is reported', async () => {
    const { runtime, health } = await start();
    const registry = (globalThis as Record<symbol, { module: (...args: unknown[]) => unknown }>)[RUNTIME_SYMBOL];
    const sites = [{ symbol: 'run', line: 1, column: 0, params: [], async: false, kind: 'function' }];
    const first = registry.module('@acme/agent/src/legacy.ts', '/app/src/legacy.ts', sites, [
      { symbol: 'legacy', reason: 'unsupported_capability' },
    ]);
    expect(registry.module('@acme/agent/src/legacy.ts', '/app/src/legacy.ts', sites, [{ symbol: 'legacy', reason: 'unsupported_capability' }])).toBe(first);
    expect(registry.module('@acme/agent/src/legacy.ts', '/app/src/legacy.ts', sites, [{ symbol: 'newLegacy', reason: 'unsupported_capability' }])).toBeUndefined();
    runtime.tickNow();
    expect(health.records).toContainEqual(expect.objectContaining({ key: 'transform:/app/src/legacy.ts', code: 'duplicate_module' }));
  });

  it('a sloppy module registered while a runtime runs keeps its reasons for the next runtime', async () => {
    const first = await start();
    registerUnguardedModule(MODULE, '/app/src/planner.js', [
      { symbol: 'Planner.prototype.run', reason: 'unsupported_capability', detail: 'sloppy_mode', line: 2, column: 2 },
    ]);
    first.runtime.stop();
    // The stopped runtime's records are only weakly held; the plain-data reasons stay.
    const registry = (globalThis as Record<symbol, { skipped: Record<string, unknown> }>)[RUNTIME_SYMBOL];
    expect(registry.skipped[MODULE]).toBeDefined();
    registry.modules = [];
    serve(['obs_run_return']);
    const { runtime, health } = await start();
    await runtime.pollNow();
    runtime.tickNow();
    expect(health.records).toContainEqual(
      expect.objectContaining({ key: 'binding:obs_run_return', code: 'unsupported_capability' })
    );
  });
});

describe('Observations runtime: review round six', () => {
  it('reads the active trace through saved built-ins only, whatever the app replaced', async () => {
    serve(['obs_run_return']);
    const { runtime } = await start();
    const { Planner } = loadPlanner();
    await runtime.pollNow();
    const originals = { slice: String.prototype.slice, parseInt: Number.parseInt, isInteger: Number.isInteger };
    let calls = 0;
    const span = trace.setSpanContext(context.active(), {
      traceId: '4bf92f3577b34da6a3ce929d0e0e4736',
      spanId: '00f067aa0ba902b7',
      traceFlags: TraceFlags.SAMPLED,
    });
    let result: unknown;
    try {
      String.prototype.slice = function () {
        calls++;
        throw new Error('replaced slice');
      };
      Number.parseInt = () => {
        calls++;
        throw new Error('replaced parseInt');
      };
      Number.isInteger = () => {
        calls++;
        throw new Error('replaced isInteger');
      };
      result = context.with(span, () => new Planner('a').run(2, {}));
    } finally {
      String.prototype.slice = originals.slice;
      Number.parseInt = originals.parseInt;
      Number.isInteger = originals.isInteger;
    }
    expect(result).toEqual({ total: 4 });
    expect(calls).toBe(0);
    expect(runtime.capturingNow).toBe(true);
    const events = await delivered();
    expect(events.map((e) => [e.event, e.trace_id])).toEqual([['planner.run.result', '4bf92f3577b34da6a3ce929d0e0e4736']]);
  });

  it('ten faults while adopting the lazy modules keep capture off after the core loads', async () => {
    serve(['obs_run_return']);
    // Ten valid records the runtime can't attach to: frozen.
    for (let i = 0; i < 10; i++) loadPlanner();
    const registry = (globalThis as Record<symbol, { modules: unknown[] }>)[RUNTIME_SYMBOL];
    for (const entry of registry.modules) {
      const record = entry instanceof WeakRef ? entry.deref() : entry;
      if (record !== undefined) Object.freeze(record);
    }
    const logs: string[] = [];
    const { runtime, health } = await start({ log: (line: string) => logs.push(line) });
    // A normal module, loaded after the cutoff.
    const { Planner } = loadPlanner();
    await runtime.pollNow();
    expect(runtime.capturingNow).toBe(false);
    const registryNow = (globalThis as Record<symbol, { owner?: { modules: { slots: number[] }[] } }>)[RUNTIME_SYMBOL];
    expect(registryNow.owner!.modules.flatMap((record) => record.slots).every((slot) => slot === 0)).toBe(true);
    const config = [...api.requests].reverse().find((r) => r.path === '/api/observations/runtime/config')!;
    expect(config.headers['x-struct-native']).toBeUndefined();
    expect(new Planner('a').run(2, {})).toEqual({ total: 4 });
    expect(await delivered()).toEqual([]);
    runtime.tickNow();
    expect(health.records).toContainEqual(expect.objectContaining({ key: 'process:core', code: 'repeated_faults' }));
  });
});

describe('Observations runtime: review round seven', () => {
  it('a module that loads during a core call registers when the call ends, and both modules capture', async () => {
    serve(['obs_run_return', 'obs_second_return']);
    let second: Record<string, any> | undefined;
    const { runtime } = await start({
      // The active span's context loads another guarded module, as a lazy OpenTelemetry setup can.
      traceContext: () => {
        second ??= evaluate(guard(SECOND, 'src/second.ts').code, 'src/second.ts');
        return null;
      },
    });
    const { Planner } = loadPlanner();
    await runtime.pollNow();
    expect(new Planner('a').run(2, {})).toEqual({ total: 4 });
    expect(second).toBeDefined();
    expect(second!.second(5)).toBe(6);
    expect(new Planner('b').run(3, {})).toEqual({ total: 6 });
    const events = await delivered();
    expect(events.map((e) => e.event).sort()).toEqual(['planner.run.result', 'planner.run.result', 'second.result']);
    // A 304 poll keeps both bound.
    await runtime.pollNow();
    expect(second!.second(7)).toBe(8);
    new Planner('c').run(1, {});
    expect((await delivered()).map((e) => e.event).sort()).toEqual(['planner.run.result', 'second.result']);
  });

  it('a generator-only module loaded while a runtime runs keeps its skip reason for the next runtime', async () => {
    const first = await start();
    const { gen } = evaluate(guard(GENERATOR_ONLY, 'src/gen.ts').code, 'src/gen.ts');
    first.runtime.stop();
    // Its record is held weakly and nothing keeps it alive: as if collected.
    const registry = (globalThis as Record<symbol, { modules: unknown[]; skipped: Record<string, unknown> }>)[RUNTIME_SYMBOL];
    registry.modules = [];
    expect(registry.skipped['@acme/agent/src/gen.ts']).toBeDefined();
    serve(['obs_gen_return']);
    const { runtime, health } = await start();
    await runtime.pollNow();
    runtime.tickNow();
    expect(health.records).toContainEqual(
      expect.objectContaining({ key: 'binding:obs_gen_return', code: 'unsupported_capability' })
    );
    expect([...gen(3)]).toEqual([3]);
    expect(await delivered()).toEqual([]);
  });
});

describe('Observations runtime: review round eight', () => {
  it('shutdown cancels an artifact download in flight, applies nothing, and a new runtime captures', async () => {
    for (let cycle = 0; cycle < 3; cycle++) {
      serve(['obs_run_return']);
      api.fault('stall_artifact');
      const { runtime, health } = await start();
      const poll = runtime.pollNow();
      for (let i = 0; i < 100 && !api.requests.some((r) => r.path.startsWith('/api/observations/runtime/artifacts/')); i++) {
        await new Promise((resolve) => setTimeout(resolve, 10));
      }
      expect(await api.openConnections()).toBe(1);
      runtime.stop();
      // The download ends at once: no socket stays open, and nothing was applied or reported.
      await poll;
      for (let i = 0; i < 50 && (await api.openConnections()) > 0; i++) await new Promise((resolve) => setTimeout(resolve, 10));
      expect(await api.openConnections()).toBe(0);
      expect(runtime.capturingNow).toBe(false);
      runtime.tickNow();
      expect(health.records.filter((r) => r.key === 'configuration')).toEqual([]);
      api.fault(null);
      api.requests.length = 0;
    }
    serve(['obs_run_return']);
    const { runtime } = await start();
    const { Planner } = loadPlanner();
    await runtime.pollNow();
    new Planner('a').run(2, {});
    expect((await delivered()).map((e) => e.event)).toEqual(['planner.run.result']);
  });
});

describe('Observations runtime: review round nine', () => {
  it('shutdown that starts inside a core callback unbinds and drains once the call ends', async () => {
    serve(['obs_run_enter', 'obs_run_return', 'obs_fetch_return']);
    let trigger: (() => void) | undefined;
    const { runtime, health } = await start({
      traceContext: () => {
        const run = trigger;
        trigger = undefined;
        run?.();
        return null;
      },
    });
    const { Planner, fetchPlan } = loadPlanner();
    await runtime.pollNow();
    const gate = gates();
    gate.open(1);
    const suspended = fetchPlan('awaited', 1);
    // Captured before the shutdown, still in the core's ring.
    expect(new Planner('a').run(1, {})).toEqual({ total: 2 });
    let flushed: Promise<void> | undefined;
    trigger = () => {
      // What a host spanContext() callback calling shutdown() does first: quiesce, then flush.
      runtime.quiesce();
      flushed = runtime.forceFlush();
    };
    expect(new Planner('b').run(2, {})).toEqual({ total: 4 });
    gate.release(1, 9);
    expect(await suspended).toBe(9);
    await flushed;
    const events = api.batches.flatMap((batch) => decode(batch, records));
    api.batches.length = 0;
    // The call that triggered it made no terminal read; what the ring held went out.
    expect(events.filter((e) => e.event === 'planner.run.result').map((e) => e.fields['planner.total'])).toEqual([{ int: '2' }]);
    expect(events.some((e) => e.event === 'plan.fetch.result')).toBe(false);
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
    runtime.tickNow();
    expect(health.records.some((r) => r.key === 'process:core')).toBe(false);
    runtime.stop();
  });
});

describe('Observations runtime: review round ten', () => {
  // A replacement that records calls made from the runtime's own code (by stack), and runs the
  // original otherwise, so the test runner itself is unaffected.
  function watchCalls<T extends object, K extends keyof T>(target: T, key: K): { calls: () => number; restore: () => void } {
    const descriptor = Object.getOwnPropertyDescriptor(target, key)!;
    let calls = 0;
    const original = descriptor.value ?? descriptor.get;
    const fromRuntime = (): boolean => (new Error().stack ?? '').includes('/observations/runtime/');
    if ('value' in descriptor) {
      Object.defineProperty(target, key, {
        ...descriptor,
        value: function (this: unknown, ...args: unknown[]) {
          if (fromRuntime()) {
            calls++;
            throw new Error(`replaced ${String(key)}`);
          }
          return Reflect.apply(original, this, args);
        },
      });
    } else {
      Object.defineProperty(target, key, {
        ...descriptor,
        get(this: unknown) {
          if (fromRuntime()) {
            calls++;
            throw new Error(`replaced ${String(key)}`);
          }
          return Reflect.apply(original, this, []);
        },
      });
    }
    return { calls: () => calls, restore: () => Object.defineProperty(target, key, descriptor) };
  }

  it('settles native-promise reactions with Math.max replaced, and releases everything', async () => {
    serve(['obs_fetch_return', 'obs_fetch_unwind']);
    const { runtime } = await start();
    const { fetchPlan } = loadPlanner();
    await runtime.pollNow();
    const gate = gates();
    gate.open(1);
    gate.open(2);
    // Directly returned pending native promises: each call attaches a reaction.
    const reactionsSlot = () =>
      (globalThis as Record<symbol, { observations?: { reactions?: { outstanding: number } } }>)[
        Symbol.for('@struct-ai/sdk.state/1')
      ]?.observations?.reactions;
    const baseline = reactionsSlot()?.outstanding ?? 0;
    (globalThis as any).__deferred = (globalThis as any).__gates[1];
    const fulfilled = fetchPlan('deferred', 1);
    (globalThis as any).__deferred = (globalThis as any).__gates[2];
    const rejected = fetchPlan('deferred', 2);
    expect(reactionsSlot()!.outstanding).toBe(baseline + 2);
    const max = watchCalls(Math, 'max');
    const failure = new RangeError('late');
    let fulfilledValue: unknown;
    let rejection: unknown;
    try {
      gate.release(1, 7);
      gate.fail(2, failure);
      fulfilledValue = await fulfilled;
      await rejected.catch((reason: unknown) => {
        rejection = reason;
      });
      await new Promise((resolve) => setImmediate(resolve));
    } finally {
      max.restore();
    }
    expect(fulfilledValue).toBe(7);
    expect(rejection).toBe(failure);
    expect(max.calls()).toBe(0);
    expect(reactionsSlot()!.outstanding).toBe(baseline);
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
    const events = await delivered();
    expect(events.map((e) => e.event).sort()).toEqual(['plan.fetch.failed', 'plan.fetch.result']);
  });

  it('reads keys and Map entries with the typed-array species and TextDecoder replaced', async () => {
    serve(['obs_run_enter', 'obs_run_return']);
    const { runtime } = await start();
    const { Planner } = loadPlanner();
    await runtime.pollNow();
    // Typed arrays inherit their species getter from %TypedArray%.
    const species = watchCalls(Object.getPrototypeOf(Uint8Array) as object, Symbol.species as never);
    const decode = watchCalls(TextDecoder.prototype, 'decode');
    let result: unknown;
    try {
      result = new Planner('a').run(3, { mode: 'fast', tags: new Map([['primary', 'blue']]) });
    } finally {
      species.restore();
      decode.restore();
    }
    expect(result).toEqual({ total: 6 });
    expect(species.calls()).toBe(0);
    expect(decode.calls()).toBe(0);
    expect(runtime.capturingNow).toBe(true);
    const events = await delivered();
    const started = events.find((e) => e.event === 'planner.run.started')!;
    expect(started.fields['planner.tag']).toEqual({ string: 'blue' });
    expect(started.fields['planner.mode']).toEqual({ string: 'fast' });
    expect(events.find((e) => e.event === 'planner.run.result')!.fields['planner.total']).toEqual({ int: '6' });
  });

  it('keeps polling with Math.max or Math.min replaced, and captures once restored', async () => {
    serve(['obs_run_return']);
    const { runtime } = await start({ intervalMs: 20 });
    const { Planner } = loadPlanner();
    await runtime.pollNow();
    const polls = (): number => api.requests.filter((r) => r.path === '/api/observations/runtime/config').length;
    const unhandled: unknown[] = [];
    const listen = (reason: unknown): void => {
      unhandled.push(reason);
    };
    process.on('unhandledRejection', listen);
    try {
      // Successful polls reschedule with Math.max replaced.
      const max = watchCalls(Math, 'max');
      const before = polls();
      try {
        await new Promise((resolve) => setTimeout(resolve, 250));
      } finally {
        max.restore();
      }
      expect(polls()).toBeGreaterThan(before + 2);
      expect(max.calls()).toBe(0);
      // Failing polls back off with Math.min replaced.
      api.failWith(503);
      const min = watchCalls(Math, 'min');
      const failing = polls();
      try {
        await new Promise((resolve) => setTimeout(resolve, 400));
      } finally {
        min.restore();
      }
      expect(polls()).toBeGreaterThan(failing);
      expect(min.calls()).toBe(0);
      api.failWith(null);
      await runtime.pollNow();
      new Planner('a').run(2, {});
      expect((await delivered()).map((e) => e.event)).toEqual(['planner.run.result']);
      runtime.stop();
      const stopped = polls();
      await new Promise((resolve) => setTimeout(resolve, 100));
      expect(polls()).toBe(stopped);
    } finally {
      process.off('unhandledRejection', listen);
    }
    expect(unhandled).toEqual([]);
  });
});

describe('Observations runtime: review round twelve', () => {
  /**
   * Replaces `target[key]` with a function that throws, and counts, when the runtime's own code
   * calls it directly (its caller's frame is under `observations/runtime/`); anything else, the
   * app's OpenTelemetry API included, gets the original. Reentrant calls made while reading the
   * stack pass through.
   */
  function replaceForRuntime(target: object, key: PropertyKey): { calls: () => number; restore: () => void } {
    const descriptor = Object.getOwnPropertyDescriptor(target, key)!;
    const original = descriptor.value as (...args: unknown[]) => unknown;
    let calls = 0;
    let inside = false;
    const replacement = function (this: unknown, ...args: unknown[]): unknown {
      if (!inside) {
        inside = true;
        let caller = '';
        try {
          caller = (new Error().stack ?? '').split('\n')[2] ?? '';
        } finally {
          inside = false;
        }
        if (caller.includes('/observations/runtime/')) {
          calls++;
          throw new Error(`replaced ${String(key)}`);
        }
      }
      return Reflect.apply(original, this, args);
    };
    Object.defineProperty(target, key, { ...descriptor, value: replacement });
    return { calls: () => calls, restore: () => Object.defineProperty(target, key, descriptor) };
  }

  it('captures with collection, iterator and BigInt built-ins replaced, and keeps capturing once restored', async () => {
    serve(['obs_run_enter', 'obs_run_return', 'obs_run_unwind', 'obs_fetch_return', 'obs_fetch_unwind']);
    const { runtime } = await start();
    const { Planner, fetchPlan } = loadPlanner();
    await runtime.pollNow();
    const rejection = new RangeError('rejected');
    (globalThis as any).__rejection = rejection;
    const replaced: Record<string, { calls: () => number; restore: () => void }> = {};
    const targets: [string, object, PropertyKey][] = [
      ['Map.get', Map.prototype, 'get'],
      ['Map.set', Map.prototype, 'set'],
      ['Map.has', Map.prototype, 'has'],
      ['Map.delete', Map.prototype, 'delete'],
      ['Map.iterator', Map.prototype, Symbol.iterator],
      ['Set.add', Set.prototype, 'add'],
      ['Set.has', Set.prototype, 'has'],
      ['Set.delete', Set.prototype, 'delete'],
      ['Set.iterator', Set.prototype, Symbol.iterator],
      ['Array.push', Array.prototype, 'push'],
      ['Array.pop', Array.prototype, 'pop'],
      ['Array.shift', Array.prototype, 'shift'],
      ['Array.iterator', Array.prototype, Symbol.iterator],
      ['BigInt', globalThis, 'BigInt'],
    ];
    const results: unknown[] = [];
    const thrown: unknown[] = [];
    let fetched: unknown;
    let rejected: unknown;
    for (const [name, target, key] of targets) replaced[name] = replaceForRuntime(target, key);
    try {
      for (let i = 0; i < 20; i++) {
        results[i] = new Planner('a').run(i, { mode: 'fast', tags: new Map([['primary', 'blue']]) });
        try {
          new Planner('a').run(-1, {});
        } catch (error) {
          thrown[i] = error;
        }
      }
      fetched = await fetchPlan('promise', 4);
      await fetchPlan('reject', 0).catch((error: unknown) => {
        rejected = error;
      });
    } finally {
      for (const name of Object.keys(replaced)) replaced[name].restore();
    }
    expect(Object.fromEntries(Object.entries(replaced).map(([name, r]) => [name, r.calls()]))).toEqual(
      Object.fromEntries(targets.map(([name]) => [name, 0]))
    );
    expect(results).toEqual(Array.from({ length: 20 }, (_, i) => ({ total: i * 2 })));
    expect(thrown.every((error) => error instanceof TypeError && error.message === 'bad plan')).toBe(true);
    expect(fetched).toBe(4);
    expect(rejected).toBe(rejection);
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
    const events = await delivered();
    const count = (name: string): number => events.filter((e) => e.event === name).length;
    expect([count('planner.run.started'), count('planner.run.result'), count('planner.run.failed')]).toEqual([40, 20, 20]);
    expect(events.find((e) => e.event === 'planner.run.started')!.fields['planner.tag']).toEqual({ string: 'blue' });
    expect(events.find((e) => e.event === 'plan.fetch.result')!.fields['plan.value']).toEqual({ int: '4' });
    expect(events.find((e) => e.event === 'plan.fetch.failed')!.fields['error.message']).toEqual({ string: 'rejected' });
    // Restored: capture goes on as before.
    expect(runtime.capturingNow).toBe(true);
    new Planner('a').run(5, {});
    expect((await delivered()).filter((e) => e.event === 'planner.run.result').map((e) => e.fields['planner.total'])).toEqual([{ int: '10' }]);
  });

  it('reports an unchanged withdrawal once when every poll answers a full 200, and again after a re-enable', async () => {
    serve(['obs_run_return']);
    const { runtime, health } = await start();
    const { Planner } = loadPlanner();
    await runtime.pollNow();
    const registry = (globalThis as Record<symbol, { owner?: { modules: { slots: number[] }[] } }>)[RUNTIME_SYMBOL];
    const slots = (): number[] => registry.owner!.modules.flatMap((record) => record.slots);
    expect(slots().some((slot) => slot !== 0)).toBe(true);
    const stopped = (): EmittedHealth[] => health.records.filter((r) => r.key === 'client_policy' && r.reason === 'stopped');
    // A proxy strips the ETag: every poll answers the same withdrawal in full.
    api.stripEtag(true);
    api.disable();
    for (let i = 0; i < 4; i++) {
      await runtime.pollNow();
      runtime.tickNow();
    }
    expect(stopped()).toHaveLength(1);
    expect(slots().every((slot) => slot === 0)).toBe(true);
    new Planner('a').run(1, {});
    expect(await delivered()).toEqual([]);
    // A full package re-enables capture; a later withdrawal is reported again, once.
    serve(['obs_run_return']);
    await runtime.pollNow();
    new Planner('a').run(2, {});
    expect((await delivered()).map((e) => e.event)).toEqual(['planner.run.result']);
    api.disable();
    for (let i = 0; i < 3; i++) {
      await runtime.pollNow();
      runtime.tickNow();
    }
    expect(stopped()).toHaveLength(2);
    expect(slots().every((slot) => slot === 0)).toBe(true);
  });

  /** Replaces a timer's own method (`unref`) on the shared timer prototype, as `replaceForRuntime` does. */
  function timerPrototype(): object {
    const handle = setTimeout(() => undefined, 0);
    clearTimeout(handle);
    return Object.getPrototypeOf(handle) as object;
  }

  it.each(['expiry', 'shutdown'] as const)(
    'calls open at %s with the Set, Map and Array iterators replaced make no terminal reads, and release everything',
    async (when) => {
      serve(['obs_fetch_return', 'obs_fetch_unwind', 'obs_fetch_pair']);
      const gate = gates();
      const time = manualClocks();
      const { runtime } = await start({ clocks: time.clocks });
      const { fetchPlan } = loadPlanner();
      await runtime.pollNow();
      // Captured before: delivered whatever follows.
      expect(await fetchPlan('plain', 5)).toBe(5);
      gate.open(1);
      gate.open(2);
      const fulfilled = fetchPlan('awaited', 1);
      const rejected = fetchPlan('awaited', 2);
      expect(runtime.retained().frames).toBeGreaterThan(0);
      const failure = new RangeError('late');
      const replaced = [
        replaceForRuntime(Set.prototype, Symbol.iterator),
        replaceForRuntime(Map.prototype, Symbol.iterator),
        replaceForRuntime(Array.prototype, Symbol.iterator),
      ];
      let value: unknown;
      let reason: unknown;
      try {
        if (when === 'expiry') time.wall += 10_001;
        else runtime.quiesce();
        gate.release(1, 11);
        gate.fail(2, failure);
        value = await fulfilled;
        await rejected.catch((error: unknown) => {
          reason = error;
        });
        await new Promise((resolve) => setImmediate(resolve));
      } finally {
        for (const r of replaced) r.restore();
      }
      expect(replaced.map((r) => r.calls())).toEqual([0, 0, 0]);
      expect(value).toBe(11);
      expect(reason).toBe(failure);
      const events = await delivered();
      // Only the call that ended before: nothing for the calls open at expiry or shutdown.
      expect(events.some((e) => e.event === 'plan.fetch.result' && e.fields['plan.value']?.int === '5')).toBe(true);
      expect(events.filter((e) => e.event === 'plan.fetch.failed' || e.fields['plan.value']?.int === '11')).toEqual([]);
      expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
    }
  );

  it('a flush and stop with the Set, Map and Array iterators replaced deliver, and leave no flush hold', async () => {
    serve(['obs_run_return']);
    const { runtime } = await start();
    const { Planner } = loadPlanner();
    await runtime.pollNow();
    new Planner('a').run(6, {});
    const replaced = [
      replaceForRuntime(Set.prototype, Symbol.iterator),
      replaceForRuntime(Map.prototype, Symbol.iterator),
      replaceForRuntime(Array.prototype, Symbol.iterator),
    ];
    try {
      await runtime.forceFlush();
      runtime.stop();
    } finally {
      for (const r of replaced) r.restore();
    }
    expect(replaced.map((r) => r.calls())).toEqual([0, 0, 0]);
    expect((runtime as unknown as { delivery: { flushersNow: number } }).delivery.flushersNow).toBe(0);
    const events = api.batches.flatMap((batch) => decode(batch, records));
    api.batches.length = 0;
    expect(events.map((e) => e.fields['planner.total'])).toEqual([{ int: '12' }]);
  });

  it.each(['unavailable', 'disabled'] as const)(
    'keeps polling with setTimeout, clearTimeout and unref replaced (configuration %s), and recovers',
    async (answer) => {
      serve(['obs_run_return']);
      const { runtime } = await start({ intervalMs: 20 });
      const { Planner } = loadPlanner();
      await runtime.pollNow();
      const polls = (): number => api.requests.filter((r) => r.path === '/api/observations/runtime/config').length;
      const unhandled: unknown[] = [];
      const listen = (reason: unknown): void => {
        unhandled.push(reason);
      };
      process.on('unhandledRejection', listen);
      try {
        if (answer === 'unavailable') api.failWith(503);
        else api.disable();
        const replaced = [
          replaceForRuntime(globalThis, 'setTimeout'),
          replaceForRuntime(globalThis, 'clearTimeout'),
          replaceForRuntime(globalThis, 'setInterval'),
          replaceForRuntime(globalThis, 'clearInterval'),
          replaceForRuntime(timerPrototype(), 'unref'),
        ];
        const before = polls();
        try {
          await new Promise((resolve) => setTimeout(resolve, 400));
        } finally {
          for (const r of replaced) r.restore();
        }
        expect(replaced.map((r) => r.calls())).toEqual([0, 0, 0, 0, 0]);
        expect(polls()).toBeGreaterThan(before);
        // Back to a valid package: capture resumes.
        api.failWith(null);
        serve(['obs_run_return']);
        await runtime.pollNow();
        new Planner('a').run(3, {});
        expect((await delivered()).map((e) => e.fields['planner.total'])).toEqual([{ int: '6' }]);
        runtime.stop();
        const stopped = polls();
        await new Promise((resolve) => setTimeout(resolve, 100));
        expect(polls()).toBe(stopped);
      } finally {
        process.off('unhandledRejection', listen);
      }
      expect(unhandled).toEqual([]);
    }
  );

  it('a restart whose package no longer carries an Observation ends its shared binding condition once configuration applies', async () => {
    serve(['obs_generator', 'obs_run_return']);
    const { Planner } = loadPlanner();
    const first = await start();
    await first.runtime.pollNow();
    first.runtime.tickNow();
    expect(first.health.records).toContainEqual(expect.objectContaining({ key: 'binding:obs_generator', code: 'unsupported_capability' }));
    first.runtime.stop();
    serve(['obs_run_return']);
    // A failed poll first: the condition waits for a package that applies.
    api.failWith(503);
    const { runtime, health } = await start();
    await runtime.pollNow();
    runtime.tickNow();
    const generator = (): EmittedHealth[] => health.records.filter((r) => r.key === 'binding:obs_generator');
    expect(generator().filter((r) => r.reason === 'recovered')).toEqual([]);
    api.failWith(null);
    await runtime.pollNow();
    runtime.tickNow();
    expect(generator().filter((r) => r.reason === 'recovered')).toHaveLength(1);
    const after = generator().length;
    runtime.tickNow();
    await runtime.forceFlush();
    expect(generator()).toHaveLength(after);
    new Planner('a').run(4, {});
    expect((await delivered()).map((e) => e.fields['planner.total'])).toEqual([{ int: '8' }]);
  });

  it('enters and leaves calls with numeric accessors on Array.prototype, and runs none of them', async () => {
    serve(['obs_run_enter', 'obs_run_return', 'obs_run_unwind', 'obs_fetch_return']);
    const { runtime } = await start();
    const { Planner, fetchPlan } = loadPlanner();
    await runtime.pollNow();
    // Accessors on the first indices, as an app might install: a write runs the setter (which
    // keeps ordinary behaviour by defining the element), a read of a hole runs the getter.
    const calls = { runtime: 0, other: 0 };
    const fromRuntime = (): boolean => ((new Error().stack ?? '').split('\n')[2] ?? '').includes('/observations/runtime/');
    const descriptors: [string, PropertyDescriptor | undefined][] = [];
    for (let i = 0; i < 6; i++) {
      const key = String(i);
      descriptors.push([key, Object.getOwnPropertyDescriptor(Array.prototype, key)]);
      Object.defineProperty(Array.prototype, key, {
        configurable: true,
        get() {
          if (fromRuntime()) calls.runtime++;
          return undefined;
        },
        set(this: unknown[], value: unknown) {
          if (fromRuntime()) calls.runtime++;
          else calls.other++;
          Object.defineProperty(this, key, { value, writable: true, enumerable: true, configurable: true });
        },
      });
    }
    const results: number[] = [];
    let thrown = 0;
    let fetched: unknown;
    try {
      for (let i = 0; i < 10; i++) {
        results.push((new Planner('a').run(i, { mode: 'fast', tags: new Map([['primary', 'blue']]) }) as { total: number }).total);
        try {
          new Planner('a').run(-1, {});
        } catch (error) {
          if (error instanceof TypeError && error.message === 'bad plan') thrown++;
        }
      }
      fetched = await fetchPlan('promise', 4);
    } finally {
      for (const [key, descriptor] of descriptors) {
        if (descriptor) Object.defineProperty(Array.prototype, key, descriptor);
        else delete (Array.prototype as unknown as Record<string, unknown>)[key];
      }
    }
    expect(calls.runtime).toBe(0);
    expect(results).toEqual(Array.from({ length: 10 }, (_, i) => i * 2));
    expect(thrown).toBe(10);
    expect(fetched).toBe(4);
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
    const events = await delivered();
    const count = (name: string): number => events.filter((e) => e.event === name).length;
    expect([count('planner.run.started'), count('planner.run.result'), count('planner.run.failed'), count('plan.fetch.result')]).toEqual([20, 10, 10, 1]);
  });

  it('a health table lets go of a stopped runtime\'s logger, and keeps a newer one', async () => {
    serve(['obs_run_return']);
    const shared = (): { logger: () => unknown } =>
      (globalThis as unknown as Record<symbol, { observations?: { health?: { logger: () => unknown } } }>)[
        Symbol.for('@struct-ai/sdk.state/1')
      ]!.observations!.health!;
    const first = await start();
    expect(shared().logger()).toBeDefined();
    first.runtime.stop();
    expect(shared().logger()).toBeUndefined();
    // A newer start's logger stays when an older runtime stops after it.
    const older = await start();
    const newer = healthLogger();
    Health.shared(() => newer.logger);
    older.runtime.stop();
    expect(shared().logger()).toBe(newer.logger);
  });

  /** Counting accessors on `Array.prototype` indices that keep ordinary behaviour; returns a restore. */
  function arrayAccessors(counts: { runtime: number }): () => void {
    const fromRuntime = (): boolean => ((new Error().stack ?? '').split('\n')[2] ?? '').includes('/observations/runtime/');
    const descriptors: [string, PropertyDescriptor | undefined][] = [];
    for (let i = 0; i < 6; i++) {
      const key = String(i);
      descriptors[descriptors.length] = [key, Object.getOwnPropertyDescriptor(Array.prototype, key)];
      Object.defineProperty(Array.prototype, key, {
        configurable: true,
        get() {
          if (fromRuntime()) counts.runtime++;
          return undefined;
        },
        set(this: unknown[], value: unknown) {
          if (fromRuntime()) counts.runtime++;
          Object.defineProperty(this, key, { value, writable: true, enumerable: true, configurable: true });
        },
      });
    }
    return () => {
      for (let i = descriptors.length - 1; i >= 0; i--) {
        const [key, descriptor] = descriptors[i];
        if (descriptor) Object.defineProperty(Array.prototype, key, descriptor);
        else delete (Array.prototype as unknown as Record<string, unknown>)[key];
      }
    };
  }

  it('reads the trace context through own data only: getters, Proxies, coercing flags and a replaced RegExp test never run', async () => {
    serve(['obs_run_return']);
    const { runtime } = await start();
    const { Planner } = loadPlanner();
    await runtime.pollNow();
    const touched = { getter: 0, trap: 0, coercion: 0 };
    const ordinary = { traceId: '0af7651916cd43dd8448eb211c80319c', spanId: 'b7ad6b7169203331', traceFlags: 1 };
    const getterBacked = {
      get traceId() {
        touched.getter++;
        return ordinary.traceId;
      },
      spanId: ordinary.spanId,
      traceFlags: 1,
    };
    const proxied = new Proxy(ordinary, {
      get(target, key, receiver) {
        touched.trap++;
        return Reflect.get(target, key, receiver);
      },
      getOwnPropertyDescriptor(target, key) {
        touched.trap++;
        return Reflect.getOwnPropertyDescriptor(target, key);
      },
    });
    const coercingFlags = {
      traceId: ordinary.traceId,
      spanId: ordinary.spanId,
      traceFlags: {
        valueOf() {
          touched.coercion++;
          return 1;
        },
      },
    };
    const zeros = { traceId: '00000000000000000000000000000000', spanId: '0000000000000000', traceFlags: 1 };
    const regexTest = replaceForRuntime(RegExp.prototype, 'test');
    const run = (spanContext: object, limit: number): unknown =>
      context.with(trace.setSpanContext(context.active(), spanContext as never), () => new Planner('a').run(limit, {}));
    const results: unknown[] = [];
    try {
      results.push(run(ordinary, 1), run(getterBacked, 2), run(proxied, 3), run(coercingFlags, 4), run(zeros, 5));
    } finally {
      regexTest.restore();
    }
    expect(results).toEqual([{ total: 2 }, { total: 4 }, { total: 6 }, { total: 8 }, { total: 10 }]);
    expect(touched).toEqual({ getter: 0, trap: 0, coercion: 0 });
    expect(regexTest.calls()).toBe(0);
    const events = await delivered();
    expect(events.map((e) => [e.fields['planner.total'], e.trace_id, e.span_id])).toEqual([
      [{ int: '2' }, ordinary.traceId, ordinary.spanId],
      [{ int: '4' }, null, null],
      [{ int: '6' }, null, null],
      [{ int: '8' }, null, null],
      [{ int: '10' }, null, null],
    ]);
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
  });

  it('registers a module that loads after Map, Array and numeric-accessor replacements without running any of them', async () => {
    serve(['obs_run_return', 'obs_late_return']);
    const { runtime } = await start();
    const { Planner } = loadPlanner();
    await runtime.pollNow();
    const replaced = [
      replaceForRuntime(Map.prototype, 'get'),
      replaceForRuntime(Map.prototype, 'set'),
      replaceForRuntime(Map.prototype, 'has'),
      replaceForRuntime(Array.prototype, 'push'),
      replaceForRuntime(Array.prototype, 'includes'),
      replaceForRuntime(Array.prototype, 'slice'),
      replaceForRuntime(Array.prototype, 'map'),
      replaceForRuntime(Array.prototype, 'filter'),
      replaceForRuntime(Array.prototype, 'some'),
      replaceForRuntime(Array.prototype, 'every'),
      replaceForRuntime(Array.prototype, 'fill'),
      replaceForRuntime(Array.prototype, 'sort'),
      replaceForRuntime(Array.prototype, Symbol.iterator),
    ];
    const accessorCalls = { runtime: 0 };
    const restoreAccessors = arrayAccessors(accessorCalls);
    let lateResult: unknown;
    let plannerResult: unknown;
    try {
      const { late } = evaluate(guard(LATE, 'src/late.ts').code, 'src/late.ts');
      lateResult = late(5);
      plannerResult = new Planner('a').run(7, {});
    } finally {
      restoreAccessors();
      for (let i = replaced.length - 1; i >= 0; i--) replaced[i].restore();
    }
    expect(replaced.map((r) => r.calls())).toEqual(replaced.map(() => 0));
    expect(accessorCalls.runtime).toBe(0);
    expect(lateResult).toEqual({ total: 15 });
    expect(plannerResult).toEqual({ total: 14 });
    const events = await delivered();
    expect(events.map((e) => e.event).sort()).toEqual(['late.result', 'planner.run.result']);
    expect(events.find((e) => e.event === 'late.result')!.fields['late.total']).toEqual({ int: '15' });
  });

  it('a flush started inside a core callback is deferred without push or numeric setters, and drains what was captured before', async () => {
    // The enter definition reads the trace context at entry, so the callback runs inside that core call.
    serve(['obs_run_enter', 'obs_run_return']);
    let trigger: (() => void) | undefined;
    const { runtime } = await start({
      traceContext: () => {
        const run = trigger;
        trigger = undefined;
        run?.();
        return null;
      },
    });
    const { Planner } = loadPlanner();
    await runtime.pollNow();
    expect(new Planner('a').run(1, {})).toEqual({ total: 2 });
    const push = replaceForRuntime(Array.prototype, 'push');
    const accessorCalls = { runtime: 0 };
    const restoreAccessors = arrayAccessors(accessorCalls);
    let flushed: Promise<void> | undefined;
    let result: unknown;
    try {
      trigger = () => {
        runtime.quiesce();
        flushed = runtime.forceFlush();
      };
      result = new Planner('b').run(2, {});
    } finally {
      restoreAccessors();
      push.restore();
    }
    await flushed;
    expect(push.calls()).toBe(0);
    expect(accessorCalls.runtime).toBe(0);
    expect(result).toEqual({ total: 4 });
    const events = api.batches.flatMap((batch) => decode(batch, records));
    api.batches.length = 0;
    // The triggering call made no terminal read; what the ring held went out.
    expect(events.filter((e) => e.event === 'planner.run.result').map((e) => e.fields['planner.total'])).toEqual([{ int: '2' }]);
    expect(runtime.retained()).toEqual({ invocations: 0, frames: 0 });
    runtime.stop();
  });

  it('registers a module with toJSON hooks added to Object.prototype and Array.prototype after load, and calls neither', async () => {
    serve(['obs_late_return']);
    const { runtime } = await start();
    await runtime.pollNow();
    let calls = 0;
    const hook = function (this: unknown): never {
      calls++;
      throw new Error('toJSON ran');
    };
    const objectProto = Object.prototype as unknown as { toJSON?: unknown };
    const arrayProto = Array.prototype as unknown as { toJSON?: unknown };
    let result: unknown;
    // Transformed first: only the module's registration (its header) runs with the hooks in place.
    const code = guard(LATE, 'src/late.ts').code;
    Object.defineProperty(objectProto, 'toJSON', { value: hook, configurable: true, writable: true });
    Object.defineProperty(arrayProto, 'toJSON', { value: hook, configurable: true, writable: true });
    try {
      const { late } = evaluate(code, 'src/late.ts');
      result = late(4);
    } finally {
      delete objectProto.toJSON;
      delete arrayProto.toJSON;
    }
    expect(calls).toBe(0);
    expect(result).toEqual({ total: 12 });
    expect((await delivered()).map((e) => e.fields['late.total'])).toEqual([{ int: '12' }]);
  });
});
