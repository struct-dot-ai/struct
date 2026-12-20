import { createHash } from 'node:crypto';
import { gzipSync } from 'node:zlib';
import { afterAll, beforeAll, expect, it } from 'vitest';
import { Core, now } from '../../src/observations/runtime/core/core.js';
import { ConfigClient } from '../../src/observations/runtime/config-client.js';
import { startObservations } from '../../src/observations/runtime/index.js';
import { cleanupHarness, compile, decodeAll, manualClocks, type DefinitionRecord } from './runtime-harness.js';

const moduleId = 'orders/app.mjs';
const target = { module: moduleId, symbol: 'total' };
const event = (name: string) => ({ event: { name, severity: 'info', attributes: {} } });
const base = { kind: 'baseline' };
const owner = { kind: 'overlay', overlayId: 'extra' };
const server = Date.UTC(2026, 10, 30);
let definitions: DefinitionRecord[];
beforeAll(() => {
  definitions = compile([
    { observation: 'base', definition: { target, at: { event: 'enter' }, emit: event('base') } },
    { observation: 'extra', definition: { target, at: { event: 'return' }, emit: { ...event('extra'),
      metrics: [{ type: 'counter', name: 'extra.count', value: 1, unit: '1', attributes: {} }] } } },
    { observation: 'pair', definition: { target, start: { at: { event: 'enter' } }, end: { events: ['return', 'unwind'] },
      on: [{ at: { event: 'return' }, emit: event('pair') }] } },
    { observation: 'unwind', definition: { target, at: { event: 'unwind' }, emit: event('unwind') } },
    { observation: 'new-base', definition: { target: { ...target, symbol: 'newTotal' }, at: { event: 'enter' }, emit: event('new-base') } },
    { observation: 'held', definition: {
      target, start: { at: { event: 'enter' }, capture: { admitted: { read: "args['value']", type: 'int' } } },
      end: { events: ['return', 'unwind'] },
      emit: {
        ...event('held.started'),
        span: { name: 'held.span', kind: 'internal', parent: 'current', attributes: { admitted: { field: 'admitted' } } },
      },
      on: [{ at: { event: 'return' }, capture: { terminal: { read: 'result', type: 'int' } }, emit: {
        event: { name: 'held.finished', severity: 'info', attributes: { terminal: { field: 'terminal' } } },
        span_update: { target: 'observation', attributes: { terminal: { field: 'terminal' } } },
        metrics: [{ type: 'counter', name: 'held.count', value: { field: 'terminal' }, unit: '1', attributes: {} }],
      } }],
    } },
    { observation: 'gated', definition: { target, at: { event: 'enter' },
      when: { eq: [1, 2] }, emit: event('gated') } },
    { observation: 'missing', definition: { target: { ...target, symbol: 'notLoaded' }, at: { event: 'enter' }, emit: event('missing') } },
    { observation: 'later', definition: { target, at: { event: 'enter' }, capture: { value: { read: "args['value']", type: 'string' } },
      emit: { event: { name: 'later', severity: 'info', attributes: { value: { field: 'value' } } } } } },
  ]);
});
afterAll(cleanupHarness);

function observation(id: string, revision: number, members: [number, typeof base][]) {
  return { kind: 'observation', observationId: id, incarnation: 'obs_' + id, stopSerial: 0,
    enabled: true, baselineRevision: revision, memberships: members.map(([i, owner]) => ({
      definitionId: definitions[i].record.artifact.definition_id, token: 'member_' + id + i, retirementGeneration: 0, owner,
    })) };
}

