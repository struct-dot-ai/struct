import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterAll, expect, it } from 'vitest';
import { startObservations } from '../../src/observations/runtime/index.js';
import { cleanupHarness, compile, decode, ENVIRONMENT, fakeApi, SERVICE } from './runtime-harness.js';
import { evaluate, guard, removeRuntime } from './transform-harness.js';

const root = mkdtempSync(join(tmpdir(), 'struct-check-'));
const file = join(root, 'observations.json');
const source = join(root, 'pay.ts');
writeFileSync(join(root, 'package.json'), JSON.stringify({ name: '@acme/agent', type: 'module' }));
afterAll(() => {
  cleanupHarness();
  rmSync(root, { recursive: true, force: true });
});

function version(name: string, path = 'pay.ts') {
  return { definition: {
    target: { module: '@acme/agent/' + path, symbol: 'pay' },
    at: { event: 'enter' },
    capture: { amount: { read: `args['${name}']`, type: 'int' } },
    emit: { event: { name: 'payment', attributes: { amount: { field: 'amount' } } } },
  } };
}

function check(...offers: ReturnType<typeof version>[][]) {
  const observations = offers.map((versions, i) => ({ id: 'pay.' + i, description: 'Amount', versions }));
  writeFileSync(file, JSON.stringify({ version: '0.1.0', runtime: 'node', observations }));
  const output = execFileSync(process.execPath, [
    '--import', 'tsx', 'scripts/check-observations.ts', '--file', file, '--root', root,
  ], { encoding: 'utf8' });
  return JSON.parse(output).observations;
}

it('predicts the same fallback and named argument as a running, guarded module', async () => {
  const code = 'export function pay(total: number) { return total; }';
  writeFileSync(source, code);
  const versions = [version('amount'), version('total')];
  const [result, single, renamed] = check(versions, [versions[0]], [versions[1]]);
  expect(result).toMatchObject({
    status: 'fallback', selectedIndex: 1,
    candidates: [{ code: 'parameter_not_found', params: ['total'], line: 1 }, { state: 'selected' }],
  });
  expect(single.status).toBe('incompatible');
  expect(renamed.status).toBe('compatible');
  expect(readFileSync(source, 'utf8')).toBe(code);

  const records = compile(versions.map(v => ({ observation: 'pay.0', ...v })));
  const api = await fakeApi();
  api.serve(records, [{ id: 'pay.0', definitions: records.map(r => r.record.artifact.definition_id) }]);
  const live = startObservations({
    apiKey: 'sk-runtime-test', apiUrl: api.url, endpoint: api.url, service: SERVICE, environment: ENVIRONMENT,
    resource: {}, sdkVersion: '0.0.0-dev.1', logger: () => undefined, env: {}, intervalMs: 60_000,
  });
  try {
    if (!('runtime' in live)) throw new Error(live.notStarted);
    const runtime = live.runtime;
    await runtime.ready;
    const { pay } = evaluate(guard(code, 'pay.ts').code, 'pay.ts');
    await runtime.pollNow();
    pay(42);
    await runtime.forceFlush();
    const selection = runtime.coreHealth()?.selections[0];
    expect(selection?.candidates.find(c => c.state === 'selected')?.index).toBe(result.selectedIndex);
    expect(api.batches.flatMap(batch => decode(batch, records))[0]?.fields.amount).toEqual({ int: '42' });
  } finally {
    if ('runtime' in live) live.runtime.stop();
    removeRuntime();
    await api.close();
  }
}, 120_000);

it('distinguishes unsupported functions and unresolved targets without executing the app', () => {
  writeFileSync(source, 'throw Error("do not execute"); export function* pay(amount) { yield amount; }');
  symlinkSync(source, join(root, 'link.ts'));
  const [generator, missing, linked] = check(
    [version('amount')], [version('id', 'missing.ts'), version('amount')], [version('id', 'link.ts')],
  );
  expect(generator).toMatchObject({ status: 'incompatible', candidates: [{ skip: 'generator' }] });
  expect(missing.status).toBe('unknown');
  expect(linked.status).toBe('unknown');
}, 120_000);

it('uses unguarded registration facts for sloppy CommonJS before selecting a fallback', () => {
  writeFileSync(join(root, 'legacy.cjs'), 'function pay(amount) { return amount; }');
  writeFileSync(source, 'export function pay(amount) { return amount; }');
  const legacy = version('amount', 'legacy.cjs');
  const [single, both] = check([legacy], [legacy, version('amount')]);
  expect(single).toMatchObject({
    status: 'incompatible', candidates: [{ code: 'unsupported_capability', skip: 'sloppy_mode' }],
  });
  expect(both).toMatchObject({ status: 'fallback', selectedIndex: 1 });
}, 120_000);
