/**
 * Fix agent secrets (`struct agent jobs build secrets`, normal login) and the GitHub deploy webhook
 * (`struct github deploy-webhook`, admin login), against a local API fixture (built CLI, no
 * terminal).
 */
import assert from 'node:assert/strict';
import { afterEach, beforeEach, test } from 'node:test';
import { loginApproving, removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

let struct;
let home;
let calls;

const TOKEN = 'at-agent';
const VALUE = 'cursor-secret-value-0001';
const WEBHOOK_SECRET = 'whsec-full-secret-value-0001';
const SECRET_PATH = '/api/agents/secret';
const WEBHOOK_PATH = '/api/settings/github/deployment-webhook';

const ADMIN_LOGIN_REQUIRED = () => ({
  status: 403,
  body: { detail: { code: 'admin_login_required', message: 'Needs the admin permission.' } },
});

function webhook(overrides = {}) {
  return {
    payloadUrl: 'https://api.struct.test/api/webhook/github/deployments/t-acme',
    secret: '********',
    secretFingerprint: '0123456789ab',
    credentialsRevealed: false,
    events: ['workflow_run'],
    contentType: 'application/json',
    repository: 'acme/api',
    hookId: 7,
    provisionStatus: 'already_present',
    provisionDetail: null,
    canAutoCreate: true,
    ...overrides,
  };
}

function revealed(overrides = {}) {
  return webhook({
    secret: WEBHOOK_SECRET,
    secretFingerprint: 'fedcba987654',
    credentialsRevealed: true,
    provisionStatus: 'created',
    ...overrides,
  });
}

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
  home = await tempHome();
  calls = [];
});

afterEach(async () => {
  await struct.close();
  await removeHome(home);
});

async function run(args, { json = true, env = { STRUCT_TOKEN: TOKEN }, input } = {}) {
  const output = await runCli(json ? [...args, '--json'] : args, {
    home,
    server: struct.origin(),
    env,
    ...(input !== undefined ? { stdin: input } : {}),
  });
  return { ...output, data: json && output.stdout ? JSON.parse(output.lines.at(-1)) : null };
}

test('secrets list prints names only, and none when the workspace never saved one', async () => {
  routes({
    [`GET ${SECRET_PATH}`]: ({ query }) => {
      assert.equal(query.get('secretName'), 'code-agent-env');
      return {
        body: { secretName: 'code-agent-env', keys: ['API_TOKEN', 'NPM_TOKEN'], updatedAt: 'x' },
      };
    },
  });
  const listed = await run(['agent', 'jobs', 'build', 'secrets', 'list']);
  assert.equal(listed.code, 0, listed.stderr);
  assert.deepEqual(listed.data, { secrets: ['API_TOKEN', 'NPM_TOKEN'] });
  const text = await run(['agent', 'jobs', 'build', 'secrets', 'list'], { json: false });
  assert.equal(text.stdout, 'API_TOKEN\nNPM_TOKEN\n');

  routes({
    [`GET ${SECRET_PATH}`]: () => ({ status: 404, body: { detail: 'Agent secret not found' } }),
  });
  const empty = await run(['agent', 'jobs', 'build', 'secrets', 'list']);
  assert.equal(empty.code, 0);
  assert.deepEqual(empty.data, { secrets: [] });
});

