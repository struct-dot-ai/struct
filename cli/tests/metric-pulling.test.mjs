/**
 * `struct connections metric-polling …` and `struct scrape-endpoints …` against a local API
 * fixture (built CLI, no terminal), and the secret reader of the built module.
 */
import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import path from 'node:path';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

let struct;
let home;
let calls;

const TOKEN = 'at-agent';
// A value that must never be printed, wherever it was given.
const SECRET = 'sb_secret_0123456789abcdefDONOTPRINT';
const POLLING = '/api/connections/metric-polling';
const ENDPOINTS = '/api/metric-scrape-endpoints';

const PRESETS = {
  presets: [
    {
      key: 'supabase',
      label: 'Supabase',
      auth: 'basic',
      url: 'https://{project_ref}.supabase.co/customer/v1/privileged/metrics',
      parameters: ['project_ref'],
      username: 'service_role',
      secret: "The project's secret API key (sb_secret_...)",
      docs: 'https://supabase.com/docs/guides/telemetry/metrics',
    },
    {
      key: 'temporal_cloud',
      label: 'Temporal Cloud',
      auth: 'bearer',
      url: 'https://metrics.temporal.io/v1/metrics',
      parameters: [],
      username: null,
      secret: 'An API key of a service account with the Metrics Read-Only role',
      docs: 'https://docs.temporal.io/cloud/metrics/openmetrics',
    },
    {
      key: 'clickhouse_cloud',
      label: 'ClickHouse Cloud',
      auth: 'basic',
      url: 'https://api.clickhouse.cloud/v1/organizations/{organization_id}/services/{service_id}/prometheus?filtered_metrics=true',
      parameters: ['organization_id', 'service_id'],
      username: null,
      secret:
        'A ClickHouse Cloud API key: the key ID as the username, the key secret as the password',
      docs: 'https://clickhouse.com/docs',
    },
    {
      key: 'generic',
      label: 'Any Prometheus endpoint',
      auth: null,
      url: null,
      parameters: [],
      username: null,
      secret: 'Basic or bearer credentials, or none',
      docs: 'https://prometheus.io/docs/instrumenting/exposition_formats/',
    },
  ],
};

function scope(overrides = {}) {
  return {
    scopeId: '123456789012',
    region: 'us-east-2',
    targets: 8,
    polledThrough: '2026-11-13T03:14:00Z',
    lastAttemptAt: '2026-11-13T03:20:00Z',
    lastSuccessAt: '2026-11-13T03:20:00Z',
    lastError: null,
    dropped: 0,
    billableUnitsToday: 1200,
    ...overrides,
  };
}

function connection(overrides = {}) {
  return {
    connectionId: 'conn-aws',
    name: 'Prod AWS',
    provider: 'aws',
    enabled: true,
    billingUnit: 'metrics requested',
    dailyBudget: 300000,
    spentToday: 0,
    scopes: [scope()],
    ...overrides,
  };
}

function pollingStatus(overrides = {}) {
  return {
    observabilityEnabled: true,
    eligible: true,
    polling: true,
    cadenceSeconds: 300,
    grainSeconds: 60,
    polledThrough: '2026-11-13T03:14:00Z',
    connections: [connection()],
    metrics: [
      {
        name: 'aws_sqs_approximateageofoldestmessage_maximum',
        provider: 'aws',
        resourceKind: 'AWS/SQS',
        cloudMetric: 'ApproximateAgeOfOldestMessage',
        aggregation: 'Maximum',
        unit: 's',
        description: 'Age of the oldest message waiting.',
      },
      {
        name: 'azure_cpupercentage_average',
        provider: 'azure',
        resourceKind: 'microsoft.app/containerapps',
        cloudMetric: 'CpuPercentage',
        aggregation: 'Average',
        unit: null,
        description: null,
      },
    ],
    ...overrides,
  };
}

function endpoint(overrides = {}) {
  return {
    id: 'ep-1',
    name: 'supabase-abcd1234',
    url: 'https://abcd1234.supabase.co/customer/v1/privileged/metrics',
    preset: 'supabase',
    authType: 'basic',
    enabled: true,
    lastScrapeAt: null,
    lastSuccessAt: null,
    lastError: null,
    lastSamples: null,
    ...overrides,
  };
}

function scrapeResult(overrides = {}) {
  return {
    ok: true,
    error: null,
    name: 'supabase-abcd1234',
    url: 'https://abcd1234.supabase.co/customer/v1/privileged/metrics',
    durationSeconds: 0.42,
    samples: 3214,
    metricCount: 2,
    metrics: [
      { name: 'pg_up', type: 'gauge', samples: 1 },
      { name: 'rpc_duration_seconds', type: 'summary', samples: 6 },
    ],
    notAlertable: ['rpc_duration_seconds'],
    ...overrides,
  };
}

function routes(table) {
  struct.state.api = async (request) => {
    calls.push(request);
    const handler = table[`${request.method} ${request.rawPath}`];
    return handler ? handler(request) : undefined;
  };
}

const sent = (method, rawPath) =>
  calls.filter((call) => call.method === method && call.rawPath === rawPath);

beforeEach(async () => {
  struct = await startStruct();
  struct.state.envTokens = { [TOKEN]: 't-acme' };
  home = await tempHome();
  calls = [];
});

afterEach(async () => {
  await struct.close();
  await removeHome(home);
});

async function run(args, { json = true, env = {}, stdin } = {}) {
  const output = await runCli(json ? [...args, '--json'] : args, {
    home,
    server: struct.origin(),
    env: {
      STRUCT_TOKEN: TOKEN,
      STRUCT_SCRAPE_SECRET: undefined,
      STRUCT_SCRAPE_USERNAME: undefined,
      ...env,
    },
    stdin,
  });
  return { ...output, data: json && output.stdout ? JSON.parse(output.lines.at(-1)) : null };
}

