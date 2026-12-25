/**
 * `struct synthetic-monitors …` against a local API fixture (built CLI, no terminal).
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
// A header value that must never be printed, wherever it was given.
const SECRET = 'sk_live_0123456789abcdefDONOTPRINT';
const MONITORS = '/api/synthetic-monitors';
const MASK = '********';
// One time for every fixture row, so two calls of `monitor()` are equal.
const LAST_RUN = new Date(Date.now() - 90_000).toISOString();

const monitor = (overrides = {}) => ({
  id: 'sm-1',
  name: 'checkout-api',
  url: 'https://api.example.com/health',
  method: 'GET',
  headers: { 'X-Api-Key': MASK },
  intervalSeconds: 300,
  timeoutSeconds: 10,
  assertions: { statuses: ['2xx'], maxDurationMs: null, bodyContains: null },
  locations: ['azure-westus3'],
  enabled: true,
  alertMonitorId: 'mon-1',
  consecutiveFailures: 0,
  nextRunAt: null,
  lastRunAt: LAST_RUN,
  lastSuccessAt: null,
  lastStatusCode: 200,
  lastDurationMs: 210,
  lastError: null,
  ...overrides,
});

const passed = { passed: true, attempts: 1, statusCode: 200, durationSeconds: 0.21 };
const failed = {
  passed: false,
  attempts: 2,
  statusCode: 503,
  durationSeconds: 0.12,
  errorType: 'status',
  error: 'the endpoint answered HTTP 503',
};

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
    env: { STRUCT_TOKEN: TOKEN, CHECKOUT_API_KEY: undefined, ...env },
    stdin,
  });
  return { ...output, data: json && output.stdout ? JSON.parse(output.lines.at(-1)) : null };
}

function neverPrinted(output, value = SECRET) {
  assert.ok(!output.stdout.includes(value), 'stdout must not hold the header value');
  assert.ok(!output.stderr.includes(value), 'stderr must not hold the header value');
}

test('list prints the answer as is with --json, and a table with each last run without it', async () => {
  const list = {
    observabilityEnabled: true,
    maxMonitors: 50,
    monitors: [
      monitor(),
      monitor({
        id: 'sm-2',
        name: 'search',
        consecutiveFailures: 3,
        lastError: 'status: the endpoint answered HTTP 503',
      }),
      monitor({ id: 'sm-3', name: 'paused', enabled: false }),
      monitor({ id: 'sm-4', name: 'new', lastRunAt: null }),
    ],
  };
  routes({ [`GET ${MONITORS}`]: () => ({ body: list }) });

  const json = await run(['synthetic-monitors', 'list']);
  assert.equal(json.code, 0);
  assert.deepEqual(json.data, list);

  const text = await run(['synthetic-monitors', 'list'], { json: false });
  assert.match(text.stdout, /4 of 50 synthetic monitors\./);
  assert.match(
    text.stdout,
    /sm-1\s+checkout-api\s+GET https:\/\/api\.example\.com\/health\s+5 min\s+passing/
  );
  assert.match(
    text.stdout,
    /sm-2\s+search\s+.*failing\s+.*\s3\s+status: the endpoint answered HTTP 503/
  );
  assert.match(text.stdout, /sm-3\s+paused\s+.*\soff\s/);
  assert.match(text.stdout, /sm-4\s+new\s+.*not run yet/);

  routes({
    [`GET ${MONITORS}`]: () => ({
      body: { observabilityEnabled: true, maxMonitors: 50, monitors: [] },
    }),
  });
  const none = await run(['synthetic-monitors', 'list'], { json: false });
  assert.match(none.stdout, /No synthetic monitors\..*struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ synthetic-monitors test --url/);
});

test('add sends the definition with headers read from named environment variables, and never prints a value', async () => {
  routes({ [`POST ${MONITORS}`]: () => ({ status: 201, body: monitor() }) });

  const args = [
    'synthetic-monitors',
    'add',
    '--name',
    'checkout-api',
    '--url',
    'https://api.example.com/health',
    '--interval',
    '5m',
    '--timeout',
    '15',
    '--status',
    '200',
    '--status',
    '3xx',
    '--max-duration-ms',
    '2000',
    '--header-env',
    'X-Api-Key=CHECKOUT_API_KEY',
    '--notify',
    'group-1',
  ];
  const output = await run(args, { env: { CHECKOUT_API_KEY: SECRET } });
  assert.equal(output.code, 0);
  assert.deepEqual(output.data, monitor());
  assert.deepEqual(sent('POST', MONITORS)[0].body, {
    name: 'checkout-api',
    url: 'https://api.example.com/health',
    headers: { 'X-Api-Key': SECRET },
    intervalSeconds: 300,
    timeoutSeconds: 15,
    assertions: { statuses: ['200', '3xx'], maxDurationMs: 2000 },
    notificationGroupIds: ['group-1'],
  });
  neverPrinted(output);

  const text = await run(args, { json: false, env: { CHECKOUT_API_KEY: SECRET } });
  assert.match(text.stdout, /Added synthetic monitor checkout-api \(sm-1\)\./);
  // One stored off says how to turn it on, with its id.
  routes({
    [`POST ${MONITORS}`]: () => ({
      status: 201,
      body: monitor({ enabled: false, alertMonitorId: null }),
    }),
  });
  const off = await run([...args, '--disabled', '--no-alert'], {
    json: false,
    env: { CHECKOUT_API_KEY: SECRET },
  });
  assert.match(off.stdout, /It is off: turn it on with `struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ synthetic-monitors enable sm-1`\./);
  assert.match(off.stdout, /It has no alert\./);
  routes({ [`POST ${MONITORS}`]: () => ({ status: 201, body: monitor() }) });
  assert.match(
    text.stdout,
    /every 5 min; its first run usually comes within about a minute/
  );
  assert.match(text.stdout, /Its alert \(monitor mon-1\) fires after two failed runs in a row\./);
  neverPrinted(text);

  // Only what was given is sent: the server's defaults fill the rest.
  calls = [];
  await run([
    'synthetic-monitors',
    'add',
    '--name',
    'plain',
    '--url',
    'https://api.example.com/',
    '--no-alert',
    '--disabled',
  ]);
  assert.deepEqual(sent('POST', MONITORS)[0].body, {
    name: 'plain',
    url: 'https://api.example.com/',
    enabled: false,
    alert: false,
  });
});

test('headers also come from a JSON file or stdin, and a missing or malformed source sends nothing', async () => {
  routes({ [`POST ${MONITORS}`]: () => ({ status: 201, body: monitor() }) });
  const base = [
    'synthetic-monitors',
    'add',
    '--name',
    'checkout-api',
    '--url',
    'https://api.example.com/health',
  ];

  const file = path.join(home, 'headers.json');
  await writeFile(
    file,
    JSON.stringify({ Authorization: `Bearer ${SECRET}`, 'X-Team': 'payments' })
  );
  const fromFile = await run([...base, '--headers-file', file]);
  assert.equal(fromFile.code, 0);
  assert.deepEqual(sent('POST', MONITORS)[0].body.headers, {
    Authorization: `Bearer ${SECRET}`,
    'X-Team': 'payments',
  });
  neverPrinted(fromFile);

  calls = [];
  const fromStdin = await run([...base, '--headers-stdin'], {
    stdin: JSON.stringify({ 'X-Api-Key': SECRET }),
  });
  assert.equal(fromStdin.code, 0);
  assert.deepEqual(sent('POST', MONITORS)[0].body.headers, { 'X-Api-Key': SECRET });
  neverPrinted(fromStdin);

  calls = [];
  const unset = await run([...base, '--header-env', 'X-Api-Key=CHECKOUT_API_KEY']);
  assert.equal(unset.code, 2);
  assert.equal(unset.data.error.code, 'missing_secret');

  // A key pasted where the variable's name belongs is a name no variable has: it is not repeated.
  const pasted = 'sk_live_PASTED_AS_A_VARIABLE_NAME';
  for (const json of [true, false]) {
    const output = await run([...base, '--header-env', `X-Api-Key=${pasted}`], { json });
    assert.equal(output.code, 2);
    neverPrinted(output, pasted);
  }
  // A name every object has is not a variable that happens to be set.
  for (const inherited of ['toString', 'constructor', '__proto__', 'hasOwnProperty']) {
    const output = await run([...base, '--header-env', `X-Api-Key=${inherited}`]);
    assert.equal(output.code, 2, inherited);
    assert.equal(output.data.error.code, 'missing_secret', inherited);
  }
  assert.equal(calls.length, 0);
  // Set for real, a variable with such a name is used.
  const named = await run([...base, '--header-env', 'X-Api-Key=toString'], {
    env: { toString: SECRET },
  });
  assert.equal(named.code, 0);
  assert.deepEqual(sent('POST', MONITORS)[0].body.headers, { 'X-Api-Key': SECRET });
  calls = [];

  // A file that is not a JSON object of strings: refused without repeating what it holds.
  await writeFile(file, JSON.stringify({ 'X-Api-Key': { token: SECRET } }));
  const malformed = await run([...base, '--headers-file', file]);
  assert.equal(malformed.code, 2);
  assert.equal(malformed.data.error.code, 'invalid_headers');
  neverPrinted(malformed);

  const twoWays = await run(
    [...base, '--headers-file', file, '--header-env', 'X-Api-Key=CHECKOUT_API_KEY'],
    {
      env: { CHECKOUT_API_KEY: SECRET },
    }
  );
  assert.equal(twoWays.code, 2);
  neverPrinted(twoWays);

  for (const refused of [
    [...base.slice(0, 4)],
    ['synthetic-monitors', 'add', '--url', 'https://api.example.com/'],
  ]) {
    assert.equal((await run(refused)).code, 2);
  }
  // `__proto__` is a valid header name: it is sent, whichever way it was given.
  await writeFile(file, '{"__proto__": "from-a-file", "X-Team": "payments"}');
  await run([...base, '--headers-file', file]);
  await run([...base, '--header-env', '__proto__=CHECKOUT_API_KEY'], {
    env: { CHECKOUT_API_KEY: SECRET },
  });
  for (const [request, value] of [
    [sent('POST', MONITORS)[0], 'from-a-file'],
    [sent('POST', MONITORS)[1], SECRET],
  ]) {
    assert.ok(Object.prototype.hasOwnProperty.call(request.body.headers, '__proto__'));
    assert.equal(Object.getOwnPropertyDescriptor(request.body.headers, '__proto__').value, value);
  }
  calls = [];

  assert.equal((await run([...base, '--interval', '2m'])).code, 2);
  assert.equal((await run([...base, '--timeout', '21'])).code, 2);
  assert.equal(calls.length, 0);
});

test('test makes one run of a definition and saves nothing', async () => {
  routes({ [`POST ${MONITORS}/test`]: () => ({ body: failed }) });

  const output = await run(
    [
      'synthetic-monitors',
      'test',
      '--url',
      'https://api.example.com/health',
      '--method',
      'HEAD',
      '--header-env',
      'X-Api-Key=CHECKOUT_API_KEY',
    ],
    { env: { CHECKOUT_API_KEY: SECRET } }
  );
  assert.equal(output.code, 0);
  assert.deepEqual(output.data, failed);
  assert.deepEqual(sent('POST', `${MONITORS}/test`)[0].body, {
    name: 'test',
    url: 'https://api.example.com/health',
    method: 'HEAD',
    headers: { 'X-Api-Key': SECRET },
  });
  assert.equal(sent('POST', MONITORS).length, 0);
  neverPrinted(output);

  const text = await run(
    ['synthetic-monitors', 'test', '--url', 'https://api.example.com/health'],
    { json: false }
  );
  assert.match(
    text.stdout,
    /Failed with HTTP 503 after 2 attempts: status: the endpoint answered HTTP 503\./
  );
  assert.match(text.stdout, /Nothing was stored\./);

  routes({ [`POST ${MONITORS}/test`]: () => ({ body: passed }) });
  const ok = await run(['synthetic-monitors', 'test', '--url', 'https://api.example.com/health'], {
    json: false,
  });
  assert.match(ok.stdout, /Passed in 0\.21 s with HTTP 200 \(1 attempt\)\./);
});

test('a run is given longer than an ordinary request, since two attempts can take 42 seconds', async () => {
  const { TIMEOUTS } = await import('../dist/constants.js');
  // The server gives a run's attempts 52 s and a test's lookup 5 s more.
  assert.ok(TIMEOUTS.SYNTHETIC_RUN_MS >= 57_000 + 10_000);
  assert.ok(TIMEOUTS.SYNTHETIC_RUN_MS > TIMEOUTS.DEFAULT_REQUEST_MS);

  // An answer that takes longer than the fixture's other answers still arrives.
  routes({
    [`POST ${MONITORS}/test`]: async () => {
      await new Promise((resolve) => setTimeout(resolve, 1500));
      return { body: failed };
    },
  });
  const slow = await run([
    'synthetic-monitors',
    'test',
    '--url',
    'https://api.example.com/health',
    '--timeout',
    '20',
  ]);
  assert.equal(slow.code, 0);
  assert.deepEqual(slow.data, failed);
  assert.equal(sent('POST', `${MONITORS}/test`).length, 1);
});

test('update sends only what is given; --keep-header keeps a stored value and --no-headers removes them all', async () => {
  routes({
    [`PATCH ${MONITORS}/sm-1`]: ({ body }) => ({
      body: monitor({ name: body.name ?? 'checkout-api' }),
    }),
  });

  const renamed = await run([
    'synthetic-monitors',
    'update',
    'sm-1',
    '--name',
    'checkout',
    '--interval',
    '1h',
  ]);
  assert.equal(renamed.code, 0);
  assert.deepEqual(calls.at(-1).body, { name: 'checkout', intervalSeconds: 3600 });
  assert.equal(renamed.data.name, 'checkout');

  const headers = await run(
    [
      'synthetic-monitors',
      'update',
      'sm-1',
      '--header-env',
      'X-New=CHECKOUT_API_KEY',
      '--keep-header',
      'X-Api-Key',
    ],
    { env: { CHECKOUT_API_KEY: SECRET } }
  );
  assert.equal(headers.code, 0);
  assert.deepEqual(calls.at(-1).body, { headers: { 'X-New': SECRET, 'X-Api-Key': MASK } });
  neverPrinted(headers);

  await run(['synthetic-monitors', 'update', 'sm-1', '--no-headers']);
  assert.deepEqual(calls.at(-1).body, { headers: {} });
  await run(['synthetic-monitors', 'update', 'sm-1', '--keep-header', '__proto__']);
  assert.equal(Object.getOwnPropertyDescriptor(calls.at(-1).body.headers, '__proto__').value, MASK);
  await run(['synthetic-monitors', 'update', 'sm-1', '--no-alert']);
  assert.deepEqual(calls.at(-1).body, { alert: false });
  await run([
    'synthetic-monitors',
    'update',
    'sm-1',
    '--alert',
    '--notify',
    'group-2',
    '--body-contains',
    'ok',
  ]);
  assert.deepEqual(calls.at(-1).body, {
    assertions: { bodyContains: 'ok' },
    alert: true,
    notificationGroupIds: ['group-2'],
  });

  calls = [];
  const nothing = await run(['synthetic-monitors', 'update', 'sm-1']);
  assert.equal(nothing.code, 2);
  assert.equal(calls.length, 0);

  // The alert refused its part: the error is the alert's, and the CLI says what that leaves.
  routes({
    [`PATCH ${MONITORS}/sm-1`]: () => ({
      status: 503,
      body: {
        detail: {
          code: 'monitor_check_unavailable',
          message:
            "This monitor wasn't saved: its check couldn't run right now. Nothing was changed.",
        },
      },
    }),
  });
  const alert = await run(['synthetic-monitors', 'update', 'sm-1', '--interval', '5m']);
  assert.equal(alert.code, 1);
  assert.equal(alert.data.error.code, 'monitor_check_unavailable');
  assert.match(
    alert.data.error.message,
    /Nothing was changed\. That answer is from its alert: the synthetic monitor's own change is saved\. Run the same command again/
  );
  // A refusal of the synthetic monitor's own says nothing of the kind.
  routes({
    [`PATCH ${MONITORS}/sm-1`]: () => ({
      status: 409,
      body: {
        detail: {
          code: 'synthetic_monitor_name_taken',
          message: 'A synthetic monitor named x already exists',
        },
      },
    }),
  });
  const own = await run(['synthetic-monitors', 'update', 'sm-1', '--name', 'x']);
  assert.equal(own.data.error.message, 'A synthetic monitor named x already exists');
});

test('get, enable, disable, run and remove name the synthetic monitor, and an unknown id is not found', async () => {
  const gone = { status: 404, body: { detail: 'Synthetic monitor not found' } };
  routes({
    [`GET ${MONITORS}/sm-1`]: () => ({
      body: monitor({ consecutiveFailures: 2, lastStatusCode: 503 }),
    }),
    [`GET ${MONITORS}/sm-9`]: () => gone,
    [`PATCH ${MONITORS}/sm-1`]: ({ body }) => ({ body: monitor({ enabled: body.enabled }) }),
    [`PATCH ${MONITORS}/sm-9`]: () => gone,
    [`POST ${MONITORS}/sm-1/run`]: () => ({ body: passed }),
    [`POST ${MONITORS}/sm-9/run`]: () => gone,
    [`DELETE ${MONITORS}/sm-1`]: () => ({ status: 204 }),
    [`DELETE ${MONITORS}/sm-9`]: () => gone,
  });

  const shown = await run(['synthetic-monitors', 'get', 'sm-1'], { json: false });
  assert.match(shown.stdout, /checkout-api \(sm-1\): failing/);
  assert.match(shown.stdout, /Headers: X-Api-Key \(values are never shown\)/);
  assert.match(shown.stdout, /Failed runs in a row: 2 \(its alert fires at 2\)/);
  assert.match(shown.stdout, /Alert: monitor mon-1/);

  const off = await run(['synthetic-monitors', 'disable', 'sm-1']);
  assert.equal(off.code, 0);
  assert.deepEqual(calls.at(-1).body, { enabled: false });
  assert.equal(off.data.enabled, false);
  const on = await run(['synthetic-monitors', 'enable', 'sm-1'], { json: false });
  assert.deepEqual(calls.at(-1).body, { enabled: true });
  assert.match(on.stdout, /checkout-api is on\. Scheduled runs follow its schedule\./);

  const ran = await run(['synthetic-monitors', 'run', 'sm-1'], { json: false });
  assert.match(ran.stdout, /Passed in 0\.21 s with HTTP 200 \(1 attempt\)\./);
  assert.match(
    ran.stdout,
    /Nothing was stored: no metric, and its alert neither fires nor resolves on this\./
  );

  for (const args of [
    ['get', 'sm-9'],
    ['enable', 'sm-9'],
    ['run', 'sm-9'],
    ['remove', 'sm-9', '--yes'],
  ]) {
    const missing = await run(['synthetic-monitors', ...args]);
    assert.equal(missing.code, 1, args.join(' '));
    assert.equal(missing.data.error.code, 'synthetic_monitor_not_found', args.join(' '));
  }

  // No terminal: removal needs --yes, and without it nothing is sent.
  calls = [];
  const unconfirmed = await run(['synthetic-monitors', 'remove', 'sm-1']);
  assert.equal(unconfirmed.code, 2);
  assert.equal(unconfirmed.data.error.code, 'confirmation_required');
  assert.equal(calls.length, 0);
  const removed = await run(['synthetic-monitors', 'remove', 'sm-1', '--yes']);
  assert.equal(removed.code, 0);
  assert.deepEqual(removed.data, { id: 'sm-1', removed: true });
  assert.equal(sent('DELETE', `${MONITORS}/sm-1`).length, 1);
});

test("the server's refusals keep their code, and a validation error never repeats what was sent", async () => {
  const base = [
    'synthetic-monitors',
    'add',
    '--name',
    'checkout-api',
    '--url',
    'https://api.example.com/health',
  ];
  const refusal = (status, code, message) => () => ({
    status,
    body: { detail: { code, message } },
  });

  routes({
    [`POST ${MONITORS}`]: refusal(
      409,
      'synthetic_monitor_name_taken',
      'A synthetic monitor named checkout-api already exists'
    ),
  });
  const taken = await run(base);
  assert.equal(taken.code, 1);
  assert.equal(taken.data.error.code, 'synthetic_monitor_name_taken');

  routes({
    [`POST ${MONITORS}`]: refusal(
      400,
      'unsafe_synthetic_monitor_url',
      'The URL must be a public http or https address.'
    ),
  });
  assert.equal((await run(base)).data.error.code, 'unsafe_synthetic_monitor_url');

  routes({
    [`POST ${MONITORS}/sm-1/run`]: () => ({
      status: 503,
      headers: { 'Retry-After': '5' },
      body: { detail: { code: 'runner_busy', message: 'Struct could not make the run just now.' } },
    }),
  });
  const busy = await run(['synthetic-monitors', 'run', 'sm-1']);
  assert.equal(busy.code, 1);
  assert.equal(busy.data.error.code, 'runner_busy');

  // The server's 422 lists where and why; the CLI prints neither the list nor the header value.
  routes({
    [`POST ${MONITORS}`]: () => ({
      status: 422,
      body: {
        detail: [
          {
            type: 'string_type',
            loc: ['body', 'headers', '<key>'],
            msg: 'Input should be a valid string',
          },
        ],
      },
    }),
  });
  const invalid = await run([...base, '--header-env', 'X-Api-Key=CHECKOUT_API_KEY'], {
    env: { CHECKOUT_API_KEY: SECRET },
  });
  assert.equal(invalid.code, 1);
  assert.equal(
    invalid.data.error.message,
    `The server rejected the request as invalid; check the values against \`struct --mode cloud --server ${struct.origin()} synthetic-monitors add --help\`.`
  );
  neverPrinted(invalid);
});

test('clear-notify changes only groups on the generated rule and accepts a missing rule', async () => {
  let missing = false;
  routes({
    [`GET ${MONITORS}/sm-1`]: () => ({ body: monitor() }),
    'PUT /api/monitors/mon-1': ({ body }) => {
      assert.deepEqual(body, { notificationGroupIds: [] });
      return missing
        ? { status: 404, body: { detail: 'Monitor not found' } }
        : { body: { id: 'mon-1' } };
    },
  });
  assert.deepEqual((await run(['synthetic-monitors', 'clear-notify', 'sm-1'])).data, {
    id: 'sm-1',
    alertMonitorId: 'mon-1',
    notificationGroupIds: [],
  });
  missing = true;
  assert.deepEqual((await run(['synthetic-monitors', 'clear-notify', 'sm-1'])).data, {
    id: 'sm-1',
    alertMonitorId: null,
    notificationGroupIds: [],
  });
});