test('secrets set sends the value from stdin or a named variable and never prints it', async () => {
  const sent = [];
  routes({
    [`PUT ${SECRET_PATH}`]: ({ body }) => {
      sent.push(body);
      return { body: { secretName: 'code-agent-env', keys: ['CURSOR_TOKEN'], updatedAt: 'x' } };
    },
  });
  const piped = await run(['agent', 'jobs', 'build', 'secrets', 'set', 'CURSOR_TOKEN', '--stdin'], {
    input: `${VALUE}\n`,
  });
  assert.equal(piped.code, 0, piped.stderr);
  assert.deepEqual(piped.data, { name: 'CURSOR_TOKEN', saved: true, secrets: ['CURSOR_TOKEN'] });
  const fromEnv = await run(
    ['agent', 'jobs', 'build', 'secrets', 'set', 'CURSOR_TOKEN', '--from-env', 'MY_VALUE'],
    {
      env: { STRUCT_TOKEN: TOKEN, MY_VALUE: VALUE },
    }
  );
  assert.equal(fromEnv.code, 0, fromEnv.stderr);
  // One trailing line ending from stdin is dropped; the value is otherwise sent as given.
  assert.deepEqual(sent, [
    { secretName: 'code-agent-env', entries: [{ key: 'CURSOR_TOKEN', value: VALUE }] },
    { secretName: 'code-agent-env', entries: [{ key: 'CURSOR_TOKEN', value: VALUE }] },
  ]);
  for (const output of [piped, fromEnv]) {
    assert.ok(!output.stdout.includes(VALUE) && !output.stderr.includes(VALUE));
  }
});

test('secrets set refuses a signed-out caller before reading a value', async () => {
  routes({});
  for (const args of [
    ['agent', 'jobs', 'build', 'secrets', 'set', 'X', '--stdin'],
    ['agent', 'jobs', 'build', 'secrets', 'set', 'X'],
  ]) {
    const { code, data } = await run(args, { env: {}, input: VALUE });
    assert.equal(code, 4, args.join(' '));
    assert.equal(data.error.code, 'auth_required', args.join(' '));
  }
  assert.equal(calls.length, 0);
});

test('secrets set never reads a variable it was not told to, and checks input first', async () => {
  routes({});
  for (const [args, options, code] of [
    // Without --stdin or --from-env there is no terminal to ask in: nothing is guessed from HOME.
    [['agent', 'jobs', 'build', 'secrets', 'set', 'HOME'], {}, 'value_required'],
    [['agent', 'jobs', 'build', 'secrets', 'set', 'X', '--from-env', 'UNSET_VARIABLE'], {}, 'value_required'],
    // Inherited properties of the environment object are not variables.
    [['agent', 'jobs', 'build', 'secrets', 'set', 'X', '--from-env', 'toString'], {}, 'value_required'],
    [['agent', 'jobs', 'build', 'secrets', 'set', 'X', '--from-env', '__proto__'], {}, 'value_required'],
    [['agent', 'jobs', 'build', 'secrets', 'set', 'X', '--stdin'], { input: '' }, 'value_required'],
    [['agent', 'jobs', 'build', 'secrets', 'set', 'X', '--stdin', '--from-env', 'Y'], {}, 'usage_error'],
    [
      ['agent', 'jobs', 'build', 'secrets', 'set', 'bad name', '--stdin'],
      { input: 'v' },
      'invalid_secret_name',
    ],
    [
      ['agent', 'jobs', 'build', 'secrets', 'set', 'NPM-TOKEN', '--stdin'],
      { input: 'v' },
      'invalid_secret_name',
    ],
    [['agent', 'jobs', 'build', 'secrets', 'set', '1TOKEN', '--stdin'], { input: 'v' }, 'invalid_secret_name'],
    [['agent', 'jobs', 'build', 'secrets', 'remove', 'bad name'], {}, 'usage_error'],
  ]) {
    const { code: exit, data } = await run(args, options);
    assert.equal(exit, 2, args.join(' '));
    assert.equal(data.error.code, code, args.join(' '));
  }
  assert.equal(calls.length, 0);
});

test('secrets set and remove accept a long name, as Struct does', async () => {
  const long = `V_${'X'.repeat(200)}`;
  routes({
    [`PUT ${SECRET_PATH}`]: () => ({
      body: { secretName: 'code-agent-env', keys: [long], updatedAt: 'x' },
    }),
    [`DELETE ${SECRET_PATH}`]: () => ({ body: { message: 'Agent secret deleted successfully' } }),
  });
  const saved = await run(['agent', 'jobs', 'build', 'secrets', 'set', long, '--stdin'], { input: VALUE });
  assert.equal(saved.code, 0, saved.stderr);
  const removed = await run(['agent', 'jobs', 'build', 'secrets', 'remove', long]);
  assert.equal(removed.code, 0, removed.stderr);
});