function neverPrinted(output, value = SECRET) {
  assert.ok(!output.stdout.includes(value), 'stdout must not hold the secret');
  assert.ok(!output.stderr.includes(value), 'stderr must not hold the secret');
}

// ── cloud polling ───────────────────────────────────────────────────────────

test('metric-polling status prints the answer as is with --json, and says who is billed without it', async () => {
  const status = pollingStatus({
    connections: [
      connection({
        // What the budget is compared with. It is kept apart from the scopes, so it can be more
        // than they add up to (1,234 here) after a scope's progress was cleared.
        spentToday: 5678,
        scopes: [
          scope(),
          scope({
            region: 'us-west-2',
            dropped: 12,
            lastError:
              'waiting for the daily budget: one read of this scope can cost 12 metrics requested ' +
              'and 3 are available now; it is read whole when they are',
            billableUnitsToday: 34,
          }),
          // Failing since its first attempt: attempts happen, and none has succeeded.
          scope({
            region: 'us-east-1',
            polledThrough: null,
            lastSuccessAt: null,
            lastError: 'pull failed: Throttling',
            billableUnitsToday: 0,
          }),
        ],
      }),
      connection({
        connectionId: 'conn-azure',
        name: 'Prod Azure',
        provider: 'azure',
        enabled: false,
        billingUnit: 'API calls',
        dailyBudget: 100000,
        scopes: [],
      }),
    ],
  });
  routes({ [`GET ${POLLING}`]: () => ({ body: status }) });

  const json = await run(['connections', 'metric-polling', 'status']);
  assert.equal(json.code, 0);
  assert.equal(json.lines.length, 1);
  assert.deepEqual(json.data, status);

  const text = await run(['connections', 'metric-polling', 'status'], { json: false });
  assert.equal(text.code, 0);
  assert.match(text.stdout, /^Metric polling is running\.$/m);
  assert.match(text.stdout, /read every 5 minutes, as one point per minute/);
  assert.match(text.stdout, /complete through 2026-11-13T03:14:00Z/);
  assert.match(
    text.stdout,
    /The cloud provider bills these reads to your own cloud account, not to Struct\./
  );
  // Today's use is the workspace's durable count for that cloud, not a sum of its scopes.
  assert.match(text.stdout, /USED TODAY \(UTC\)\s+DAILY BUDGET/);
  assert.match(text.stdout, /conn-aws\s+aws\s+Prod AWS\s+on\s+5,678 metrics requested\s+300,000/);
  assert.match(text.stdout, /conn-azure\s+azure\s+Prod Azure\s+off\s+0 API calls\s+100,000/);
  // A scope the budget can't cover is not read at all, and the server's reason is shown once.
  assert.match(
    text.stdout,
    /123456789012 us-west-2 .* not read in the last cycle \(12 read\(s\)\): waiting for the daily budget: one read of this scope can cost 12 metrics requested/
  );
  assert.doesNotMatch(text.stdout, /last error: waiting for the daily budget/);
  // The time shown is the last pull that worked, so a scope that has only failed says so.
  assert.match(
    text.stdout,
    /123456789012 us-east-2 .* last successful pull (just now|\d+[mhd] ago)/
  );
  assert.match(
    text.stdout,
    /123456789012 us-east-1 .* nothing read yet {2}· {2}last successful pull never {2}· {2}last error: pull failed: Throttling$/m
  );
  assert.doesNotMatch(text.stdout, /last pull/);
  assert.match(text.stdout, /2 metrics are pulled .*\(1 aws, 1 azure\)/);

  const metrics = await run(['connections', 'metric-polling', 'status', '--metrics'], {
    json: false,
  });
  assert.equal(metrics.code, 0);
  assert.match(
    metrics.stdout,
    /^METRIC\s+PROVIDER\s+RESOURCE KIND\s+CLOUD METRIC\s+AGGREGATION\s+UNIT$/m
  );
  assert.match(
    metrics.stdout,
    /aws_sqs_approximateageofoldestmessage_maximum\s+aws\s+AWS\/SQS\s+ApproximateAgeOfOldestMessage\s+Maximum\s+s/
  );
  assert.doesNotMatch(metrics.stdout, /Metric polling is running/);
});

test('metric-polling status says why nothing is polled', async () => {
  const cases = [
    [
      { connections: [], eligible: false, polling: false, metrics: [] },
      /nothing to poll: no AWS, Azure or Google Cloud connection/,
    ],
    [
      {
        eligible: false,
        polling: false,
        connections: [connection({ enabled: false, scopes: [] })],
      },
      /off for every cloud connection.*metric-polling enable <id>/,
    ],
    // Should be polled, but nothing ran: what a workspace sees before pulls start.
    [
      { eligible: true, polling: false, polledThrough: null },
      /is on, but Struct attempted no pull in the last 15 minutes/,
    ],
  ];
  for (const [overrides, expected] of cases) {
    routes({ [`GET ${POLLING}`]: () => ({ body: pollingStatus(overrides) }) });
    const { code, stdout } = await run(['connections', 'metric-polling', 'status'], {
      json: false,
    });
    assert.equal(code, 0);
    assert.match(stdout.split('\n')[0], expected);
  }
});

test('metric-polling enable and disable set one connection and say who is billed', async () => {
  routes({
    'PUT /api/connections/conn-aws/metric-polling': ({ body }) => ({
      body: connection({ enabled: body.enabled, scopes: [] }),
    }),
  });

  const on = await run(['connections', 'metric-polling', 'enable', 'conn-aws']);
  assert.equal(on.code, 0);
  assert.deepEqual(calls.at(-1).body, { enabled: true });
  assert.equal(on.data.connectionId, 'conn-aws');
  assert.equal(on.data.enabled, true);

  const text = await run(['connections', 'metric-polling', 'enable', 'conn-aws'], { json: false });
  assert.match(text.stdout, /Metric polling is on for Prod AWS \(aws\)\./);
  assert.match(
    text.stdout,
    /bills these reads to your own cloud account, not to Struct\. Billed in metrics requested, up to 300,000 a day/
  );

  const off = await run(['connections', 'metric-polling', 'disable', 'conn-aws'], { json: false });
  assert.equal(off.code, 0);
  assert.deepEqual(calls.at(-1).body, { enabled: false });
  assert.match(
    off.stdout,
    /Metric polling is off for Prod AWS \(aws\): reads stop at the next cycle\./
  );
  assert.match(off.stdout, /Turning it on again starts from the present\./);
});

