/** API keys and compatibility commands against a local API fixture (built CLI, no terminal). */
import assert from 'node:assert/strict';
import { afterEach, beforeEach, test } from 'node:test';
import { loginApproving, removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

let struct;
let home;
let calls;

const TOKEN = 'at-agent';
const SECRET = 'pk-0123456789abcdef0123456789abcdef';
const PATHS = { ingest: '/api/ingest-keys/', deploy: '/api/api-keys/' };

function key(overrides = {}) {
  return {
    id: 'key-1',
    name: 'production SDK',
    description: 'web app',
    prefix: 'pk-01234',
    tokenType: 'ingest_key',
    tenantId: 't-acme',
    expiresAt: null,
    createdBy: 'user_1',
    createdAt: '2026-10-01T00:00:00Z',
    updatedAt: '2026-10-01T00:00:00Z',
    ...overrides,
  };
}

function page(data, overrides = {}) {
  return {
    data,
    pagination: {
      page: 0,
      limit: 20,
      total_items: data.length,
      total_pages: 1,
      has_next: false,
      has_previous: false,
      ...overrides,
    },
  };
}

function routes(table) {
  struct.state.api = async (request) => {
    calls.push(request);
    const handler = table[`${request.method} ${request.rawPath}`];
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

async function run(args, { json = true, env = { STRUCT_TOKEN: TOKEN } } = {}) {
  const output = await runCli(json ? [...args, '--json'] : args, {
    home,
    server: struct.origin(),
    env,
  });
  return { ...output, data: json && output.stdout ? JSON.parse(output.lines.at(-1)) : null };
}

for (const kind of ['ingest', 'deploy']) {
  test(`keys ${kind} list prints metadata only, active keys by default`, async () => {
    const expired = key({ id: 'key-2', expiresAt: '2020-01-01T00:00:00Z' });
    routes({ [`GET ${PATHS[kind]}`]: () => ({ body: page([key(), expired]) }) });

    const { code, data, lines } = await run(['keys', kind, 'list']);
    assert.equal(code, 0);
    assert.equal(lines.length, 1);
    assert.equal(data.type, kind);
    assert.deepEqual(
      data.keys.map((k) => [k.id, k.expired]),
      [
        ['key-1', false],
        ['key-2', true],
      ]
    );
    assert.equal(data.pagination.total_items, 2);
    assert.ok(data.keys.every((k) => !('token' in k)));
    const sent = calls.at(-1).query;
    assert.equal(sent.get('active_only'), 'true');
    assert.equal(sent.get('limit'), '20');

    const text = await run(['keys', kind, 'list', '--all', '--limit', '5'], { json: false });
    assert.equal(text.code, 0);
    assert.match(
      text.stdout,
      /key-1 {2}production SDK {2}pk-01234… {2}created .* never expires — web app/
    );
    assert.match(text.stdout, /key-2 .* expired 2020-01-01T00:00:00Z/);
    assert.equal(calls.at(-1).query.get('active_only'), 'false');
    assert.equal(calls.at(-1).query.get('limit'), '5');
  });

  test(`keys ${kind} create shows the new key once`, async () => {
    routes({
      [`POST ${PATHS[kind]}`]: ({ body }) => ({
        body: { ...key({ name: body.name, description: body.description ?? null }), token: SECRET },
      }),
    });

    const { code, data } = await run([
      'keys',
      kind,
      'create',
      '--name',
      'ci',
      '--description',
      'GitHub Actions',
      '--expires-at',
      '2099-01-31',
    ]);
    assert.equal(code, 0);
    assert.deepEqual(calls.at(-1).body, {
      name: 'ci',
      description: 'GitHub Actions',
      expiresAt: '2099-01-31T00:00:00.000Z',
    });
    assert.equal(data.type, kind);
    assert.equal(data.token, SECRET);
    assert.equal(data.name, 'ci');

    // Without --json the secret is the only stdout line; notices go to stderr without it.
    const text = await run(['keys', kind, 'create', '--name', 'ci'], { json: false });
    assert.equal(text.code, 0);
    assert.equal(text.stdout, `${SECRET}\n`);
    assert.doesNotMatch(text.stderr, new RegExp(SECRET));
    assert.match(text.stderr, /will not show it again/);
    assert.match(text.stderr, kind === 'ingest' ? /STRUCT_INGEST_KEY/ : /STRUCT_DEPLOY_KEY/);
    assert.deepEqual(calls.at(-1).body, { name: 'ci' });
  });

  test(`keys ${kind} revoke reports the revoked key and maps a missing one`, async () => {
    routes({
      [`DELETE ${PATHS[kind]}key-1`]: () => ({ body: { deleted: true } }),
      [`DELETE ${PATHS[kind]}key-9`]: () => ({
        status: 404,
        body: { detail: 'Ingest key not found' },
      }),
    });
    const ok = await run(['keys', kind, 'revoke', 'key-1']);
    assert.equal(ok.code, 0);
    assert.deepEqual(ok.data, { type: kind, id: 'key-1', revoked: true });

    const missing = await run(['keys', kind, 'revoke', 'key-9']);
    assert.equal(missing.code, 1);
    assert.equal(missing.data.error.code, 'key_not_found');
  });
}

const ADMIN_LOGIN_REQUIRED = () => ({
  status: 403,
  body: {
    detail: {
      code: 'admin_login_required',
      message: 'Managing keys needs a login with the admin permission.',
    },
  },
});

test('a login without the admin permission is told to run struct login --admin (exit 4)', async () => {
  routes({ 'GET /api/ingest-keys/': ADMIN_LOGIN_REQUIRED });
  // STRUCT_TOKEN overrides saved logins, so the advice says to replace or unset it.
  const env = await run(['keys', 'ingest', 'list']);
  assert.equal(env.code, 4);
  assert.equal(env.data.error.code, 'admin_login_required');
  assert.match(env.data.error.message, /STRUCT_TOKEN is set/);
  assert.match(env.data.error.message, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ login --admin/);
});

test('a rejected token keeps its own recovery message instead of admin advice', async () => {
  routes({ 'GET /api/ingest-keys/': () => ({ status: 401, body: { detail: 'Unauthorized' } }) });
  const { code, data } = await run(['keys', 'ingest', 'list']);
  assert.equal(code, 4);
  assert.equal(data.error.code, 'auth_required');
  assert.match(data.error.message, /Struct rejected STRUCT_TOKEN/);
  assert.doesNotMatch(data.error.message, /--admin/);
});

test('a member is refused with the server code, and nothing is printed as a key', async () => {
  routes({
    'POST /api/api-keys/': () => ({
      status: 403,
      body: {
        detail: { code: 'admin_required', message: 'Only workspace admins can manage keys.' },
      },
    }),
  });
  const { code, data, lines } = await run(['keys', 'deploy', 'create', '--name', 'ci']);
  assert.equal(code, 1);
  assert.equal(lines.length, 1);
  assert.deepEqual(data.error, {
    code: 'admin_required',
    message: 'Only workspace admins can manage keys.',
  });
});

test('flags are checked before calling Struct', async () => {
  routes({});
  for (const args of [
    ['keys', 'ingest', 'create'],
    ['keys', 'ingest', 'create', '--name', '  '],
    ['keys', 'ingest', 'create', '--name', 'x', '--expires-at', 'tomorrow'],
    ['keys', 'ingest', 'create', '--name', 'x', '--expires-at', '2027-02-30'],
    ['keys', 'ingest', 'create', '--name', 'x', '--expires-at', '2027-01-31T25:00:00Z'],
    ['keys', 'deploy', 'revoke', '../me'],
    ['keys', 'deploy', 'list', '--limit', '0'],
  ]) {
    const { code, data } = await run(args);
    assert.equal(code, 2, args.join(' '));
    assert.equal(data.error.code, 'usage_error');
  }
  assert.equal(calls.length, 0);
});

test('only a saved login approved with --admin can manage keys', async () => {
  // Like Struct: key routes accept only grants that store the admin permission.
  routes({
    'GET /api/ingest-keys/': ({ grant }) =>
      grant?.scope?.split(' ').includes('admin') ? { body: page([key()]) } : ADMIN_LOGIN_REQUIRED(),
  });
  const options = { home, server: struct.origin() };
  assert.equal((await loginApproving(['--no-browser'], options)).code, 0);
  const refused = await run(['keys', 'ingest', 'list'], { env: {} });
  assert.equal(refused.code, 4);
  assert.equal(refused.data.error.code, 'admin_login_required');
  assert.match(refused.data.error.message, /Run `struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ login --admin`/);

  assert.equal((await loginApproving(['--no-browser', '--admin'], options)).code, 0);
  const allowed = await run(['keys', 'ingest', 'list'], { env: {} });
  assert.equal(allowed.code, 0, allowed.stderr);
  assert.equal(allowed.data.keys[0].id, 'key-1');
});

test('name and description limits count characters, not UTF-16 units', async () => {
  routes({
    'POST /api/ingest-keys/': ({ body }) => ({
      body: { ...key({ name: body.name }), token: SECRET },
    }),
  });
  const emoji = '🔑'.repeat(200); // 200 characters, 400 UTF-16 units
  const ok = await run(['keys', 'ingest', 'create', '--name', emoji, '--description', emoji]);
  assert.equal(ok.code, 0, ok.stderr);
  assert.equal(ok.data.name, emoji);
  const tooLong = await run(['keys', 'ingest', 'create', '--name', '🔑'.repeat(256)]);
  assert.equal(tooLong.code, 2);
  assert.equal(tooLong.data.error.code, 'usage_error');
});

const SCOPED = {
  ...key({ prefix: 'sk-01234', tokenType: 'api_key' }),
  scopes: ['telemetry:write', 'observations:read'],
  observationGrants: [
    {
      id: 'grant-1',
      serviceName: 'checkout-api',
      environment: 'production',
      createdAt: '2026-10-01T00:00:00Z',
    },
  ],
};

const SIGNED = 'sk-v1.synthetic.kid.nonce.tag';

test('keys list uses one unified page with effective scopes and explicit read modes', async () => {
  const rows = [
    { ...SCOPED, prefix: 'sk-v1.abcd', observationReads: 'every_pair', observationGrants: [] },
    { ...SCOPED, id: 'key-2', observationReads: 'granted_pairs', observationGrants: [] },
    key({ id: 'key-3', scopes: ['telemetry:write'], observationReads: 'none' }),
    {
      ...SCOPED,
      id: 'key-4',
      prefix: 'pk-v2.abcd',
      tokenType: 'ingest_key',
      observationReads: 'granted_pairs',
    },
  ];
  const response = page(rows, {
    page: 1,
    limit: 4,
    total_items: 10,
    total_pages: 3,
    has_next: true,
    has_previous: true,
  });
  routes({ 'GET /api/api-keys/': () => ({ body: response }) });

  const args = ['keys', 'list', '--all', '--page', '1', '--limit', '4'];
  const listed = await run(args);
  assert.equal(listed.code, 0, listed.stderr);
  assert.equal(listed.lines.length, 1);
  assert.deepEqual(listed.data, {
    type: 'api',
    keys: rows.map((row) => ({ ...row, expired: false })),
    pagination: response.pagination,
  });
  assert.equal(calls.length, 1);
  assert.deepEqual(Object.fromEntries(calls[0].query), {
    include_ingest: 'true',
    active_only: 'false',
    page: '1',
    limit: '4',
  });
  const text = await run(args, { json: false });
  assert.match(text.stdout, /key-1 .* reads every service and environment/);
  assert.match(text.stdout, /key-2 .* reads no pairs .*struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ keys api grant/);
  assert.match(
    text.stdout,
    /key-3 .* scopes telemetry:write {2}reads no configuration .*struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ keys ingest/
  );
  assert.match(
    text.stdout,
    /key-4 .* reads checkout-api:production \(grant-1\).*struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ keys ingest/
  );
  assert.match(text.stderr, /--page 2/);
});

test('keys api create expands presets to scopes without sending a preset field', async () => {
  routes({
    'POST /api/api-keys/': ({ body }) => ({ body: { ...SCOPED, ...body, token: SIGNED } }),
  });
  for (const [preset, scopes] of [
    ['telemetry-only', ['telemetry:write']],
    ['deployment', ['deployments:write']],
    ['read-only', ['workspace:read', 'telemetry:read', 'monitors:read', 'dashboards:read']],
    [
      'automation',
      [
        'workspace:read',
        'telemetry:read',
        'monitors:read',
        'dashboards:read',
        'monitors:write',
        'observations:publish',
        'dashboards:write',
      ],
    ],
  ]) {
    const output = await run(['keys', 'api', 'create', '--name', 'k', '--preset', preset]);
    assert.equal(output.code, 0, output.stderr);
    assert.deepEqual(calls.at(-1).body, { name: 'k', scopes });
    assert.equal(output.lines.length, 1);
    assert.equal(output.data.type, 'api');
    assert.equal(output.data.token, SIGNED);
    assert.ok(!output.stderr.includes(SIGNED));
  }
});

test('keys api create permits every pair only by explicit choice, including custom scopes', async () => {
  routes({
    'POST /api/api-keys/': ({ body }) => ({
      body: {
        ...SCOPED,
        ...body,
        observationReads: body.observationReads ?? 'granted_pairs',
        token: SIGNED,
      },
    }),
  });
  const create = ['keys', 'api', 'create', '--name', 'k'];
  const sdk = [...create, '--preset', 'sdk'];
  const all = await run([...sdk, '--all-services'], { json: false });
  assert.equal(all.code, 0, all.stderr);
  assert.deepEqual(calls.at(-1).body, {
    name: 'k',
    scopes: SCOPED.scopes,
    observationReads: 'every_pair',
  });
  assert.equal(all.stdout, `${SIGNED}\n`);
  assert.ok(!all.stderr.includes(SIGNED));
  assert.match(all.stderr, /STRUCT_INGEST_KEY/);
  assert.match(all.stderr, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ keys api revoke key-1/);
  const selected = await run([...sdk, '--grant', 'orders:v2:staging']);
  assert.equal(selected.code, 0, selected.stderr);
  assert.equal(selected.data.observationReads, 'granted_pairs');
  assert.deepEqual(calls.at(-1).body, {
    name: 'k',
    scopes: SCOPED.scopes,
    observationGrants: [{ serviceName: 'orders:v2', environment: 'staging' }],
  });
  for (const args of [[], ['--preset', 'custom']]) {
    const custom = await run([
      ...create,
      ...args,
      '--scope',
      'observations:read',
      '--all-services',
    ]);
    assert.equal(custom.code, 0, custom.stderr);
    assert.equal(custom.data.observationReads, 'every_pair');
    assert.deepEqual(calls.at(-1).body, {
      name: 'k',
      scopes: ['observations:read'],
      observationReads: 'every_pair',
    });
  }
});

test('ambiguous presets and read modes are usage errors before any request', async () => {
  routes({});
  for (const args of [
    ['--preset', 'sdk'],
    ['--preset', 'sdk', '--grant', 'orders:prod', '--all-services'],
    ['--scope', 'observations:read', '--all-services', '--grant', 'orders:prod'],
    ['--preset', 'telemetry-only', '--all-services'],
    ['--preset', 'telemetry-only', '--grant', 'orders:prod'],
    ['--all-services'],
    ['--preset', 'custom'],
    ['--preset', 'read-only', '--scope', 'telemetry:write'],
    ['--agent-key', '--preset', 'automation'],
    ['--preset', SIGNED],
  ]) {
    const output = await run(['keys', 'api', 'create', '--name', 'k', ...args]);
    assert.equal(output.code, 2);
    assert.equal(output.data.error.code, 'usage_error');
    assert.ok(!(output.stdout + output.stderr).includes(SIGNED));
  }
  assert.equal(calls.length, 0);
});

test('a refused every-pair request never falls back to broader or legacy issuance', async () => {
  routes({
    'POST /api/api-keys/': () => ({
      status: 503,
      body: { detail: 'Key creation is paused.' },
    }),
  });
  const output = await run([
    'keys',
    'api',
    'create',
    '--name',
    'k',
    '--preset',
    'sdk',
    '--all-services',
  ]);
  assert.equal(output.code, 1);
  assert.equal(output.lines.length, 1);
  assert.ok(output.data.error);
  assert.deepEqual(
    calls.map(({ rawPath }) => rawPath),
    ['/api/api-keys/']
  );
});

test('keys api create sends the scopes and pairs, split at the last colon', async () => {
  routes({
    'POST /api/api-keys/': () => ({ body: { ...SCOPED, token: 'sk-secret-value' } }),
  });
  const { code, stdout } = await run(
    [
      'keys',
      'api',
      'create',
      '--name',
      'checkout',
      '--scope',
      'telemetry:write',
      '--scope',
      'observations:read',
      '--grant',
      'checkout-api:production',
      '--grant',
      'orders:v2:staging',
    ],
    { json: false }
  );
  assert.equal(code, 0);
  assert.equal(stdout.trim(), 'sk-secret-value');
  assert.deepEqual(calls.at(-1).body, {
    name: 'checkout',
    scopes: ['telemetry:write', 'observations:read'],
    observationGrants: [
      { serviceName: 'checkout-api', environment: 'production' },
      { serviceName: 'orders:v2', environment: 'staging' },
    ],
  });
});

test('an admin provisions an agent key that a separate CLI uses for identity and firings', async () => {
  const scopes = [
    'workspace:read',
    'telemetry:read',
    'monitors:read',
    'monitors:write',
    'observations:publish',
  ];
  const token = SIGNED;
  routes({
    'POST /api/api-keys/': ({ body, grant }) => {
      assert.ok(grant.scope.split(' ').includes('admin'));
      assert.deepEqual(body, { name: 'oncall', scopes });
      struct.state.envTokens[token] = 't-acme';
      return { body: { ...key({ name: 'oncall', tokenType: 'api_key', scopes }), token } };
    },
    'GET /api/monitors/firings': ({ grant }) => {
      assert.equal(grant.workspace, 't-acme');
      return { body: { firings: [], hasMore: false, limit: 50, offset: 0 } };
    },
  });
  const options = { home, server: struct.origin() };
  assert.equal((await loginApproving(['--no-browser', '--admin'], options)).code, 0);
  const created = await run(['keys', 'api', 'create', '--name', 'oncall', '--agent-key'], {
    json: false,
    env: {},
  });
  assert.equal(created.code, 0, created.stderr);
  assert.equal(created.stdout.trim(), token);

  const isolatedHome = await tempHome();
  try {
    const env = { STRUCT_TOKEN: created.stdout.trim() };
    const identity = await runCli(['whoami', '--json'], { ...options, home: isolatedHome, env });
    assert.equal(identity.code, 0, identity.stderr);
    assert.deepEqual(JSON.parse(identity.stdout), {
      server: struct.origin(),
      source: 'STRUCT_TOKEN',
      workspace: { id: 't-acme' },
    });
    const firings = await runCli(['monitors', 'firings', '--json'], {
      ...options,
      home: isolatedHome,
      env,
    });
    assert.equal(firings.code, 0, firings.stderr);
    assert.deepEqual(JSON.parse(firings.stdout).firings, []);
    assert.equal((await runCli(['whoami', '--json'], { ...options, home: isolatedHome })).code, 4);
  } finally {
    await removeHome(isolatedHome);
  }
});

test('keys api create uses explicit scopes ahead of the agent defaults', async () => {
  routes({ 'POST /api/api-keys/': () => ({ body: { ...SCOPED, token: 'sk-secret-value' } }) });
  const explicit = await run([
    'keys',
    'api',
    'create',
    '--name',
    'poller',
    '--scope',
    'telemetry:read',
    '--agent-key',
  ]);
  assert.equal(explicit.code, 0, explicit.stderr);
  assert.deepEqual(calls.at(-1).body, { name: 'poller', scopes: ['telemetry:read'] });

  const defaults = await run(['keys', 'api', 'create', '--name', 'deployer']);
  assert.equal(defaults.code, 0, defaults.stderr);
  assert.deepEqual(calls.at(-1).body, { name: 'deployer' });
});

test('an unknown scope is refused by Struct, not by the CLI', async () => {
  routes({
    'POST /api/api-keys/': () => ({
      status: 422,
      body: { detail: [{ msg: 'Input should be a valid scope' }] },
    }),
  });
  const { code } = await run(['keys', 'api', 'create', '--name', 'k', '--scope', 'future:scope']);
  assert.equal(code, 1);
  assert.deepEqual(calls.at(-1).body.scopes, ['future:scope']);
});

test('keys api revoke says installed observations keep running', async () => {
  routes({ 'DELETE /api/api-keys/key-1': () => ({ body: { deleted: true } }) });
  const { code, stderr } = await run(['keys', 'api', 'revoke', 'key-1'], { json: false });
  assert.equal(code, 0);
  assert.match(stderr, /Revoked API key key-1/);
  assert.match(stderr, /keep any observations they already installed/);
});

test('a temporary login gets the server refusal for a scope it cannot use', async () => {
  routes({
    'POST /api/api-keys/': () => ({
      status: 403,
      body: {
        detail: { code: 'workspace_unclaimed', message: 'Nobody has claimed this workspace yet.' },
      },
    }),
  });
  const { code, stdout } = await run([
    'keys',
    'api',
    'create',
    '--name',
    'k',
    '--scope',
    'telemetry:write',
  ]);
  assert.equal(code, 1);
  assert.match(stdout, /workspace_unclaimed/);
});

test('keys api create checks pairs before calling Struct', async () => {
  routes({});
  for (const args of [
    ['--grant', 'no-colon'],
    ['--grant', ':production'],
    ['--grant', 'checkout-api:'],
  ]) {
    const { code } = await run(['keys', 'api', 'create', '--name', 'k', ...args]);
    assert.equal(code, 2, args.join(' '));
  }
  assert.equal(calls.length, 0);
});

test('keys deploy create sends no scopes, and only keys api takes them', async () => {
  routes({ 'POST /api/api-keys/': () => ({ body: { ...SCOPED, token: 'sk-secret-value' } }) });
  await run(['keys', 'deploy', 'create', '--name', 'deploys']);
  assert.deepEqual(calls.at(-1).body, { name: 'deploys' });
  const refused = await run([
    'keys',
    'deploy',
    'create',
    '--name',
    'd',
    '--scope',
    'telemetry:write',
  ]);
  assert.equal(refused.code, 2);
});

test('keys deploy list asks for deployment keys, keys api list for all of them', async () => {
  routes({ 'GET /api/api-keys/': () => ({ body: page([SCOPED]) }) });
  await run(['keys', 'deploy', 'list']);
  assert.equal(calls.at(-1).query.get('scope'), 'deployments:write');
  assert.equal(calls.at(-1).query.has('include_ingest'), false);
  const listed = await run(['keys', 'api', 'list']);
  assert.equal(listed.data.type, 'api');
  assert.deepEqual(listed.data.keys[0].scopes, SCOPED.scopes);
  const { stdout } = await run(['keys', 'api', 'list'], { json: false });
  assert.equal(calls.at(-1).query.get('scope'), null);
  assert.equal(calls.at(-1).query.has('include_ingest'), false);
  assert.match(stdout, /scopes telemetry:write,observations:read/);
  assert.match(stdout, /reads checkout-api:production \(grant-1\)/);
  assert.doesNotMatch(stdout, /sk-secret/);
});

test('keys api grant and ungrant change one pair and map a missing key', async () => {
  routes({
    'POST /api/api-keys/key-1/observation-grants': () => ({ body: SCOPED.observationGrants[0] }),
    'DELETE /api/api-keys/key-1/observation-grants/grant-1': () => ({ body: { deleted: true } }),
    'POST /api/api-keys/missing/observation-grants': () => ({
      status: 404,
      body: { detail: 'API key not found' },
    }),
  });
  const granted = await run(['keys', 'api', 'grant', 'key-1', 'checkout-api:production']);
  assert.equal(granted.code, 0);
  assert.deepEqual(calls.at(-1).body, { serviceName: 'checkout-api', environment: 'production' });
  assert.equal(granted.data.grant.id, 'grant-1');
  const removed = await run(['keys', 'api', 'ungrant', 'key-1', 'grant-1']);
  assert.equal(removed.code, 0);
  assert.deepEqual(removed.data, {
    type: 'api',
    keyId: 'key-1',
    grantId: 'grant-1',
    removed: true,
  });
  const missing = await run(['keys', 'api', 'grant', 'missing', 'checkout-api:production']);
  assert.equal(missing.code, 1);
  assert.match(missing.stdout, /key_not_found/);
});

test('a key without the scope gets the server refusal', async () => {
  routes({
    'POST /api/api-keys/key-1/observation-grants': () => ({
      status: 409,
      body: {
        detail: { code: 'observations_read_scope_required', message: 'Create a key with it.' },
      },
    }),
  });
  const { code, stdout } = await run(['keys', 'api', 'grant', 'key-1', 'checkout-api:production']);
  assert.equal(code, 1);
  assert.match(stdout, /observations_read_scope_required/);
});

// An ingest key reads configured observations: every pair, or only those it was created with.
const GRANT = SCOPED.observationGrants[0];

test('keys ingest create sends pairs split at the last colon, and none by default', async () => {
  routes({
    'POST /api/ingest-keys/': ({ body }) => ({
      body: {
        ...key({ name: body.name }),
        observationReads: body.observationGrants ? 'granted_pairs' : 'every_pair',
        observationGrants: body.observationGrants ? [GRANT] : [],
        token: SECRET,
      },
    }),
  });
  const restricted = await run(
    [
      'keys',
      'ingest',
      'create',
      '--name',
      'checkout',
      '--grant',
      'checkout-api:production',
      '--grant',
      'orders:v2:staging',
    ],
    { json: false }
  );
  assert.equal(restricted.code, 0);
  assert.equal(restricted.stdout, `${SECRET}\n`);
  assert.deepEqual(calls.at(-1).body, {
    name: 'checkout',
    observationGrants: [
      { serviceName: 'checkout-api', environment: 'production' },
      { serviceName: 'orders:v2', environment: 'staging' },
    ],
  });
  const universal = await run(['keys', 'ingest', 'create', '--name', 'sdk']);
  assert.equal(universal.code, 0);
  assert.deepEqual(calls.at(-1).body, { name: 'sdk' });
  assert.equal(universal.data.observationReads, 'every_pair');
  const refused = await run(['keys', 'ingest', 'create', '--name', 'k', '--grant', 'no-colon']);
  assert.equal(refused.code, 2);
  assert.equal(calls.length, 2);
});

test('keys ingest list says what each key reads', async () => {
  routes({
    'GET /api/ingest-keys/': () => ({
      body: page([
        key({ observationReads: 'every_pair', observationGrants: [] }),
        key({ id: 'key-2', observationReads: 'granted_pairs', observationGrants: [GRANT] }),
        key({ id: 'key-3', observationReads: 'granted_pairs', observationGrants: [] }),
        key({ id: 'key-4', prefix: 'pk-abcde', observationReads: 'none', observationGrants: [] }),
      ]),
    }),
  });
  const { code, stdout } = await run(['keys', 'ingest', 'list'], { json: false });
  assert.equal(code, 0);
  assert.match(stdout, /key-1 .* reads every service and environment/);
  assert.match(stdout, /key-2 .* reads checkout-api:production \(grant-1\)/);
  assert.match(stdout, /key-3 .* reads no pairs/);
  assert.match(stdout, /key-4 .* reads no configuration \(made before signing\)/);
});

test('keys ingest grant and ungrant change one pair, and a key made without pairs takes none', async () => {
  routes({
    'POST /api/ingest-keys/key-1/observation-grants': () => ({ body: GRANT }),
    'DELETE /api/ingest-keys/key-1/observation-grants/grant-1': () => ({ body: { deleted: true } }),
    'POST /api/ingest-keys/key-2/observation-grants': () => ({
      status: 409,
      body: {
        detail: {
          code: 'ingest_key_takes_no_pairs',
          message: 'To limit a key to some pairs, create an ingest key with them.',
        },
      },
    }),
    'POST /api/ingest-keys/missing/observation-grants': () => ({
      status: 404,
      body: { detail: 'Ingest key not found' },
    }),
  });
  const granted = await run(['keys', 'ingest', 'grant', 'key-1', 'checkout-api:production']);
  assert.equal(granted.code, 0);
  assert.deepEqual(calls.at(-1).body, { serviceName: 'checkout-api', environment: 'production' });
  assert.deepEqual(granted.data, { type: 'ingest', keyId: 'key-1', grant: GRANT });
  const removed = await run(['keys', 'ingest', 'ungrant', 'key-1', 'grant-1'], { json: false });
  assert.equal(removed.code, 0);
  assert.match(removed.stderr, /with no pair left it reads nothing/);
  const universal = await run(['keys', 'ingest', 'grant', 'key-2', 'checkout-api:production']);
  assert.equal(universal.code, 1);
  assert.match(universal.stdout, /ingest_key_takes_no_pairs/);
  const missing = await run(['keys', 'ingest', 'grant', 'missing', 'checkout-api:production']);
  assert.equal(missing.code, 1);
  assert.match(missing.stdout, /key_not_found/);
  assert.match(missing.stdout, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ keys ingest list/);
});

test('keys api create --help groups scopes by category and notes disjoint runtime and automation rules', async () => {
  const { code, stdout } = await run(['keys', 'api', 'create', '--help'], { json: false });
  assert.equal(code, 0);
  const flat = stdout.replace(/\s+/g, ' ');
  assert.match(flat, /sdk: telemetry:write, observations:read/);
  assert.match(flat, /choose --grant or --all-services/);
  assert.match(flat, /Runtime SDK: telemetry:write, observations:read/);
  assert.match(flat, /Workspace automation: workspace:read/);
  assert.match(flat, /cannot be combined on the same key/);
});

test('keys ingest revoke says installed observations keep running', async () => {
  routes({ 'DELETE /api/ingest-keys/key-1': () => ({ body: { deleted: true } }) });
  const { code, stderr } = await run(['keys', 'ingest', 'revoke', 'key-1'], { json: false });
  assert.equal(code, 0);
  assert.match(stderr, /Revoked ingest key key-1/);
  assert.match(stderr, /keep any observations they already installed/);
});
