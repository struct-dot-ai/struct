/** `struct members list` against a local API fixture (built CLI, no terminal). */
import assert from 'node:assert/strict';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

let struct;
let home;

const TOKEN = 'at-agent';
const MEMBERS = [
  {
    userId: 'user_c',
    email: 'c@acme.test',
    name: 'Cy Admin',
    role: 'admin',
    joinedAt: '2026-10-01T00:00:00Z',
  },
  { userId: 'user_b', email: 'b@acme.test', name: null, role: 'member', joinedAt: null },
];

beforeEach(async () => {
  struct = await startStruct();
  struct.state.envTokens = { [TOKEN]: 't-acme' };
  home = await tempHome();
});

afterEach(async () => {
  await struct.close();
  await removeHome(home);
});

const run = (args) => runCli(args, { home, server: struct.origin(), env: { STRUCT_TOKEN: TOKEN } });

test('members list prints the members as JSON, and one row each for people', async () => {
  struct.state.api = async ({ method, path, grant }) =>
    method === 'GET' && path === '/api/members' && grant
      ? { body: { members: MEMBERS } }
      : undefined;

  const json = await run(['members', 'list', '--json']);
  assert.equal(json.code, 0);
  assert.equal(json.lines.length, 1);
  assert.deepEqual(JSON.parse(json.stdout), { members: MEMBERS });

  const text = await run(['members', 'list']);
  assert.equal(text.code, 0);
  assert.equal(text.stdout, 'admin   c@acme.test  (Cy Admin)\nmember  b@acme.test\n');
});

test('members list reports a refusal with a stable code', async () => {
  struct.state.api = async () => ({
    status: 403,
    body: { detail: 'Forbidden: tenant membership required' },
  });
  const { code, stdout } = await run(['members', 'list', '--json']);
  assert.equal(code, 1);
  assert.deepEqual(JSON.parse(stdout).error, {
    code: 'forbidden',
    message: 'Forbidden: tenant membership required',
  });
});

// ── invite, invites, set-role, remove (workspace admins with the admin permission) ──────────

const INVITATION = {
  id: 'orginv_1',
  email: 'new@example.com',
  role: 'member',
  status: 'pending',
  createdAt: '2026-10-25T09:00:00Z',
  expiresAt: null,
};

/** A fake members API: records every request and answers like Struct. */
function membersApi(overrides = {}) {
  const calls = [];
  struct.state.api = async ({ method, path, body, grant }) => {
    if (!grant) return undefined;
    calls.push({ method, path, body });
    const key = `${method} ${path}`;
    if (overrides[key]) return overrides[key];
    if (key === 'GET /api/members') return { body: { members: MEMBERS } };
    if (key === 'POST /api/members/invitations')
      return { status: 201, body: { ...INVITATION, email: body.email, role: body.role } };
    if (key === 'GET /api/members/invitations') return { body: { invitations: [INVITATION] } };
    if (key === 'DELETE /api/members/invitations/orginv_1')
      return { body: { ...INVITATION, status: 'revoked' } };
    if (method === 'PATCH' && path.startsWith('/api/members/user_'))
      return { body: { ...MEMBERS[1], userId: path.split('/').at(-1), role: body.role } };
    if (method === 'DELETE' && path.startsWith('/api/members/user_'))
      return { body: { userId: path.split('/').at(-1), removed: true } };
    return undefined;
  };
  return calls;
}

test('members invite sends the email and role, and prints the invitation', async () => {
  const calls = membersApi();
  const json = await run(['members', 'invite', 'new@example.com', '--role', 'admin', '--json']);
  assert.equal(json.code, 0);
  assert.deepEqual(JSON.parse(json.stdout), { ...INVITATION, role: 'admin' });
  assert.deepEqual(calls, [
    {
      method: 'POST',
      path: '/api/members/invitations',
      body: { email: 'new@example.com', role: 'admin' },
    },
  ]);

  const text = await run(['members', 'invite', 'new@example.com', '--role', 'member']);
  assert.equal(text.code, 0);
  assert.equal(text.stdout, 'Invited new@example.com as member. Invitation: orginv_1\n');
  assert.match(text.stderr, /emailed them a link/);
  assert.match(text.stderr, /Any earlier invitation to this address no longer works\./);
});

