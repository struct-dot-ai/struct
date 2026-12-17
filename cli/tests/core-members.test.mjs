/**
 * Self-hosted `struct setup admin` and `struct members …` against a stand-in Struct server that
 * answers the accounts routes as the Rust server does. The built CLI runs as a real process with
 * an isolated HOME and piped stdio; the key goes in STRUCT_TOKEN.
 */
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import http from 'node:http';
import { fileURLToPath } from 'node:url';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, tempHome } from './helpers/fixture.mjs';

const cli = fileURLToPath(new URL('../dist/index.js', import.meta.url));
const KEY = 'ak-synthetic-test-key';
const NOW = '2026-12-17T10:00:00Z';
const ADA = { userId: 'user_0a', email: 'ada@example.com', name: 'Ada', role: 'admin', joinedAt: NOW };
const GRACE = { userId: 'user_0b', email: 'grace@example.com', name: null, role: 'member', joinedAt: NOW };

let home;
let server;

beforeEach(async () => {
  home = await tempHome();
});

afterEach(async () => {
  if (server) {
    server.closeAllConnections();
    await new Promise((resolve) => server.close(resolve));
    server = null;
  }
  await removeHome(home);
});

/** A stand-in that records each request and answers from `routes`, keyed by "METHOD path". */
async function serve(routes) {
  const requests = [];
  server = http.createServer(async (req, res) => {
    let text = '';
    for await (const chunk of req) text += chunk;
    const url = new URL(req.url, 'http://127.0.0.1');
    const body = text ? JSON.parse(text) : undefined;
    requests.push({ method: req.method, path: url.pathname, body, auth: req.headers.authorization });
    const route = routes[`${req.method} ${url.pathname}`];
    const [status, answer] = route ? route(body) : [404, { detail: 'Not Found' }];
    res.writeHead(status, { 'content-type': 'application/json' });
    res.end(JSON.stringify(answer));
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return { origin: `http://127.0.0.1:${server.address().port}`, requests };
}

async function run(origin, args, stdin = '') {
  const env = { ...process.env, HOME: home, NO_COLOR: '1', NO_PROXY: '127.0.0.1,localhost' };
  delete env.STRUCT_PROFILE;
  Object.assign(env, {
    STRUCT_API_URL: origin,
    STRUCT_TOKEN: KEY,
    STRUCT_MODE: 'self-hosted',
    STRUCT_TOKEN_MODE: 'self-hosted',
    STRUCT_TOKEN_ORIGIN: origin,
  });
  const child = spawn(process.execPath, [cli, ...args], { cwd: home, env, stdio: ['pipe', 'pipe', 'pipe'] });
  child.stdin.end(stdin);
  let stdout = '';
  let stderr = '';
  child.stdout.on('data', (chunk) => (stdout += chunk));
  child.stderr.on('data', (chunk) => (stderr += chunk));
  const [code] = await once(child, 'close');
  const last = stdout.split('\n').filter(Boolean).at(-1);
  let data = null;
  try {
    data = last ? JSON.parse(last) : null;
  } catch {
    // text output
  }
  return { code, stdout, stderr, data };
}

test('setup admin sends the password from stdin once and never prints it', async () => {
  const password = 'a long synthetic passphrase';
  const struct = await serve({
    'POST /api/auth/setup': (body) => [
      201,
      { user: { ...ADA, email: body.email }, csrfToken: 'csrf', expiresAt: NOW },
    ],
  });
  const made = await run(
    struct.origin,
    ['setup', 'admin', '--email', 'ada@example.com', '--name', 'Ada', '--password-stdin'],
    password + '\n'
  );
  assert.equal(made.code, 0, made.stderr);
  assert.deepEqual(struct.requests[0].body, { email: 'ada@example.com', name: 'Ada', password });
  assert.equal(struct.requests[0].auth, `Bearer ${KEY}`);
  assert.doesNotMatch(made.stdout + made.stderr, /synthetic passphrase/);
  assert.match(made.stdout, /first admin/);

  const short = await run(
    struct.origin,
    ['setup', 'admin', '--email', 'ada@example.com', '--password-stdin', '--json'],
    'too short'
  );
  assert.equal(short.code, 2);
  assert.equal(short.data.error.code, 'invalid_password');
  assert.equal(struct.requests.length, 1, 'a short password is never sent');

  const noPrompt = await run(struct.origin, ['setup', 'admin', '--email', 'ada@example.com', '--json']);
  assert.equal(noPrompt.code, 2);
  assert.equal(noPrompt.data.error.code, 'prompt_required');
});

test('members commands call the accounts routes and resolve a person by email', async () => {
  const invitation = {
    id: 'inv_01',
    email: 'grace@example.com',
    role: 'member',
    status: 'pending',
    createdAt: NOW,
    expiresAt: '2026-12-24T10:00:00Z',
  };
  const struct = await serve({
    'GET /api/members': () => [200, { members: [ADA, GRACE] }],
    'POST /api/members/invitations': () => [
      201,
      { ...invitation, url: 'https://struct.example.com/join#token=synthetic', token: 'synthetic' },
    ],
    'GET /api/members/invitations': () => [200, { invitations: [invitation] }],
    'DELETE /api/members/invitations/inv_01': () => [200, { ...invitation, status: 'revoked' }],
    'PATCH /api/members/user_0b': (body) => [200, { ...GRACE, role: body.role }],
    'DELETE /api/members/user_0b': () => [200, { userId: 'user_0b', removed: true }],
    'POST /api/members/user_0b/password-reset': () => [
      201,
      { ...invitation, url: 'https://struct.example.com/reset-password#token=synthetic', token: 'synthetic' },
    ],
    'DELETE /api/members/user_0a': () => [
      409,
      { detail: { code: 'last_admin', message: 'Struct needs at least one admin. Make someone else admin first.' } },
    ],
  });
  const list = await run(struct.origin, ['members', 'list']);
  assert.equal(list.code, 0, list.stderr);
  assert.match(list.stdout, /admin\s+user_0a\s+ada@example.com\s+\(Ada\)/);

  const invite = await run(struct.origin, ['members', 'invite', 'grace@example.com', '--role', 'member']);
  assert.equal(invite.code, 0, invite.stderr);
  assert.equal(invite.stdout.trim(), 'https://struct.example.com/join#token=synthetic');
  assert.match(invite.stderr, /privately/);
  assert.deepEqual(struct.requests.at(-1).body, { email: 'grace@example.com', role: 'member' });

  const pending = await run(struct.origin, ['members', 'invites', 'list', '--json']);
  assert.equal(pending.data.invitations[0].id, 'inv_01');
  const revoked = await run(struct.origin, ['members', 'invites', 'revoke', 'inv_01', '--json']);
  assert.equal(revoked.data.status, 'revoked');
  const badId = await run(struct.origin, ['members', 'invites', 'revoke', 'orginv_x', '--json']);
  assert.equal(badId.code, 2);

  const promoted = await run(struct.origin, ['members', 'set-role', 'Grace@example.com', 'admin', '--json']);
  assert.equal(promoted.code, 0, promoted.stderr);
  assert.equal(struct.requests.at(-1).path, '/api/members/user_0b');
  assert.deepEqual(struct.requests.at(-1).body, { role: 'admin' });

  const reset = await run(struct.origin, ['members', 'reset-password', 'user_0b']);
  assert.equal(reset.stdout.trim(), 'https://struct.example.com/reset-password#token=synthetic');

  const unconfirmed = await run(struct.origin, ['members', 'remove', 'user_0b', '--json']);
  assert.equal(unconfirmed.data.error.code, 'confirmation_required');
  const removed = await run(struct.origin, ['members', 'remove', 'user_0b', '--yes', '--json']);
  assert.deepEqual(removed.data, { userId: 'user_0b', removed: true });
  const last = await run(struct.origin, ['members', 'remove', 'ada@example.com', '--yes', '--json']);
  assert.equal(last.code, 1);
  assert.equal(last.data.error.code, 'last_admin');

  const nobody = await run(struct.origin, ['members', 'remove', 'nobody@example.com', '--yes', '--json']);
  assert.equal(nobody.data.error.code, 'member_not_found');
});