function setup(traceContext = () => null as unknown) {
  const time = manualClocks();
  const core = new Core(traceContext, 0, time.clocks);
  expect(core.configure({ resource: [] })).toBeNull();
  const mod = core.registerModule(moduleId, { sites: ['total', 'newTotal'].map(symbol => ({ symbol, params: ['value'], kind: 'function' })) });
  const extra = observation('extra', 0, [[1, owner]]);
  const overlay = { kind: 'overlay', overlayId: 'extra', revision: 3, expiryGeneration: 2, expiresAt: new Date(server + 1000).toISOString() };
  const started = () => ({ wall: time.wall, mono: time.monotonic });
  async function stage(revision: number, rows: object[], start = started(), stamp = new Date(server).toISOString(), scope = 'scope') {
    const body = Buffer.from([...definitions.map(d => d.record), observation('base', 1, [[0, base]]), ...rows].map(r => JSON.stringify(r)).join('\n'));
    const payload = gzipSync(body);
    const descriptor = Buffer.from(JSON.stringify({ format: 'struct-config/1', kind: 'full',
      scope: { service: 'orders', environment: 'test', tenantId: 'local', incarnation: scope }, serverNow: stamp,
      result: { artifactId: 'art_' + revision, revision }, head: { revision }, payloadSha256: createHash('sha256').update(payload).digest('hex'),
      compressedBytes: payload.length, decodedBytes: body.length }));
    return core.preparePackage(descriptor, payload, () => true, start);
  }
  async function install(...args: Parameters<typeof stage>) {
    const plan = await stage(...args);
    return typeof plan === 'string' ? plan : core.publishPrepared(plan);
  }
  const enter = (site = 0, value = 7) => core.enter(core.bind(mod, 2)[site], undefined, [value], now());
  const exit = (token: number, kind = 0, value = 1) => core.exit(token, kind, value, now());
  const call = (site = 0) => exit(enter(site));
  const collectBatches = () => {
    core.tick(true);
    const batches = [];
    for (let bytes = core.drain(); bytes !== null; bytes = core.drain()) {
      batches.push(decodeAll(bytes, definitions));
    }
    return batches;
  };
  const collect = () => {
    const batches = collectBatches();
    return { events: batches.flatMap(b => b.events.map(e => e.event)), sums: batches.flatMap(b => b.metrics.map(m => m.value)) };
  };
  return { time, core, install, stage, started, call, enter, exit, collect, collectBatches, overlay, extra };
}

it('lets a signed credential ask only the configured API; legacy keys never poll', () => {
  const options = { apiKey: 'pk-v2.fixture', endpoint: 'https://collector.example', environment: 'test',
    service: 'orders', resource: {}, sdkVersion: '1.0.0', env: {}, logger: () => undefined };
  expect(startObservations(options)).toEqual({ notStarted: 'no_api_url' });
  expect(startObservations({ ...options, apiUrl: 'https://api.example', apiKey: 'pk-legacy' })).toEqual({ notStarted: 'ingest_only_key' });
});

it('accepts a newer publisher head for the held result, but not a changed descriptor proof for its artifact', async () => {
  const descriptor = { format: 'struct-config/1', kind: 'full', scope: { tenantId: 'local', service: 'orders', environment: 'test', incarnation: 'i' },
    result: { revision: 1, artifactId: 'art_1' }, head: { revision: 1 }, compressedBytes: 1, decodedBytes: 1, payloadSha256: 'a'.repeat(64) };
  let accepted = 0, loads = 0;
  const failures: string[] = [];
  const client = new ConfigClient({ apiUrl: 'http://api.test', apiKey: 'fixture', service: 'orders', environment: 'test', identity: {},
    send: async request => ({ status: 200, headers: {}, overflow: false, body: request.url.includes('/artifacts/') ? Buffer.from('a') : Buffer.from(JSON.stringify(descriptor)) }),
    onPackage: () => { loads++; return null; }, onDisabled: () => undefined, onSuccess: () => { accepted++; }, onFailure: (_, code) => { failures.push(code); } });
  await client.pollNow();
  descriptor.head.revision++;
  await client.pollNow();
  descriptor.payloadSha256 = 'b'.repeat(64);
  await client.pollNow();
  client.stop();
  expect({ accepted, loads, failures }).toEqual({ accepted: 2, loads: 1, failures: ['stale_response'] });
});

it('fences held point exits on verified early end without discarding pre-cut metrics or the baseline', async () => {
  const r = setup();
  expect(await r.install(1, [r.overlay, r.extra])).toBe(true);
  r.call(); const held = r.enter();
  expect(await r.install(2, [])).toBe(true);
  r.exit(held); r.call();
  expect(r.collect()).toEqual({ events: ['base', 'extra', 'base', 'base'], sums: [{ sum: '1' }] });
  expect(await r.install(1, [r.overlay, r.extra])).toBe('stale_response');
  expect(await r.install(2, [r.overlay, r.extra])).toBe('stale_response');
  expect(await r.install(3, [r.overlay, r.extra])).toBe(true);
  r.call(); expect(r.collect().events).toEqual(['base']);
});

