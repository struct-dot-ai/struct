/**
 * The per-process cap on outstanding async reactions: in
 * its own file, because a promise that never settles keeps its place for the life of the process.
 * Repeated stop and re-enable cycles against never-settling promises level off at the cap, and an
 * async return past it ends as `blocked_read` with no reaction.
 */
import { afterAll, beforeAll, expect, it } from 'vitest';

import { MAX_OUTSTANDING_REACTIONS, reactions } from '../../src/observations/runtime/async-ending.js';
import { startObservations } from '../../src/observations/runtime/index.js';
import type { ObservationsRuntime } from '../../src/observations/runtime/runtime.js';
import { evaluate, guard } from './transform-harness.js';
import { cleanupHarness, compile, decode, ENVIRONMENT, fakeApi, SERVICE, type DefinitionRecord, type FakeApi } from './runtime-harness.js';

const SOURCE = `
export async function waitFor(mode: string): Promise<unknown> {
  if (mode === "never") return new Promise(() => {});
  return Promise.resolve(7);
}
`;

let api: FakeApi;
let records: DefinitionRecord[];

beforeAll(async () => {
  records = compile([
    {
      observation: 'obs_wait',
      definition: {
        target: { module: '@acme/agent/src/wait.ts', symbol: 'waitFor' },
        at: { event: 'return' },
        capture: { value: { read: 'result', type: 'int' } },
        emit: { event: { name: 'wait.result', severity: 'info', attributes: { 'wait.value': { field: 'value' } } } },
      },
    },
  ]);
  api = await fakeApi();
  api.serve(records, [{ id: 'obs_wait', definitions: [records[0].record.artifact.definition_id] }]);
}, 300_000);

afterAll(async () => {
  try {
    await api.close();
  } finally {
    cleanupHarness();
  }
});

async function cycle(): Promise<ObservationsRuntime> {
  const started = startObservations({
    apiKey: 'sk-runtime-test',
    apiUrl: api.url,
    endpoint: api.url,
    service: SERVICE,
    environment: ENVIRONMENT,
    resource: {},
    sdkVersion: '0.0.0-dev.1',
    logger: () => undefined,
    env: {},
    intervalMs: 60_000,
  });
  if (!('runtime' in started)) throw new Error(started.notStarted);
  await started.runtime.ready;
  await started.runtime.pollNow();
  return started.runtime;
}

it('levels off at the cap across stop and re-enable cycles', async () => {
  const { waitFor } = evaluate(guard(SOURCE, 'src/wait.ts').code, 'src/wait.ts');
  const before = reactions().outstanding;
  for (let round = 0; round < 3; round++) {
    const runtime = await cycle();
    for (let i = 0; i < MAX_OUTSTANDING_REACTIONS / 2 + 10; i++) void waitFor('never');
    expect(reactions().outstanding).toBeLessThanOrEqual(MAX_OUTSTANDING_REACTIONS);
    // Returned promises leave no open guard calls while their settlement reactions wait.
    expect(runtime.retained().invocations).toBe(0);
    // Returned promises wait for settlement with no open guard calls; stop releases their frames,
    // and hands the module's record back to the lazy registry for the next start to adopt.
    runtime.stop();
  }
  expect(reactions().outstanding).toBe(MAX_OUTSTANDING_REACTIONS);
  expect(before).toBe(0);

  // Past the cap, an async return that would wait on a plain promise ends as blocked_read.
  const runtime = await cycle();
  const capped = reactions().capped;
  expect(await waitFor('settles')).toBe(7);
  expect(reactions().capped).toBe(capped + 1);
  await runtime.forceFlush();
  const events = api.batches.flatMap((batch) => decode(batch, records));
  expect(events.map((e) => e.fields['wait.value'])).toContainEqual({ state: 'blocked_read' });
  expect(reactions().outstanding).toBe(MAX_OUTSTANDING_REACTIONS);
  runtime.stop();
});
