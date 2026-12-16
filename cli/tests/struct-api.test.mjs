/** Generated API client bundling, request authentication and runtime helpers. */
import assert from 'node:assert/strict';
import { once } from 'node:events';
import { mkdtemp, rm } from 'node:fs/promises';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { afterEach, beforeEach, mock, test } from 'node:test';

process.env.NO_PROXY = '127.0.0.1,localhost';
const { getCurrentTenant } = await import('../dist/api/struct-api.js');
const { withFileLock } = await import('../dist/config/files.js');
const { ProfileStore, currentOrigin } = await import('../dist/config/profiles.js');
const { API_CONFIG } = await import('../dist/constants.js');
const { CliError, ExitCode, promptsDisabled, canPrompt, reportError, setJsonOutput } =
  await import('../dist/cli/runtime.js');

let home;
let requests;
let server;
let respond;

beforeEach(async () => {
  home = await mkdtemp(path.join(os.tmpdir(), 'struct-cli-api-'));
  mock.method(os, 'homedir', () => home);
  requests = [];
  respond = (_req, res) => res.end(JSON.stringify({ id: 'tenant-fixture' }));
  server = http.createServer((req, res) => {
    requests.push({ url: req.url, authorization: req.headers.authorization });
    res.setHeader('Content-Type', 'application/json');
    respond(req, res);
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  API_CONFIG.BASE_URL = `http://127.0.0.1:${server.address().port}`;
});

afterEach(async () => {
  mock.restoreAll();
  setJsonOutput(false);
  server.closeAllConnections();
  await new Promise((resolve) => server.close(resolve));
  await rm(home, { recursive: true, force: true });
});

async function saveLogin(credentials) {
  // Profiles are bound to the currently configured server origin.
  const store = new ProfileStore();
  await store.save({
    version: 2,
    serverOrigin: currentOrigin(),
    workspace: { id: 'tenant-fixture', name: 'Fixture' },
    source: 'oauth',
    savedAt: Date.now(),
    ...credentials,
  });
  await store.select('tenant-fixture');
}

test('generated operation uses the saved login against the configured /api base', async () => {
  await saveLogin({ accessToken: 'api-fixture', expiresAt: Date.now() + 3600000 });
  assert.deepEqual(await getCurrentTenant(), { id: 'tenant-fixture' });
  assert.deepEqual(requests, [{ url: '/api/tenant/me', authorization: 'Bearer api-fixture' }]);
});

test('a login saved for another server is never sent to the configured server', async () => {
  await saveLogin({ accessToken: 'api-fixture', expiresAt: Date.now() + 3600000 });
  // Same listener, different origin: the saved login must not be used.
  API_CONFIG.BASE_URL = API_CONFIG.BASE_URL.replace('127.0.0.1', 'localhost');
  await assert.rejects(getCurrentTenant(), (error) => error.exitCode === ExitCode.AuthRequired);
  assert.equal(requests.length, 0);
});

test('a rejected login (HTTP 401) is auth-required; server errors pass through', async () => {
  await saveLogin({ accessToken: 'revoked', expiresAt: Date.now() + 3600000 });
  respond = (_req, res) => {
    res.statusCode = 401;
    res.end('{}');
  };
  await assert.rejects(getCurrentTenant(), (error) => {
    assert.ok(error instanceof CliError);
    assert.equal(error.code, 'auth_required');
    assert.equal(error.exitCode, ExitCode.AuthRequired);
    return true;
  });
  respond = (_req, res) => {
    res.statusCode = 500;
    res.end('{}');
  };
  await assert.rejects(getCurrentTenant(), (error) => {
    assert.ok(!(error instanceof CliError));
    assert.equal(error.response?.status, 500);
    return true;
  });
});

test('missing login is an auth-required error without a request', async () => {
  await assert.rejects(getCurrentTenant(), (error) => {
    assert.ok(error instanceof CliError);
    assert.equal(error.code, 'auth_required');
    assert.equal(error.exitCode, ExitCode.AuthRequired);
    return true;
  });
  assert.equal(requests.length, 0);
});

/** Answer the token endpoint with `token`, and tenant lookups with the fixture tenant. */
function tokenEndpoint(token) {
  respond = (req, res) => {
    if (req.url === '/api/oauth/token') {
      res.statusCode = token.status;
      res.end(JSON.stringify(token.body));
    } else {
      res.end(JSON.stringify({ id: 'tenant-fixture' }));
    }
  };
}

/** The saved login as written on disk, and its state. */
const savedLogin = () => new ProfileStore().loadLogin('tenant-fixture');

const expiringLogin = (expiresAt) => ({
  accessToken: 'api-fixture',
  refreshToken: 'api-refresh',
  expiresAt,
});

// A 5xx may follow the consumption of the token: the login stays renewing (the next command
// resends the same token). An error answer below 500 shows it unspent: it stays active.
for (const [name, token, state] of [
  ['HTTP 503', { status: 503, body: {} }, 'renewing'],
  ['HTTP 500 server_error', { status: 500, body: { error: 'server_error' } }, 'renewing'],
  ['HTTP 400 invalid_request', { status: 400, body: { error: 'invalid_request' } }, 'active'],
]) {
  test(`a refresh failing with ${name} keeps the saved login (${state})`, async () => {
    tokenEndpoint(token);
    // Still valid for two minutes: the request proceeds with the current token.
    await saveLogin(expiringLogin(Date.now() + 120000));
    assert.deepEqual(await getCurrentTenant(), { id: 'tenant-fixture' });
    assert.equal(requests.at(-1).authorization, 'Bearer api-fixture');
    assert.equal((await savedLogin())?.saved.refreshToken, 'api-refresh');
    assert.equal((await savedLogin())?.state.kind, state);

    // Already expired: the command fails (exit 1, not auth-required) and keeps the login.
    await saveLogin(expiringLogin(Date.now() - 1000));
    await assert.rejects(getCurrentTenant(), (error) => {
      assert.ok(error instanceof CliError);
      assert.equal(error.code, 'refresh_failed');
      assert.equal(error.exitCode, ExitCode.Error);
      return true;
    });
    assert.equal((await savedLogin())?.saved.refreshToken, 'api-refresh');
    assert.equal((await savedLogin())?.state.kind, state);
  });
}

test('a refresh that cannot reach the server keeps the saved login', async () => {
  await saveLogin(expiringLogin(Date.now() - 1000));
  server.closeAllConnections();
  await new Promise((resolve) => server.close(resolve));
  await assert.rejects(getCurrentTenant(), (error) => error.code === 'refresh_failed');
  // Nothing was sent (connection refused), so the token is unspent and the login active.
  assert.equal((await savedLogin())?.profile.refreshToken, 'api-refresh');
  assert.equal((await savedLogin())?.state.kind, 'active');
  server.listen(0, '127.0.0.1'); // afterEach closes it again
  await once(server, 'listening');
});

for (const status of [400, 401]) {
  test(`a refresh rejected with invalid_grant (HTTP ${status}) removes the saved login and asks to log in`, async () => {
    tokenEndpoint({ status, body: { error: 'invalid_grant' } });
    await saveLogin(expiringLogin(Date.now() + 120000));
    await assert.rejects(getCurrentTenant(), (error) => {
      assert.ok(error instanceof CliError);
      assert.equal(error.code, 'auth_required');
      assert.equal(error.exitCode, ExitCode.AuthRequired);
      assert.match(error.message, /struct login/);
      return true;
    });
    assert.equal(await savedLogin(), null);
    assert.ok(!requests.some((r) => r.url === '/api/tenant/me'));
  });
}

test('generated requests never follow redirects with saved credentials', async () => {
  const forwarded = [];
  const other = http.createServer((req, res) => {
    forwarded.push(req.headers.authorization);
    res.end('{}');
  });
  other.listen(0, '127.0.0.1');
  await once(other, 'listening');
  try {
    respond = (_req, res) => {
      res.writeHead(302, { Location: `http://127.0.0.1:${other.address().port}/api/tenant/me` });
      res.end();
    };
    await saveLogin({ accessToken: 'api-fixture', expiresAt: Date.now() + 3600000 });
    await assert.rejects(getCurrentTenant());
    assert.deepEqual(forwarded, []);
  } finally {
    other.closeAllConnections();
    await new Promise((resolve) => other.close(resolve));
  }
});

test('STRUCT_PROMPT_DISABLED accepts common truthy values only', () => {
  for (const value of ['1', 'true', 'yes', 'TRUE']) {
    assert.equal(promptsDisabled({ STRUCT_PROMPT_DISABLED: value }), true, value);
  }
  for (const value of [undefined, '', '0', 'false', ' ']) {
    assert.equal(promptsDisabled({ STRUCT_PROMPT_DISABLED: value }), false, String(value));
  }
});

test('prompts require a terminal on stdin and stdout and no opt-out', () => {
  const original = [process.stdin.isTTY, process.stdout.isTTY, process.env.STRUCT_PROMPT_DISABLED];
  try {
    delete process.env.STRUCT_PROMPT_DISABLED;
    for (const [stdin, stdout, expected] of [
      [true, true, true],
      [true, false, false],
      [false, true, false],
    ]) {
      process.stdin.isTTY = stdin;
      process.stdout.isTTY = stdout;
      assert.equal(canPrompt(), expected);
    }
    process.env.STRUCT_PROMPT_DISABLED = '1';
    assert.equal(canPrompt(), false);
  } finally {
    [process.stdin.isTTY, process.stdout.isTTY] = original;
    if (original[2] === undefined) delete process.env.STRUCT_PROMPT_DISABLED;
    else process.env.STRUCT_PROMPT_DISABLED = original[2];
  }
});

test('errors map to JSON or plain text and keep their exit code', () => {
  const stdout = [];
  const stderr = [];
  mock.method(console, 'log', (value) => stdout.push(value));
  mock.method(console, 'error', (value) => stderr.push(value));
  setJsonOutput(true);
  assert.equal(reportError(new CliError('auth_required', 'Log in', ExitCode.AuthRequired)), 4);
  assert.equal(reportError(new Error('boom')), 1);
  assert.deepEqual(
    stdout.map((line) => JSON.parse(line)),
    [
      { error: { code: 'auth_required', message: 'Log in' } },
      { error: { code: 'error', message: 'boom' } },
    ]
  );
  setJsonOutput(false);
  assert.equal(reportError(new Error('plain')), 1);
  assert.equal(stdout.length, 2);
  assert.match(stderr.at(-1), /Error: plain/);
});

test('a lock left by a process that exited is taken over', async () => {
  const { writeFile, mkdir } = await import('node:fs/promises');
  const lock = path.join(home, 'locks', 'profile.lock');
  await mkdir(lock, { recursive: true });
  // PID 2**22 + 1 is above Linux's pid_max default, so no such process exists.
  await writeFile(
    path.join(lock, 'owner-token'),
    JSON.stringify({ pid: 4194305, host: os.hostname() })
  );
  assert.equal(await withFileLock(lock, async () => 'ran'), 'ran');
});

test('profiles with a tampered origin or workspace are ignored', async () => {
  const { readFile, writeFile } = await import('node:fs/promises');
  await saveLogin({ accessToken: 'api-fixture', expiresAt: Date.now() + 3600000 });
  const store = new ProfileStore();
  const file = store.profilePath('tenant-fixture');
  const saved = JSON.parse(await readFile(file, 'utf8'));
  await writeFile(file, JSON.stringify({ ...saved, workspace: { id: 'other-tenant' } }));
  assert.equal(await store.load('tenant-fixture'), null);
  assert.deepEqual(await store.list(), []);
  await assert.rejects(getCurrentTenant(), (error) => error.exitCode === ExitCode.AuthRequired);
  assert.equal(requests.length, 0);
});
