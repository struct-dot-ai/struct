/** `struct settings connections-access` and `struct settings observability` against a local API fixture (built CLI, no terminal). */
import assert from 'node:assert/strict';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

let struct;
let home;

const TOKEN = 'at-agent';
const POLICY = '/api/settings/connections/access-policy';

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

test('connections-access get reads the policy and this login’s access from /api/me', async () => {
  struct.state.connectionsAccess = { restrictedToAdmins: true, canManage: true };

  const json = await run(['settings', 'connections-access', 'get', '--json']);
  assert.equal(json.code, 0);
  assert.equal(json.lines.length, 1);
  assert.deepEqual(JSON.parse(json.stdout), {
    restrictedToAdmins: true,
    canManage: true,
    role: 'admin',
    permission: 'admin',
  });

  struct.state.connectionsAccess = { restrictedToAdmins: false, canManage: true };
  const text = await run(['settings', 'connections-access', 'get']);
  assert.equal(text.code, 0);
  assert.equal(
    text.stdout,
    'Restrict connections to admins: off\nEvery member can add, change or remove connections.\nWorkspace policy: connection management allowed (role: admin).\n'
  );
});

test('connections-access set sends the typed body and prints the saved policy', async () => {
  const bodies = [];
  struct.state.api = async ({ method, path, body, grant }) => {
    if (method !== 'PUT' || path !== POLICY || !grant) return undefined;
    bodies.push(body);
    return { body: { restrictConnectionsToAdmins: body.restrictConnectionsToAdmins } };
  };

  const on = await run(['settings', 'connections-access', 'set', '--admins-only=true', '--json']);
  assert.equal(on.code, 0);
  assert.deepEqual(JSON.parse(on.stdout), { restrictedToAdmins: true });

  const off = await run(['settings', 'connections-access', 'set', '--admins-only', 'false']);
  assert.equal(off.code, 0);
  assert.equal(off.stdout, 'Restrict connections to admins: off\n');
  assert.match(off.stderr, /Every member can add, change or remove connections\./);
  assert.deepEqual(bodies, [
    { restrictConnectionsToAdmins: true },
    { restrictConnectionsToAdmins: false },
  ]);
});

test('connections-access set: a member is refused by the server, and a bad value never reaches it', async () => {
  let calls = 0;
  struct.state.api = async ({ method, path }) => {
    if (method !== 'PUT' || path !== POLICY) return undefined;
    calls += 1;
    return { status: 403, body: { detail: "Forbidden: requires role 'admin'" } };
  };
  const refused = await run([
    'settings',
    'connections-access',
    'set',
    '--admins-only=true',
    '--json',
  ]);
  assert.equal(refused.code, 1);
  assert.deepEqual(JSON.parse(refused.stdout).error, {
    code: 'forbidden',
    message: "Forbidden: requires role 'admin'",
  });

  const bad = await run(['settings', 'connections-access', 'set', '--admins-only=yes', '--json']);
  assert.equal(bad.code, 2);
  const missing = await run(['settings', 'connections-access', 'set', '--json']);
  assert.equal(missing.code, 2);
  assert.equal(calls, 1);
});

test('settings observability subcommand is removed', async () => {
  const removed = await run(['settings', 'observability', '--json']);
  assert.equal(removed.code, 2);
});