test('members invite checks its input before sending anything', async () => {
  const calls = membersApi();
  const noRole = await run(['members', 'invite', 'new@example.com', '--json']);
  const badRole = await run(['members', 'invite', 'new@example.com', '--role', 'owner', '--json']);
  const badEmail = await run(['members', 'invite', 'not-an-email', '--role', 'member', '--json']);
  assert.equal(noRole.code, 2);
  assert.equal(badRole.code, 2);
  assert.equal(badEmail.code, 2);
  assert.equal(JSON.parse(badEmail.stdout).error.code, 'usage_error');
  assert.deepEqual(calls, []);
});

test('members invites list and revoke', async () => {
  const calls = membersApi();
  const listed = await run(['members', 'invites', 'list']);
  assert.equal(listed.code, 0);
  assert.equal(listed.stdout, 'orginv_1  member  new@example.com  sent 2026-10-25 09:00 UTC\n');

  const revoked = await run(['members', 'invites', 'revoke', 'orginv_1', '--json']);
  assert.equal(revoked.code, 0);
  assert.equal(JSON.parse(revoked.stdout).status, 'revoked');

  const bad = await run(['members', 'invites', 'revoke', '../members/user_b', '--json']);
  assert.equal(bad.code, 2);
  assert.deepEqual(
    calls.map((call) => `${call.method} ${call.path}`),
    ['GET /api/members/invitations', 'DELETE /api/members/invitations/orginv_1']
  );
});

test('members set-role takes a user id or an email address it looks up', async () => {
  const calls = membersApi();
  const byEmail = await run(['members', 'set-role', 'B@acme.test', 'admin', '--json']);
  assert.equal(byEmail.code, 0);
  assert.equal(JSON.parse(byEmail.stdout).role, 'admin');
  const byId = await run(['members', 'set-role', 'user_c', 'member']);
  assert.equal(byId.code, 0);
  assert.equal(byId.stdout, 'b@acme.test is now a member.\n');
  const unknown = await run(['members', 'set-role', 'nobody@acme.test', 'admin', '--json']);
  assert.equal(unknown.code, 1);
  assert.equal(JSON.parse(unknown.stdout).error.code, 'member_not_found');
  const badRole = await run(['members', 'set-role', 'user_c', 'owner', '--json']);
  assert.equal(badRole.code, 2);
  assert.deepEqual(calls, [
    { method: 'GET', path: '/api/members', body: undefined },
    { method: 'PATCH', path: '/api/members/user_b', body: { role: 'admin' } },
    { method: 'PATCH', path: '/api/members/user_c', body: { role: 'member' } },
    { method: 'GET', path: '/api/members', body: undefined },
  ]);
});

test('members remove needs --yes without a terminal', async () => {
  const calls = membersApi();
  const unconfirmed = await run(['members', 'remove', 'user_b', '--json']);
  assert.equal(unconfirmed.code, 2);
  assert.equal(JSON.parse(unconfirmed.stdout).error.code, 'confirmation_required');
  const removed = await run(['members', 'remove', 'user_b', '--yes', '--json']);
  assert.equal(removed.code, 0);
  assert.deepEqual(JSON.parse(removed.stdout), { userId: 'user_b', removed: true });
  assert.deepEqual(
    calls.map((call) => `${call.method} ${call.path}`),
    ['DELETE /api/members/user_b']
  );
});

