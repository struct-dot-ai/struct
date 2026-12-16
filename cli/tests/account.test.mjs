/** Workspace profiles, whoami, logout revocation, STRUCT_TOKEN and safe refresh (built CLI). */
import assert from 'node:assert/strict';
import { mkdir, readdir, readFile, stat, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { afterEach, beforeEach, test } from 'node:test';
import {
  loginApproving,
  removeHome,
  runCli,
  startCli,
  startStruct,
  tempHome,
} from './helpers/fixture.mjs';

let struct;
let home;

beforeEach(async () => {
  struct = await startStruct();
  home = await tempHome();
});

afterEach(async () => {
  await struct.close();
  await removeHome(home);
});

const opts = (extra = {}) => ({ home, server: struct.origin(), ...extra });
const profilesDir = () => path.join(home, '.struct', 'profiles');

async function loginTo(workspace) {
  struct.state.approve = workspace;
  const name = struct.state.workspaces[workspace].name;
  const output = await loginApproving(['--no-browser', '--org', name], opts());
  assert.equal(output.code, 0, output.stderr);
  return JSON.parse(output.lines.at(-1));
}

async function readProfile(configPath) {
  return JSON.parse(await readFile(configPath, 'utf8'));
}

async function editProfile(configPath, changes) {
  const profile = await readProfile(configPath);
  await writeFile(configPath, JSON.stringify({ ...profile, ...changes }), { mode: 0o600 });
}

async function json(args, extra) {
  const output = await runCli([...args, '--json'], opts(extra));
  return { ...output, data: output.stdout ? JSON.parse(output.stdout) : null };
}

test('whoami shows user, workspace and role; exits 4 when not logged in', async () => {
  const missing = await json(['whoami']);
  assert.equal(missing.code, 4);
  assert.equal(missing.data.error.code, 'auth_required');

  await loginTo('t-acme');
  const { code, data } = await json(['whoami']);
  assert.equal(code, 0);
  assert.equal(data.source, 'saved_login');
  assert.equal(data.server, struct.origin());
  assert.equal(data.user.email, 'agent@struct.ai');
  assert.deepEqual(data.workspace, { id: 't-acme', name: 'Acme' });
  assert.equal(data.role, 'admin');
  assert.equal(data.activated, true);

  const human = await runCli(['whoami'], opts());
  assert.equal(human.code, 0);
  assert.match(human.stdout, /as agent@struct\.ai\nWorkspace: Acme \(t-acme\)\nRole: admin/);
});

test('orgs list/switch: one profile per workspace, switch selects without a new login', async () => {
  await loginTo('t-acme');
  await loginTo('t-demo');
  assert.equal((await readdir(profilesDir())).filter((f) => f.endsWith('.json')).length, 2);

  let list = (await json(['orgs', 'list'])).data;
  assert.deepEqual(
    list.workspaces.map(({ id, name, current, saved, status }) => ({
      id,
      name,
      current,
      saved,
      status,
    })),
    [
      { id: 't-acme', name: 'Acme', current: false, saved: true, status: 'ok' },
      { id: 't-demo', name: 'DemoCo', current: true, saved: true, status: 'ok' },
    ]
  );
  const grantsBefore = struct.state.grants.size;
  const switched = await json(['orgs', 'switch', 'acme']);
  assert.equal(switched.code, 0);
  assert.deepEqual(switched.data.workspace, { id: 't-acme', name: 'Acme' });
  assert.equal(struct.state.grants.size, grantsBefore, 'switching reuses the saved grant');
  assert.equal((await json(['whoami'])).data.workspace.id, 't-acme');
  list = (await json(['orgs', 'list'])).data;
  assert.equal(list.workspaces.find((w) => w.current).id, 't-acme');

  const human = await runCli(['orgs', 'list'], opts());
  assert.equal(
    human.stdout,
    '*  Acme    t-acme  admin   agent@struct.ai\n   DemoCo  t-demo  member  agent@struct.ai\n'
  );
});

test('orgs list reports the saved logins and selection left after checking them', async () => {
  await loginTo('t-demo');
  const acme = await loginTo('t-acme'); // selected
  // Acme's login expired and its grant is gone: checking it removes the profile.
  await editProfile(acme.configPath, { expiresAt: Date.now() - 1000 });
  const grantOf = (workspace) =>
    [...struct.state.grants.values()].find((g) => g.workspace === workspace);
  grantOf('t-acme').revoked = true;
  const rows = (data) =>
    data.workspaces.map(({ id, current, saved, status }) => ({ id, current, saved, status }));

  const first = await json(['orgs', 'list']);
  assert.equal(first.code, 0);
  assert.deepEqual(rows(first.data), [{ id: 't-demo', current: true, saved: true, status: 'ok' }]);
  assert.match(first.stderr, /no longer accepts the saved login for Acme/);
  await assert.rejects(stat(acme.configPath), { code: 'ENOENT' });
  assert.equal((await json(['whoami'])).data.workspace.id, 't-demo');

  // A rejected access token (HTTP 401) keeps the file, so the row stays, marked login_required.
  grantOf('t-demo').revoked = true;
  const second = await json(['orgs', 'list']);
  assert.deepEqual(rows(second.data), [
    { id: 't-demo', current: true, saved: true, status: 'login_required' },
  ]);
});

test('a removed login names its workspace id in the command to log in again (two workspaces share a name)', async () => {
  struct.state.workspaces['t-demo'].name = 'Acme';
  const loginById = async (workspace) => {
    struct.state.approve = workspace;
    const output = await loginApproving(['--no-browser', '--org', workspace], opts());
    assert.equal(output.code, 0, output.stderr);
    return JSON.parse(output.lines.at(-1));
  };
  const grantOf = (workspace) =>
    [...struct.state.grants.values()].find((g) => g.workspace === workspace && !g.revoked);
  await loginById('t-demo');
  const acme = await loginById('t-acme'); // selected
  await editProfile(acme.configPath, { expiresAt: Date.now() - 1000 });
  grantOf('t-acme').revoked = true;

  const rejected = await json(['whoami']);
  assert.equal(rejected.code, 4);
  assert.match(
    rejected.data.error.message,
    /`struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ login --org t-acme` to log in again to Acme \(t-acme\)/
  );

  // The suggested command logs in to that workspace again; the other "Acme" is untouched.
  const demoGrant = grantOf('t-demo');
  await loginById('t-acme');
  assert.equal(demoGrant.revoked, false);
  assert.equal((await json(['whoami'])).data.workspace.id, 't-acme');

  // orgs list: the same for a login removed while checking it (same profile file).
  await editProfile(acme.configPath, { expiresAt: Date.now() - 1000 });
  grantOf('t-acme').revoked = true;
  const listed = await json(['orgs', 'list']);
  assert.equal(listed.code, 0);
  assert.match(
    listed.stderr,
    /saved login for Acme \(t-acme\), so it was removed\. Run `struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ login --org t-acme` to log in again\./
  );
  assert.deepEqual(
    listed.data.workspaces.map((w) => w.id),
    ['t-demo']
  );
});

test('orgs list reports a login replaced while it was checked as unavailable, not with the checked answer', async () => {
  const acme = await loginTo('t-acme');
  // A concurrent login replaces Acme's profile while its token is checked.
  struct.state.beforeMe = async () => {
    struct.state.beforeMe = null;
    await editProfile(acme.configPath, {
      loginId: 'another-login',
      accessToken: 'at-other',
      refreshToken: 'rt-other',
      user: { id: 'u2', email: 'other@struct.ai', name: null },
      role: 'member',
    });
  };
  const { code, data } = await json(['orgs', 'list']);
  assert.equal(code, 0);
  const [row] = data.workspaces;
  assert.equal(row.id, 't-acme');
  assert.equal(row.status, 'unavailable');
  assert.equal(row.user, 'other@struct.ai');
  assert.equal(row.role, 'member');
});

test('orgs list keeps reporting a login renewed while it was checked, even one saved without a login id', async () => {
  const acme = await loginTo('t-acme');
  await editProfile(acme.configPath, { expiresAt: Date.now() - 1000, loginId: undefined });
  const { code, data } = await json(['orgs', 'list']);
  assert.equal(code, 0);
  assert.equal(data.workspaces[0].status, 'ok');
  assert.equal(struct.state.refreshCalls, 1);
});

test('orgs list saves a renamed workspace name, so switch and logout find it by that name', async () => {
  const acme = await loginTo('t-acme');
  await loginTo('t-demo');
  struct.state.workspaces['t-acme'].name = 'Acme Labs';
  const tokenBefore = (await readProfile(acme.configPath)).refreshToken;

  const list = (await json(['orgs', 'list'])).data;
  assert.equal(list.workspaces.find((w) => w.id === 't-acme').name, 'Acme Labs');
  const saved = await readProfile(acme.configPath);
  assert.deepEqual(saved.workspace, { id: 't-acme', name: 'Acme Labs' });
  assert.equal(saved.refreshToken, tokenBefore, 'only the name changes');

  const grants = struct.state.grants.size;
  // Under STRUCT_PROMPT_DISABLED a name that is not saved would exit 4 instead of starting a login.
  const switched = await json(['orgs', 'switch', 'acme labs'], {
    env: { STRUCT_PROMPT_DISABLED: '1' },
  });
  assert.equal(switched.code, 0, switched.stdout);
  assert.deepEqual(switched.data.workspace, { id: 't-acme', name: 'Acme Labs' });
  assert.equal(struct.state.grants.size, grants);
  const out = await json(['logout', '--org', 'Acme Labs']);
  assert.equal(out.code, 0, out.stdout);
  assert.deepEqual(
    out.data.workspaces.map((w) => w.id),
    ['t-acme']
  );
});

test('orgs switch to a workspace without a saved login starts login for it', async () => {
  await loginTo('t-acme');
  struct.state.approve = 't-demo';
  const callbacks = [];
  const { code, lines } = await startCli(['orgs', 'switch', 'DemoCo', '--no-browser', '--json'], {
    ...opts(),
    onLine: async (line) => {
      const event = JSON.parse(line);
      if (event.status === 'waiting_for_human') {
        const { approveInBrowser } = await import('./helpers/fixture.mjs');
        callbacks.push(await approveInBrowser(event.url));
      }
    },
  }).done;
  assert.equal(code, 0);
  assert.equal(JSON.parse(lines[0]).workspace, 'DemoCo');
  assert.deepEqual(JSON.parse(lines.at(-1)).workspace, { id: 't-demo', name: 'DemoCo' });
});

test('orgs switch refuses browser approval under STRUCT_PROMPT_DISABLED (exit 4)', async () => {
  const { code, data } = await json(['orgs', 'switch', 'DemoCo'], {
    env: { STRUCT_PROMPT_DISABLED: '1' },
  });
  assert.equal(code, 4);
  assert.match(data.error.message, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ login --org DemoCo/);
});

test('logout revokes only the selected profile; the other workspace keeps working', async () => {
  const acme = await loginTo('t-acme');
  const demo = await loginTo('t-demo');
  const demoToken = (await readProfile(demo.configPath)).accessToken;
  await runCli(['orgs', 'switch', 'Acme'], opts());

  const { code, data } = await json(['logout']);
  assert.equal(code, 0);
  assert.deepEqual(data.workspaces, [{ id: 't-acme', name: 'Acme', revocation: 'revoked' }]);
  const revoke = struct.state.requests.find((r) => r.path === '/api/oauth/revoke');
  assert.equal(revoke.form.client_id, 'struct-cli');
  assert.equal(revoke.authorization, undefined);
  assert.deepEqual(
    struct.activeGrants().map((g) => g.workspace),
    ['t-demo']
  );
  await assert.rejects(stat(acme.configPath), { code: 'ENOENT' });

  // Nothing selected now; the remaining workspace still works after switching.
  assert.equal((await json(['whoami'])).code, 0, 'a single remaining profile is used');
  const demoMe = await fetch(`${struct.origin()}/api/me`, {
    headers: { Authorization: `Bearer ${demoToken}` },
  });
  assert.equal(demoMe.status, 200);
});

test('logout reports a failed server revocation with exit 1 and never claims a remote logout', async () => {
  const acme = await loginTo('t-acme');
  struct.state.revokeStatus = 503;
  const { code, data, stderr } = await json(['logout']);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'revoke_failed');
  assert.match(data.error.message, /stays active on the server/);
  assert.doesNotMatch(stderr, /Struct revoked/);
  assert.equal(struct.activeGrants().length, 1);
  await assert.rejects(stat(acme.configPath), { code: 'ENOENT' });
});

