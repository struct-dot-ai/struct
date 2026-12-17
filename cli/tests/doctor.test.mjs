import assert from 'node:assert/strict';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

const scope = {
  createdAt: '2026-01-01T00:00:00Z',
  archivedAt: null,
  archiveVersion: 0,
  baselineRevision: 1,
  headRevision: 1,
  readyRevision: 1,
  incarnation: 'initial',
  id: 'scope-1',
  serviceName: "a\\b'c",
  environment: 'dev',
};
const args = ['--service', scope.serviceName, '--environment', scope.environment];
let server;
let home;
let calls;
const issue = (conditionKey) => ({
  conditionKey,
  streamId: 'private-host',
  reason: 'private-reason',
  code: 'private-code',
});

beforeEach(async () => {
  server = await startStruct();
  server.state.envTokens = { 'at-test': 't-acme' };
  home = await tempHome();
  calls = [];
});
afterEach(async () => {
  await server.close();
  await removeHome(home);
});

function serve({
  values = { spans: 4, logs: 3, http: 0 },
  scopes = [scope],
  status = 200,
  verifyStatus = 200,
  evidence = {},
  response = {},
} = {}) {
  server.state.api = async (request) => {
    calls.push(request);
    switch (`${request.method} ${request.path}`) {
      case 'POST /api/telemetry/query':
        if (typeof response === 'function') return response(request.body.document);
        return { body: { ok: true, result: { rows: [{ values }] }, ...response } };
      case 'GET /api/observations/scopes':
        return { status, body: { scopes } };
      case 'GET /api/observations/scopes/scope-1/verify':
        return {
          status: verifyStatus,
          body: {
            scope,
            artifactReady: true,
            summary: { unhealthy: 0, total: 1, stopped: 0 },
            observations: [],
            ...evidence,
          },
        };
    }
  };
}

async function run(flags = args, json = true, selfHosted = false) {
  const output = await runCli(['doctor', ...flags, ...(json ? ['--json'] : [])], {
    home,
    selfHosted,
    server: server.origin(),
    env: { STRUCT_TOKEN: 'at-test', STRUCT_PROMPT_DISABLED: '1' },
  });
  if (json) assert.equal(output.lines.length, 1, output.stdout + output.stderr);
  return { ...output, data: json ? JSON.parse(output.lines[0]) : undefined };
}

test('doctor scopes traffic and does not infer Observation readiness from ordinary spans', async () => {
  serve({
    scopes: [
      { ...scope, environment: 'prod' },
      { ...scope, serviceName: 'other' },
      { ...scope, archivedAt: '2026-01-01' },
    ],
  });
  const { code, data } = await run();
  assert.equal(code, 0);
  assert.deepEqual(data.telemetry, {
    spans: 4,
    logs: 3,
    httpInstrumentation: 'unknown',
    partial: false,
  });
  assert.equal(data.observations.verification, 'no_scope');
  assert.equal(data.observations.targetPreparation, 'unknown');
  assert.equal(data.observations.configurationPolling, 'unknown');
  assert.equal(data.observations.delivery, 'unknown');
  assert.equal(calls.length, 3);
  const { document } = calls[0].body;
  assert.equal(document.range.last, '900s');
  for (const query of document.queries) {
    assert.ok(
      query.filter.startsWith(
        "service.name = 'a\\\\b\\'c' AND resource.deployment.environment.name = 'dev' AND struct.observation.id NOT EXISTS"
      )
    );
    assert.equal(query.aggregation, 'count()');
  }
  assert.match(
    calls[1].body.document.queries.find((q) => q.signal === 'logs').filter,
    /log.event_name NOT IN/
  );
});