test('metric-polling refuses a connection that is not a cloud connection, and an id that is not one', async () => {
  routes({
    'PUT /api/connections/conn-datadog/metric-polling': () => ({
      status: 404,
      body: { detail: 'Cloud connection not found' },
    }),
  });
  const missing = await run(['connections', 'metric-polling', 'enable', 'conn-datadog']);
  assert.equal(missing.code, 1);
  assert.equal(missing.data.error.code, 'connection_not_found');
  assert.match(missing.data.error.message, /No AWS, Azure or Google Cloud connection with that id/);

  calls = [];
  const pasted = await run(['connections', 'metric-polling', 'disable', `../${SECRET}`]);
  assert.equal(pasted.code, 2);
  assert.equal(calls.length, 0);
  neverPrinted(pasted);
});

function budget(overrides = {}) {
  return {
    provider: 'aws',
    billingUnit: 'metrics requested',
    dailyBudget: 500000,
    defaultDailyBudget: 300000,
    maxDailyBudget: 3000000,
    source: 'workspace',
    spentToday: 1200,
    ...overrides,
  };
}

test("metric-polling budget set and reset change one cloud's daily budget and say who is billed", async () => {
  routes({
    [`PUT ${POLLING}/budgets/aws`]: ({ body }) => ({
      body: budget({ dailyBudget: body.dailyBudget }),
    }),
    [`DELETE ${POLLING}/budgets/aws`]: () => ({
      body: budget({ dailyBudget: 300000, source: 'default' }),
    }),
  });

  const set = await run(['connections', 'metric-polling', 'budget', 'set', 'aws', '500000']);
  assert.equal(set.code, 0);
  assert.deepEqual(calls.at(-1).body, { dailyBudget: 500000 });
  assert.deepEqual(set.data, budget());

  const text = await run(['connections', 'metric-polling', 'budget', 'set', 'AWS', '500000'], {
    json: false,
  });
  assert.match(
    text.stdout,
    /^The daily budget for AWS is now 500,000 metrics requested a day \(UTC\) for the workspace\. Struct's default is 300,000\.$/m
  );
  assert.match(text.stdout, /bills these reads to your own cloud account, not to Struct\./);
  assert.doesNotMatch(text.stdout, /reads nothing more/);

  // Lowered below what was used today: nothing more is read until the next UTC day.
  const lowered = await run(['connections', 'metric-polling', 'budget', 'set', 'aws', '1000'], {
    json: false,
  });
  assert.match(
    lowered.stdout,
    /Today's use, 1,200 metrics requested, already reaches it: Struct reads nothing more on AWS until 00:00 UTC\. What was used today stays counted\./
  );

  const reset = await run(['connections', 'metric-polling', 'budget', 'reset', 'aws'], {
    json: false,
  });
  assert.equal(reset.code, 0);
  assert.equal(sent('DELETE', `${POLLING}/budgets/aws`).length, 1);
  assert.match(
    reset.stdout,
    /^The daily budget for AWS is Struct's default: 300,000 metrics requested a day \(UTC\) for the workspace\.$/m
  );
});

test('metric-polling budget refuses what it cannot send, and keeps the server range', async () => {
  for (const args of [
    ['set', 'datadog', '100'],
    ['set', `../${SECRET}`, '100'],
    ['set', 'aws', '0'],
    ['set', 'aws', '1.5'],
    ['set', 'aws', '5e5'],
    ['set', 'aws', SECRET],
    ['reset', 'gcloud'],
  ]) {
    calls = [];
    const refused = await run(['connections', 'metric-polling', 'budget', ...args]);
    assert.equal(refused.code, 2, args.join(' '));
    assert.equal(calls.length, 0);
    neverPrinted(refused);
  }

  routes({
    [`PUT ${POLLING}/budgets/gcp`]: () => ({
      status: 400,
      body: {
        detail: {
          code: 'budget_out_of_range',
          message:
            "A daily budget for Google Cloud is a whole number from 1 to 20,000,000 time series returned, ten times Struct's default.",
        },
      },
    }),
  });
  const over = await run(['connections', 'metric-polling', 'budget', 'set', 'gcp', '99999999']);
  assert.equal(over.code, 1);
  assert.equal(over.data.error.code, 'budget_out_of_range');
  assert.match(over.data.error.message, /from 1 to 20,000,000 time series returned/);
});

function scopeSetting(overrides = {}) {
  return {
    provider: 'aws',
    scopeId: '123456789012',
    region: 'us-west-2',
    enabled: false,
    ...overrides,
  };
}

test('metric-polling scope disable and enable turn one cloud scope off and on for the workspace', async () => {
  routes({
    [`PUT ${POLLING}/scopes`]: ({ body }) => ({ body: scopeSetting(body) }),
  });

  const off = await run([
    'connections',
    'metric-polling',
    'scope',
    'disable',
    'aws',
    '123456789012',
    'us-west-2',
  ]);
  assert.equal(off.code, 0);
  assert.deepEqual(calls.at(-1).body, {
    provider: 'aws',
    scopeId: '123456789012',
    region: 'us-west-2',
    enabled: false,
  });
  assert.deepEqual(off.data, scopeSetting());

  const offText = await run(
    ['connections', 'metric-polling', 'scope', 'disable', 'aws', '123456789012', 'us-west-2'],
    { json: false }
  );
  assert.match(
    offText.stdout,
    /^Metric polling is off for AWS 123456789012 us-west-2, whichever connection reaches it: reads stop at the next cycle, and monitors no longer wait for it\.$/m
  );
  assert.match(offText.stdout, /Turning it on again starts from the present\./);

  const on = await run(
    ['connections', 'metric-polling', 'scope', 'enable', 'gcp', 'acme-staging'],
    {
      json: false,
    }
  );
  assert.equal(on.code, 0);
  assert.deepEqual(calls.at(-1).body, {
    provider: 'gcp',
    scopeId: 'acme-staging',
    region: null,
    enabled: true,
  });
  assert.match(
    on.stdout,
    /^Metric polling is on again for Google Cloud acme-staging: Struct reads it from the present at the next cycle, not the minutes while it was off\.$/m
  );
  assert.match(on.stdout, /bills these reads to your own cloud account, not to Struct\./);
});