test('logout of a --with-token profile removes it locally without claiming revocation', async () => {
  struct.state.envTokens = { 'provided-token': 't-acme' };
  await runCli(['login', '--with-token'], opts({ stdin: 'provided-token' }));
  const { code, data } = await json(['logout']);
  assert.equal(code, 0);
  assert.equal(data.workspaces[0].revocation, 'not_applicable');
  assert.ok(!struct.state.requests.some((r) => r.path === '/api/oauth/revoke'));
});

test('logout --org and --all, and logout when not logged in is a no-op', async () => {
  await loginTo('t-acme');
  await loginTo('t-demo');
  const one = await json(['logout', '--org', 't-acme']);
  assert.deepEqual(
    one.data.workspaces.map((w) => w.id),
    ['t-acme']
  );
  const unknown = await json(['logout', '--org', 'nope']);
  assert.equal(unknown.code, 2, 'an unknown workspace is a usage error');
  assert.equal(unknown.data.error.code, 'workspace_not_found');
  await loginTo('t-acme');
  const all = await json(['logout', '--all']);
  assert.deepEqual(all.data.workspaces.map((w) => w.id).sort(), ['t-acme', 't-demo']);
  assert.deepEqual(struct.activeGrants(), []);
  const none = await json(['logout']);
  assert.equal(none.code, 0);
  assert.equal(none.data.loggedOut, false);
});

