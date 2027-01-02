/** `struct connections catalog|list|show|test` against a local Struct API fixture (built CLI, no terminal). */
import assert from 'node:assert/strict';
import { readdir, readFile, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { afterEach, beforeEach, test } from 'node:test';
import { loginApproving, removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

let struct;
let home;

const NOW = '2026-10-15T12:00:00Z';
const DATADOG_FIELDS = [
  {
    key: 'site',
    label: 'Datadog site',
    type: 'select',
    required: true,
    secret: false,
    default: 'us1',
    options: [{ value: 'us1', label: 'US1' }],
    envVar: 'DATADOG_SITE',
    flag: '--site',
    showIf: {},
    generated: false,
  },
  {
    key: 'api_key',
    label: 'API key',
    type: 'secret',
    required: true,
    secret: true,
    options: [],
    envVar: 'DATADOG_API_KEY',
    flag: '--api-key',
    hint: 'Organization Settings → API Keys.',
    showIf: {},
    generated: false,
  },
  {
    key: 'application_key',
    label: 'Application key',
    type: 'secret',
    required: true,
    secret: true,
    options: [],
    envVar: 'DATADOG_APP_KEY',
    flag: '--application-key',
    showIf: {},
    generated: false,
  },
];

function entry(provider, connection, extra = {}) {
  return {
    provider,
    permissionProvider: provider,
    catalogVersion: 'v1',
    requirements: [],
    displayName: provider === 'datadog' ? 'Datadog' : 'GitHub',
    summary: provider === 'datadog' ? 'The application key needs logs_read_data.' : '',
    grants: [],
    connectionIds: [],
    connection: { provider, docsUrl: null, entitlement: null, ...connection },
    ...extra,
  };
}

const CATALOG = {
  catalogVersion: 'v1',
  changelog: [{ version: 'v1', summary: 'First catalog.' }],
  providers: [
    entry(
      'datadog',
      {
        kind: 'observability',
        authMethod: 'api_key',
        browserRequired: false,
        description: 'Datadog logs',
        fields: DATADOG_FIELDS,
        testSupported: true,
        savedTestSupported: true,
        cliCommand: 'DATADOG_API_KEY=… DATADOG_APP_KEY=… struct connect datadog --site us1',
      },
      { connectionIds: ['obs-1'] }
    ),
    entry('github', {
      kind: 'oauth_app',
      authMethod: 'oauth',
      browserRequired: true,
      description: 'GitHub',
      fields: [],
      testSupported: false,
      savedTestSupported: false,
      cliCommand: 'struct connect github',
    }),
  ],
};

const CONNECTIONS = [
  {
    id: 'obs-1',
    kind: 'observability',
    provider: 'datadog',
    name: 'Prod Datadog',
    config: { site: 'us1' },
    enabled: true,
    health: { status: 'missing_permissions', checkedAt: NOW, detail: 'Missing access: Monitors' },
  },
  {
    id: '0123456789abcdef0123456789abcdef',
    kind: 'oauth_app',
    provider: 'github',
    name: 'acme',
    config: {},
    enabled: true,
    health: { status: 'unknown' },
  },
];

function testResult(extra) {
  return {
    provider: 'datadog',
    kind: 'observability',
    ok: true,
    health: 'ok',
    message: 'Datadog accepted the credentials.',
    checkedAt: NOW,
    checks: [],
    ...extra,
  };
}

beforeEach(async () => {
  struct = await startStruct();
  home = await tempHome();
  struct.state.envTokens = { 'cli-token': 't-acme' };
  struct.state.api = ({ method, path, query, body, grant }) => {
    if (!grant) return { status: 401, body: { detail: 'Unauthorized' } };
    if (method === 'GET' && path === '/api/connections/catalog') {
      const provider = query.get('provider');
      if (!provider) return { status: 200, body: CATALOG };
      const found = CATALOG.providers.find((p) => p.provider === provider);
      return found
        ? { status: 200, body: { ...CATALOG, providers: [found] } }
        : {
            status: 404,
            body: { detail: { code: 'unknown_provider', message: `No entry for ${provider}` } },
          };
    }
    if (method === 'GET' && path === '/api/connections') {
      const kind = query.get('kind');
      const provider = query.get('provider');
      const connections = CONNECTIONS.filter(
        (c) => (!kind || c.kind === kind) && (!provider || c.provider === provider)
      );
      return { status: 200, body: { connections } };
    }
    if (method === 'GET' && path === '/api/connections/prom-1') {
      return {
        status: 200,
        body: {
          id: 'prom-1',
          kind: 'observability',
          provider: 'prometheus',
          name: 'Prometheus',
          config: {},
          enabled: true,
          health: {
            status: 'missing_permissions',
            detail: 'Missing access: Metrics read',
            missingPermissions: ['Metrics read'],
          },
          grantInstructions: null,
        },
      };
    }
    if (method === 'GET' && path === '/api/connections/db-1') {
      return {
        status: 200,
        body: {
          id: 'db-1',
          kind: 'data',
          provider: 'postgres',
          name: 'Primary DB',
          config: {},
          enabled: true,
          health: { status: 'unknown' },
          savedConnection: {
            type: 'postgres',
            postgres: {
              host: 'db.example',
              port: 5432,
              database: 'app',
              username: 'reader',
              hasPassword: true,
            },
          },
        },
      };
    }
    if (method === 'GET' && path === '/api/connections/db-2') {
      return {
        status: 200,
        body: {
          id: 'db-2',
          kind: 'data',
          provider: 'postgres',
          name: 'Malformed DB',
          config: {},
          enabled: true,
          health: { status: 'unknown' },
          savedConnection: {
            type: 'postgres',
            postgres: null,
            problem:
              'The saved connection string could not be parsed, so its settings are not shown.',
          },
        },
      };
    }
    if (method === 'GET' && path === '/api/connections/obs-1') {
      return {
        status: 200,
        body: { ...CONNECTIONS[0], grantInstructions: 'Add monitors_read to the application key' },
      };
    }
    if (method === 'POST' && path === '/api/connections/test') {
      assert.ok(body.fields, 'dry run sends fields');
      return { status: 200, body: testResult() };
    }
    if (method === 'POST' && path === '/api/connections/obs-1/test') {
      return {
        status: 200,
        body: testResult({
          connectionId: 'obs-1',
          ok: false,
          health: 'missing_permissions',
          message: 'Missing access: Monitors',
          grantInstructions: 'Add monitors_read',
        }),
      };
    }
    if (method === 'POST' && path.endsWith('/test')) {
      return {
        status: 400,
        body: { detail: { code: 'test_not_supported', message: 'Not supported yet.' } },
      };
    }
    return undefined;
  };
});

afterEach(async () => {
  await struct.close();
  await removeHome(home);
});

const env = (extra = {}) => ({ STRUCT_TOKEN: 'cli-token', ...extra });

async function json(args, extra) {
  const output = await runCli([...args, '--json'], {
    home,
    server: struct.origin(),
    env: env(extra),
  });
  assert.equal(output.lines.length, 1, `one JSON document (stdout: ${output.stdout})`);
  return { ...output, data: JSON.parse(output.stdout) };
}

const apiRequests = () =>
  struct.state.requests.filter((r) => r.path.startsWith('/api/connections'));

test('catalog lists providers and shows one provider with its fields and env vars', async () => {
  const all = await json(['connections', 'catalog']);
  assert.equal(all.code, 0, all.stderr);
  assert.deepEqual(
    all.data.providers.map((p) => p.provider),
    ['datadog', 'github']
  );

  const one = await json(['connections', 'catalog', 'datadog']);
  // The API's shape with one provider, changelog included.
  assert.deepEqual(Object.keys(one.data).sort(), ['catalogVersion', 'changelog', 'providers']);
  assert.equal(one.data.providers.length, 1);
  assert.equal(one.data.providers[0].connection.fields[1].envVar, 'DATADOG_API_KEY');
  assert.deepEqual(one.data.changelog, CATALOG.changelog);
  assert.equal(apiRequests().at(-1).query.provider, 'datadog');
  const flag = await json(['connections', 'catalog', '--provider', 'datadog']);
  assert.equal(flag.code, 0);
  assert.deepEqual(flag.data, one.data);
  const conflicting = await json(['connections', 'catalog', 'datadog', '--provider', 'github']);
  assert.equal(conflicting.code, 2);

  const human = await runCli(['connections', 'catalog', 'datadog'], {
    home,
    server: struct.origin(),
    env: env(),
  });
  assert.equal(human.code, 0);
  assert.match(
    human.stdout,
    /Planned connect command: DATADOG_API_KEY=… DATADOG_APP_KEY=… struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ connect datadog/
  );
  assert.match(human.stdout, /--api-key \/ DATADOG_API_KEY {2}API key \(required; secret\)/);
  // The field's hint follows it in text output, as in JSON.
  assert.match(
    human.stdout,
    /API key \(required; secret\)\n {4}Organization Settings → API Keys\./
  );

  const unknown = await json(['connections', 'catalog', 'nope']);
  assert.equal(unknown.code, 1);
  // Struct's own words, even when a server's message repeats the provider (a pasted secret can land there).
  assert.deepEqual(unknown.data.error, {
    code: 'unknown_provider',
    message:
      `No connection catalog entry for this provider. Run \`struct --mode cloud --server ${struct.origin()} connections catalog\` to see providers.`,
  });
});

test('list shows health and filters by kind or provider', async () => {
  const all = await json(['connections', 'list']);
  assert.equal(all.code, 0);
  assert.equal(all.data.connections[0].health.status, 'missing_permissions');

  await json(['connections', 'list', '--type', 'observability']);
  assert.deepEqual(apiRequests().at(-1).query, { kind: 'observability' });
  const byProvider = await json(['connections', 'list', '--type', 'github']);
  assert.deepEqual(apiRequests().at(-1).query, { provider: 'github' });
  assert.equal(byProvider.data.connections.length, 1);

  const human = await runCli(['connections', 'list'], {
    home,
    server: struct.origin(),
    env: env(),
  });
  assert.match(human.stdout, /^ID +KIND +PROVIDER +NAME +HEALTH$/m);
  assert.match(human.stdout, /obs-1 +observability +datadog +Prod Datadog +missing_permissions/);
});

test('show prints settings and health; --grant-command prints only the grant text', async () => {
  const shown = await json(['connections', 'show', 'obs-1']);
  assert.equal(shown.data.grantInstructions, 'Add monitors_read to the application key');

  const plain = await runCli(['connections', 'show', 'obs-1', '--grant-command'], {
    home,
    server: struct.origin(),
    env: env(),
  });
  assert.equal(plain.code, 0);
  assert.equal(plain.stdout, 'Add monitors_read to the application key\n');

  const database = await runCli(['connections', 'show', 'db-1'], {
    home,
    server: struct.origin(),
    env: env(),
  });
  assert.equal(database.code, 0);
  assert.match(database.stdout, /^host: db\.example$/m);
  assert.match(database.stdout, /^database: app$/m);
  assert.match(database.stdout, /^username: reader$/m);

  // Saved settings the server could not read: its note, and no settings.
  const malformed = await runCli(['connections', 'show', 'db-2'], {
    home,
    server: struct.origin(),
    env: env(),
  });
  assert.equal(malformed.code, 0);
  assert.match(malformed.stdout, /^The saved connection string could not be parsed/m);
  assert.doesNotMatch(malformed.stdout, /^host:/m);

  // Missing access with no grant template (Prometheus): say what is missing and where to look.
  const noTemplate = await runCli(['connections', 'show', 'prom-1', '--grant-command'], {
    home,
    server: struct.origin(),
    env: env(),
  });
  assert.equal(noTemplate.code, 0);
  assert.equal(noTemplate.stdout, '', 'stdout stays empty for piping');
  assert.match(
    noTemplate.stderr,
    /Missing access: Metrics read\. prometheus has no generated grant command/
  );
  assert.match(noTemplate.stderr, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ connections catalog prometheus/);
  assert.doesNotMatch(noTemplate.stderr, /No missing access recorded/);
  const noTemplateJson = await json(['connections', 'show', 'prom-1', '--grant-command']);
  assert.deepEqual(noTemplateJson.data.missingAccess, ['Metrics read']);
  const noTemplateShow = await runCli(['connections', 'show', 'prom-1'], {
    home,
    server: struct.origin(),
    env: env(),
  });
  assert.match(noTemplateShow.stdout, /prometheus has no generated grant command/);

  const missing = await json(['connections', 'show', 'nope-404']);
  assert.equal(missing.code, 1);
  assert.equal(missing.data.error.code, 'not_found');

  const unsafe = await json(['connections', 'show', '../api-keys']);
  assert.equal(unsafe.code, 2);
  assert.equal(unsafe.data.error.code, 'usage_error');
  assert.equal(
    apiRequests().filter((r) => r.path.includes('api-keys')).length,
    0,
    'an unsafe id never becomes a request path'
  );
});

test('test a saved connection, or every testable one', async () => {
  const one = await json(['connections', 'test', 'obs-1']);
  assert.equal(one.code, 0);
  assert.equal(one.data.health, 'missing_permissions');
  assert.equal(one.data.grantInstructions, 'Add monitors_read');

  const all = await json(['connections', 'test']);
  assert.equal(all.code, 0);
  assert.equal(all.data.ok, false);
  assert.deepEqual(
    all.data.results.map((r) => r.connectionId),
    ['obs-1']
  );
  assert.deepEqual(all.data.skipped, ['0123456789abcdef0123456789abcdef']);

  const unsupported = await json(['connections', 'test', '0123456789abcdef0123456789abcdef']);
  assert.equal(unsupported.code, 1);
  assert.equal(unsupported.data.error.code, 'test_not_supported');
});

test('an all-connections test keeps the workspace it started with when another terminal switches', async () => {
  for (const workspace of ['t-demo', 't-acme']) {
    struct.state.approve = workspace;
    const name = struct.state.workspaces[workspace].name;
    const login = await loginApproving(['--no-browser', '--org', name], {
      home,
      server: struct.origin(),
    });
    assert.equal(login.code, 0, login.stderr + login.stdout);
  }
  const previous = struct.state.api;
  const workspaces = [];
  let switched = false;
  struct.state.api = async (request) => {
    if (request.grant)
      workspaces.push(`${request.method} ${request.path} ${request.grant.workspace}`);
    if (
      request.method === 'GET' &&
      request.path === '/api/connections' &&
      request.grant?.workspace === 't-acme'
    ) {
      return {
        status: 200,
        body: { connections: [CONNECTIONS[0], { ...CONNECTIONS[0], id: 'obs-2' }] },
      };
    }
    if (request.method === 'POST' && request.path === '/api/connections/obs-1/test' && !switched) {
      switched = true;
      // `struct orgs switch DemoCo` in another terminal while the first test runs.
      const other = await runCli(['orgs', 'switch', 'DemoCo', '--json'], {
        home,
        server: struct.origin(),
      });
      assert.equal(other.code, 0, other.stderr);
    }
    if (request.method === 'POST' && request.path === '/api/connections/obs-2/test') {
      return request.grant?.workspace === 't-acme'
        ? { status: 200, body: testResult({ connectionId: 'obs-2' }) }
        : {
            status: 404,
            body: { detail: { code: 'connection_not_found', message: 'No connection' } },
          };
    }
    return previous(request);
  };
  const output = await runCli(['connections', 'test', '--json'], { home, server: struct.origin() });
  assert.equal(output.code, 0, output.stdout + output.stderr);
  assert.ok(switched, 'the workspace was switched mid-run');
  assert.deepEqual(
    JSON.parse(output.stdout).results.map((r) => r.connectionId),
    ['obs-1', 'obs-2']
  );
  const run = workspaces.filter((line) => line.includes('/api/connections'));
  assert.ok(run.length >= 4);
  for (const line of run) assert.match(line, / t-acme$/, line);
});

test('API failures use the shared error codes; a validation error never repeats its messages', async () => {
  const previous = struct.state.api;
  struct.state.api = (request) => {
    if (request.path === '/api/connections')
      return { status: 503, body: { detail: 'Unavailable' } };
    if (request.path === '/api/connections/test') {
      return {
        status: 422,
        body: {
          detail: [{ loc: ['body', 'fields'], msg: 'Value error, sk-live-echoed is invalid' }],
        },
      };
    }
    return previous(request);
  };
  const server = await json(['connections', 'list']);
  assert.equal(server.code, 1);
  assert.equal(server.data.error.code, 'server_error');
  const invalid = await json(['connections', 'test', '--provider', 'datadog'], {
    DATADOG_API_KEY: 'sk-live-echoed',
    DATADOG_APP_KEY: 'a',
  });
  assert.equal(invalid.data.error.code, 'invalid_request');
  assert.equal(invalid.data.error.message, 'The server rejected the request as invalid.');
  assert.doesNotMatch(invalid.stdout + invalid.stderr, /sk-live/);

  const offline = await runCli(['connections', 'list', '--json'], {
    home,
    server: 'http://127.0.0.1:9',
    env: env(),
  });
  assert.equal(offline.code, 1);
  assert.equal(JSON.parse(offline.stdout).error.code, 'network_error');
});

test('missing access without report labels shows the health detail, not "No missing access"', async () => {
  const previous = struct.state.api;
  struct.state.api = (request) =>
    request.method === 'GET' && request.path === '/api/connections/db-9'
      ? {
          status: 200,
          body: {
            id: 'db-9',
            kind: 'data',
            provider: 'postgres',
            name: 'Denied DB',
            config: {},
            enabled: true,
            health: {
              status: 'missing_permissions',
              detail: 'The database refused the login (SQLSTATE 42501).',
            },
            grantInstructions: null,
          },
        }
      : previous(request);
  const output = await runCli(['connections', 'show', 'db-9', '--grant-command'], {
    home,
    server: struct.origin(),
    env: env(),
  });
  assert.equal(output.code, 0);
  assert.equal(output.stdout, '');
  assert.doesNotMatch(output.stderr, /No missing access recorded/);
  assert.match(
    output.stderr,
    /Access is missing\. The database refused the login \(SQLSTATE 42501\)\. See: struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ connections catalog postgres\./
  );
});

test('dry run reads fields from catalog env vars and --field flags, warning about secret flags', async () => {
  const fromEnv = await json(['connections', 'test', '--provider', 'datadog'], {
    DATADOG_API_KEY: 'env-api',
    DATADOG_APP_KEY: 'env-app',
  });
  assert.equal(fromEnv.code, 0, fromEnv.stderr);
  assert.deepEqual(JSON.parse(apiRequests().at(-1).body), {
    provider: 'datadog',
    fields: { api_key: 'env-api', application_key: 'env-app' },
  });
  assert.doesNotMatch(fromEnv.stderr, /shell history/);

  const fromFlags = await json(
    [
      'connections',
      'test',
      '--provider',
      'datadog',
      '--field',
      'site=us1',
      '--field',
      'api-key=flag-api',
    ],
    { DATADOG_APP_KEY: 'env-app' }
  );
  assert.equal(fromFlags.code, 0);
  assert.deepEqual(JSON.parse(apiRequests().at(-1).body).fields, {
    site: 'us1',
    api_key: 'flag-api',
    application_key: 'env-app',
  });
  assert.match(
    fromFlags.stderr,
    /--field api_key may be saved in your shell history\. Prefer DATADOG_API_KEY/
  );
  assert.doesNotMatch(fromFlags.stdout, /flag-api/, 'secrets are never echoed');

  const unknown = await json(['connections', 'test', '--provider', 'datadog', '--field', 'nope=1']);
  assert.equal(unknown.code, 2);
  const browser = await json(['connections', 'test', '--provider', 'github']);
  assert.equal(browser.data.error.code, 'test_not_supported');
  // GitHub cannot be tested after connecting either, so the error does not suggest it.
  assert.doesNotMatch(browser.data.error.message, /connections test <id>/);
  const both = await json(['connections', 'test', 'obs-1', '--provider', 'datadog']);
  assert.equal(both.code, 2);
});

test('a member refused by "restrict connections to admins" sees the stable code', async () => {
  const previous = struct.state.api;
  struct.state.api = (request) =>
    request.method === 'POST' && request.path === '/api/connections/test'
      ? {
          status: 403,
          body: {
            detail: {
              code: 'connections_restricted_to_admins',
              message: 'Forbidden: connections and setup changes are restricted to org admins',
            },
          },
        }
      : previous(request);
  const refused = await json(['connections', 'test', '--provider', 'datadog'], {
    DATADOG_API_KEY: 'k',
    DATADOG_APP_KEY: 'a',
  });
  assert.equal(refused.code, 1);
  assert.equal(refused.data.error.code, 'connections_restricted_to_admins');
});

test('a malformed --field never echoes its value, in JSON or text', async () => {
  // The last is well formed but names no catalog field: a secret pasted as the key is not echoed either.
  for (const field of [
    'api_key:sk-live-secret',
    'api_key:sk-live=secret',
    '=sk-live-secret',
    'sk-live-secret=1',
  ]) {
    const asJson = await json(['connections', 'test', '--provider', 'datadog', '--field', field]);
    assert.equal(asJson.code, 2);
    assert.equal(asJson.data.error.code, 'usage_error');
    const text = await runCli(['connections', 'test', '--provider', 'datadog', '--field', field], {
      home,
      server: struct.origin(),
      env: env(),
    });
    assert.equal(text.code, 2);
    for (const output of [asJson.stdout, asJson.stderr, text.stdout, text.stderr]) {
      assert.doesNotMatch(output, /sk[-_]live/, `no part of ${field} is echoed`);
    }
  }
});

// Like Struct: a valid read-only login on a change gets 403 write_login_required.
const WRITE_LOGIN_REQUIRED = {
  status: 403,
  body: { detail: { code: 'write_login_required', message: 'Server text, not shown.' } },
};

test('a read-only login on a change exits 4 saying it can only read, and the login is kept', async () => {
  const api = struct.state.api;
  struct.state.api = (request) =>
    request.method === 'POST' && request.grant?.scope === 'read'
      ? WRITE_LOGIN_REQUIRED
      : api(request);
  const options = { home, server: struct.origin() };
  assert.equal((await loginApproving(['--no-browser'], options)).code, 0);
  await markSavedLoginReadOnly();

  const refused = await runCli(['connections', 'test', 'obs-1', '--json'], options);
  assert.equal(refused.code, 4);
  assert.deepEqual(JSON.parse(refused.stdout).error, {
    code: 'write_login_required',
    message: `This login can only read. Run \`struct --mode cloud --server ${struct.origin()} login --org t-acme\` to allow changes.`,
  });
  const text = await runCli(['connections', 'test', 'obs-1'], options);
  assert.equal(text.code, 4);
  assert.match(
    text.stderr,
    /This login can only read\. Run `struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ login --org t-acme` to allow changes\./
  );
  assert.doesNotMatch(text.stderr, /rejected|Server text/);
  // The saved login is kept and still reads.
  const read = await runCli(['connections', 'list', '--json'], options);
  assert.equal(read.code, 0, read.stderr);
  assert.equal(JSON.parse(read.stdout).connections.length, CONNECTIONS.length);
});

/**
 * A saved login's file (the only one, or the one for `workspace`), with its grant recorded as
 * read-only (like a `read` consent), or with no saved scope at all (`withScope: false`). That
 * workspace's grants at Struct become read-only too.
 */
async function markSavedLoginReadOnly({ withScope = true, workspace } = {}) {
  const dir = path.join(home, '.struct', 'profiles');
  for (const name of (await readdir(dir)).filter((file) => file.endsWith('.json'))) {
    const profile = JSON.parse(await readFile(path.join(dir, name), 'utf8'));
    if (workspace && profile.workspace.id !== workspace) continue;
    await writeFile(
      path.join(dir, name),
      JSON.stringify({ ...profile, scope: withScope ? 'read' : undefined }),
      { mode: 0o600 }
    );
    for (const grant of struct.state.grants.values()) {
      if (grant.workspace === profile.workspace.id) grant.scope = 'read';
    }
  }
}

test('replacing a read-only login is bound to its workspace: approving another saves nothing', async () => {
  const options = { home, server: struct.origin() };
  assert.equal((await loginApproving(['--no-browser'], options)).code, 0);
  await markSavedLoginReadOnly();
  const [oldGrant] = [...struct.state.grants.values()];

  struct.state.approve = 't-demo'; // the person picks DemoCo on the approval page
  const other = await loginApproving(['--no-browser'], options);
  assert.equal(other.code, 1);
  const error = JSON.parse(other.lines.at(-1)).error;
  assert.equal(error.code, 'workspace_mismatch');
  assert.match(error.message, /You approved DemoCo \(t-demo\), but this login was replacing/);
  assert.match(error.message, /read-only login for Acme \(t-acme\)\. Nothing was saved/);
  assert.match(
    error.message,
    /Run `struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ login --org t-acme` again and choose Acme \(t-acme\) on the approval page, or run `struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ login --org <workspace>` to add another workspace\.$/
  );
  // The waiting line names the bound workspace, so an agent can pass it on.
  assert.equal(JSON.parse(other.lines[0]).workspace, 'Acme');
  // The DemoCo grant is revoked; the read-only Acme login stays saved and selected.
  const grants = [...struct.state.grants.values()];
  assert.equal(grants.length, 2);
  assert.equal(grants[1].workspace, 't-demo');
  assert.equal(grants[1].revoked, true);
  assert.equal(oldGrant.revoked, false);
  const whoami = JSON.parse((await runCli(['whoami', '--json'], options)).stdout);
  assert.equal(whoami.workspace.id, 't-acme');

  // An explicit login for another workspace is unchanged: a separate profile, no prompt.
  const added = await loginApproving(['--no-browser', '--org', 't-demo'], options);
  assert.equal(added.code, 0, added.stderr);
  assert.equal(JSON.parse(added.lines.at(-1)).workspace.id, 't-demo');
  assert.equal(oldGrant.revoked, false);
});

test('a browser login with no saved scope gets logout-then-login advice and is never replaced unasked', async () => {
  const api = struct.state.api;
  struct.state.api = (request) =>
    request.method === 'POST' && request.grant?.scope === 'read'
      ? WRITE_LOGIN_REQUIRED
      : api(request);
  const options = { home, server: struct.origin() };
  // Two saved workspaces: DemoCo (writable), then Acme (selected, no saved scope).
  struct.state.approve = 't-demo';
  assert.equal((await loginApproving(['--no-browser', '--org', 't-demo'], options)).code, 0);
  struct.state.approve = 't-acme';
  assert.equal((await loginApproving(['--no-browser', '--org', 't-acme'], options)).code, 0);
  await markSavedLoginReadOnly({ withScope: false, workspace: 't-acme' });

  const refused = await runCli(['connections', 'test', 'obs-1', '--json'], options);
  assert.equal(refused.code, 4);
  assert.deepEqual(JSON.parse(refused.stdout).error, {
    code: 'write_login_required',
    message:
      `This login can only read. Run \`struct --mode cloud --server ${struct.origin()} logout --org t-acme\` and then ` +
      `\`struct --mode cloud --server ${struct.origin()} login --org t-acme\` to allow changes.`,
  });
  // Unknown scope may still allow changes, so plain `struct login` asks (exit 2 without a terminal).
  assert.equal((await runCli(['login', '--no-browser', '--json'], options)).code, 2);
  // The advice works without a terminal, and never touches the other saved workspace.
  assert.equal((await runCli(['logout', '--org', 't-acme', '--json'], options)).code, 0);
  const again = await loginApproving(['--no-browser', '--org', 't-acme'], options);
  assert.equal(again.code, 0, again.stderr);
  assert.equal(JSON.parse(again.lines.at(-1)).workspace.id, 't-acme');
  assert.equal((await runCli(['connections', 'test', 'obs-1', '--json'], options)).code, 0);
  const demo = [...struct.state.grants.values()].find((grant) => grant.workspace === 't-demo');
  assert.equal(demo.revoked, false, 'the DemoCo login was not replaced');
});

test('a read-only login bound by a shared name is replaced only by its own workspace', async () => {
  struct.state.workspaces['t-demo'].name = 'Acme'; // two workspaces named Acme
  const options = { home, server: struct.origin() };
  assert.equal((await loginApproving(['--no-browser'], options)).code, 0); // t-acme
  await markSavedLoginReadOnly();

  struct.state.approve = 't-demo'; // the other "Acme" is approved
  const other = await loginApproving(['--no-browser', '--org', 'Acme'], options);
  assert.equal(other.code, 1);
  const error = JSON.parse(other.lines.at(-1)).error;
  assert.equal(error.code, 'workspace_mismatch');
  assert.match(error.message, /You approved Acme \(t-demo\), but this login was replacing/);
  const whoami = JSON.parse((await runCli(['whoami', '--json'], options)).stdout);
  assert.equal(whoami.workspace.id, 't-acme');
  const grants = [...struct.state.grants.values()];
  assert.equal(grants.find((grant) => grant.workspace === 't-demo').revoked, true);
  assert.equal(grants.find((grant) => grant.workspace === 't-acme').revoked, false);
});

test('struct login replaces a read-only browser login without asking, saving it before revoking the old grant', async () => {
  const api = struct.state.api;
  struct.state.api = (request) =>
    request.method === 'POST' && request.grant?.scope === 'read'
      ? WRITE_LOGIN_REQUIRED
      : api(request);
  const options = { home, server: struct.origin() };
  assert.equal((await loginApproving(['--no-browser'], options)).code, 0);
  await markSavedLoginReadOnly();
  const [oldGrant] = [...struct.state.grants.values()];

  const refused = await runCli(['connections', 'test', 'obs-1', '--json'], options);
  assert.equal(refused.code, 4);
  assert.match(
    JSON.parse(refused.stdout).error.message,
    /Run `struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ login --org t-acme` to allow changes/
  );

  // No terminal: the advice works as given (no "log in again?" prompt, no prompt_required).
  // The old grant's revocation fails here, so only a login saved before revoking survives it.
  struct.state.revokeStatus = 503;
  const again = await loginApproving(['--no-browser'], options);
  assert.equal(again.code, 0, again.stderr);
  assert.match(again.stderr, /can only read\.\nLogging in again to allow changes\./);
  assert.equal(JSON.parse(again.lines.at(-1)).reauthenticated, true);
  const grants = [...struct.state.grants.values()];
  assert.equal(grants.length, 2, 'a fresh consent created a new grant');
  assert.equal(grants[1].scope, 'read write');

  // The old grant's revocation was tried after the new login was received, and failed.
  const paths = struct.state.requests.map((r) => r.path);
  assert.ok(paths.lastIndexOf('/api/oauth/revoke') > paths.lastIndexOf('/api/oauth/token'));
  assert.equal(oldGrant.revoked, false);

  const allowed = await runCli(['connections', 'test', 'obs-1', '--json'], options);
  assert.equal(allowed.code, 0, allowed.stdout);
});

test('the read-only advice names its workspace, so it works after another workspace is selected', async () => {
  const api = struct.state.api;
  struct.state.api = (request) =>
    request.method === 'POST' && request.grant?.scope === 'read'
      ? WRITE_LOGIN_REQUIRED
      : api(request);
  const options = { home, server: struct.origin() };
  struct.state.approve = 't-demo';
  assert.equal((await loginApproving(['--no-browser', '--org', 't-demo'], options)).code, 0);
  struct.state.approve = 't-acme';
  assert.equal((await loginApproving(['--no-browser', '--org', 't-acme'], options)).code, 0);
  await markSavedLoginReadOnly({ workspace: 't-acme' });

  const refused = await runCli(['connections', 'test', 'obs-1', '--json'], options);
  assert.equal(
    JSON.parse(refused.stdout).error.message,
    `This login can only read. Run \`struct --mode cloud --server ${struct.origin()} login --org t-acme\` to allow changes.`
  );
  // Another terminal selects DemoCo (it allows changes); the advice still targets Acme.
  assert.equal((await runCli(['orgs', 'switch', 't-demo', '--json'], options)).code, 0);
  const again = await loginApproving(['--no-browser', '--org', 't-acme'], options);
  assert.equal(again.code, 0, again.stderr); // no "log in again?" prompt
  assert.equal(JSON.parse(again.lines.at(-1)).workspace.id, 't-acme');
  const grants = [...struct.state.grants.values()];
  assert.equal(grants.find((grant) => grant.workspace === 't-demo').revoked, false);
  const acme = grants.filter((grant) => grant.workspace === 't-acme');
  assert.deepEqual(
    acme.map((grant) => [grant.scope, grant.revoked]),
    [
      ['read', true],
      ['read write', false],
    ]
  );
});

test('a read-only --with-token login is told how to replace it, and both ways work without a terminal', async () => {
  const api = struct.state.api;
  let readOnly = true;
  struct.state.api = (request) =>
    request.method === 'POST' && request.grant?.workspace === 't-acme' && readOnly
      ? WRITE_LOGIN_REQUIRED
      : api(request);
  struct.state.envTokens = { 'ro-token': 't-acme', 'rw-token': 't-acme', 'demo-token': 't-demo' };
  const options = { home, server: struct.origin() };
  // Another saved workspace first (DemoCo, a browser login), then the selected token login.
  struct.state.approve = 't-demo';
  assert.equal((await loginApproving(['--no-browser', '--org', 't-demo'], options)).code, 0);
  const saved = await runCli(['login', '--with-token', '--json'], {
    ...options,
    stdin: 'ro-token\n',
  });
  assert.equal(saved.code, 0, saved.stderr);

  const refused = await runCli(['connections', 'test', 'obs-1', '--json'], options);
  assert.equal(refused.code, 4);
  assert.deepEqual(JSON.parse(refused.stdout).error, {
    code: 'write_login_required',
    message:
      'This login can only read. Save a token that allows changes with ' +
      `\`struct --mode cloud --server ${struct.origin()} login --with-token --org t-acme\`, or run \`struct --mode cloud --server ${struct.origin()} logout --org t-acme\` and then ` +
      `\`struct --mode cloud --server ${struct.origin()} login --org t-acme\`.`,
  });

  // A token login records no scope, so plain `struct login` still asks before replacing it.
  const asks = await runCli(['login', '--no-browser', '--json'], options);
  assert.equal(asks.code, 2);

  // The advised command refuses a token for another workspace and changes nothing.
  const before = (await runCli(['orgs', 'list', '--json'], options)).stdout;
  const wrong = await runCli(['login', '--with-token', '--org', 't-acme', '--json'], {
    ...options,
    stdin: 'demo-token\n',
  });
  assert.equal(wrong.code, 1, wrong.stderr);
  // A token has no approval page: the refusal asks for a token from the right workspace.
  assert.deepEqual(JSON.parse(wrong.stdout).error, {
    code: 'workspace_mismatch',
    message:
      'That token is for DemoCo (t-demo), not "t-acme". Nothing was saved. ' +
      'Use a token from a login to "t-acme".',
  });
  assert.doesNotMatch(wrong.stdout, /approval page/);
  assert.equal((await runCli(['orgs', 'list', '--json'], options)).stdout, before);

  // Way 1: save a token that allows changes over it.
  const replaced = await runCli(['login', '--with-token', '--org', 't-acme', '--json'], {
    ...options,
    stdin: 'rw-token\n',
  });
  assert.equal(replaced.code, 0, replaced.stderr);
  readOnly = false;
  assert.equal((await runCli(['connections', 'test', 'obs-1', '--json'], options)).code, 0);

  // Way 2: log out of that workspace, then log in to it with the browser; DemoCo is untouched.
  readOnly = true;
  assert.equal((await runCli(['logout', '--org', 't-acme', '--json'], options)).code, 0);
  struct.state.approve = 't-acme';
  const again = await loginApproving(['--no-browser', '--org', 't-acme'], options);
  assert.equal(again.code, 0, again.stderr);
  readOnly = false;
  assert.equal((await runCli(['connections', 'test', 'obs-1', '--json'], options)).code, 0);
  const demo = [...struct.state.grants.values()].find((grant) => grant.workspace === 't-demo');
  assert.equal(demo.revoked, false, 'the DemoCo login was not replaced');
});

test('a read-only STRUCT_TOKEN on a change is told to replace or unset it', async () => {
  const api = struct.state.api;
  struct.state.api = (request) => (request.method === 'POST' ? WRITE_LOGIN_REQUIRED : api(request));
  const { code, data } = await json(['connections', 'test', 'obs-1']);
  assert.equal(code, 4);
  assert.equal(data.error.code, 'write_login_required');
  assert.match(data.error.message, /^STRUCT_TOKEN can only read\./);
  assert.match(
    data.error.message,
    /unset it to use your saved login \(run `struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ login` if none is saved\)\.$/
  );
});

test('a rejected login still gets auth_required, not the read-only message', async () => {
  struct.state.api = () => ({ status: 401, body: { detail: 'Unauthorized' } });
  const { code, data } = await json(['connections', 'test', 'obs-1']);
  assert.equal(code, 4);
  assert.equal(data.error.code, 'auth_required');
  assert.doesNotMatch(data.error.message, /can only read/);
});

test('connections commands need a login and never prompt', async () => {
  const output = await runCli(['connections', 'list', '--json'], {
    home,
    server: struct.origin(),
  });
  assert.equal(output.code, 4);
  assert.equal(JSON.parse(output.stdout).error.code, 'auth_required');
});

test('update sends name and settings, retries a propagating refusal, and prints the new health', async () => {
  const previous = struct.state.api;
  let refusals = 1;
  struct.state.api = (request) => {
    if (request.method === 'PATCH' && request.path === '/api/connections/aws-1') {
      if (refusals-- > 0) {
        return {
          status: 409,
          body: {
            detail: {
              code: 'permissions_propagating',
              message: 'AWS refused.',
              retryAfterSeconds: 0,
              retryWindowSeconds: 90,
            },
          },
        };
      }
      return {
        status: 200,
        body: {
          message: 'Updated Prod AWS. Required access verified.',
          connection: {
            id: 'aws-1',
            kind: 'observability',
            provider: 'aws',
            name: 'Prod AWS',
            health: { status: 'ok' },
          },
        },
      };
    }
    return previous(request);
  };
  const { code, data } = await json([
    'connections',
    'update',
    'aws-1',
    '--name',
    'Prod AWS',
    '--role-arn',
    'arn:aws:iam::123456789012:role/New',
    '--region',
    'eu-west-1',
  ]);
  assert.equal(code, 0);
  assert.equal(data.connection.name, 'Prod AWS');
  const patches = struct.state.requests.filter((r) => r.method === 'PATCH');
  assert.equal(patches.length, 2);
  assert.deepEqual(JSON.parse(patches.at(-1).body), {
    name: 'Prod AWS',
    fields: { role_arn: 'arn:aws:iam::123456789012:role/New', region: 'eu-west-1' },
  });
  const nothing = await json(['connections', 'update', 'aws-1']);
  assert.equal(nothing.code, 2);
});

test('remove needs --yes without a terminal and reports a typed refusal', async () => {
  const previous = struct.state.api;
  struct.state.api = (request) => {
    if (request.method === 'DELETE' && request.path === '/api/connections/aws-1') {
      return {
        status: 409,
        body: { detail: { code: 'connection_in_use', message: 'SSH tunnels use this role.' } },
      };
    }
    if (request.method === 'DELETE' && request.path === '/api/connections/aws-2') {
      return {
        status: 200,
        body: { id: 'aws-2', provider: 'aws', removed: true, message: 'Removed Old AWS.' },
      };
    }
    if (request.method === 'GET' && /^\/api\/connections\/(aws-2|gcp-1)$/.test(request.path)) {
      const id = request.path.split('/').at(-1);
      return {
        status: 200,
        body: {
          id,
          kind: 'observability',
          provider: id === 'gcp-1' ? 'gcloud' : 'aws',
          name: id,
          config: {},
        },
      };
    }
    return previous(request);
  };
  const unconfirmed = await json(['connections', 'remove', 'aws-2']);
  assert.equal(unconfirmed.code, 2);
  assert.equal(unconfirmed.data.error.code, 'confirmation_required');
  assert.match(
    unconfirmed.data.error.message,
    /^Removing a connection stops Struct from using it\./
  );
  const google = await json(['connections', 'remove', 'gcp-1']);
  assert.equal(google.code, 2);
  assert.equal(google.data.error.code, 'confirmation_required');
  assert.match(
    google.data.error.message,
    /deletes Struct's stored copy of its service account key unless another connection uses it/
  );
  assert.match(google.data.error.message, /Older unlinked connections may leave stored credentials behind/);
  assert.match(google.data.error.message, /delete the key in Google Cloud\. Pass --yes/);
  assert.ok(!struct.state.requests.some((r) => r.method === 'DELETE'));
  const inUse = await json(['connections', 'remove', 'aws-1', '--yes']);
  assert.equal(inUse.code, 1);
  assert.equal(inUse.data.error.code, 'connection_in_use');
  const removed = await json(['connections', 'remove', 'aws-2', '--yes']);
  assert.equal(removed.code, 0);
  assert.equal(removed.data.removed, true);
});

test('connections remove confirmation describes exclusive credential deletion for azure, gcloud, and kubernetes', async () => {
  const { removalNote } = await import('../dist/commands/connections.js');
  for (const [provider, credential, revoke] of [
    ['azure', 'client secret', 'Microsoft Entra ID'],
    ['gcloud', 'service account key', 'Google Cloud'],
    ['kubernetes', 'token or kubeconfig', 'ServiceAccount token Secret'],
  ]) {
    const note = removalNote(provider);
    assert.match(
      note,
      new RegExp(`deletes Struct's stored copy of its ${credential} unless another connection uses it`)
    );
    assert.match(note, /Older unlinked connections may leave stored credentials behind/);
    assert.match(note, new RegExp(revoke));
    assert.doesNotMatch(note, /keeps its stored .* so agents and Auto Monitors can still read/);
  }
});

test('grant-command prints only the command on stdout and its note on stderr', async () => {
  const previous = struct.state.api;
  struct.state.api = (request) =>
    request.method === 'GET' && request.path === '/api/connections/aws-1/grant-command'
      ? {
          status: 200,
          body: {
            connectionId: 'aws-1',
            provider: 'aws',
            source: 'full_setup',
            text: 'aws iam attach-role-policy --role-name=StructCloudWatchRole …',
            missingAccess: [],
            message: 'No missing access is recorded.',
          },
        }
      : previous(request);
  const human = await runCli(['connections', 'grant-command', 'aws-1'], {
    home,
    server: struct.origin(),
    env: env(),
  });
  assert.equal(human.code, 0);
  assert.equal(
    human.stdout.trim(),
    'aws iam attach-role-policy --role-name=StructCloudWatchRole …'
  );
  assert.match(human.stderr, /No missing access is recorded/);
  const { data } = await json(['connections', 'grant-command', 'aws-1']);
  assert.equal(data.source, 'full_setup');
});

test('the catalog table names its command column CONNECT COMMAND', async () => {
  const human = await runCli(['connections', 'catalog'], {
    home,
    server: struct.origin(),
    env: env(),
  });
  assert.equal(human.code, 0);
  assert.match(human.stdout, /^PROVIDER +KIND +AUTH +CONNECTED +CONNECT COMMAND$/m);
});

test('rotate reads the new secret from its variable or stdin, never a flag, and retries a propagating refusal', async () => {
  const { readFileSync } = await import('node:fs');
  const snapshot = JSON.parse(
    readFileSync(
      new URL('./helpers/catalog.json', import.meta.url),
      'utf8'
    )
  );
  const azure = snapshot.providers.find((setup) => setup.provider === 'azure');
  assert.equal(azure.rotateSupported, true);
  const secret = 'azure-secret-value-NEW';
  const previous = struct.state.api;
  let refusals = 1;
  struct.state.api = (request) => {
    if (request.method === 'GET' && request.path === '/api/connections/az-1') {
      return {
        status: 200,
        body: {
          id: 'az-1',
          kind: 'observability',
          provider: 'azure',
          name: 'Prod Azure',
          config: {},
        },
      };
    }
    if (request.method === 'GET' && request.query.get('provider') === 'azure') {
      return { status: 200, body: { ...CATALOG, providers: [entry('azure', azure)] } };
    }
    if (request.method === 'POST' && request.path === '/api/connections/az-1/rotate') {
      if (refusals-- > 0) {
        return {
          status: 409,
          body: {
            detail: {
              code: 'permissions_propagating',
              message: 'Azure denied the Log Analytics query (HTTP 403).',
              retryAfterSeconds: 0,
              retryWindowSeconds: 300,
            },
          },
        };
      }
      return {
        status: 200,
        body: {
          // A saved name may hold terminal controls: the human output prints them as spaces.
          message: 'Replaced the client secret of Prod\u001b[2JAzure. Required access verified.',
          connection: {
            id: 'az-1',
            kind: 'observability',
            provider: 'azure',
            name: 'Prod Azure',
            health: { status: 'ok' },
          },
        },
      };
    }
    return previous(request);
  };
  const rotations = () =>
    struct.state.requests.filter((r) => r.method === 'POST' && r.path.endsWith('/rotate'));
  const fromEnv = await json(
    ['connections', 'rotate', 'az-1', '--workspace-id', 'dddddddd-0000-4000-8000-000000000004'],
    { AZURE_CLIENT_SECRET: secret }
  );
  assert.equal(fromEnv.code, 0);
  assert.equal(rotations().length, 2);
  assert.deepEqual(JSON.parse(rotations().at(-1).body), {
    fields: { workspace_id: 'dddddddd-0000-4000-8000-000000000004', client_secret: secret },
  });
  assert.doesNotMatch(fromEnv.stdout + fromEnv.stderr, new RegExp(secret));

  const piped = await runCli(['connections', 'rotate', 'az-1', '--stdin', '--json'], {
    home,
    server: struct.origin(),
    env: env({ AZURE_CLIENT_SECRET: undefined }),
    stdin: `${secret}\n`,
  });
  assert.equal(piped.code, 0);
  assert.deepEqual(JSON.parse(rotations().at(-1).body), { fields: { client_secret: secret } });
  // JSON keeps the message as sent
  assert.ok(JSON.parse(piped.lines.at(-1)).message.includes('Prod\u001b[2JAzure'));

  const human = await runCli(['connections', 'rotate', 'az-1'], {
    home,
    server: struct.origin(),
    env: env({ AZURE_CLIENT_SECRET: secret }),
  });
  assert.equal(human.code, 0);
  assert.match(human.stdout, /Replaced the client secret of Prod \[2JAzure\./);
  assert.ok(!human.stdout.includes('\u001b'));

  // Empty stdin is a missing secret, not an empty one sent to the server.
  const sent = rotations().length;
  const empty = await runCli(['connections', 'rotate', 'az-1', '--stdin', '--json'], {
    home,
    server: struct.origin(),
    env: env({ AZURE_CLIENT_SECRET: undefined }),
    stdin: '',
  });
  assert.equal(empty.code, 2);
  assert.equal(JSON.parse(empty.lines.at(-1)).error.code, 'missing_fields');
  assert.equal(rotations().length, sent);

  // Without a terminal and without the variable, nothing is asked and nothing is sent.
  const missing = await json(['connections', 'rotate', 'az-1'], { AZURE_CLIENT_SECRET: undefined });
  assert.equal(missing.code, 2);
  assert.equal(missing.data.error.code, 'missing_fields');
  // The same collector as `struct connect`: the variable, or the secret's own stdin switch.
  assert.match(missing.data.error.message, /AZURE_CLIENT_SECRET \(or --client-secret-stdin\)/);
  // A secret flag is not an option.
  const flag = await json(['connections', 'rotate', 'az-1', '--client-secret', secret]);
  assert.equal(flag.code, 2);
  assert.doesNotMatch(flag.stdout + flag.stderr, new RegExp(secret));
  // --field (as for `connections update`) takes a setting, or the secret with a warning.
  const fields = await json(
    [
      'connections',
      'rotate',
      'az-1',
      '--field',
      `client_secret=${secret}`,
      '--field',
      'region=uksouth',
    ],
    { AZURE_CLIENT_SECRET: undefined }
  );
  assert.equal(fields.code, 0);
  assert.match(fields.stderr, /--field client_secret may be saved in your shell history/);
  assert.deepEqual(JSON.parse(rotations().at(-1).body), {
    fields: { client_secret: secret, region: 'uksouth' },
  });
  const unknown = await json(['connections', 'rotate', 'az-1', '--field', 'client_id=x'], {
    AZURE_CLIENT_SECRET: secret,
  });
  assert.equal(unknown.code, 2);
  // A provider whose secret is replaced by connecting again is refused before anything is sent.
  const datadog = await json(['connections', 'rotate', 'obs-1'], { DATADOG_API_KEY: secret });
  assert.equal(datadog.data.error.code, 'rotate_not_supported');
  assert.equal(rotations().length, 5);
});

test('update sends an Azure workspace and region', async () => {
  const previous = struct.state.api;
  struct.state.api = (request) => {
    if (request.method === 'PATCH' && request.path === '/api/connections/az-1') {
      return {
        status: 200,
        body: {
          message: 'Updated Prod Azure.',
          connection: { id: 'az-1', kind: 'observability', provider: 'azure', name: 'Prod Azure' },
        },
      };
    }
    return previous(request);
  };
  const { code } = await json([
    'connections',
    'update',
    'az-1',
    '--workspace-id',
    'eeeeeeee-0000-4000-8000-000000000005',
    '--region',
    'uksouth',
  ]);
  assert.equal(code, 0);
  const patch = struct.state.requests.find((r) => r.method === 'PATCH');
  assert.deepEqual(JSON.parse(patch.body), {
    fields: { region: 'uksouth', workspace_id: 'eeeeeeee-0000-4000-8000-000000000005' },
  });
});

// ── Kubernetes: rotate, update --namespace, dry run with files ─────────────

const K8S_SETUP = JSON.parse(
  await readFile(
    new URL('./helpers/catalog.json', import.meta.url),
    'utf8'
  )
).providers.find((setup) => setup.provider === 'kubernetes');
const K8S_TOKEN = 'eyJhbGciOiJSUzI1NiJ9.k8s-SECRET-token';
const PEM = '-----BEGIN CERTIFICATE-----\nMIIBsynthetic\n-----END CERTIFICATE-----\n';

function kubernetesApi(previous) {
  const detail = (id, deploymentType) => ({
    id,
    kind: 'observability',
    provider: 'kubernetes',
    name: 'Prod cluster',
    config: { deployment_type: deploymentType, default_namespace: 'default' },
    enabled: true,
    health: { status: 'ok' },
  });
  const updated = (message) => ({
    status: 200,
    body: { message, connection: { ...detail('k8s-1', 'service_account') } },
  });
  return (request) => {
    const { method, path, query } = request;
    if (
      method === 'GET' &&
      path === '/api/connections/catalog' &&
      query.get('provider') === 'kubernetes'
    ) {
      return { status: 200, body: { ...CATALOG, providers: [entry('kubernetes', K8S_SETUP)] } };
    }
    if (method === 'GET' && path === '/api/connections/k8s-1') {
      return { status: 200, body: detail('k8s-1', 'service_account') };
    }
    if (method === 'GET' && path === '/api/connections/k8s-2') {
      return { status: 200, body: detail('k8s-2', 'kubeconfig') };
    }
    if (method === 'GET' && path === '/api/connections/obs-1') {
      return { status: 200, body: CONNECTIONS[0] };
    }
    if (method === 'POST' && /^\/api\/connections\/k8s-[12]\/rotate$/.test(path)) {
      return updated('Replaced the credential of Prod cluster. Required access verified.');
    }
    if (method === 'PATCH' && path === '/api/connections/k8s-1') {
      return updated('Updated Prod cluster. Required access verified.');
    }
    if (method === 'POST' && path === '/api/connections/test') {
      return { status: 200, body: testResult({ provider: 'kubernetes' }) };
    }
    return previous(request);
  };
}

const rotations = () =>
  struct.state.requests
    .filter((r) => r.method === 'POST' && r.path.endsWith('/rotate'))
    .map((r) => JSON.parse(r.body));

test('rotate a ServiceAccount connection: the token from K8S_TOKEN, the CA from its file', async () => {
  struct.state.api = kubernetesApi(struct.state.api);
  const caFile = path.join(home, 'ca.pem');
  await writeFile(caFile, PEM);
  const { code, data, stdout, stderr } = await json(
    ['connections', 'rotate', 'k8s-1', '--ca-cert-file', caFile],
    { K8S_TOKEN }
  );
  assert.equal(code, 0, stderr);
  assert.match(data.message, /Replaced the credential/);
  assert.deepEqual(rotations(), [{ fields: { bearer_token: K8S_TOKEN, ca_cert_pem: PEM } }]);
  assert.doesNotMatch(stdout + stderr, /k8s-SECRET/);
});

test('rotate a kubeconfig connection takes the kubeconfig file, never the token variable', async () => {
  struct.state.api = kubernetesApi(struct.state.api);
  const file = path.join(home, 'kubeconfig');
  await writeFile(file, 'apiVersion: v1\n');
  const { code, stderr } = await json(
    ['connections', 'rotate', 'k8s-2', '--kubeconfig', file, '--context', 'prod'],
    { K8S_TOKEN }
  );
  assert.equal(code, 0, stderr);
  assert.deepEqual(rotations(), [
    { fields: { kubeconfig_yaml: 'apiVersion: v1\n', kubeconfig_context: 'prod' } },
  ]);
});

test('rotate reads a piped token, and refuses nothing given or a provider without rotation', async () => {
  struct.state.api = kubernetesApi(struct.state.api);
  const piped = await runCli(['connections', 'rotate', 'k8s-1', '--stdin', '--json'], {
    home,
    server: struct.origin(),
    env: env(),
    stdin: `${K8S_TOKEN}\n`,
  });
  assert.equal(piped.code, 0, piped.stderr);
  assert.deepEqual(rotations(), [{ fields: { bearer_token: K8S_TOKEN } }]);
  const nothing = await json(['connections', 'rotate', 'k8s-1']);
  assert.equal(nothing.code, 2);
  assert.equal(nothing.data.error.code, 'missing_fields');
  assert.match(nothing.data.error.message, /K8S_TOKEN, --ca-cert-file/);
  const datadog = await json(['connections', 'rotate', 'obs-1']);
  assert.equal(datadog.data.error.code, 'rotate_not_supported');
  assert.match(datadog.data.error.message, /Replace its credential in the Struct web app/);
  assert.doesNotMatch(datadog.data.error.message, /struct .*connect /);
  assert.equal(rotations().length, 1);
});

test('rotate names its own usage for a stray argument', async () => {
  struct.state.api = kubernetesApi(struct.state.api);
  const { code, data } = await json(['connections', 'rotate', 'k8s-1', 'extra'], { K8S_TOKEN });
  assert.equal(code, 2);
  assert.equal(
    data.error.message,
    `Unexpected argument after the connection id. Give values as --flag value; run \`struct --mode cloud --server ${struct.origin()} connections rotate --help\`.`
  );
  assert.equal(rotations().length, 0);
});

test('rotate refuses options after --, before reading a file or stdin', async () => {
  struct.state.api = kubernetesApi(struct.state.api);
  const caFile = path.join(home, 'ca.pem');
  await writeFile(caFile, PEM);
  for (const after of [['--ca-cert-file', caFile], ['--stdin']]) {
    const { code, stdout } = await runCli(
      ['connections', 'rotate', 'k8s-1', '--json', '--', ...after],
      {
        home,
        server: struct.origin(),
        env: env({ K8S_TOKEN }),
        stdin: `${K8S_TOKEN}\n`,
      }
    );
    assert.equal(code, 2);
    assert.match(JSON.parse(stdout).error.message, /Unexpected argument after `--`/);
  }
  assert.equal(rotations().length, 0);
});

test('--field-file: a malformed pair names --field-file, and a file-backed secret has no history warning', async () => {
  struct.state.api = kubernetesApi(struct.state.api);
  const malformed = await json([
    'connections',
    'test',
    '--provider',
    'kubernetes',
    '--field-file',
    'nopath',
  ]);
  assert.equal(malformed.code, 2);
  assert.match(malformed.data.error.message, /^--field-file takes key=path/);
  const file = path.join(home, 'kubeconfig');
  await writeFile(file, 'apiVersion: v1\n');
  const { code, stderr } = await json(
    [
      'connections',
      'test',
      '--provider',
      'kubernetes',
      '--field',
      'deployment_type=kubeconfig',
      '--field-file',
      'kubeconfig_yaml=' + file,
    ],
    {}
  );
  assert.equal(code, 0, stderr);
  assert.doesNotMatch(stderr, /shell history/);
});

test('update --namespace changes the Kubernetes default namespace', async () => {
  struct.state.api = kubernetesApi(struct.state.api);
  const { code } = await json(['connections', 'update', 'k8s-1', '--namespace', 'payments']);
  assert.equal(code, 0);
  const patch = struct.state.requests.filter((r) => r.method === 'PATCH').at(-1);
  assert.deepEqual(JSON.parse(patch.body), { fields: { default_namespace: 'payments' } });
});

test("the human catalog lists a field's file flag and what it reads", async () => {
  struct.state.api = kubernetesApi(struct.state.api);
  const human = await runCli(['connections', 'catalog', 'kubernetes'], {
    home,
    server: struct.origin(),
    env: env(),
  });
  assert.equal(human.code, 0, human.stderr);
  assert.match(human.stdout, /--ca-cert \/ --ca-cert-file <path> \/ KUBERNETES_CA_CERT/);
  assert.match(human.stdout, /--ca-cert-file <path> reads the value from that file\./);
  assert.match(human.stdout, /--kubeconfig-yaml \/ --kubeconfig <path> \//);
});

test('a Kubernetes dry run takes the CA certificate from --field-file', async () => {
  struct.state.api = kubernetesApi(struct.state.api);
  const caFile = path.join(home, 'ca.pem');
  await writeFile(caFile, PEM);
  const { code, stderr } = await json(
    [
      'connections',
      'test',
      '--provider',
      'kubernetes',
      '--field',
      'api_server_url=https://kube.example.com',
      '--field-file',
      'ca_cert_pem=' + caFile,
    ],
    { K8S_TOKEN }
  );
  assert.equal(code, 0, stderr);
  assert.deepEqual(JSON.parse(apiRequests().at(-1).body).fields, {
    api_server_url: 'https://kube.example.com',
    bearer_token: K8S_TOKEN,
    ca_cert_pem: PEM,
  });
  const twice = await json([
    'connections',
    'test',
    '--provider',
    'kubernetes',
    '--field',
    'ca_cert_pem=x',
    '--field-file',
    'ca_cert_pem=' + caFile,
  ]);
  assert.equal(twice.code, 2);
});

// ── databases ────────────────────────────────────────────────────────────────

const SERVER_CATALOG = JSON.parse(
  await readFile(
    new URL('./helpers/catalog.json', import.meta.url),
    'utf8'
  )
);
const POSTGRES_SETUP = SERVER_CATALOG.providers.find((setup) => setup.provider === 'postgres');
const PG_PASSWORD = 'pg-SECRET-0123456789';
const FINGERPRINT = `SHA256:${'C'.repeat(43)}`;

function postgresApi(
  previous,
  config = { connection_method: 'fields', ssh_via: 'direct', ssh_auth: 'password' }
) {
  const detail = {
    id: 'db-1',
    kind: 'data',
    provider: 'postgres',
    name: 'Orders DB',
    // As the server lists a saved database: how it connects and its SSH tunnel.
    config,
    enabled: true,
    health: { status: 'ok' },
  };
  return (request) => {
    const { method, path, query, body } = request;
    if (
      method === 'GET' &&
      path === '/api/connections/catalog' &&
      query.get('provider') === 'postgres'
    ) {
      return { status: 200, body: { ...CATALOG, providers: [entry('postgres', POSTGRES_SETUP)] } };
    }
    if (method === 'GET' && path === '/api/connections/db-1') {
      return { status: 200, body: detail };
    }
    if (method === 'POST' && path === '/api/connections/db-1/rotate') {
      return {
        status: 200,
        body: {
          message: 'Replaced the credential of Orders DB. Required access verified.',
          connection: detail,
        },
      };
    }
    if (method === 'DELETE' && path === '/api/connections/db-1') {
      return {
        status: 200,
        body: {
          id: 'db-1',
          provider: 'postgres',
          removed: true,
          message: 'Removed Orders DB and deleted its stored password or key.',
        },
      };
    }
    if (method === 'POST' && path === '/api/data-providers/ssh-host-key') {
      return {
        status: 200,
        body: {
          hostKey: 'ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIE',
          fingerprint: FINGERPRINT,
          hostKeyToken: `token-for-${body.host}`,
        },
      };
    }
    return previous(request);
  };
}

test('rotate a database: its password, an SSH password or both, with settings as flags', async () => {
  struct.state.api = postgresApi(struct.state.api);
  const one = await json(['connections', 'rotate', 'db-1'], { PGPASSWORD: PG_PASSWORD });
  assert.equal(one.code, 0, one.stderr);
  const moved = await json(['connections', 'rotate', 'db-1', '--host', 'db2.example.com'], {
    PGPASSWORD: PG_PASSWORD,
    SSH_PASSWORD: 'ssh-SECRET',
  });
  assert.equal(moved.code, 0, moved.stderr);
  assert.deepEqual(rotations(), [
    { fields: { password: PG_PASSWORD } },
    { fields: { host: 'db2.example.com', password: PG_PASSWORD, ssh_password: 'ssh-SECRET' } },
  ]);
  const nothing = await json(['connections', 'rotate', 'db-1']);
  assert.equal(nothing.code, 2);
  assert.match(nothing.data.error.message, /PGPASSWORD.*SSH_PASSWORD/);
  assert.doesNotMatch(
    one.stdout + one.stderr + moved.stdout + moved.stderr,
    /pg-SECRET|ssh-SECRET/
  );
});

test('rotate in a terminal asks for the database password when no secret was given', async () => {
  const { collectRotateFields } = await import('../dist/commands/connections.js');
  const asked = [];
  const ask = async (field) => {
    asked.push([field.key, field.secret]);
    return PG_PASSWORD;
  };
  const config = { connection_method: 'fields', ssh_via: 'direct', ssh_auth: 'password' };
  const fields = await collectRotateFields(
    POSTGRES_SETUP,
    [],
    {},
    { env: {}, interactive: true, ask },
    config
  );
  // Only the database's own password, with a hidden prompt; the bastion's stays as saved.
  assert.deepEqual(asked, [['password', true]]);
  assert.deepEqual(fields, { password: PG_PASSWORD });
  // Without a terminal, nothing is asked: the missing secret is named instead.
  await assert.rejects(
    collectRotateFields(POSTGRES_SETUP, [], {}, { env: {}, interactive: false, ask }, config),
    (error) => error.code === 'missing_fields'
  );
  assert.equal(asked.length, 1);
});

test('rotate may clear an optional BigQuery dataset or location, never another setting', async () => {
  const { collectRotateFields } = await import('../dist/commands/connections.js');
  const bigquery = SERVER_CATALOG.providers.find((setup) => setup.provider === 'bigquery');
  const key = bigquery.fields.find((field) => field.key === 'credentials_json');
  const io = { env: { [key.envVar]: '{"type":"service_account"}' }, interactive: false };
  const cleared = await collectRotateFields(
    bigquery,
    ['--dataset=', '--field', 'location='],
    {},
    io
  );
  assert.deepEqual(cleared, {
    dataset_id: '',
    location: '',
    credentials_json: '{"type":"service_account"}',
  });
  await assert.rejects(
    collectRotateFields(bigquery, ['--project='], {}, io),
    /--project needs a value/
  );
});

test('rotate picks fields by the new tunnel or connection method, and reads a named variable', async () => {
  struct.state.api = postgresApi(struct.state.api, {
    connection_method: 'fields',
    ssh_via: 'none',
  });
  const tunnel = await json(
    [
      'connections',
      'rotate',
      'db-1',
      '--ssh-via',
      'direct',
      '--ssh-host',
      'b.example.com',
      '--ssh-user',
      'jump',
    ],
    { PGPASSWORD: PG_PASSWORD, SSH_PASSWORD: 'ssh-SECRET' }
  );
  assert.equal(tunnel.code, 0, tunnel.stderr);
  const string = await json(
    [
      'connections',
      'rotate',
      'db-1',
      '--connection-method',
      'connection_string',
      '--connection-string-env',
      'PG_URL',
    ],
    { PG_URL: 'postgresql://reader:pg-SECRET@db2.example.com/app' }
  );
  assert.equal(string.code, 0, string.stderr);
  // The `--field=key=value` spelling picks fields the same way.
  const spelled = await json(
    ['connections', 'rotate', 'db-1', '--field=ssh_via=direct', '--ssh-host', 'c.example.com'],
    { PGPASSWORD: PG_PASSWORD, SSH_PASSWORD: 'ssh-SECRET' }
  );
  assert.equal(spelled.code, 0, spelled.stderr);
  // Dashed keys too, as `--field` reads them everywhere.
  const dashed = await json(
    ['connections', 'rotate', 'db-1', '--field', 'ssh-via=direct', '--ssh-host', 'd.example.com'],
    { PGPASSWORD: PG_PASSWORD, SSH_PASSWORD: 'ssh-SECRET' }
  );
  assert.equal(dashed.code, 0, dashed.stderr);
  // A --field pair wins over the dedicated flag, as the rotation itself reads them.
  const both = await json(
    [
      'connections',
      'rotate',
      'db-1',
      '--field',
      'ssh-via=direct',
      '--ssh-via',
      'none',
      '--ssh-host',
      'e.example.com',
    ],
    { PGPASSWORD: PG_PASSWORD, SSH_PASSWORD: 'ssh-SECRET' }
  );
  assert.equal(both.code, 0, both.stderr);
  assert.deepEqual(rotations(), [
    {
      fields: {
        ssh_via: 'direct',
        ssh_host: 'b.example.com',
        ssh_user: 'jump',
        password: PG_PASSWORD,
        ssh_password: 'ssh-SECRET',
      },
    },
    {
      fields: {
        connection_method: 'connection_string',
        connection_string: 'postgresql://reader:pg-SECRET@db2.example.com/app',
      },
    },
    {
      fields: {
        ssh_via: 'direct',
        ssh_host: 'c.example.com',
        password: PG_PASSWORD,
        ssh_password: 'ssh-SECRET',
      },
    },
    {
      fields: {
        ssh_via: 'direct',
        ssh_host: 'd.example.com',
        password: PG_PASSWORD,
        ssh_password: 'ssh-SECRET',
      },
    },
    {
      fields: {
        ssh_via: 'direct',
        ssh_host: 'e.example.com',
        password: PG_PASSWORD,
        ssh_password: 'ssh-SECRET',
      },
    },
  ]);
  assert.doesNotMatch(tunnel.stdout + string.stdout + string.stderr, /pg-SECRET|ssh-SECRET/);
});

test('ssh-host-key shows the fingerprint to check, never the trust token', async () => {
  struct.state.api = postgresApi(struct.state.api);
  const { code, data, stdout } = await json([
    'connections',
    'ssh-host-key',
    '--ssh-host',
    'bastion.example.com',
    '--ssh-port',
    '2222',
  ]);
  assert.equal(code, 0);
  assert.deepEqual(data, {
    fingerprint: FINGERPRINT,
    keyType: 'ssh-ed25519',
    hostKey: 'ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIE',
  });
  assert.doesNotMatch(stdout, /token-for/);
  const sent = struct.state.requests.find((r) => r.path === '/api/data-providers/ssh-host-key');
  assert.deepEqual(JSON.parse(sent.body), {
    via: 'direct',
    host: 'bastion.example.com',
    port: 2222,
  });
  for (const args of [
    ['--ssh-host', 'b', '--ssh-port', '0'],
    ['--ssh-port', '22'],
    ['--ssh-endpoint-id', 'eice-1'],
  ]) {
    const refused = await json(['connections', 'ssh-host-key', ...args]);
    assert.equal(refused.code, 2, args.join(' '));
  }
});

test('removing a database says its stored password is deleted too', async () => {
  struct.state.api = postgresApi(struct.state.api);
  const asked = await json(['connections', 'remove', 'db-1']);
  assert.equal(asked.data.error.code, 'confirmation_required');
  assert.match(asked.data.error.message, /also deletes its stored password or key/);
  const removed = await json(['connections', 'remove', 'db-1', '--yes']);
  assert.equal(removed.code, 0);
  assert.match(removed.data.message, /deleted its stored password/);
});

// ── Snowflake: a key pair Struct makes ───────────────────────────────────────

const SNOWFLAKE_SETUP = SERVER_CATALOG.providers.find((setup) => setup.provider === 'snowflake');

function snowflakeApi(previous) {
  const detail = {
    id: 'sf-1',
    kind: 'data',
    provider: 'snowflake',
    name: 'Warehouse',
    config: {},
    enabled: true,
  };
  return (request) => {
    const { method, path, query, body } = request;
    if (
      method === 'GET' &&
      path === '/api/connections/catalog' &&
      query.get('provider') === 'snowflake'
    ) {
      return {
        status: 200,
        body: { ...CATALOG, providers: [entry('snowflake', SNOWFLAKE_SETUP)] },
      };
    }
    if (method === 'GET' && path === '/api/connections/sf-1') {
      return { status: 200, body: detail };
    }
    if (method === 'POST' && path === '/api/connections/setup') {
      return {
        status: 200,
        body: {
          provider: 'snowflake',
          generated: { key_pair_id: 'sfk_rotation0123456789' },
          commands: [
            {
              key: 'rotate_key_2',
              title: 'Add the new key (RSA_PUBLIC_KEY_2)',
              format: 'sql',
              text: `ALTER USER STRUCT_READER SET RSA_PUBLIC_KEY_2 = 'MIIBIjAN';`,
            },
          ],
          connectCommand: `struct connections rotate ${body.fields.connection_id} --key-pair sfk_rotation0123456789`,
          notes: ['Struct never runs it.'],
        },
      };
    }
    if (method === 'POST' && path === '/api/connections/sf-1/rotate') {
      return {
        status: 200,
        body: {
          message:
            'Replaced the credential of Warehouse. Remove the old one in Snowsight: ALTER USER STRUCT_READER UNSET RSA_PUBLIC_KEY;',
          connection: detail,
        },
      };
    }
    return previous(request);
  };
}

test('removing a Snowflake connection says its stored private key is deleted, and names only its own key', async () => {
  struct.state.api = snowflakeApi(struct.state.api);
  const asked = await json(['connections', 'remove', 'sf-1']);
  assert.equal(asked.data.error.code, 'confirmation_required');
  assert.match(asked.data.error.message, /also deletes its stored private key/);
  assert.match(asked.data.error.message, /only this connection’s own key/);
});

test('rotate Snowflake: --print-commands makes a key pair for this connection, --key-pair swaps it in', async () => {
  struct.state.api = snowflakeApi(struct.state.api);
  const printed = await runCli(['connections', 'rotate', 'sf-1', '--print-commands'], {
    home,
    server: struct.origin(),
    env: { STRUCT_TOKEN: 'cli-token' },
  });
  assert.equal(printed.code, 0, printed.stderr);
  assert.match(printed.stdout, /SET RSA_PUBLIC_KEY_2 = 'MIIBIjAN'/);
  assert.match(
    printed.stdout,
    /# Then rotate:\n# struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ connections rotate sf-1 --key-pair sfk_rotation0123456789/
  );
  const setups = struct.state.requests.filter((r) => r.path === '/api/connections/setup');
  assert.deepEqual(
    setups.map((r) => JSON.parse(r.body)),
    [{ provider: 'snowflake', fields: { connection_id: 'sf-1' } }]
  );
  assert.equal(rotations().length, 0);

  const missing = await json(['connections', 'rotate', 'sf-1']);
  assert.equal(missing.code, 2);
  assert.match(
    missing.data.error.message,
    /--key-pair \(or SNOWFLAKE_KEY_PAIR\).*--print-commands/
  );
  // An explicit empty --key-pair is missing: it never falls back to SNOWFLAKE_KEY_PAIR.
  const empty = await json(['connections', 'rotate', 'sf-1', '--key-pair='], {
    SNOWFLAKE_KEY_PAIR: 'sfk_rotation0123456789',
  });
  assert.equal(empty.code, 2);
  assert.equal(empty.data.error.code, 'missing_fields');
  assert.equal(rotations().length, 0);
  const piped = await json(['connections', 'rotate', 'sf-1', '--stdin', '--key-pair', 'sfk_x']);
  assert.equal(piped.code, 2);
  const rotated = await json([
    'connections',
    'rotate',
    'sf-1',
    '--key-pair',
    'sfk_rotation0123456789',
  ]);
  assert.equal(rotated.code, 0, rotated.stderr);
  assert.match(rotated.data.message, /UNSET RSA_PUBLIC_KEY;/);
  assert.deepEqual(rotations(), [{ fields: { key_pair_id: 'sfk_rotation0123456789' } }]);

  // A provider whose secret the person brings has no rotation setup.
  struct.state.api = postgresApi(struct.state.api);
  const refused = await json(['connections', 'rotate', 'db-1', '--print-commands']);
  assert.equal(refused.code, 2);
  assert.equal(rotations().length, 1);
});

test('disable and enable a custom MCP server for agent runs', async () => {
  const previous = struct.state.api;
  const patches = [];
  struct.state.api = (request) => {
    if (request.method === 'PATCH' && request.path === '/api/connections/m-1') {
      patches.push(request.body);
      return {
        status: 200,
        body: {
          message: 'Updated Docs MCP.',
          connection: { id: 'm-1', kind: 'custom_mcp', provider: 'custom_mcp', name: 'Docs MCP' },
        },
      };
    }
    return previous(request);
  };
  const off = await runCli(['connections', 'disable', 'm-1'], {
    home,
    server: struct.origin(),
    env: env(),
  });
  assert.equal(off.code, 0, off.stderr);
  assert.match(off.stdout, /Disabled Docs MCP: agent runs no longer use this MCP server\./);
  const on = await json(['connections', 'enable', 'm-1']);
  assert.equal(on.code, 0, on.stderr);
  assert.deepEqual(patches, [
    { enabled: false, fields: {} },
    { enabled: true, fields: {} },
  ]);
});

/**
 * Serve custom MCP server `m-1` over `previous`: its catalog entry (the server catalog snapshot), its detail with
 * the saved `authType` (change it through the returned object) and its rotation. Rotations are read with
 * `rotations()`.
 */
function serveCustomMcp(previous, authType) {
  const setup = SERVER_CATALOG.providers.find((each) => each.provider === 'custom_mcp');
  const saved = { authType };
  struct.state.api = (request) => {
    const { method, path, query } = request;
    if (
      method === 'GET' &&
      path === '/api/connections/catalog' &&
      query.get('provider') === 'custom_mcp'
    ) {
      return { status: 200, body: { ...CATALOG, providers: [entry('custom_mcp', setup)] } };
    }
    if (method === 'GET' && path === '/api/connections/m-1') {
      return {
        status: 200,
        body: {
          id: 'm-1',
          kind: 'custom_mcp',
          provider: 'custom_mcp',
          name: 'Docs MCP',
          config: { authType: saved.authType },
        },
      };
    }
    if (method === 'POST' && path === '/api/connections/m-1/rotate') {
      return {
        status: 200,
        body: {
          message: 'Replaced the credential of Docs MCP.',
          connection: { id: 'm-1', name: 'Docs MCP' },
        },
      };
    }
    return previous(request);
  };
  return saved;
}

test('rotate a custom MCP server: its token from MCP_AUTH_VALUE, picked by the saved authType', async () => {
  const previous = struct.state.api;
  serveCustomMcp(previous, 'bearer');
  const rotated = await json(
    ['connections', 'rotate', 'm-1', '--url', 'https://mcp.example.com/v2'],
    {
      MCP_AUTH_VALUE: 'new-SECRET-token',
    }
  );
  assert.equal(rotated.code, 0, rotated.stderr);
  assert.deepEqual(rotations().at(-1), {
    fields: { url: 'https://mcp.example.com/v2', auth_value: 'new-SECRET-token' },
  });
  assert.doesNotMatch(rotated.stdout + rotated.stderr, /new-SECRET-token/);
});

test('rotate a custom MCP server to settings with no secret: --auth none, or a new URL without authentication', async () => {
  const previous = struct.state.api;
  const saved = serveCustomMcp(previous, 'bearer');
  // A bearer server switched to no authentication: no token is asked for.
  let rotated = await json(['connections', 'rotate', 'm-1', '--auth', 'none']);
  assert.equal(rotated.code, 0, rotated.stderr);
  assert.deepEqual(rotations().at(-1), { fields: { auth_type: 'none' } });
  // An option value as typed is sent as the catalog's value.
  rotated = await json(['connections', 'rotate', 'm-1', '--auth', 'NONE']);
  assert.equal(rotated.code, 0, rotated.stderr);
  assert.deepEqual(rotations().at(-1), { fields: { auth_type: 'none' } });
  // A server without authentication moved to a new URL.
  saved.authType = 'none';
  rotated = await json(['connections', 'rotate', 'm-1', '--url', 'https://mcp.example.com/v2']);
  assert.equal(rotated.code, 0, rotated.stderr);
  assert.deepEqual(rotations().at(-1), { fields: { url: 'https://mcp.example.com/v2' } });
  // Nothing to change: refused before any request.
  const before = rotations().length;
  rotated = await json(['connections', 'rotate', 'm-1']);
  assert.equal(rotated.code, 2);
  assert.equal(rotations().length, before);
  struct.state.api = previous;
});

test('a settings-only custom MCP rotation takes --field as an ordinary rotation does', async () => {
  const previous = struct.state.api;
  const saved = serveCustomMcp(previous, 'bearer');
  try {
    // A bearer server switched off with --field, its value normalized.
    let rotated = await json(['connections', 'rotate', 'm-1', '--field', 'auth_type=NONE']);
    assert.equal(rotated.code, 0, rotated.stderr);
    assert.deepEqual(rotations().at(-1), { fields: { auth_type: 'none' } });
    // --field wins over the field's own flag, as when the rotation picks its fields.
    rotated = await json([
      'connections',
      'rotate',
      'm-1',
      '--auth',
      'bearer',
      '--field=auth-type=none',
      '--field',
      'url=https://mcp.example.com/v3',
    ]);
    assert.equal(rotated.code, 0, rotated.stderr);
    assert.deepEqual(rotations().at(-1), {
      fields: { auth_type: 'none', url: 'https://mcp.example.com/v3' },
    });
    const before = rotations().length;
    // A bearer server moved without its token: refused before any request, naming MCP_AUTH_VALUE.
    rotated = await json([
      'connections',
      'rotate',
      'm-1',
      '--field',
      'url=https://mcp.example.com/v4',
    ]);
    assert.equal(rotated.code, 2, rotated.stderr);
    assert.equal(rotated.data.error.code, 'missing_fields');
    assert.match(rotated.data.error.message, /MCP_AUTH_VALUE/);
    // Only the fields this rotation takes: no token for a server left without authentication, no other key.
    saved.authType = 'none';
    for (const pair of ['auth_value=typed-SECRET-value', 'name=Other']) {
      rotated = await json(['connections', 'rotate', 'm-1', '--field', pair]);
      assert.equal(rotated.code, 2, rotated.stderr);
      assert.match(
        rotated.stdout,
        /--field takes a field a rotation of custom_mcp takes: url, auth_type/
      );
      assert.doesNotMatch(rotated.stdout + rotated.stderr, /typed-SECRET-value/);
    }
    rotated = await json(['connections', 'rotate', 'm-1', '--field', 'url=']);
    assert.equal(rotated.code, 2);
    assert.match(rotated.stdout, /--url needs a value/);
    assert.equal(rotations().length, before);
  } finally {
    struct.state.api = previous;
  }
});

test('rotate refuses a saved OAuth MCP server before asking for anything', async () => {
  const previous = struct.state.api;
  serveCustomMcp(previous, 'oauth');
  try {
    const before = rotations().length;
    // No token is read or asked for, and no field is checked: the advice is to authorize again.
    for (const words of [[], ['--auth', 'bearer'], ['--url', 'https://mcp.example.com/v2']]) {
      const refused = await json(['connections', 'rotate', 'm-1', ...words], {
        MCP_AUTH_VALUE: 'new-SECRET-token',
      });
      assert.equal(refused.code, 1, refused.stderr);
      assert.equal(refused.data.error.code, 'rotate_not_supported');
      assert.match(refused.data.error.message, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ connections remove m-1 --yes/);
      assert.match(refused.data.error.message, /--auth oauth/);
      assert.doesNotMatch(refused.stdout + refused.stderr, /new-SECRET-token/);
    }
    assert.equal(rotations().length, before);
  } finally {
    struct.state.api = previous;
  }
});

test('rotate PlanetScale to Vitess can switch its tunnel off, and only off', async () => {
  const setup = SERVER_CATALOG.providers.find((s) => s.provider === 'planetscale');
  const detail = {
    id: 'ps-1',
    kind: 'data',
    provider: 'planetscale',
    name: 'Orders on PlanetScale',
    config: { engine: 'postgres', ssh_via: 'direct', ssh_auth: 'password' },
    enabled: true,
    health: { status: 'ok' },
  };
  const previous = struct.state.api;
  struct.state.api = (request) => {
    const { method, path, query } = request;
    if (
      method === 'GET' &&
      path === '/api/connections/catalog' &&
      query.get('provider') === 'planetscale'
    ) {
      return { status: 200, body: { ...CATALOG, providers: [entry('planetscale', setup)] } };
    }
    if (method === 'GET' && path === '/api/connections/ps-1') {
      return { status: 200, body: detail };
    }
    if (method === 'POST' && path === '/api/connections/ps-1/rotate') {
      return { status: 200, body: { message: 'Replaced the credential.', connection: detail } };
    }
    return previous(request);
  };
  const env = { PLANETSCALE_PASSWORD: 'ps-SECRET-0123456789' };
  const flag = await json(
    ['connections', 'rotate', 'ps-1', '--engine', 'vitess', '--ssh-via', 'none'],
    env
  );
  assert.equal(flag.code, 0, flag.stdout + flag.stderr);
  const spelled = await json(
    ['connections', 'rotate', 'ps-1', '--engine', 'vitess', '--field', 'ssh_via=none'],
    env
  );
  assert.equal(spelled.code, 0, spelled.stderr);
  assert.deepEqual(rotations().slice(-2), [
    { fields: { engine: 'vitess', ssh_via: 'none', password: 'ps-SECRET-0123456789' } },
    { fields: { engine: 'vitess', ssh_via: 'none', password: 'ps-SECRET-0123456789' } },
  ]);
  // The tunnel's own settings stay out for Vitess.
  const host = await json(
    ['connections', 'rotate', 'ps-1', '--engine', 'vitess', '--ssh-host', 'b.example.com'],
    env
  );
  assert.equal(host.code, 2, host.stderr);
});
