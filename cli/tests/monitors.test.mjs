/** `struct monitors` against a local API fixture (built CLI, no terminal). */
import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

let struct;
let home;
let calls;

const TOKEN = 'at-agent';
const ID = '11111111-2222-3333-4444-555555555555';
const FIRING = '99999999-8888-7777-6666-555555555555';

function monitor(overrides = {}) {
  return {
    id: ID,
    name: 'LLM errors',
    description: null,
    severity: 'critical',
    sourceType: 'template',
    sourceConfig: { template_id: 'llm_error_rate', params: {} },
    evaluationWindowSeconds: 300,
    cadenceSeconds: 60,
    threshold: { comparator: 'gt', value: 0.05 },
    forSeconds: 0,
    enabled: true,
    silencedUntil: null,
    currentState: 'inactive',
    nextEvalAt: '2026-10-26T03:00:00Z',
    labels: {},
    groupByKeys: [],
    deliveryConfigs: [
      {
        type: 'webhook',
        config: { url: 'https://example.com/********#3f2a', hmacSecret: '********' },
      },
    ],
    noDataBehavior: 'ignore',
    noDataThresholdSeconds: 900,
    createdAt: '2026-10-26T00:00:00Z',
    updatedAt: '2026-10-26T00:00:00Z',
    ...overrides,
  };
}

/** Route table: `${METHOD} ${path}` → handler(request) → { status, body }. */
function routes(table) {
  struct.state.api = async (request) => {
    calls.push(request);
    const handler = table[`${request.method} ${request.path}`];
    return handler ? handler(request) : undefined;
  };
}

beforeEach(async () => {
  struct = await startStruct();
  struct.state.envTokens = { [TOKEN]: 't-acme' };
  struct.state.featureFlags = ['observability'];
  home = await tempHome();
  calls = [];
});

afterEach(async () => {
  await struct.close();
  await removeHome(home);
});

async function run(args, { json = true, stdin } = {}) {
  const output = await runCli(json ? [...args, '--json'] : args, {
    home,
    server: struct.origin(),
    env: { STRUCT_TOKEN: TOKEN },
    stdin,
  });
  return { ...output, data: json && output.stdout ? JSON.parse(output.lines.at(-1)) : null };
}

test('firings polls the workspace and can filter one monitor', async () => {
  const firing = {
    id: FIRING,
    monitorId: ID,
    monitorName: 'Checkout\n\x1b[31mworker',
    state: 'firing',
    startedAt: '2026-11-16T12:00:00Z',
    endedAt: null,
  };
  routes({
    'GET /api/monitors/firings': () => ({
      body: { firings: [firing], hasMore: false, limit: 50, offset: 0 },
    }),
  });
  const workspace = await run(['monitors', 'firings']);
  assert.equal(workspace.code, 0, workspace.stderr);
  assert.deepEqual(workspace.data.firings, [firing]);
  assert.equal(calls[0].query.get('monitor_id'), null);
  assert.equal(calls[0].query.get('open_only'), null);

  const scoped = await run(['monitors', 'firings', ID, '--open', '--since', '2026-11-16', '--limit', '10', '--page', '3']);
  assert.equal(scoped.code, 0, scoped.stderr);
  assert.equal(calls[1].query.get('monitor_id'), ID);
  assert.equal(calls[1].query.get('open_only'), 'true');
  assert.equal(calls[1].query.get('since'), '2026-11-16T00:00:00.000Z');
  assert.equal(calls[1].query.get('offset'), '20');

  const terminal = await run(['monitors', 'firings'], { json: false });
  assert.equal(terminal.code, 0, terminal.stderr);
  assert.equal(terminal.stdout.trim().split('\n').length, 2);
  assert.ok(!terminal.stdout.includes('\x1b'));
});