test('logout --all with --org is a usage error and changes nothing', async () => {
  await loginTo('t-acme');
  await loginTo('t-demo');
  const before = (await readdir(profilesDir())).sort();
  for (const args of [
    ['logout', '--all', '--org', 'nonexistent'],
    ['logout', '--org', 't-acme', '--all'],
  ]) {
    const { code, data } = await json(args);
    assert.equal(code, 2, args.join(' '));
    assert.equal(data.error.code, 'usage_error');
  }
  assert.deepEqual((await readdir(profilesDir())).sort(), before, 'every login is still saved');
  assert.equal(struct.activeGrants().length, 2, 'nothing was revoked');
  assert.ok(!struct.state.requests.some((r) => r.path === '/api/oauth/revoke'));
});

test('logout leaves unrelated configuration alone', async () => {
  await mkdir(path.join(home, '.struct'), {recursive:true});
  const file = path.join(home, '.struct', 'config.json');
  await writeFile(file, '{}');
  assert.equal((await json(['logout'])).code, 0);
  assert.equal(await readFile(file, 'utf8'), '{}');
});

test('STRUCT_TOKEN is used in memory only and wins over saved logins', async () => {
  await loginTo('t-acme');
  struct.state.envTokens = { 'env-secret': 't-demo' };
  const before = await readdir(profilesDir());
  const { code, data, stdout, stderr } = await json(['whoami'], {
    env: { STRUCT_TOKEN: 'env-secret' },
  });
  assert.equal(code, 0);
  assert.equal(data.source, 'STRUCT_TOKEN');
  assert.equal(data.workspace.id, 't-demo');
  assert.doesNotMatch(stdout + stderr, /env-secret/);
  assert.deepEqual(await readdir(profilesDir()), before);
  for (const file of before) {
    assert.doesNotMatch(await readFile(path.join(profilesDir(), file), 'utf8'), /env-secret/);
  }
  const rejected = await json(['whoami'], { env: { STRUCT_TOKEN: 'wrong' } });
  assert.equal(rejected.code, 4);
  assert.match(rejected.data.error.message, /STRUCT_TOKEN/);
});