it.each(['wall', 'monotonic'] as const)('cuts the same generation on %s time, not collection or a later refresh', async clock => {
  const r = setup(), start = r.started();
  r.time[clock] += 400;
  expect(await r.install(1, [r.overlay, r.extra], start)).toBe(true);
  r.call(); const held = r.enter();
  expect(await r.install(2, [r.overlay, r.extra])).toBe(true);
  r.time[clock] += 600;
  r.exit(held); r.call();
  expect(r.collect()).toEqual({ events: ['base', 'extra', 'base', 'base'], sums: [{ sum: '1' }] });
  expect(await r.install(2, [r.overlay, r.extra])).toBe(true);
  r.call(); expect(r.collect().events).toEqual(['base']);
});

it('does not register an expired metric when a prepared package publishes', async () => {
  const r = setup();
  const plan = await r.stage(1, [r.overlay, r.extra]);
  if (typeof plan === 'string') throw Error(plan);
  r.time.monotonic += 1100;
  expect(r.core.publishPrepared(plan)).toBe(true);
  expect(r.core.health().metric_bindings).toBe(0);
  r.call();
  expect(r.collect()).toEqual({ events: ['base'], sums: [] });
});

it('selects one viable temporary point before the baseline and ignores unjoined offers', async () => {
  const r = setup();
  const mixed = observation('mixed', 1, [[1, owner], [4, base]]);
  const other = observation('other', 0, [[1, owner], [3, { kind: 'overlay', overlayId: 'other' } as typeof base]]);
  expect(await r.install(1, [r.overlay, r.extra, mixed, other,
    observation('unknown', 0, [[1, { kind: 'overlay', overlayId: 'absent' } as typeof base]])])).toBe(true);
  r.call(); r.call(1);
  expect(r.collect().events.sort()).toEqual(['base', 'extra', 'extra']);
});

it('reveals the latest prepared baseline at its own target on the first call past local expiry', async () => {
  const r = setup();
  const mixed = observation('mixed', 1, [[1, owner], [0, base]]);
  expect(await r.install(1, [r.overlay, mixed])).toBe(true);
  const edited = observation('mixed', 2, [[1, owner], [4, base], [0, base]]);
  expect(await r.install(2, [r.overlay, edited])).toBe(true);
  r.call(); r.call(1);
  expect(r.collect().events).toEqual(['base', 'extra']);
  const held = r.enter();
  r.time.monotonic += 1000;
  r.call(1);
  r.exit(held); r.call();
  expect(r.collect().events).toEqual(['base', 'new-base', 'base']);
});

it('selects the first compatible temporary pair before its point fallback', async () => {
  const r = setup();
  expect(await r.install(1, [r.overlay, observation('fallback', 0, [[2, owner], [1, owner]])])).toBe(true);
  expect(r.core.health().selections.find(selection => selection.observation === 'fallback')).toMatchObject({
    outcome: 'selected', unbound: null, candidates: [
      { index: 0, state: 'selected', code: null },
      { index: 1, state: 'not_considered', code: null },
    ],
  });
  r.call();
  const held = r.enter();
  r.time.monotonic += 1000;
  r.exit(held);
  r.call();
  expect(r.collect()).toEqual({ events: ['base', 'pair', 'base', 'base'], sums: [] });
});

it('falls back from an incompatible override but not a selected override with a false condition', async () => {
  const r = setup();
  expect(await r.install(1, [r.overlay, observation('override', 1, [[7, owner], [4, base]])])).toBe(true);
  r.call(1);
  expect(r.collect().events).toEqual(['new-base']);
  expect(await r.install(2, [r.overlay, observation('override', 1, [[6, owner], [4, base]])])).toBe(true);
  r.call(); r.call(1);
  expect(r.collect().events).toEqual(['base']);
});