test('doctor shows captures and simultaneous configuration and transform problems without private fields', async () => {
  serve({
    values: { spans: 5, logs: 0, http: 3 },
    scopes: [{ ...scope, environment: 'prod', id: 'wrong' }, scope],
    evidence: {
      artifactReady: false,
      observations: [{ traceCount: 2 }],
      processHealthIssues: [
        issue('configuration'),
        issue('process:transform'),
        issue('transform:private-path'),
      ],
    },
  });
  const { code, data, stdout } = await run([...args, '--since', '2h']);
  assert.equal(code, 0);
  assert.equal(calls[3].query.get('since_seconds'), '7200');
  assert.equal(data.telemetry.httpInstrumentation, 'scope_seen');
  assert.equal(data.observations.targetPreparation, 'issue_reported');
  assert.equal(data.observations.configurationPolling, 'issue_reported');
  assert.equal(data.observations.delivery, 'captured');
  assert.equal(data.observations.artifactReady, false);
  assert.doesNotMatch(stdout, /private-/);
  const text = await run(args, false);
  assert.match(text.stdout, /Configuration polling: issue_reported/);
  assert.match(text.stdout, /Observation delivery: captured/);
  assert.doesNotMatch(text.stdout, /private-/);
});

test('doctor reports capture independently of current polling or pending artifacts', async () => {
  serve({ evidence: { observations: [{ logCount: 1 }] } });
  const captured = (await run()).data.observations;
  assert.equal(captured.targetPreparation, 'capture_seen');
  assert.equal(captured.configurationPolling, 'unknown');
  serve({ evidence: { artifactReady: false } });
  assert.equal((await run()).data.observations.delivery, 'no_capture_seen');
});

test('doctor retains ordinary evidence on forbidden verification and surfaces query failures', async () => {
  serve({ status: 403, response: { plan: { historyNotes: ['partial history'] } } });
  const refused = await run();
  assert.equal(refused.data.telemetry.partial, true);
  assert.equal(refused.data.observations.verification, 'forbidden');
  assert.equal(refused.data.observations.delivery, 'unknown');
  serve({ response: { ok: false, errors: ['invalid query'] } });
  assert.equal((await run()).data.error.code, 'query_invalid');
  serve({ values: {} });
  assert.equal((await run()).data.error.code, 'unexpected_response');
});

test('doctor rejects invalid input before sending a request', async () => {
  serve();
  for (const flags of [
    [],
    [...args, '--since', '35d'],
    ['--service', '  ', '--environment', 'dev'],
    ['--service', 'x', '--environment', 'dev\n'],
  ]) {
    assert.equal((await run(flags)).code, 2);
  }
  assert.equal(calls.length, 0);
});

test('doctor keeps trace evidence if the log catalog does not know the environment field', async () => {
  serve({
    response: (document) => {
      if (document.queries[0].signal === 'logs')
        return {
          body: {
            ok: false,
            errors: ["unknown field 'resource.deployment.environment.name' for logs"],
          },
        };
      return { body: { ok: true, result: { rows: [{ values: { spans: 2, http: 1 } }] } } };
    },
  });
  const { data } = await run();
  assert.deepEqual(data.telemetry, {
    spans: 2,
    logs: null,
    httpInstrumentation: 'scope_seen',
    partial: true,
  });
  assert.equal(calls.length, 4);
});

test('doctor reads the same scoped report on a self-hosted target', async () => {
  serve({ evidence: { observations: [{ logCount: 1 }] } });
  const { code, data } = await run(args, true, true);
  assert.equal(code, 0);
  assert.equal(data.observations.scopeId, scope.id);
  assert.equal(data.observations.delivery, 'captured');
  assert.equal(data.observations.configurationPolling, 'unknown');
  assert.deepEqual(calls.map(({ method, path }) => [method, path]), [
    ['POST', '/api/telemetry/query'],
    ['POST', '/api/telemetry/query'],
    ['GET', '/api/observations/scopes'],
    ['GET', '/api/observations/scopes/scope-1/verify'],
  ]);
});

test('doctor preserves self-hosted telemetry without Observation access', async () => {
  serve({ status: 403 });
  const { code, data } = await run(args, true, true);
  assert.equal(code, 0);
  assert.equal(data.telemetry.spans, 4);
  assert.equal(data.observations.verification, 'forbidden');
  assert.equal(calls.length, 3);
});