test('concurrent refresh: two processes share one refresh under the profile lock', async () => {
  const acme = await loginTo('t-acme');
  await editProfile(acme.configPath, { expiresAt: Date.now() - 1000 });
  struct.state.refreshDelayMs = 400;
  const results = await Promise.all([json(['whoami']), json(['whoami']), json(['whoami'])]);
  for (const result of results) assert.equal(result.code, 0, result.stderr);
  assert.equal(struct.state.refreshCalls, 1);
  assert.equal(struct.activeGrants().length, 1, 'no refresh-token replay revoked the grant');
  const saved = await readProfile(acme.configPath);
  assert.ok(saved.expiresAt > Date.now());
  assert.equal((await stat(acme.configPath)).mode & 0o777, 0o600);
  const leftovers = (await readdir(profilesDir())).filter((f) => !f.endsWith('.json'));
  assert.deepEqual(leftovers, [], 'no temporary or lock files remain');
});

test('invalid_grant on refresh asks for login (exit 4) and removes the dead login', async () => {
  const acme = await loginTo('t-acme');
  await editProfile(acme.configPath, { expiresAt: Date.now() - 1000 });
  for (const grant of struct.state.grants.values()) grant.revoked = true;
  const { code, data } = await json(['whoami']);
  assert.equal(code, 4);
  assert.match(data.error.message, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ login --org t-acme` to log in again to Acme \(t-acme\)/);
  await assert.rejects(stat(acme.configPath), { code: 'ENOENT' });
});

test('transient refresh failures are not treated as revocation', async () => {
  const acme = await loginTo('t-acme');
  struct.state.refreshStatus = 503;
  // Expired: the command fails (exit 1) but keeps the login for a retry.
  await editProfile(acme.configPath, { expiresAt: Date.now() - 1000 });
  const failed = await json(['whoami']);
  assert.equal(failed.code, 1);
  assert.equal(failed.data.error.code, 'refresh_failed');
  assert.ok((await readProfile(acme.configPath)).refreshToken);
  // Expiring soon but still valid: the current access token is used.
  await editProfile(acme.configPath, { expiresAt: Date.now() + 60000 });
  assert.equal((await json(['whoami'])).code, 0);
  // Server reachable again: the same saved login refreshes.
  struct.state.refreshStatus = null;
  await editProfile(acme.configPath, { expiresAt: Date.now() - 1000 });
  assert.equal((await json(['whoami'])).code, 0);
  assert.equal(struct.activeGrants().length, 1);
});

test('switching servers never sends saved credentials to the other server', async () => {
  await loginTo('t-acme');
  const other = await startStruct();
  try {
    const { code, data } = await json(['whoami'], { server: other.origin() });
    assert.equal(code, 4);
    assert.equal(data.error.code, 'auth_required');
    // Same listener under another origin spelling is another server too.
    const alias = struct.origin().replace('127.0.0.1', 'localhost');
    assert.equal((await json(['whoami'], { server: alias })).code, 4);
    assert.ok(!other.state.requests.some((r) => r.authorization || r.form.refresh_token));
    assert.equal(
      (await json(['orgs', 'list'], { server: other.origin() })).data.workspaces.length,
      0
    );
    assert.equal((await json(['logout'], { server: other.origin() })).data.loggedOut, false);
    assert.ok(!other.state.requests.some((r) => r.path === '/api/oauth/revoke'));
  } finally {
    await other.close();
  }
  assert.equal((await json(['whoami'])).code, 0);
});

test('a profile file whose origin was edited is ignored', async () => {
  const acme = await loginTo('t-acme');
  await editProfile(acme.configPath, { serverOrigin: 'https://evil.example' });
  assert.equal((await json(['whoami'])).code, 4);
});

test('refresh never follows a token endpoint redirect with the refresh token', async () => {
  const acme = await loginTo('t-acme');
  const other = await startStruct();
  try {
    struct.state.tokenRedirect = `${other.origin()}/api/oauth/token`;
    await editProfile(acme.configPath, { expiresAt: Date.now() - 1000 });
    const { code } = await json(['whoami']);
    assert.equal(code, 1);
    assert.deepEqual(other.state.requests, []);
    assert.ok((await readProfile(acme.configPath)).refreshToken, 'login kept for a retry');
  } finally {
    await other.close();
  }
});

test('default Cloud logout revokes matching legacy grants and leaves other origins alone', async () => {
  const dir = path.join(home, '.struct');
  await mkdir(dir);
  const file = path.join(dir, 'config.json');
  const other = path.join(dir, 'mcp-config.json');
  struct.state.grants.set('old', { id: 'old', workspace: 't-acme', revoked: false });
  struct.state.refresh.set('old-refresh', { grant: 'old', used: false });
  await writeFile(file, JSON.stringify({ serverOrigin: struct.origin(), refreshToken: 'old-refresh' }));
  const foreign = JSON.stringify({ serverOrigin: 'https://other.example', accessToken: 'foreign' });
  await writeFile(other, foreign);
  const { data, code } = await json(['logout']);
  assert.equal(code, 0);
  assert.equal(data.loggedOut, true);
  assert.deepEqual(data.removed, [file]);
  assert.equal(struct.state.grants.get('old').revoked, true);
  assert.deepEqual(struct.state.requests.map((r) => r.form.token), ['old-refresh']);
  await assert.rejects(readFile(file), { code: 'ENOENT' });
  assert.equal(await readFile(other, 'utf8'), foreign);
});

test('legacy logout reports a refused revocation and still removes the matching local copy', async () => {
  await mkdir(path.join(home, '.struct'));
  const file = path.join(home, '.struct', 'mcp-config.json');
  await writeFile(file, JSON.stringify({ serverOrigin: struct.origin(), accessToken: 'old-access' }));
  struct.state.revokeStatus = 503;
  const { code, data, stdout, stderr } = await json(['logout', '--all']);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'revoke_failed');
  assert.match(data.error.message, /mcp-config\.json/);
  assert.doesNotMatch(stdout + stderr, /old-access/);
  assert.equal(struct.state.requests[0].form.token, 'old-access');
  await assert.rejects(readFile(file), { code: 'ENOENT' });
});

test('workspace logout skips unscoped legacy grants and default logout ignores other modes', async () => {
  await loginTo('t-acme');
  const file = path.join(home, '.struct', 'config.json');
  const record = { serverOrigin: struct.origin(), refreshToken: 'unscoped' };
  await writeFile(file, JSON.stringify(record));
  assert.equal((await json(['logout', '--org', 't-acme'])).code, 0);
  assert.deepEqual(await readProfile(file), record);
  const other = { ...record, mode: 'self-hosted' };
  await writeFile(file, JSON.stringify(other));
  assert.equal((await json(['logout', '--all'])).code, 0);
  assert.deepEqual(await readProfile(file), other);
  assert.ok(!struct.state.requests.some((r) => r.form.token === 'unscoped'));
});