test('list prints a row per monitor and the response as JSON', async () => {
  routes({
    'GET /api/monitors/': () => ({
      body: {
        monitors: [
          monitor(),
          monitor({ id: 'm-2', name: 'Slow chat', enabled: false, severity: 'warning' }),
          monitor({
            id: 'm-3',
            name: 'Muted',
            severity: 'warning',
            silencedUntil: '2999-01-01T00:00:00Z',
          }),
        ],
      },
    }),
  });

  const text = await run(['monitors', 'list'], { json: false });
  assert.equal(text.code, 0);
  assert.deepEqual(text.stdout.trim().split('\n'), [
    'ID                                    NAME        STATE     SEVERITY  SOURCE          THRESHOLD',
    `${ID}  LLM errors  inactive  critical  llm_error_rate  gt 0.05`,
    'm-2                                   Slow chat   disabled  warning   llm_error_rate  gt 0.05',
    'm-3                                   Muted       silenced  warning   llm_error_rate  gt 0.05',
  ]);

  const json = await run(['monitors', 'list']);
  assert.equal(json.code, 0);
  assert.equal(json.lines.length, 1);
  assert.equal(json.data.monitors.length, 3);
});

const ERROR_PCT = {
  version: 'struct-condition/1',
  kind: 'monitor',
  queries: [
    { name: 'A', signal: 'traces', filter: 'http.response.status_code >= 500', aggregation: 'count()', groupBy: ['http.route'] },
    { name: 'B', signal: 'traces', aggregation: 'count()', groupBy: ['http.route'] },
  ],
  formulas: [{ name: 'F1', expression: 'A / B * 100', unit: '%' }],
  window: '15m',
  cadence: '5m',
  detect: { kind: 'threshold', on: 'F1', op: '>', value: 5 },
};
const SLO_DETECT = {
  kind: 'all',
  conditions: [
    { kind: 'threshold', on: 'burn_5m', op: '>', value: 14.4 },
    { kind: 'threshold', on: 'burn_1h', op: '>', value: 14.4 },
  ],
};

function conditionMonitor(overrides = {}) {
  return monitor({
    name: '5xx by route',
    sourceType: 'condition',
    sourceConfig: { condition: ERROR_PCT, preset: null },
    evaluationWindowSeconds: 900,
    cadenceSeconds: 300,
    threshold: { comparator: 'gt', value: 5 },
    groupByKeys: ['http.route'],
    ...overrides,
  });
}

test('condition monitors show their detect and preset instead of a template', async () => {
  routes({
    'GET /api/monitors/': () => ({
      body: {
        monitors: [
          conditionMonitor(),
          conditionMonitor({
            id: 'm-2',
            name: 'API burn',
            sourceConfig: { condition: { ...ERROR_PCT, detect: SLO_DETECT }, preset: { id: 'slo_burn', version: 1 } },
          }),
          conditionMonitor({
            id: 'm-3',
            name: 'Rare routes',
            sourceConfig: {
              condition: { ...ERROR_PCT, detect: { kind: 'threshold', on: 'F1', op: '>', value: 5, minShareOfGroups: 0.001 } },
              preset: null,
            },
          }),
        ],
      },
    }),
    [`GET /api/monitors/${ID}`]: () => ({ body: conditionMonitor() }),
  });

  const list = await run(['monitors', 'list'], { json: false });
  assert.equal(list.code, 0);
  const rows = list.stdout.trim().split('\n');
  assert.match(rows[1], /5xx by route +inactive +critical +condition +F1 > 5$/);
  assert.match(rows[2], /condition \(slo_burn\) +all\(burn_5m > 14\.4, burn_1h > 14\.4\)$/);
  // A fractional share keeps its digits: 0.1%, not 0%.
  assert.match(rows[3], /F1 > 5 in at least 0\.1% of groups$/);

  const text = await run(['monitors', 'get', ID], { json: false });
  assert.match(text.stdout, /Source: {4}condition\n/);
  assert.match(text.stdout, /Fires on: {2}F1 > 5, every 300s over 900s/);
});