test('secrets remove still deletes names saved before the naming rule', async () => {
  routes({
    [`DELETE ${SECRET_PATH}`]: () => ({ body: { message: 'Agent secret deleted successfully' } }),
  });
  for (const name of ['NPM-TOKEN', '1TOKEN']) {
    const removed = await run(['agent', 'jobs', 'build', 'secrets', 'remove', name]);
    assert.equal(removed.code, 0, removed.stderr);
    assert.deepEqual(removed.data, { name, removed: true });
  }
  assert.deepEqual(
    calls.map((call) => call.query.get('key')),
    ['NPM-TOKEN', '1TOKEN']
  );
});

test('secrets set reports the server refusal of a name the Build Agent cannot use', async () => {
  routes({
    [`PUT ${SECRET_PATH}`]: () => ({
      status: 400,
      body: {
        detail: {
          code: 'invalid_secret_name',
          message: 'Secret names must be environment variable names.',
        },
      },
    }),
  });
  const { code, data } = await run(['agent', 'jobs', 'build', 'secrets', 'set', 'TOKEN', '--stdin'], {
    input: VALUE,
  });
  assert.equal(code, 1);
  assert.equal(data.error.code, 'invalid_secret_name');
});

test('secrets remove deletes one name and reports a missing one', async () => {
  routes({
    [`DELETE ${SECRET_PATH}`]: ({ query }) =>
      query.get('key') === 'NPM_TOKEN'
        ? { body: { message: 'Agent secret deleted successfully' } }
        : { status: 404, body: { detail: 'Agent secret or key not found' } },
  });
  const removed = await run(['agent', 'jobs', 'build', 'secrets', 'remove', 'NPM_TOKEN']);
  assert.equal(removed.code, 0, removed.stderr);
  assert.deepEqual(removed.data, { name: 'NPM_TOKEN', removed: true });
  assert.equal(calls[0].query.get('secretName'), 'code-agent-env');
  const missing = await run(['agent', 'jobs', 'build', 'secrets', 'remove', 'OTHER']);
  assert.equal(missing.code, 1);
  assert.equal(missing.data.error.code, 'secret_not_found');
});

test('deploy-webhook show prints the masked status and creates nothing', async () => {
  routes({ [`GET ${WEBHOOK_PATH}`]: () => ({ body: webhook() }) });
  const shown = await run(['github', 'deploy-webhook', 'show']);
  assert.equal(shown.code, 0, shown.stderr);
  assert.equal(shown.data.provisionStatus, 'already_present');
  assert.equal(shown.data.credentialsRevealed, false);
  const text = await run(['github', 'deploy-webhook', 'show'], { json: false });
  assert.match(text.stdout, /Repository: acme\/api/);
  assert.match(text.stdout, /Webhook: set up on GitHub \(already_present\)/);
  assert.match(
    text.stdout,
    /Payload URL: https:\/\/api\.struct\.test\/api\/webhook\/github\/deployments\/t-acme\n/
  );
  assert.match(text.stdout, /Secret: hidden\nSecret fingerprint: 0123456789ab/);
  assert.doesNotMatch(text.stdout, /whsec/);
  assert.deepEqual(
    calls.map((call) => call.method),
    ['GET', 'GET']
  );
});