it.each(['end', 'edit', 'expiry', 'stop', 'restore', 'recreate', 'withdraw', 'extend'] as const)(
  'holds an original paired plan through %s only while authorized and within its lease', async (transition) => {
    const trace = { traceId: '12345678901234567890123456789012', spanId: '1234567890123456', traceFlags: 1 };
    const r = setup(() => trace);
    const held = observation('held', 0, [[5, owner]]);
    expect(await r.install(1, [r.overlay, held])).toBe(true);
    const token = r.enter(0, 17);
    const start = r.collectBatches().flatMap(b => b.events).find(e => e.event === 'held.started')!;
    expect(start.enclosing_span_id).toBeTruthy();
    expect(r.core.health().open_spans).toBe(1);
    if (transition === 'end') {
      expect(await r.install(2, [])).toBe(true);
      r.call();
      expect(r.collect().events).toEqual(['base']);
    } else if (transition === 'edit') {
      expect(await r.install(2, [r.overlay, observation('held', 0, [[2, owner]])])).toBe(true);
      r.call();
      expect(r.collect().events).toEqual(['base', 'pair']);
    } else if (transition === 'expiry') {
      expect(await r.install(2, [])).toBe(true);
      r.time.monotonic += 1000;
      r.core.cutTemporary();
    } else if (transition === 'stop' || transition === 'restore' || transition === 'recreate') {
      expect(await r.install(2, [r.overlay, { ...held, stopSerial: 1, enabled: transition !== 'stop',
        incarnation: transition === 'recreate' ? 'recreated' : held.incarnation }])).toBe(true);
    } else if (transition === 'extend') {
      r.time.monotonic += 300;
      const extended = { ...r.overlay, revision: 4, expiryGeneration: 3, expiresAt: new Date(server + 1500).toISOString() };
      expect(await r.install(2, [extended, held])).toBe(true);
      r.time.monotonic += 700;
      r.core.cutTemporary();
    } else {
      const payload = gzipSync('');
      const descriptor = Buffer.from(JSON.stringify({ format: 'struct-config/1', kind: 'full', decodedBytes: 0, scope: { incarnation: 'scope' },
        compressedBytes: payload.length, payloadSha256: createHash('sha256').update(payload).digest('hex') }));
      expect(r.core.init(descriptor, payload)).toBeNull();
    }
    const completes = transition === 'end' || transition === 'edit';
    expect(r.core.health().open_spans).toBe(completes ? 1 : 0);
    const ran = r.core.ran;
    r.exit(token, 0, 29);
    r.exit(token, 0, 39);
    const batches = r.collectBatches();
    const events = batches.flatMap(b => b.events);
    const metrics = batches.flatMap(b => b.metrics);
    const spans = batches.flatMap(b => b.spans);
    if (completes) {
      expect(events.map(e => [e.event, e.fields.terminal])).toEqual([['held.finished', { int: '29' }]]);
      expect(metrics).toMatchObject([{ metric: 'held.count', value: { sum: '29' } }]);
    } else {
      expect(r.core.ran).toBe(ran);
      expect(events).toEqual([]);
      expect(metrics).toEqual([]);
    }
    if (transition === 'withdraw') {
      expect(spans).toEqual([]);
    } else {
      expect(spans).toHaveLength(1);
      expect(spans[0]).toMatchObject({ span_id: start.enclosing_span_id, trace_id: trace.traceId, parent_span_id: trace.spanId,
        completion: completes ? 'Ended' : transition === 'expiry' || transition === 'extend' ? 'Expired' : 'Stopped' });
      expect(spans[0].contributions.map(item => item.fields)).toEqual(
        completes ? [{ admitted: { int: '17' } }, { terminal: { int: '29' } }] : [{ admitted: { int: '17' } }]);
    }
    expect(r.core.openPairs).toBe(0);
    expect(r.core.health()).toMatchObject({ open_spans: 0, open_frames: 0 });
    if (transition === 'extend') {
      r.call();
      expect(r.collect().events).toEqual(['base', 'held.started', 'held.finished']);
    }
  }
);