test('metric-polling scope refuses a scope it cannot name, and one the server has not found', async () => {
  for (const [args, code] of [
    [['aws', '123456789012'], 'missing_fields'],
    [['gcp', 'acme-prod', 'us-central1'], 'usage_error'],
    [['datadog', 'acme-prod'], 'usage_error'],
    [['azure', `../${SECRET}`], 'usage_error'],
    [['aws', '123456789012', `${SECRET}!`], 'usage_error'],
  ]) {
    calls = [];
    const refused = await run(['connections', 'metric-polling', 'scope', 'disable', ...args]);
    assert.equal(refused.code, 2, args.join(' '));
    assert.equal(refused.data.error.code, code);
    assert.equal(calls.length, 0);
    neverPrinted(refused);
  }

  routes({
    [`PUT ${POLLING}/scopes`]: () => ({
      status: 404,
      body: { detail: 'Struct has not found that scope for this workspace.' },
    }),
  });
  const missing = await run([
    'connections',
    'metric-polling',
    'scope',
    'disable',
    'aws',
    '123456789012',
    'eu-west-3',
  ]);
  assert.equal(missing.code, 1);
  assert.equal(missing.data.error.code, 'scope_not_found');
  assert.match(missing.data.error.message, /metric-polling status` to see the scopes it found/);
});

test('metric-polling status marks a budget the workspace set and a scope turned off', async () => {
  const status = pollingStatus({
    connections: [
      connection({
        dailyBudget: 500000,
        scopes: [scope(), scope({ region: 'us-west-2', enabled: false, polledThrough: null })],
      }),
    ],
    budgets: [
      budget({ spentToday: 0 }),
      budget({
        provider: 'azure',
        billingUnit: 'API calls',
        dailyBudget: 100000,
        defaultDailyBudget: 100000,
        maxDailyBudget: 1000000,
        source: 'default',
        spentToday: 0,
      }),
    ],
  });
  routes({ [`GET ${POLLING}`]: () => ({ body: status }) });

  const text = await run(['connections', 'metric-polling', 'status'], { json: false });
  assert.equal(text.code, 0);
  assert.match(text.stdout, /^Metric polling is running\.$/m);
  assert.match(
    text.stdout,
    /conn-aws\s+aws\s+Prod AWS\s+on\s+0 metrics requested\s+500,000 \(set\)/
  );
  assert.match(
    text.stdout,
    /^ {2}123456789012 us-west-2 {2}· {2}turned off: not read, and monitors do not wait for it$/m
  );
  assert.match(text.stdout, /123456789012 us-east-2 .* read through 2026-11-13T03:14:00Z/);

  // Every scope off: the first line says so, and how to turn one on.
  routes({
    [`GET ${POLLING}`]: () => ({
      body: pollingStatus({
        polling: false,
        connections: [connection({ scopes: [scope({ enabled: false, polledThrough: null })] })],
        budgets: [budget({ dailyBudget: 300000, source: 'default', spentToday: 0 })],
      }),
    }),
  });
  const allOff = await run(['connections', 'metric-polling', 'status'], { json: false });
  assert.match(
    allOff.stdout.split('\n')[0],
    /every scope Struct found is turned off\. Turn one on with `struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ connections metric-polling scope enable <cloud> <scope-id> \[region\]`\./
  );
  assert.match(
    allOff.stdout,
    /conn-aws\s+aws\s+Prod AWS\s+on\s+0 metrics requested\s+300,000 \(default\)/
  );

  // A budget set for a cloud with no connection yet is shown apart: no connection row would show it.
  const gcpSet = budget({
    provider: 'gcp',
    billingUnit: 'time series returned',
    dailyBudget: 1000,
    defaultDailyBudget: 2000000,
    maxDailyBudget: 20000000,
    source: 'workspace',
    spentToday: 0,
  });
  for (const connections of [[connection()], []]) {
    routes({
      [`GET ${POLLING}`]: () => ({
        body: pollingStatus({ connections, budgets: [budget({ spentToday: 0 }), gcpSet] }),
      }),
    });
    const unconnected = await run(['connections', 'metric-polling', 'status'], { json: false });
    assert.equal(unconnected.code, 0);
    assert.match(unconnected.stdout, /^Daily budgets set for clouds with no connection:$/m);
    assert.match(
      unconnected.stdout,
      /^ {2}Google Cloud: 1,000 time series returned a day \(set\); no connection yet$/m
    );
  }
});

// ── scrape endpoints ────────────────────────────────────────────────────────

test('scrape-endpoints presets lists what each preset needs', async () => {
  routes({ [`GET ${ENDPOINTS}/presets`]: () => ({ body: PRESETS }) });

  const json = await run(['scrape-endpoints', 'presets']);
  assert.equal(json.code, 0);
  assert.deepEqual(json.data, PRESETS);

  const text = await run(['scrape-endpoints', 'presets'], { json: false });
  assert.match(text.stdout, /^supabase {2}Supabase$/m);
  assert.match(text.stdout, /Sign-in: basic credentials, user service_role/);
  assert.match(text.stdout, /Needs: {3}--param project_ref=<value>$/m);
  assert.match(
    text.stdout,
    /Needs: {3}--param organization_id=<value> --param service_id=<value> --username <name>$/m
  );
  assert.match(text.stdout, /Needs: {3}only the secret$/m);
  // A generic endpoint has no name of its own, and signs in with nothing unless told how: a
  // username is needed only for basic credentials.
  assert.match(text.stdout, /Needs: {3}--url <endpoint URL> --name <name>$/m);
  assert.match(
    text.stdout,
    /Sign-in: none, or --auth basic with --username <name>, or --auth bearer$/m
  );
  assert.doesNotMatch(text.stdout, /Needs: .*--auth/);
  assert.match(
    text.stdout,
    /STRUCT_SCRAPE_SECRET, --secret-env <NAME>, --secret-file <path> or --secret-stdin, never from a flag value/
  );
});

test('scrape-endpoints test scrapes once with the preset and the secret, and saves nothing', async () => {
  routes({
    [`GET ${ENDPOINTS}/presets`]: () => ({ body: PRESETS }),
    [`POST ${ENDPOINTS}/test`]: () => ({ body: scrapeResult() }),
  });

  const output = await run(
    ['scrape-endpoints', 'test', 'supabase', '--param', 'project_ref=abcd1234'],
    {
      env: { STRUCT_SCRAPE_SECRET: SECRET },
    }
  );
  assert.equal(output.code, 0);
  assert.deepEqual(output.data, scrapeResult());
  assert.deepEqual(sent('POST', `${ENDPOINTS}/test`)[0].body, {
    preset: 'supabase',
    parameters: { project_ref: 'abcd1234' },
    enabled: true,
    // The preset fixes the user (service_role), so none is sent.
    auth: { type: 'basic', password: SECRET },
  });
  assert.equal(sent('POST', ENDPOINTS).length, 0);
  neverPrinted(output);

  const text = await run(
    ['scrape-endpoints', 'test', 'supabase', '--param', 'project_ref=abcd1234'],
    {
      json: false,
      env: { STRUCT_SCRAPE_SECRET: SECRET },
    }
  );
  assert.match(
    text.stdout,
    /The scrape of supabase-abcd1234 answered in 0\.42 s: 3,214 samples in 2 metrics\./
  );
  assert.match(
    text.stdout,
    /1 of them are Prometheus summaries: Struct can store them, but monitors cannot read them yet \(rpc_duration_seconds\)/
  );
  // A test stores nothing, so it never says it stored something.
  assert.doesNotMatch(text.stdout, /: stored,/);
  assert.match(text.stdout, /pg_up\s+gauge\s+1/);
  assert.match(text.stdout, /^Nothing was saved\.$/m);
  neverPrinted(text);
});

test('scrape-endpoints test reports a failed scrape with ok false and exit 0', async () => {
  const failed = scrapeResult({
    ok: false,
    error: 'the endpoint answered HTTP 401',
    samples: 0,
    metricCount: 0,
    metrics: [],
    notAlertable: [],
  });
  routes({
    [`GET ${ENDPOINTS}/presets`]: () => ({ body: PRESETS }),
    [`POST ${ENDPOINTS}/test`]: () => ({ body: failed }),
  });
  const json = await run(['scrape-endpoints', 'test', 'temporal-cloud'], {
    env: { STRUCT_SCRAPE_SECRET: SECRET },
  });
  assert.equal(json.code, 0);
  assert.equal(json.data.ok, false);
  // A bearer preset sends the secret as the token; `temporal-cloud` names `temporal_cloud`.
  assert.deepEqual(sent('POST', `${ENDPOINTS}/test`)[0].body, {
    preset: 'temporal_cloud',
    parameters: {},
    enabled: true,
    auth: { type: 'bearer', token: SECRET },
  });
  const text = await run(['scrape-endpoints', 'test', 'temporal_cloud'], {
    json: false,
    env: { STRUCT_SCRAPE_SECRET: SECRET },
  });
  assert.equal(text.code, 0);
  assert.match(
    text.stdout,
    /The scrape of supabase-abcd1234 failed: the endpoint answered HTTP 401\./
  );
});

test('the secret comes from a named variable, a file or stdin, exactly one of them', async () => {
  routes({
    [`GET ${ENDPOINTS}/presets`]: () => ({ body: PRESETS }),
    [`POST ${ENDPOINTS}/test`]: () => ({ body: scrapeResult() }),
  });
  const base = ['scrape-endpoints', 'test', 'supabase', '--param', 'project_ref=abcd1234'];
  const password = () => sent('POST', `${ENDPOINTS}/test`).at(-1).body.auth.password;

  const named = await run([...base, '--secret-env', 'SUPABASE_SECRET_KEY'], {
    // The named variable wins over the default one.
    env: { SUPABASE_SECRET_KEY: SECRET, STRUCT_SCRAPE_SECRET: 'the-default-variable' },
  });
  assert.equal(named.code, 0);
  assert.equal(password(), SECRET);
  neverPrinted(named);

  const file = path.join(home, 'secret.txt');
  await writeFile(file, `${SECRET}\n`, { mode: 0o600 });
  const fromFile = await run([...base, '--secret-file', file]);
  assert.equal(fromFile.code, 0);
  // One trailing newline is not part of the secret.
  assert.equal(password(), SECRET);
  neverPrinted(fromFile);

  const piped = await run([...base, '--secret-stdin'], { stdin: `${SECRET}\n` });
  assert.equal(piped.code, 0);
  assert.equal(password(), SECRET);
  neverPrinted(piped);

  const before = sent('POST', `${ENDPOINTS}/test`).length;
  const both = await run([...base, '--secret-stdin', '--secret-env', 'SUPABASE_SECRET_KEY'], {
    stdin: SECRET,
    env: { SUPABASE_SECRET_KEY: SECRET },
  });
  assert.equal(both.code, 2);
  assert.match(both.data.error.message, /one way: --secret-stdin or --secret-env, not both/);
  assert.equal(sent('POST', `${ENDPOINTS}/test`).length, before);
  neverPrinted(both);
});

test('a missing secret is a usage error that sends nothing and repeats nothing', async () => {
  routes({ [`GET ${ENDPOINTS}/presets`]: () => ({ body: PRESETS }) });
  const base = ['scrape-endpoints', 'add', 'supabase', '--param', 'project_ref=abcd1234'];

  // No terminal, so nothing is asked.
  const missing = await run(base);
  assert.equal(missing.code, 2);
  assert.equal(missing.data.error.code, 'missing_secret');
  assert.match(
    missing.data.error.message,
    /Set STRUCT_SCRAPE_SECRET, or use --secret-env <NAME>, --secret-file <path> or --secret-stdin/
  );

  // A pasted secret where a variable's name belongs, an unset variable, and a file that is not there.
  const pasted = await run([...base, '--secret-env', SECRET.replace(/_/g, '-')]);
  assert.equal(pasted.code, 2);
  neverPrinted(pasted, SECRET.replace(/_/g, '-'));
  const unset = await run([...base, '--secret-env', 'NOT_SET_ANYWHERE_1794']);
  assert.equal(unset.code, 2);
  assert.equal(unset.data.error.code, 'missing_secret');
  neverPrinted(unset, 'NOT_SET_ANYWHERE_1794');
  const noFile = await run([...base, '--secret-file', path.join(home, SECRET)]);
  assert.equal(noFile.code, 2);
  assert.equal(noFile.data.error.code, 'file_unreadable');
  neverPrinted(noFile);

  // There is no value flag for the secret: what follows one is never repeated.
  for (const flag of ['--password', '--token', '--secret']) {
    const typed = await run([...base, flag, SECRET]);
    assert.equal(typed.code, 2);
    neverPrinted(typed);
  }
  assert.deepEqual(
    calls.filter((call) => call.method !== 'GET').map((call) => call.rawPath),
    []
  );
});

test('scrape-endpoints add scrapes first and stores only an endpoint that answered', async () => {
  routes({
    [`GET ${ENDPOINTS}/presets`]: () => ({ body: PRESETS }),
    [`POST ${ENDPOINTS}/test`]: () => ({ body: scrapeResult() }),
    [`POST ${ENDPOINTS}`]: () => ({ status: 201, body: endpoint() }),
  });
  const args = ['scrape-endpoints', 'add', 'supabase', '--param', 'project_ref=abcd1234'];
  const env = { STRUCT_SCRAPE_SECRET: SECRET };

  const added = await run(args, { env });
  assert.equal(added.code, 0);
  assert.equal(added.lines.length, 1);
  assert.deepEqual(added.data, { endpoint: endpoint(), test: scrapeResult() });
  // The same request is tested, then stored.
  assert.deepEqual(
    calls.filter((call) => call.method === 'POST').map((call) => call.rawPath),
    [`${ENDPOINTS}/test`, ENDPOINTS]
  );
  assert.deepEqual(sent('POST', ENDPOINTS)[0].body, sent('POST', `${ENDPOINTS}/test`)[0].body);
  neverPrinted(added);

  const text = await run(args, { json: false, env });
  assert.match(text.stdout, /Added scrape endpoint supabase-abcd1234\.\nID: ep-1/);
  assert.match(text.stdout, /3,214 samples in 2 metrics/);
  assert.match(
    text.stdout,
    /service\.name=supabase-abcd1234; `up` is 1 after a scrape that worked and 0 after one that failed/
  );
  neverPrinted(text);

  // A scrape that fails stores nothing.
  calls = [];
  routes({
    [`GET ${ENDPOINTS}/presets`]: () => ({ body: PRESETS }),
    [`POST ${ENDPOINTS}/test`]: () => ({
      body: scrapeResult({
        ok: false,
        error: 'the endpoint answered HTTP 401',
        samples: 0,
        metricCount: 0,
        metrics: [],
      }),
    }),
    [`POST ${ENDPOINTS}`]: () => ({ status: 201, body: endpoint() }),
  });
  const refused = await run(args, { env });
  assert.equal(refused.code, 1);
  assert.equal(refused.data.error.code, 'scrape_failed');
  assert.match(refused.data.error.message, /answered HTTP 401\. Nothing was saved\./);
  assert.equal(sent('POST', ENDPOINTS).length, 0);
  neverPrinted(refused);
});

test('scrape-endpoints add --no-test stores unchecked, and --disabled stores it off', async () => {
  routes({
    [`GET ${ENDPOINTS}/presets`]: () => ({ body: PRESETS }),
    [`POST ${ENDPOINTS}`]: ({ body }) => ({
      status: 201,
      body: endpoint({ enabled: body.enabled }),
    }),
  });
  const added = await run(
    [
      'scrape-endpoints',
      'add',
      'supabase',
      '--param',
      'project_ref=abcd1234',
      '--no-test',
      '--disabled',
      '--name',
      'orders-db',
    ],
    { env: { STRUCT_SCRAPE_SECRET: SECRET } }
  );
  assert.equal(added.code, 0);
  assert.equal(added.data.test, null);
  assert.equal(added.data.endpoint.enabled, false);
  assert.equal(sent('POST', `${ENDPOINTS}/test`).length, 0);
  assert.deepEqual(sent('POST', ENDPOINTS)[0].body, {
    preset: 'supabase',
    name: 'orders-db',
    parameters: { project_ref: 'abcd1234' },
    enabled: false,
    auth: { type: 'basic', password: SECRET },
  });
});

test('a generic endpoint takes its URL and sign-in, and a preset refuses what it fixes', async () => {
  routes({
    [`GET ${ENDPOINTS}/presets`]: () => ({ body: PRESETS }),
    [`POST ${ENDPOINTS}/test`]: () => ({ body: scrapeResult({ name: 'billing-api' }) }),
  });
  const body = () => sent('POST', `${ENDPOINTS}/test`).at(-1).body;
  const url = 'https://metrics.example.com/metrics';

  // No preset is `generic`. Without --auth nothing signs in, and a variable set for other
  // endpoints is not sent.
  const open = await run(['scrape-endpoints', 'test', '--url', url, '--name', 'billing-api'], {
    env: { STRUCT_SCRAPE_SECRET: SECRET },
  });
  assert.equal(open.code, 0);
  assert.deepEqual(body(), {
    preset: 'generic',
    name: 'billing-api',
    url,
    parameters: {},
    enabled: true,
    auth: { type: 'none' },
  });

  const bearer = await run(
    [
      'scrape-endpoints',
      'test',
      'generic',
      '--url',
      url,
      '--name',
      'billing-api',
      '--auth',
      'bearer',
    ],
    {
      env: { STRUCT_SCRAPE_SECRET: SECRET },
    }
  );
  assert.equal(bearer.code, 0);
  assert.deepEqual(body().auth, { type: 'bearer', token: SECRET });

  const basic = await run(
    [
      'scrape-endpoints',
      'test',
      'clickhouse_cloud',
      '--param',
      'organization_id=org-1',
      '--param',
      'service-id=svc-1',
      '--username',
      'key-id',
    ],
    { env: { STRUCT_SCRAPE_SECRET: SECRET } }
  );
  assert.equal(basic.code, 0);
  assert.deepEqual(body().parameters, { organization_id: 'org-1', service_id: 'svc-1' });
  assert.deepEqual(body().auth, { type: 'basic', username: 'key-id', password: SECRET });

  const before = sent('POST', `${ENDPOINTS}/test`).length;
  const refusals = [
    [['scrape-endpoints', 'test', 'generic'], /needs --url/, 'missing_fields'],
    [
      ['scrape-endpoints', 'test', 'supabase', '--param', 'project_ref=a', '--url', url],
      /fixed URL/,
      'usage_error',
    ],
    [
      ['scrape-endpoints', 'test', 'supabase'],
      /needs --param project_ref=<value>/,
      'missing_fields',
    ],
    [
      ['scrape-endpoints', 'test', 'supabase', '--param', 'project_ref=a', '--param', 'region=b'],
      /and no other --param/,
      'usage_error',
    ],
    [
      ['scrape-endpoints', 'test', 'supabase', '--param', 'project_ref=a', '--username', 'me'],
      /signs in as service_role/,
      'usage_error',
    ],
    [
      ['scrape-endpoints', 'test', 'supabase', '--param', 'project_ref=a', '--auth', 'bearer'],
      /signs in with basic credentials/,
      'usage_error',
    ],
    [
      [
        'scrape-endpoints',
        'test',
        'clickhouse_cloud',
        '--param',
        'organization_id=o',
        '--param',
        'service_id=s',
      ],
      /needs --username <name> \(or STRUCT_SCRAPE_USERNAME\)/,
      'missing_fields',
    ],
    [
      ['scrape-endpoints', 'test', 'generic', '--url', url, '--secret-stdin'],
      /needs --auth basic or --auth bearer/,
      'usage_error',
    ],
    [
      ['scrape-endpoints', 'test', 'no_such_preset', '--url', url],
      /Unknown preset\. Presets: supabase, temporal_cloud, clickhouse_cloud, generic\./,
      'usage_error',
    ],
  ];
  for (const [args, message, code] of refusals) {
    const refused = await run(args, { env: { STRUCT_SCRAPE_SECRET: SECRET }, stdin: SECRET });
    assert.equal(refused.code, 2, args.join(' '));
    assert.equal(refused.data.error.code, code, args.join(' '));
    assert.match(refused.data.error.message, message);
    neverPrinted(refused);
  }
  // A pasted secret where the preset belongs is never repeated or sent.
  const pasted = await run(['scrape-endpoints', 'test', SECRET, '--url', url]);
  assert.equal(pasted.code, 2);
  neverPrinted(pasted);
  assert.equal(sent('POST', `${ENDPOINTS}/test`).length, before);
});

test('scrape-endpoints list shows each endpoint and whether anything is scraped', async () => {
  const list = {
    observabilityEnabled: true,
    scraping: true,
    scrapeIntervalSeconds: 60,
    maxEndpoints: 20,
    endpoints: [
      endpoint({
        lastScrapeAt: new Date().toISOString(),
        lastSuccessAt: new Date().toISOString(),
        lastSamples: 3214,
      }),
      endpoint({
        id: 'ep-2',
        name: 'temporal-cloud',
        preset: 'temporal_cloud',
        lastScrapeAt: new Date().toISOString(),
        lastError: 'the endpoint answered HTTP 401',
      }),
      endpoint({ id: 'ep-3', name: 'billing-api', preset: 'generic', enabled: false }),
    ],
  };
  routes({ [`GET ${ENDPOINTS}`]: () => ({ body: list }) });

  const json = await run(['scrape-endpoints', 'list']);
  assert.equal(json.code, 0);
  assert.deepEqual(json.data, list);

  const text = await run(['scrape-endpoints', 'list'], { json: false });
  assert.match(text.stdout, /^Enabled endpoints are scraped every minute\.\n3 of 20 endpoints\.$/m);
  assert.match(text.stdout, /ep-1\s+supabase-abcd1234\s+supabase\s+ok\s+just now\s+3,214/);
  assert.match(
    text.stdout,
    /ep-2\s+temporal-cloud\s+temporal_cloud\s+failing\s+just now\s+the endpoint answered HTTP 401/
  );
  assert.match(text.stdout, /ep-3\s+billing-api\s+generic\s+off\s+never/);

  routes({ [`GET ${ENDPOINTS}`]: () => ({ body: { ...list, scraping: false } }) });
  const idle = await run(['scrape-endpoints', 'list'], { json: false });
  assert.match(idle.stdout, /^Struct scraped no endpoint in the last five minutes\.$/m);

  routes({ [`GET ${ENDPOINTS}`]: () => ({ body: { ...list, endpoints: [] } }) });
  const none = await run(['scrape-endpoints', 'list'], { json: false });
  assert.match(none.stdout, /^No scrape endpoints\./);
});

test('scrape-endpoints enable, disable and remove change one endpoint', async () => {
  routes({
    [`PATCH ${ENDPOINTS}/ep-1`]: ({ body }) => ({ body: endpoint({ enabled: body.enabled }) }),
    [`PATCH ${ENDPOINTS}/ep-9`]: () => ({
      status: 404,
      body: { detail: 'Scrape endpoint not found' },
    }),
    [`DELETE ${ENDPOINTS}/ep-1`]: () => ({ status: 204 }),
    [`DELETE ${ENDPOINTS}/ep-9`]: () => ({
      status: 404,
      body: { detail: 'Scrape endpoint not found' },
    }),
  });

  const off = await run(['scrape-endpoints', 'disable', 'ep-1']);
  assert.equal(off.code, 0);
  assert.deepEqual(calls.at(-1).body, { enabled: false });
  assert.equal(off.data.enabled, false);
  const on = await run(['scrape-endpoints', 'enable', 'ep-1'], { json: false });
  assert.deepEqual(calls.at(-1).body, { enabled: true });
  assert.match(on.stdout, /Scraping is on for supabase-abcd1234\./);

  const missing = await run(['scrape-endpoints', 'enable', 'ep-9']);
  assert.equal(missing.code, 1);
  assert.equal(missing.data.error.code, 'endpoint_not_found');

  // No terminal: removal needs --yes, and without it nothing is sent.
  calls = [];
  const unconfirmed = await run(['scrape-endpoints', 'remove', 'ep-1']);
  assert.equal(unconfirmed.code, 2);
  assert.equal(unconfirmed.data.error.code, 'confirmation_required');
  assert.match(unconfirmed.data.error.message, /deletes its stored credentials/);
  assert.equal(calls.length, 0);

  const removed = await run(['scrape-endpoints', 'remove', 'ep-1', '--yes']);
  assert.equal(removed.code, 0);
  assert.deepEqual(removed.data, { id: 'ep-1', removed: true });
  assert.equal(sent('DELETE', `${ENDPOINTS}/ep-1`).length, 1);

  const gone = await run(['scrape-endpoints', 'remove', 'ep-9', '--yes']);
  assert.equal(gone.code, 1);
  assert.equal(gone.data.error.code, 'endpoint_not_found');
});

test("the server's refusals keep their codes, and a validation error's entries are not printed", async () => {
  const refusal = (status, code, message) => () => ({
    status,
    body: { detail: { code, message } },
  });
  const args = [
    'scrape-endpoints',
    'add',
    '--url',
    'https://metrics.example.com/metrics',
    '--name',
    'billing-api',
    '--no-test',
  ];
  const cases = [
    [
      refusal(400, 'invalid_endpoint', 'A workspace can have 20 scrape endpoints.'),
      'invalid_endpoint',
      /20 scrape endpoints/,
    ],
    [
      refusal(400, 'unsafe_provider_url', 'The URL must be a public HTTPS or HTTP address.'),
      'unsafe_provider_url',
      /public/,
    ],
    [
      refusal(409, 'endpoint_name_taken', 'An endpoint named billing-api already exists.'),
      'endpoint_name_taken',
      /already exists/,
    ],
    [
      refusal(403, 'forbidden', 'Changing connections needs the configure level.'),
      'forbidden',
      /configure level/,
    ],
    [
      () => ({
        status: 422,
        body: {
          detail: [
            {
              loc: ['body', 'auth', 'token'],
              msg: `Value error, ${SECRET} is too long`,
              input: SECRET,
            },
          ],
        },
      }),
      'invalid_request',
      /^The server rejected the request as invalid\.$/,
    ],
  ];
  for (const [handler, code, message] of cases) {
    routes({
      [`GET ${ENDPOINTS}/presets`]: () => ({ body: PRESETS }),
      [`POST ${ENDPOINTS}`]: handler,
    });
    const refused = await run(args);
    assert.equal(refused.code, 1);
    assert.equal(refused.data.error.code, code);
    assert.match(refused.data.error.message, message);
    neverPrinted(refused);
  }
});

test('in a terminal a missing secret is asked for, hidden; given sources never prompt', async () => {
  const { readScrapeSecret } = await import('../dist/commands/metric-pulling.js');
  const asked = [];
  const terminal = {
    env: {},
    canPrompt: () => true,
    prompt: async (label) => {
      asked.push(label);
      return SECRET;
    },
  };
  assert.equal(await readScrapeSecret({}, 'the password', terminal), SECRET);
  assert.deepEqual(asked, ['the password']);

  assert.equal(
    await readScrapeSecret({}, 'the password', {
      ...terminal,
      env: { STRUCT_SCRAPE_SECRET: 'from-env' },
    }),
    'from-env'
  );
  assert.equal(
    await readScrapeSecret({ secretFile: 'secret.txt' }, 'the password', {
      ...terminal,
      readFile: async () => 'from-file\r\n',
    }),
    'from-file'
  );
  assert.equal(asked.length, 1);

  // Without a terminal nothing is asked; an empty file is a missing secret too.
  const headless = { env: {}, canPrompt: () => false, prompt: terminal.prompt };
  await assert.rejects(readScrapeSecret({}, 'the password', headless), {
    code: 'missing_secret',
    exitCode: 2,
  });
  await assert.rejects(
    readScrapeSecret({ secretFile: 'empty' }, 'the password', {
      ...headless,
      readFile: async () => '\n',
    }),
    { code: 'missing_secret', exitCode: 2 }
  );
  assert.equal(asked.length, 1);
});