test("member changes keep Struct's refusal codes; a login without the admin permission is exit 4", async () => {
  membersApi({
    'DELETE /api/members/user_c': {
      status: 409,
      body: { detail: { code: 'last_admin', message: 'A workspace needs at least one admin.' } },
    },
    'POST /api/members/invitations': {
      status: 403,
      body: { detail: { code: 'admin_login_required', message: 'needs the admin permission' } },
    },
  });
  const last = await run(['members', 'remove', 'user_c', '--yes', '--json']);
  assert.equal(last.code, 1);
  assert.deepEqual(JSON.parse(last.stdout).error, {
    code: 'last_admin',
    message: 'A workspace needs at least one admin.',
  });
  const plain = await run(['members', 'invite', 'new@example.com', '--role', 'member', '--json']);
  assert.equal(plain.code, 4);
  const error = JSON.parse(plain.stdout).error;
  assert.equal(error.code, 'admin_login_required');
  assert.match(error.message, /member management/);
  assert.match(error.message, /STRUCT_TOKEN/);
});

test('a member change waits for the whole server budget, is sent once, and an unanswered one is reported as unknown', async () => {
  process.env.NO_PROXY = '127.0.0.1,localhost';
  const { API_CONFIG, TIMEOUTS } = await import('../dist/constants.js');
  const { membersRemoveCommand, membersInviteCommand } =
    await import('../dist/commands/members.js');
  // Struct may wait 10 s for the members lock, then 15 s to check the caller's role in Clerk,
  // 15 s for the Clerk write and 15 s to read it back (an invitation takes no lock).
  assert.equal(TIMEOUTS.MEMBER_CHANGE_MS, 85_000);
  assert.ok(TIMEOUTS.MEMBER_CHANGE_MS >= 10_000 + 3 * 15_000);

  let removals = 0;
  let invites = 0;
  struct.state.api = async ({ method, path }) => {
    if (method === 'DELETE' && path === '/api/members/user_b') {
      removals += 1;
      await new Promise((resolve) => setTimeout(resolve, 300)); // the server's reconciliation
      return { body: { userId: 'user_b', removed: true } };
    }
    if (method === 'POST' && path === '/api/members/invitations') {
      invites += 1;
      return { status: 502, body: { detail: 'Bad Gateway' } }; // a proxy, not Struct
    }
    return undefined;
  };
  const saved = {
    url: API_CONFIG.BASE_URL,
    token: process.env.STRUCT_TOKEN,
    request: TIMEOUTS.DEFAULT_REQUEST_MS,
    change: TIMEOUTS.MEMBER_CHANGE_MS,
  };
  const log = console.log;
  const error = console.error;
  API_CONFIG.BASE_URL = struct.origin();
  process.env.STRUCT_TOKEN = TOKEN;
  // Scaled down: the reconciliation (300 ms) outlasts the default timeout but not the change's.
  TIMEOUTS.DEFAULT_REQUEST_MS = 100;
  TIMEOUTS.MEMBER_CHANGE_MS = 3000;
  console.log = () => {};
  console.error = () => {};
  try {
    await membersRemoveCommand('user_b', { yes: true });
    assert.equal(removals, 1);

    // No answer within the change's own timeout: it may have been made. Reported once, not resent.
    removals = 0;
    TIMEOUTS.MEMBER_CHANGE_MS = 100;
    await assert.rejects(membersRemoveCommand('user_b', { yes: true }), (err) => {
      assert.equal(err.code, 'outcome_unknown');
      assert.match(err.message, /may or may not have been made/);
      assert.match(err.message, /struct members list/);
      return true;
    });
    assert.equal(removals, 1);

    // An untyped 5xx is just as unclear; the invitation check is named.
    await assert.rejects(membersInviteCommand('new@example.com', { role: 'member' }), (err) => {
      assert.equal(err.code, 'outcome_unknown');
      assert.match(err.message, /struct members invites list/);
      return true;
    });
    assert.equal(invites, 1);
  } finally {
    console.log = log;
    console.error = error;
    API_CONFIG.BASE_URL = saved.url;
    if (saved.token === undefined) delete process.env.STRUCT_TOKEN;
    else process.env.STRUCT_TOKEN = saved.token;
    TIMEOUTS.DEFAULT_REQUEST_MS = saved.request;
    TIMEOUTS.MEMBER_CHANGE_MS = saved.change;
  }
});