test('deploy-webhook show reports a stored secret Struct cannot read: hidden, no fingerprint, status error', async () => {
  const detail =
    'Struct cannot read the stored webhook secret, so deliveries are rejected. A workspace admin must rotate the webhook credentials to replace it.';
  routes({
    [`GET ${WEBHOOK_PATH}`]: () => ({
      body: webhook({
        secretFingerprint: null,
        hookId: null,
        provisionStatus: 'error',
        provisionDetail: detail,
        canAutoCreate: false,
      }),
    }),
  });
  const shown = await run(['github', 'deploy-webhook', 'show']);
  assert.equal(shown.code, 0, shown.stderr);
  assert.equal(shown.data.secretFingerprint, null);
  assert.equal(shown.data.provisionStatus, 'error');
  const text = await run(['github', 'deploy-webhook', 'show'], { json: false });
  assert.equal(text.code, 0, text.stderr);
  assert.match(text.stdout, /Webhook: needs attention, see Detail \(error\)/);
  assert.doesNotMatch(text.stdout, /GitHub refused/);
  assert.match(text.stdout, new RegExp(`Detail: ${detail.replace(/[.]/g, '\\.')}`));
  assert.match(text.stdout, /Secret: hidden\n?$/);
  assert.doesNotMatch(text.stdout, /fingerprint/i);
});

test('deploy-webhook show says what is wrong with a hook that exists but does not deliver', async () => {
  routes({
    [`GET ${WEBHOOK_PATH}`]: () => ({
      body: webhook({ provisionStatus: 'not_created', hookIssue: 'inactive' }),
    }),
  });
  const text = await run(['github', 'deploy-webhook', 'show'], { json: false });
  assert.equal(text.code, 0, text.stderr);
  assert.match(text.stdout, /Webhook: present but inactive \(not_created, inactive\)/);
  assert.doesNotMatch(text.stdout, /not created yet/);
});

test('deploy-webhook create prints new credentials once, on stdout', async () => {
  routes({ [`POST ${WEBHOOK_PATH}`]: () => ({ body: revealed() }) });
  const created = await run(['github', 'deploy-webhook', 'create']);
  assert.equal(created.code, 0, created.stderr);
  assert.equal(created.data.secret, WEBHOOK_SECRET);
  assert.equal(created.lines.length, 1);

  routes({
    [`POST ${WEBHOOK_PATH}`]: () => ({
      body: revealed({ provisionStatus: 'needs_permission', hookId: null }),
    }),
  });
  const manual = await run(['github', 'deploy-webhook', 'create'], { json: false });
  assert.equal(manual.code, 0, manual.stderr);
  assert.match(
    manual.stdout,
    new RegExp(`Secret: ${WEBHOOK_SECRET}\nSecret fingerprint: fedcba987654`)
  );
  assert.ok(!manual.stderr.includes(WEBHOOK_SECRET));
  assert.match(manual.stderr, /Add this payload URL and secret to the repository webhook/);
});

test('deploy-webhook rotate needs --yes without a terminal', async () => {
  routes({
    [`POST ${WEBHOOK_PATH}/rotate`]: () => ({ body: revealed({ provisionStatus: 'updated' }) }),
  });
  const refused = await run(['github', 'deploy-webhook', 'rotate']);
  assert.equal(refused.code, 2);
  assert.equal(refused.data.error.code, 'prompt_required');
  assert.equal(calls.length, 0);
  const rotated = await run(['github', 'deploy-webhook', 'rotate', '--yes']);
  assert.equal(rotated.code, 0, rotated.stderr);
  assert.equal(rotated.data.secret, WEBHOOK_SECRET);
  assert.equal(rotated.data.provisionStatus, 'updated');
});

test('a failed rotation is never retried and says how to check what happened', async () => {
  routes({
    [`POST ${WEBHOOK_PATH}/rotate`]: () => ({ status: 502, body: { detail: 'Bad gateway' } }),
    [`POST ${WEBHOOK_PATH}`]: () => ({ status: 502, body: { detail: 'Bad gateway' } }),
  });
  for (const args of [
    ['github', 'deploy-webhook', 'rotate', '--yes'],
    ['github', 'deploy-webhook', 'create'],
  ]) {
    calls = [];
    const { code, data } = await run(args);
    assert.equal(code, 1, args.join(' '));
    assert.equal(data.error.code, 'server_error');
    assert.match(data.error.message, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ github deploy-webhook show/);
    assert.match(data.error.message, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ github deploy-webhook rotate/);
    assert.equal(calls.length, 1, args.join(' ')); // one request, no retry
  }
});