for (const selfHosted of [false, true]) {
  const mode = selfHosted ? 'self-hosted' : 'cloud';
  const report = async () => {
    const json = await run(args, true, selfHosted);
    const text = await run(args, false, selfHosted);
    assert.equal(json.code, 0, json.stdout + json.stderr);
    assert.equal(text.code, 0, text.stdout + text.stderr);
    assert.doesNotMatch(json.stdout + json.stderr + text.stdout + text.stderr, /private-/);
    const obs = json.data.observations;
    assert.ok(text.stdout.includes('Target preparation: ' + obs.targetPreparation));
    assert.ok(text.stdout.includes('Observation delivery: ' + obs.delivery));
    assert.ok(text.stdout.includes('Observation verification: ' + obs.verification));
    for (const line of json.data.guidance) assert.ok(text.stdout.includes(line));
    return json.data;
  };

  test(mode + ' distinguishes failed target binding from output errors alongside captures', async () => {
    const good = { observationId: 'live', enabled: true, status: 'delivering', traceCount: 1 };
    for (const [key, failed] of [
      ['binding:private-id', true],
      ['binding:private-id:baseline', true],
      ['metric-registration:private-id:v1', false],
      ['span:private-id', false],
    ]) {
      const other = {
        observationId: 'private-id',
        enabled: true,
        status: 'unhealthy',
        healthIssues: [{ ...issue(key), observationId: 'private-id' }],
      };
      serve({ evidence: { observations: [good, other], summary: { total: 2, stopped: 0, unhealthy: 1 } } });
      const { observations, guidance } = await report();
      assert.equal(observations.delivery, 'captured');
      assert.equal(observations.targetPreparation, failed ? 'issue_reported' : 'capture_seen');
      assert.equal(guidance.some((line) => line.includes('Check target preparation')), failed);
    }
  });

  test(mode + ' rejects scope changes and retains counts after denied verification', async () => {
    for (const changed of [
      { id: 'other' },
      { environment: 'other' },
      { incarnation: 'replacement' },
      { archivedAt: '2026-01-02T00:00:00Z' },
    ]) {
      serve({ evidence: { scope: { ...scope, ...changed }, observations: [{ traceCount: 1 }] } });
      const mismatch = await run(args, true, selfHosted);
      assert.equal(mismatch.code, 1);
      assert.equal(mismatch.data.error.code, 'unexpected_response');
      assert.deepEqual(Object.keys(mismatch.data), ['error']);
    }
    serve({ verifyStatus: 403 });
    const { observations, telemetry } = await report();
    assert.equal(calls.at(-1).path, '/api/observations/scopes/scope-1/verify');
    assert.equal(telemetry.spans, 4);
    assert.equal(telemetry.logs, 3);
    assert.equal(observations.verification, 'forbidden');
    assert.equal(observations.delivery, 'unknown');
    assert.equal(observations.targetPreparation, 'unknown');
  });

  test(mode + ' distinguishes metrics, truncated verification and inactive baselines', async () => {
    serve({ evidence: { observations: [{ metricsSeen: ['checkout'] }] } });
    const metric = (await report()).observations;
    assert.equal(metric.delivery, 'metric_name_seen');
    assert.equal(metric.targetPreparation, 'unknown');
    for (const evidence of [
      { truncated: true },
      { healthTruncated: true },
      { observations: [{ metricsTruncated: true }] },
    ]) {
      serve({ evidence });
      const partial = (await report()).observations;
      assert.equal(partial.verification, 'partial');
      assert.equal(partial.delivery, 'unknown');
    }
    for (const total of [0, 2]) {
      for (const truncated of [true, false]) {
        serve({ evidence: { summary: { total, stopped: total, unhealthy: 0 }, truncated } });
        const { observations, guidance } = await report();
        assert.equal(observations.delivery, truncated ? 'unknown' : 'no_capture_seen');
        assert.equal(observations.configurationPolling, 'unknown');
        assert.equal(guidance.some((line) => line.includes('No active Observations found')), !truncated);
        assert.equal(guidance.some((line) => line.includes('Check SDK initialization')), truncated);
      }
    }
  });
}
