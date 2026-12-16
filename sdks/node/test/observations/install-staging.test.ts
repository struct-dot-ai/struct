import { afterAll, beforeAll, describe, expect, it, vi } from 'vitest';

import { Core } from '../../src/observations/runtime/core/core.js';
import { INFLATE_BUSY, SUPERSEDED } from '../../src/observations/runtime/core/install.js';
import { cleanupHarness, compile, configPackage, decode, type DefinitionRecord } from './runtime-harness.js';

const inflateGate = vi.hoisted(() => ({ hold: false, jobs: [] as (() => void)[] }));
vi.mock(import('../../src/observations/runtime/primordials.js'), async (original) => {
  const real = await original();
  return { ...real, saved: { ...real.saved, gunzip: (...args: Parameters<typeof real.saved.gunzip>) => {
    if (inflateGate.hold) inflateGate.jobs.push(() => real.saved.gunzip(...args));
    else real.saved.gunzip(...args);
  } } };
});

const moduleId = 'app/checkout.mjs';
const site = { symbol: 'checkout', params: ['value'], async: false, kind: 'function' };
let records: DefinitionRecord[];

beforeAll(() => {
  records = compile([{
    observation: 'checkout',
    definition: {
      target: { module: moduleId, symbol: site.symbol },
      at: { event: 'enter' },
      capture: { value: { read: "args['value']", type: 'int' } },
      emit: { event: { name: 'checkout.value', attributes: { value: { field: 'value' } } } },
    },
  }]);
});
afterAll(cleanupHarness);

function configuration(id: string) {
  const { payload, ...size } = configPackage(records, [{ id, definitions: [records[0].record.artifact.definition_id] }]);
  const descriptor = Buffer.from(JSON.stringify({ format: 'struct-config/1', scope: { incarnation: 'first' }, kind: 'full', ...size }));
  return { descriptor, payload };
}

function prepare() {
  const core = new Core(() => null);
  expect(core.configure({ resource: [] })).toBeNull();
  const module = core.registerModule(moduleId, { sites: [site] });
  const old = configuration('old');
  expect(core.init(old.descriptor, old.payload)).toBeNull();
  return { core, module };
}

function capture(core: Core, module: number, value: number) {
  core.enter(core.bind(module, 1)[0], undefined, [value], 10);
  const batch = core.drain();
  return batch === null ? [] : decode(batch, records).map(e => [e.observation, e.fields.value.int]);
}

describe('staged Observation installation', () => {
  it('keeps the old inflate reserved until it completes and lets a replacement retry without stale publication', async () => {
    const old = prepare();
    const replacement = prepare();
    const next = configuration('new');
    let current = true;
    inflateGate.hold = true;
    const pending = old.core.preparePackage(next.descriptor, next.payload, () => current);
    try {
      expect(inflateGate.jobs).toHaveLength(1);
      current = false;
      for (let i = 0; i < 4; i++) {
        expect(await replacement.core.preparePackage(next.descriptor, next.payload, () => true)).toBe(INFLATE_BUSY);
      }
      expect(inflateGate.jobs).toHaveLength(1);
    } finally {
      inflateGate.hold = false;
      for (const job of inflateGate.jobs.splice(0)) job();
    }
    expect(await pending).toBe(SUPERSEDED);
    expect(capture(old.core, old.module, 7)).toEqual([['old', '7']]);
    const prepared = await replacement.core.preparePackage(next.descriptor, next.payload, () => true);
    if (typeof prepared === 'string') throw Error(prepared);
    expect(replacement.core.publishPrepared(prepared)).toBe(true);
    expect(capture(replacement.core, replacement.module, 8)).toEqual([['new', '8']]);
  });

  it('keeps serving the previous bindings until the verified full package publishes', async () => {
    const { core, module } = prepare();
    const next = configuration('new');
    const prepared = await core.preparePackage(next.descriptor, next.payload, () => true);
    if (typeof prepared === 'string') throw new Error(prepared);
    expect(capture(core, module, 7)).toEqual([['old', '7']]);
    expect(core.publishPrepared(prepared)).toBe(true);
    expect(capture(core, module, 8)).toEqual([['new', '8']]);
  });

  it('does not publish a plan prepared before a registration or a stop fence', async () => {
    const { core, module } = prepare();
    const next = configuration('new');
    const prepared = await core.preparePackage(next.descriptor, next.payload, () => true);
    if (typeof prepared === 'string') throw new Error(prepared);
    core.registerModule('app/late.mjs', { sites: [site] });
    expect(core.publishPrepared(prepared)).toBe(false);
    expect(capture(core, module, 1)).toEqual([['old', '1']]);
    expect(await core.preparePackage(next.descriptor, next.payload, () => false)).toBe('install_superseded');
    expect(capture(core, module, 2)).toEqual([['old', '2']]);
  });
});