it('does not accept an expired install, bad time, clock rollback, or lower overlay generation', async () => {
  const r = setup(), start = r.started();
  r.time.monotonic += 1100;
  expect(await r.install(1, [r.overlay, r.extra], start)).toBe(true);
  r.call(); expect(r.collect().events).toEqual(['base']);
  for (const [index, stamp] of ['', '2026-02-30T01:00:00Z', '2026-11-30'].entries()) {
    expect(await r.install(2 + index, [{ ...r.overlay, expiryGeneration: 3 + index }, r.extra], r.started(), stamp)).toBe(true);
    r.call(); expect(r.collect().events).toEqual(['base']);
  }
  const next = { ...r.overlay, expiryGeneration: 6 };
  expect(await r.install(5, [next, r.extra])).toBe(true);
  r.call(); expect(r.collect().events).toEqual(['base', 'extra']);
  r.time.monotonic--;
  r.call(); expect(r.collect().events).toEqual(['base']);
  expect(await r.install(6, [r.overlay, r.extra])).toBe('stale_response');
});

it('keeps a retained binding across a verified edit, but never across a changed token or scope', async () => {
  const r = setup();
  expect(await r.install(1, [r.overlay, r.extra])).toBe(true);
  const first = r.enter();
  expect(await r.install(2, [r.overlay, r.extra])).toBe(true);
  r.exit(first);
  const second = r.enter();
  const changed = { ...r.extra, memberships: r.extra.memberships.map(m => ({ ...m, token: 'new-member' })) };
  expect(await r.install(3, [r.overlay, changed])).toBe(true);
  r.exit(second);
  const third = r.enter();
  expect(await r.install(1, [r.overlay, changed], r.started(), new Date(server).toISOString(), 'new-scope')).toBe(true);
  r.exit(third); r.call();
  expect(r.collect().events).toEqual(['base', 'extra', 'base', 'base', 'base', 'extra']);
});

it('keeps the overlay owner and capture-time publication on queued events across a refresh', async () => {
  const r = setup();
  expect(await r.install(10, [r.overlay, r.extra])).toBe(true);
  r.call();
  expect(await r.install(11, [r.overlay, r.extra])).toBe(true);
  r.call();
  const bytes = Buffer.from(r.core.drain()!);
  expect(decodeAll(bytes, definitions).events.map(e => e.event)).toEqual(['base', 'extra', 'base', 'extra']);
  const encoding = (definitions[1].record.encodings as { id: string; definition: { kind: string } }[]).find(e => e.definition.kind === 'event')!;
  for (const revision of [10, 11]) {
    const entry = Buffer.concat([Buffer.from(encoding.id, 'hex'), Buffer.from([0, 0, 5]), Buffer.from('extra'), Buffer.from([1, 5]), Buffer.from('extra'), Buffer.from([revision])]);
    expect(bytes.includes(entry)).toBe(true);
  }
});

it('keeps the overlay owner and capture-time publication on events waiting for settlement across a same-task publication', async () => {
  const r = setup();
  const row = observation('extra', 0, [[8, owner]]);
  expect(await r.install(10, [r.overlay, row])).toBe(true);
  const next = await r.stage(11, [r.overlay, row]);
  expect(typeof next).not.toBe('string');
  r.core.onPending = () => undefined;
  r.exit(r.enter(0, 'before' as unknown as number));
  expect(r.core.pending).toBe(2);
  expect(r.core.publishPrepared(next as Exclude<typeof next, string>)).toBe(true);
  expect(r.core.pending).toBe(0);
  r.exit(r.enter(0, 'after' as unknown as number));
  expect(r.core.pending).toBe(2);
  const bytes = Buffer.from(r.core.drain()!);
  expect(decodeAll(bytes, definitions).events.map(e => [e.event, e.fields.value])).toEqual([
    ['base', undefined], ['later', { string: 'before' }], ['base', undefined], ['later', { string: 'after' }],
  ]);
  const encoding = (definitions[8].record.encodings as { id: string; definition: { kind: string } }[]).find(e => e.definition.kind === 'event')!;
  // The event's entry: its encoding, then the overlay owner and the revision it was captured under.
  const entry = (revision: number) => Buffer.concat([Buffer.from(encoding.id, 'hex'), Buffer.from([0, 1, 3, 5]), Buffer.from('extra'), Buffer.from([1, 5]), Buffer.from('extra'), Buffer.from([revision])]);
  expect(bytes.indexOf(entry(10))).toBeGreaterThanOrEqual(0);
  expect(bytes.indexOf(entry(11))).toBeGreaterThan(bytes.indexOf(entry(10)));
  expect(typeof next !== 'string' && r.core.publishPrepared(next)).toBe(false);
});