test('deploy-webhook says when GitHub is not connected', async () => {
  routes({
    [`GET ${WEBHOOK_PATH}`]: () => ({
      status: 404,
      body: { detail: 'github OAuth connection not found for tenant' },
    }),
  });
  const { code, data } = await run(['github', 'deploy-webhook', 'show']);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'github_not_connected');
});

test('deploy-webhook: a login without the admin permission is told to run struct login --admin', async () => {
  routes({ [`POST ${WEBHOOK_PATH}`]: ADMIN_LOGIN_REQUIRED });
  const { code, data } = await run(['github', 'deploy-webhook', 'create']);
  assert.equal(code, 4);
  assert.equal(data.error.code, 'admin_login_required');
  assert.match(data.error.message, /GitHub deploy webhook/);
  assert.match(data.error.message, /STRUCT_TOKEN is set/);
});

for (const [name, args, method, path] of [
  ['secrets list', ['agent', 'jobs', 'build', 'secrets', 'list'], 'GET', SECRET_PATH],
  ['deploy-webhook create', ['github', 'deploy-webhook', 'create'], 'POST', WEBHOOK_PATH],
]) {
  test(`${name}: a member gets the server's admin_required`, async () => {
    routes({
      [`${method} ${path}`]: () => ({
        status: 403,
        body: { detail: { code: 'admin_required', message: 'Only workspace admins can do this.' } },
      }),
    });
    const { code, data } = await run(args);
    assert.equal(code, 1);
    assert.deepEqual(data.error, {
      code: 'admin_required',
      message: 'Only workspace admins can do this.',
    });
  });
}

test('secrets work with a normal login; only the deploy webhook needs --admin', async () => {
  // Like Struct: the admin scope covers only credentials that let something into Struct.
  const admin =
    (body) =>
    ({ grant }) =>
      grant?.scope?.split(' ').includes('admin') ? { body } : ADMIN_LOGIN_REQUIRED();
  const sent = [];
  routes({
    [`PUT ${SECRET_PATH}`]: ({ grant, body }) => {
      sent.push({ scope: grant?.scope, body });
      return { body: { secretName: 'code-agent-env', keys: ['X'], updatedAt: 'x' } };
    },
    [`POST ${WEBHOOK_PATH}/rotate`]: admin(revealed({ provisionStatus: 'updated' })),
  });
  const options = { home, server: struct.origin() };
  assert.equal((await loginApproving(['--no-browser'], options)).code, 0);
  const saved = await run(['agent', 'jobs', 'build', 'secrets', 'set', 'X', '--stdin'], {
    env: {},
    input: VALUE,
  });
  assert.equal(saved.code, 0, saved.stderr);
  assert.deepEqual(sent, [
    {
      scope: 'read write',
      body: { secretName: 'code-agent-env', entries: [{ key: 'X', value: VALUE }] },
    },
  ]);
  const refused = await run(['github', 'deploy-webhook', 'rotate', '--yes'], { env: {} });
  assert.equal(refused.code, 4);
  assert.equal(refused.data.error.code, 'admin_login_required');
  assert.match(refused.data.error.message, /Run `struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ login --admin`/);

  assert.equal((await loginApproving(['--no-browser', '--admin'], options)).code, 0);
  const rotated = await run(['github', 'deploy-webhook', 'rotate', '--yes'], { env: {} });
  assert.equal(rotated.code, 0, rotated.stderr);
  assert.equal(rotated.data.secret, WEBHOOK_SECRET);
});