test('get shows the server-masked configuration as is', async () => {
  routes({ [`GET /api/monitors/${ID}`]: () => ({ body: monitor() }) });

  const json = await run(['monitors', 'get', ID]);
  assert.equal(json.code, 0);
  assert.deepEqual(json.data.deliveryConfigs, monitor().deliveryConfigs);

  const text = await run(['monitors', 'get', ID], { json: false });
  assert.match(text.stdout, /^LLM errors \(11111111-/);
  assert.match(text.stdout, /Threshold: gt 0\.05, every 60s over 300s/);
  assert.match(text.stdout, /Channels: {2}webhook/);
});

test('an unhealthy monitor is marked unhealthy in list and get', async () => {
  const unhealthy = monitor({
    currentState: 'firing',
    health: {
      state: 'unhealthy',
      failedChecksInARow: 4,
      unhealthySince: '2026-11-03T22:00:00Z',
      lastError: "The condition's query timed out: Code: 159. (TIMEOUT_EXCEEDED)",
    },
  });
  routes({
    'GET /api/monitors/': () => ({
      body: {
        monitors: [
          unhealthy,
          monitor({ id: 'm-2', name: 'Slow chat', health: { state: 'healthy', failedChecksInARow: 1 } }),
        ],
      },
    }),
    [`GET /api/monitors/${ID}`]: () => ({ body: unhealthy }),
  });

  const list = await run(['monitors', 'list'], { json: false });
  assert.equal(list.code, 0);
  const rows = list.stdout.trim().split('\n');
  assert.match(rows[1], /LLM errors +firing, can't run +critical/);
  assert.match(rows[2], /Slow chat +inactive +critical/);

  const text = await run(['monitors', 'get', ID], { json: false });
  assert.match(
    text.stdout,
    /Health: {4}unhealthy since 2026-11-03T22:00:00Z, 4 failed checks in a row: it can't alert until this is fixed\. Last error: The condition's query timed out: Code: 159\. \(TIMEOUT_EXCEEDED\)\n/
  );
  const healthy = await run(['monitors', 'get', ID], { json: true });
  assert.equal(healthy.data.health.state, 'unhealthy');
});

test('create sends the JSON file; update sends only the given fields', async () => {
  const bodies = [];
  routes({
    'POST /api/monitors/': ({ body }) => {
      bodies.push(['create', body]);
      return { status: 201, body: monitor({ name: body.name }) };
    },
    [`PUT /api/monitors/${ID}`]: ({ body }) => {
      bodies.push(['update', body]);
      return { body: monitor({ severity: 'warning' }) };
    },
  });
  const spec = {
    name: 'LLM errors',
    sourceType: 'template',
    sourceConfig: { template_id: 'llm_error_rate', params: {} },
    evaluationWindowSeconds: 300,
    cadenceSeconds: 60,
    threshold: { comparator: 'gt', value: 0.05 },
  };
  const file = join(home, 'monitor.json');
  await writeFile(file, JSON.stringify(spec));

  const created = await run(['monitors', 'create', '--file', file], { json: false });
  assert.equal(created.code, 0);
  assert.equal(created.stdout.trim(), `Created monitor "LLM errors" (${ID}).`);

  const updated = await run(['monitors', 'update', ID, '--file', '-'], {
    stdin: '{"severity": "warning"}',
  });
  assert.equal(updated.code, 0);
  assert.equal(updated.data.severity, 'warning');
  assert.deepEqual(bodies, [
    ['create', spec],
    ['update', { severity: 'warning' }],
  ]);
});

test('update sends expectedUpdatedAt as given; a refused stale update is a conflict, sent once', async () => {
  const current = '2026-10-26T00:00:00Z';
  const stale = '2026-10-25T00:00:00Z';
  const message = "The monitor was changed meanwhile, so this update wasn't saved.";
  const sent = [];
  routes({
    [`PUT /api/monitors/${ID}`]: ({ body }) => {
      sent.push(body);
      return body.expectedUpdatedAt === current
        ? { body: monitor({ severity: body.severity }) }
        : { status: 409, body: { detail: message } };
    },
  });
  const update = (expectedUpdatedAt) =>
    run(['monitors', 'update', ID, '--file', '-'], {
      stdin: JSON.stringify({ severity: 'warning', expectedUpdatedAt }),
    });

  const saved = await update(current);
  assert.equal(saved.code, 0, saved.stderr);
  assert.equal(saved.data.severity, 'warning');

  const refused = await update(stale);
  assert.equal(refused.code, 1);
  assert.deepEqual(refused.data.error, { code: 'conflict', message });
  assert.deepEqual(sent, [
    { severity: 'warning', expectedUpdatedAt: current },
    { severity: 'warning', expectedUpdatedAt: stale },
  ]);
});

test('a condition monitor read with get --json goes back whole with update --file', async () => {
  const sent = [];
  routes({
    [`GET /api/monitors/${ID}`]: () => ({ body: conditionMonitor() }),
    [`PUT /api/monitors/${ID}`]: ({ body }) => {
      sent.push(body);
      return { body: conditionMonitor() };
    },
  });
  const read = await run(['monitors', 'get', ID]);
  assert.equal(read.code, 0);
  const file = join(home, 'condition.json');
  await writeFile(file, JSON.stringify(read.data));

  const updated = await run(['monitors', 'update', ID, '--file', file]);
  assert.equal(updated.code, 0);
  // Sent as read, the threshold copy included; the server accepts it when it matches detect.
  assert.deepEqual(sent, [read.data]);
  assert.deepEqual(sent[0].threshold, { comparator: 'gt', value: 5 });
});

test('create refuses a missing or invalid body before calling the server', async () => {
  routes({});
  const missing = await run(['monitors', 'create']);
  assert.equal(missing.code, 2);
  assert.equal(missing.data.error.code, 'usage_error');

  const invalid = await run(['monitors', 'create', '--file', '-'], { stdin: 'not json' });
  assert.equal(invalid.code, 2);
  assert.equal(invalid.data.error.code, 'invalid_json');

  const array = await run(['monitors', 'preview', '--file', '-'], { stdin: '[]' });
  assert.equal(array.data.error.code, 'invalid_json');
  assert.equal(calls.filter((c) => c.path.startsWith('/api/monitors')).length, 0);
});

test('preview prints how often the monitor would have fired', async () => {
  routes({
    'POST /api/monitors/preview': () => ({
      body: {
        buckets: [{ at: '2026-10-25T00:00:00Z', value: 0.1, wouldFire: true }],
        summary: { wouldHaveFiredCount: 3, mostRecentFiringAt: '2026-10-25T12:00:00Z' },
        query: { sql: 'SELECT 1', error: null },
        groups: [],
        bucketSeconds: 3600,
        windowSeconds: 604800,
      },
    }),
  });
  const text = await run(['monitors', 'preview', '--file', '-'], {
    json: false,
    stdin: '{"sourceType":"template"}',
  });
  assert.equal(text.code, 0);
  assert.match(
    text.stdout,
    /^Would have fired 3 times in the last 168h, most recently at 2026-10-25T12:00:00Z\./
  );
});

test('a condition preview says how each query ran', async () => {
  const sent = [];
  routes({
    'POST /api/monitors/preview': ({ body }) => {
      sent.push(body);
      return {
        body: {
          buckets: [],
          summary: { wouldHaveFiredCount: 1, groupsThatFired: 1, totalGroups: 2 },
          query: { sql: '', error: null },
          groups: [{ groupDimensions: { 'http.route': '/pay' }, buckets: [], summary: {} }],
          bucketSeconds: 300,
          windowSeconds: 18000,
          plans: [
            { query: 'A', source: 'raw', estimatedRows: 1200, reason: 'no rollup has http.route' },
            { query: 'B', source: 'R1', estimatedRows: null, reason: null },
          ],
          notes: [],
        },
      };
    },
  });
  const body = { sourceType: 'condition', sourceConfig: { condition: ERROR_PCT, preset: null } };
  const text = await run(['monitors', 'preview', '--file', '-'], {
    json: false,
    stdin: JSON.stringify(body),
  });
  assert.equal(text.code, 0);
  assert.match(text.stdout, /^Would have fired 1 time in the last 5h\./);
  assert.match(text.stdout, /Queries: A on raw \(about 1200 rows\), B on R1\.$/m);
  assert.deepEqual(sent, [body]);
});

test('delete asks first; --yes deletes', async () => {
  routes({ [`DELETE /api/monitors/${ID}`]: () => ({ body: { deleted: true } }) });

  const unasked = await run(['monitors', 'delete', ID]);
  assert.equal(unasked.code, 2);
  assert.equal(unasked.data.error.code, 'prompt_required');
  assert.equal(calls.length, 0);

  const deleted = await run(['monitors', 'delete', ID, '--yes']);
  assert.equal(deleted.code, 0);
  assert.deepEqual(deleted.data, { deleted: true, id: ID });
});

test('an id that is not one path segment is refused before any request', async () => {
  routes({});
  for (const args of [
    ['delete', `${ID}/silence`, '--yes'],
    ['get', '../templates'],
    ['update', `${ID}?x=1`, '--file', '-'],
    ['silence', `${ID}/x`, '--for', '2h'],
    ['unsilence', ''],
    ['firings', `${ID}#`],
    ['chart', ' '],
    ['resolve', ID, `${FIRING}/redispatch`],
  ]) {
    const refused = await run(['monitors', ...args], { stdin: '{}' });
    assert.equal(refused.code, 2, args.join(' '));
    assert.equal(refused.data.error.code, 'invalid_id', args.join(' '));
  }
  assert.equal(calls.length, 0);
});

test('silence takes --for or --until; unsilence ends it', async () => {
  const sent = [];
  routes({
    [`POST /api/monitors/${ID}/silence`]: ({ body }) => {
      sent.push(body);
      return {
        body: {
          id: 's-1',
          monitorId: ID,
          silencedUntil: body.silencedUntil,
          reason: body.reason ?? null,
          createdAt: '2026-10-26T00:00:00Z',
        },
      };
    },
    [`DELETE /api/monitors/${ID}/silence`]: () => ({ body: { unsilenced: true } }),
  });

  const before = Date.now();
  const forTwoHours = await run(['monitors', 'silence', ID, '--for', '2h', '--reason', 'deploy']);
  assert.equal(forTwoHours.code, 0);
  const until = Date.parse(sent[0].silencedUntil) - before;
  assert.ok(until >= 2 * 3600_000 && until < 2 * 3600_000 + 60_000, `${until}`);
  assert.equal(sent[0].reason, 'deploy');

  const fixed = await run(['monitors', 'silence', ID, '--until', '2026-11-01T09:00:00+02:00']);
  assert.equal(fixed.code, 0);
  assert.equal(sent[1].silencedUntil, '2026-11-01T07:00:00.000Z');

  for (const args of [
    [],
    ['--for', '2h', '--until', '2026-11-01T09:00:00Z'],
    ['--until', '2026-11-01'],
    ['--until', '2026-11-31T09:00:00Z'],
    ['--until', '11/31/2026 09:00:00Z'],
    ['--for', 'soon'],
  ]) {
    const refused = await run(['monitors', 'silence', ID, ...args]);
    assert.equal(refused.code, 2, args.join(' '));
  }
  assert.equal(sent.length, 2);

  const unsilenced = await run(['monitors', 'unsilence', ID]);
  assert.deepEqual(unsilenced.data, { unsilenced: true, id: ID });
});

test('unsilence succeeds whether or not a silence was active, and with older answers', async () => {
  let answer;
  routes({ [`DELETE /api/monitors/${ID}/silence`]: () => ({ body: answer }) });
  for (answer of [
    { unsilenced: true, ended: true },
    { unsilenced: true, ended: false },
    { unsilenced: true },
  ]) {
    const out = await run(['monitors', 'unsilence', ID], { json: false });
    assert.equal(out.code, 0, out.stderr);
    assert.equal(out.stdout.trim(), `Monitor ${ID} is no longer silenced.`);
  }
});

test('firings pages with --limit and --page; resolve closes one', async () => {
  const queries = [];
  routes({
    [`GET /api/monitors/${ID}/firings`]: ({ query }) => {
      queries.push(Object.fromEntries(query));
      return {
        body: {
          firings: [
            {
              id: FIRING,
              monitorId: ID,
              state: 'firing',
              startedAt: '2026-10-26T01:00:00Z',
              endedAt: null,
              queryValue: 0.2,
              evaluationDetails: {},
              groupDimensions: {},
              fingerprint: 'f',
            },
          ],
          hasMore: true,
          limit: 10,
          offset: 10,
        },
      };
    },
    [`POST /api/monitors/${ID}/firings/${FIRING}/resolve`]: ({ body }) => ({
      body: {
        id: FIRING,
        monitorId: ID,
        state: 'resolved',
        startedAt: '2026-10-26T01:00:00Z',
        endedAt: '2026-10-26T02:00:00Z',
        evaluationDetails: { resolved_reason: 'manual', reason: body.reason },
        groupDimensions: {},
        fingerprint: 'f',
      },
    }),
  });

  const text = await run(['monitors', 'firings', ID, '--limit', '10', '--page', '2'], {
    json: false,
  });
  assert.equal(text.code, 0);
  assert.deepEqual(queries[0], { limit: '10', offset: '10' });
  assert.match(text.stdout, new RegExp(`${FIRING}  firing  2026-10-26T01:00:00Z  open   0.2`));
  assert.match(text.stderr, /More firings: --limit 10 --page 3/);

  const resolved = await run(['monitors', 'resolve', ID, FIRING, '--reason', 'fixed']);
  assert.equal(resolved.code, 0);
  assert.equal(resolved.data.state, 'resolved');
  const resolvedText = await run(['monitors', 'resolve', ID, FIRING], { json: false });
  assert.equal(resolvedText.stdout.trim(), `Resolved firing ${FIRING}.`);
});

test('chart passes the window and bucket in seconds', async () => {
  const queries = [];
  routes({
    [`GET /api/monitors/${ID}/timeseries`]: ({ query }) => {
      queries.push(Object.fromEntries(query));
      return {
        body: {
          buckets: [
            { at: '2026-10-26T01:00:00Z', value: 0.01 },
            { at: '2026-10-26T01:05:00Z', value: null },
          ],
          firings: [],
          threshold: { comparator: 'gt', value: 0.05 },
          bucketSeconds: 300,
          windowSeconds: 21600,
          cadenceSeconds: 60,
          queryError: null,
          groups: [],
        },
      };
    },
  });
  const text = await run(['monitors', 'chart', ID, '--window', '6h', '--bucket', '5m'], {
    json: false,
  });
  assert.equal(text.code, 0);
  assert.deepEqual(queries[0], { window_seconds: '21600', bucket_seconds: '300' });
  assert.match(text.stdout, /2026-10-26T01:05:00Z {2}-/);
});

test('a chart without a threshold says it has no threshold line', async () => {
  routes({
    [`GET /api/monitors/${ID}/timeseries`]: () => ({
      body: {
        buckets: [{ at: '2026-10-26T01:00:00Z', value: 3 }],
        firings: [],
        threshold: null,
        bucketSeconds: 300,
        windowSeconds: 3600,
        cadenceSeconds: 300,
        queryError: null,
        groups: [],
      },
    }),
  });
  const text = await run(['monitors', 'chart', ID], { json: false });
  assert.equal(text.code, 0);
  assert.match(text.stdout, /^No threshold line; one bucket every 300s over 3600s\./);
});

test('a failing monitor query is query_failed in text; --json prints it and exits 0', async () => {
  const error = 'Code: 47. Unknown identifier: Nope';
  routes({
    'POST /api/monitors/preview': () => ({
      body: {
        buckets: [],
        summary: { wouldHaveFiredCount: 0, mostRecentFiringAt: null },
        query: { sql: 'SELECT Nope', error },
        groups: [],
        bucketSeconds: 3600,
        windowSeconds: 604800,
      },
    }),
    [`GET /api/monitors/${ID}/timeseries`]: () => ({
      body: {
        buckets: [],
        firings: [],
        threshold: { comparator: 'gt', value: 0.05 },
        bucketSeconds: 300,
        windowSeconds: 21600,
        cadenceSeconds: 60,
        queryError: error,
        groups: [],
      },
    }),
  });
  const body = { stdin: '{"sourceType":"template"}' };

  for (const args of [['monitors', 'preview', '--file', '-'], ['monitors', 'chart', ID]]) {
    const text = await run(args, { json: false, ...body });
    assert.equal(text.code, 1, args.join(' '));
    assert.match(text.stderr, /The monitor's query failed: Code: 47/);

    const json = await run(args, body);
    assert.equal(json.code, 0, args.join(' '));
    assert.equal(json.data.query?.error ?? json.data.queryError, error);
  }
});

test('a change with no answer says how to check it and is not sent again', async () => {
  routes({
    'POST /api/monitors/': () => ({ drop: true }),
    [`PUT /api/monitors/${ID}`]: () => ({ drop: true }),
    [`DELETE /api/monitors/${ID}`]: () => ({ drop: true }),
    [`POST /api/monitors/${ID}/firings/${FIRING}/resolve`]: () => ({ drop: true }),
  });
  const cases = [
    // A create runs one check before Struct saves it, so it may be saved by the time the answer is lost.
    [['monitors', 'create', '--file', '-'], `check with \`struct --mode cloud --server ${struct.origin()} monitors list\``],
    [['monitors', 'update', ID, '--file', '-'], `struct --mode cloud --server ${struct.origin()} monitors get ${ID} --json`],
    [['monitors', 'delete', ID, '--yes'], `struct --mode cloud --server ${struct.origin()} monitors get ${ID}\` (not_found means it was deleted)`],
    [['monitors', 'resolve', ID, FIRING], `find firing ${FIRING} in \`struct --mode cloud --server ${struct.origin()} monitors firings ${ID} --json\``],
  ];
  for (const [args, check] of cases) {
    calls.length = 0;
    const out = await run(args, { stdin: '{"threshold":{"comparator":"gt","value":1}}' });
    assert.equal(out.code, 1, args.join(' '));
    const { error } = JSON.parse(out.stdout);
    assert.equal(error.code, 'network_error');
    assert.ok(error.message.includes('Struct may still have saved the change'), error.message);
    assert.ok(error.message.includes(check), error.message);
    assert.equal(calls.filter((call) => call.method !== 'GET').length, 1, 'sent once');
  }
});

test('refusals keep their codes', async () => {
  routes({
    'POST /api/monitors/': () => ({
      status: 400,
      body: {
        detail: {
          code: 'webhook_secret_required',
          message:
            "A webhook's secret, header or URL is hidden. Enter the full value again to change it.",
        },
      },
    }),
    [`GET /api/monitors/${ID}`]: () => ({ status: 404, body: { detail: 'Monitor not found' } }),
  });

  const missing = await run(['monitors', 'get', ID]);
  assert.equal(missing.data.error.code, 'not_found');

  const typed = await run(['monitors', 'create', '--file', '-'], { stdin: '{}' });
  assert.equal(typed.data.error.code, 'webhook_secret_required');
});

test('preview text output shows cardPreview headline, note and presentation warnings', async () => {
  routes({
    'POST /api/monitors/preview': () => ({
      body: {
        buckets: [{ at: '2026-12-09T03:00:00Z', value: 14.4, breached: true, wouldHaveFired: true }],
        summary: { wouldHaveFiredCount: 1, mostRecentFiringAt: '2026-12-09T03:00:00Z' },
        query: { sql: '' },
        bucketSeconds: 300,
        windowSeconds: 3600,
        cardPreview: {
          heading: 'Critical · Web app 5xx rate',
          headline: '14.4% of client server spans failed',
          byline: 'since 3:15 PM UTC · limit 5%',
          note: 'Check log viewer for bodies.',
          warnings: ["presentation.headline writes '%' beside '{value}'"],
        },
      },
    }),
  });
  const text = await run(['monitors', 'preview', '--file', '-'], {
    json: false,
    stdin: '{"sourceType":"condition","sourceConfig":{"condition":{"kind":"monitor"}}}',
  });
  assert.equal(text.code, 0, text.stderr);
  assert.match(text.stdout, /Alert preview: \[Critical · Web app 5xx rate\] 14\.4% of client server spans failed/);
  assert.match(text.stdout, /Note: Check log viewer for bodies\./);
  assert.match(text.stdout, /Warning: presentation\.headline writes '%'/);
});