it('refuses a changed retained token, decreasing stop serial, and a superseded staged end', async () => {
  const r = setup(), row = { ...r.extra, stopSerial: 3 };
  expect(await r.install(1, [r.overlay, row])).toBe(true);
  const earlier = await r.stage(2, []);
  const mutated = { ...row, memberships: row.memberships.map(m => ({ ...m, definitionId: definitions[3].record.artifact.definition_id })) };
  expect(await r.install(2, [r.overlay, mutated])).toBe('immutable_id_mutated');
  expect(await r.install(2, [r.overlay, r.extra])).toBe('stale_response');
  expect(await r.install(3, [r.overlay, row])).toBe(true);
  expect(typeof earlier !== 'string' && r.core.publishPrepared(earlier)).toBe(false);
  r.call(); expect(r.collect().events).toEqual(['base', 'extra']);
});

it('checks the original deadline at an unwind and at restoration after local unbinding', async () => {
  const r = setup(), start = r.started(), row = observation('unwind', 0, [[3, owner]]);
  expect(await r.install(1, [r.overlay, row], start)).toBe(true);
  r.exit(r.enter(), 1); const held = r.enter(); r.time.wall += 1000;
  r.exit(held, 1);
  expect(r.collect().events).toEqual(['base', 'unwind', 'base']);
  const empty = gzipSync('');
  expect(r.core.init(Buffer.from(JSON.stringify({ format: 'struct-config/1', kind: 'full', scope: { incarnation: 'scope' },
    compressedBytes: empty.length, decodedBytes: 0, payloadSha256: createHash('sha256').update(empty).digest('hex') })), empty)).toBeNull();
  expect(await r.install(1, [r.overlay, row], start)).toBe(true);
  r.exit(r.enter(), 1); expect(r.collect().events).toEqual(['base']);
});

it('accepts scopeId-only and matching dual-emission scopes in Core.preparePackage and rejects invalid or mismatched ones', async () => {
  const r = setup();
  const stageWithScope = async (revision: number, scopeFields: Record<string, unknown>) => {
    const body = Buffer.from([...definitions.map(d => d.record), observation('base', 1, [[0, base]])].map(row => JSON.stringify(row)).join('\n'));
    const payload = gzipSync(body);
    const descriptor = Buffer.from(JSON.stringify({
      format: 'struct-config/1',
      kind: 'full',
      scope: { service: 'orders', environment: 'test', incarnation: 'scope', ...scopeFields },
      serverNow: new Date(server).toISOString(),
      result: { artifactId: 'art_' + revision, revision },
      head: { revision },
      payloadSha256: createHash('sha256').update(payload).digest('hex'),
      compressedBytes: payload.length,
      decodedBytes: body.length,
    }));
    const plan = await r.core.preparePackage(descriptor, payload, () => true, r.started());
    return typeof plan === 'string' ? plan : r.core.publishPrepared(plan);
  };

  expect(await stageWithScope(1, { scopeId: 'open_scope' })).toBe(true);
  // Dual-emission and tenantId-only with the same resolved ID continue the same Ready scope key.
  expect(await stageWithScope(2, { scopeId: 'open_scope', tenantId: 'open_scope' })).toBe(true);
  expect(await stageWithScope(1, { tenantId: 'open_scope' })).toBe('stale_response');

  for (const bad of [
    {},
    { scopeId: '' },
    { tenantId: '' },
    { scopeId: 42 },
    { tenantId: null },
    { scopeId: 'a', tenantId: 'b' },
    { scopeId: '', tenantId: 'open_scope' },
    { scopeId: 'open_scope', tenantId: null },
  ]) {
    expect(await stageWithScope(3, bad)).toBe('invalid_descriptor');
  }
});
