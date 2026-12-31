/** `struct init`: a workspace without an account, its temporary key, the claim link, the swap. */
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import { chmod, mkdir, readdir, readFile, rm, stat, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';
import { withFileLock } from '../dist/config/files.js';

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

const run = (args, env = {}) =>
  runCli(args, { home, server: struct.origin(), env: { STRUCT_POLL_INTERVAL_MS: '20', ...env } });

async function savedProfiles() {
  const dir = path.join(home, '.struct', 'profiles');
  const files = (await readdir(dir).catch(() => [])).filter((f) => f.endsWith('.json'));
  return Promise.all(files.map(async (f) => JSON.parse(await readFile(path.join(dir, f), 'utf8'))));
}

async function pendingClaims() {
  const dir = path.join(home, '.struct', 'pending-claims');
  const files = (await readdir(dir).catch(() => [])).filter((f) => f.endsWith('.json'));
  return Promise.all(
    files.map(async (f) => ({
      ...JSON.parse(await readFile(path.join(dir, f), 'utf8')),
      mode: (await stat(path.join(dir, f))).mode & 0o777,
    }))
  );
}

test('init creates a workspace, prints the claim link, and logs in as the person who claims', async () => {
  const { code, lines, stdout, stderr } = await run(['init', '--json', '--name', 'Acme agent']);
  assert.equal(code, 0, stderr);
  assert.equal(lines.length, 2);
  const waiting = JSON.parse(lines[0]);
  assert.equal(waiting.status, 'waiting_for_human');
  assert.equal(waiting.method, 'claim');
  assert.equal(new URL(waiting.url).pathname, '/claim');
  assert.match(waiting.userCode, /^[A-Z]{4}-[A-Z]{4}$/);
  assert.ok(Date.parse(waiting.expiresAt) > Date.now());

  const done = JSON.parse(lines[1]);
  assert.equal(done.status, 'ok');
  assert.equal(done.claimed, true);
  assert.equal(done.method, 'claim');
  assert.equal(done.scope, 'read write admin');
  assert.equal(done.workspace.id, waiting.workspace);
  assert.equal(done.user.email, 'agent@struct.ai');

  // One saved login, now the person's (the temporary key was replaced), and nothing pending.
  const [profile, ...others] = await savedProfiles();
  assert.equal(others.length, 0);
  assert.equal(profile.source, 'oauth');
  assert.equal(profile.workspace.id, done.workspace.id);
  assert.ok(profile.refreshToken);
  assert.deepEqual(await pendingClaims(), []);
  // Secrets never reach the output.
  for (const claim of struct.state.claims.keys()) assert.ok(!stdout.includes(claim));
  assert.ok(!stderr.includes('clm_'));
  // With --json the claim link and code are only on the stdout line, never on stderr.
  assert.ok(!stderr.includes(waiting.userCode), stderr);
  assert.ok(!stderr.includes('/claim'), stderr);
  assert.match(stderr, /on the waiting_for_human line on stdout/);
  assert.match(stderr, /query telemetry, publish Observations and set up native monitors/);
  const signup = struct.state.requests.find((r) => r.path === '/api/agent/identity');
  assert.deepEqual(JSON.parse(signup.body), { type: 'anonymous', name: 'Acme agent' });
});

test('without --json the claim link and code remain visible', async () => {
  const { code, stderr } = await run(['init', '--no-browser']);
  assert.equal(code, 0, stderr);
  assert.match(stderr, /\/claim\?user_code=/);
  assert.match(stderr, /Code: [A-Z]{4}-[A-Z]{4}/);
});

test('a home directory the CLI cannot write to fails with local_storage_unavailable', async () => {
  // HOME is a regular file, so ~/.struct cannot be created (like a read-only sandbox home).
  const fileHome = path.join(home, 'not-a-directory');
  await writeFile(fileHome, '');
  const { code, lines, stderr } = await runCli(['init', '--json', '--no-wait'], {
    home: fileHome,
    cwd: home, // the runner starts in HOME by default, which is a file here
    server: struct.origin(),
  });
  assert.equal(code, 1, stderr);
  const { error } = JSON.parse(lines.at(-1));
  assert.equal(error.code, 'local_storage_unavailable');
  assert.ok(error.message.includes(path.join(fileHome, '.struct')), error.message);
  assert.match(error.message, /set HOME to a writable directory/);
  assert.equal(struct.state.requests.filter((r) => r.path === '/api/agent/identity').length, 0);
});

test('init --no-wait saves the temporary key; a later init resumes the same workspace', async () => {
  const created = await run(['init', '--json', '--no-wait']);
  assert.equal(created.code, 0, created.stderr);
  assert.match(
    created.stderr,
    /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ keys ingest create --name sdk.*all services and environments/
  );
  assert.match(created.stderr, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ keys deploy create --name ci/);
  assert.equal(created.lines.length, 1);
  const first = JSON.parse(created.lines[0]);
  assert.equal(first.claimed, false);
  assert.ok(first.deleteAfter);
  assert.deepEqual(first.temporaryAccess, {
    login: 'selected',
    window: 'before_active_until',
    whenActiveAndActivated: {
      telemetry: 'query',
      nativeMonitors: 'configure',
      sdkKey: { command: `struct --mode cloud --server ${struct.origin()} keys ingest create --name sdk`, observationReads: 'every_pair' },
      deploymentKey: { command: `struct --mode cloud --server ${struct.origin()} keys deploy create --name ci` },
      observations: 'server_dependent',
    },
    requiresClaim: [
      'selected_pair_grants',
      'outbound_notifications',
      'connections',
      'member_management',
    ],
  });
  assert.equal(first.nextCommand, undefined);
  assert.equal(first.activated, undefined);
  assert.deepEqual(
    struct.state.requests.map((r) => r.path),
    ['/api/agent/identity']
  );

  const [temporary] = await savedProfiles();
  assert.equal(temporary.source, 'token');
  assert.equal(temporary.workspace.id, first.workspace.id);
  const [pending] = await pendingClaims();
  assert.equal(pending.workspace.id, first.workspace.id);
  for (const secret of [pending.claimToken, pending.accessToken]) {
    assert.ok(!created.stdout.includes(secret) && !created.stderr.includes(secret));
  }
  assert.equal(pending.mode, 0o600);
  assert.ok(!struct.state.requests.some((r) => r.path === '/api/agent/identity/claim'));

  // Key commands use the temporary key before the claim.
  struct.state.api = ({ method, path: p, grant, body }) => {
    if (!grant?.preclaim || p !== '/api/ingest-keys/') return;
    if (method === 'GET') {
      return {
        body: { data: [], pagination: { page: 0, limit: 20, total_items: 0, total_pages: 0 } },
      };
    }
    assert.equal(method, 'POST');
    assert.deepEqual(body, { name: 'sdk' });
    return {
      body: {
        id: 'key-1',
        name: 'sdk',
        tokenType: 'ingest_key',
        observationReads: 'every_pair',
        token: 'sk-v1.synthetic.kid.nonce.tag',
      },
    };
  };
  const keys = await run(['keys', 'ingest', 'list', '--json']);
  assert.equal(keys.code, 0, keys.stderr);
  const [, ...sdkArgs] = first.temporaryAccess.whenActiveAndActivated.sdkKey.command.split(' ');
  const sdk = await run([...sdkArgs, '--json']);
  assert.equal(sdk.code, 0, sdk.stderr);
  assert.equal(sdk.lines.length, 1);
  assert.equal(JSON.parse(sdk.lines[0]).type, 'ingest');
  assert.equal(JSON.parse(sdk.lines[0]).token, 'sk-v1.synthetic.kid.nonce.tag');
  assert.doesNotMatch(sdk.stderr, /sk-v1/);

  // Publishing uses the same saved workspace without requesting an OAuth grant or claim.
  const receipt = {
    id: 'pub-1',
    draftId: 'draft-1',
    scopeId: 'scope-1',
    publicationRevision: 1,
    targetRevision: 1,
    publicationStatus: 'published',
  };
  struct.state.api = ({ method, path: p, grant }) =>
    method === 'POST' &&
    p === '/api/observations/drafts/draft-1/publish' &&
    grant?.preclaim &&
    grant.workspace === first.workspace.id
      ? { body: receipt }
      : undefined;
  const published = await run(['observations', 'publish', receipt.draftId, '--json']);
  assert.equal(published.code, 0, published.stderr);
  assert.equal(JSON.parse(published.stdout).id, receipt.id);
  assert.ok(!struct.state.requests.some((r) => r.path === '/api/agent/identity/claim'));

  const resumed = await run(['init', '--json', '--name', 'Ignored']);
  assert.equal(resumed.code, 0, resumed.stderr);
  const done = JSON.parse(resumed.lines.at(-1));
  assert.equal(done.workspace.id, first.workspace.id);
  assert.equal(struct.state.requests.filter((r) => r.path === '/api/agent/identity').length, 1);
  assert.match(resumed.stderr, /--name applies to a new workspace/);
});

test('a command refused before the claim keeps its code and names struct init', async () => {
  assert.equal((await run(['init', '--json', '--no-wait'])).code, 0);
  struct.state.api = ({ grant }) =>
    grant?.preclaim
      ? {
          status: 403,
          body: { detail: { code: 'workspace_unclaimed', message: 'Nobody has claimed it.' } },
        }
      : undefined;

  const json = await run(['members', 'list', '--json']);
  assert.equal(json.code, 1);
  assert.equal(json.lines.length, 1);
  const { error } = JSON.parse(json.lines[0]);
  assert.equal(error.code, 'workspace_unclaimed');
  assert.equal(error.nextCommand, `struct --mode cloud --server ${struct.origin()} init`);
  assert.match(error.message, /publish Observations/);
  const restricted = await run([
    'keys',
    'ingest',
    'create',
    '--name',
    'checkout',
    '--grant',
    'checkout:dev',
    '--json',
  ]);
  assert.equal(restricted.code, 1);
  const refusal = JSON.parse(restricted.lines[0]).error;
  assert.equal(refusal.code, 'workspace_unclaimed');
  assert.match(refusal.message, /without --grant.*entire workspace/);
  assert.match(error.message, /Run `struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ init` to get a claim link/);

  const text = await run(['members', 'list']);
  assert.equal(text.code, 1);
  assert.equal(text.stdout, '');
  assert.match(text.stderr, /Run `struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ init` to get a claim link/);
});

const refuseTemporaryKeys = () => {
  struct.state.api = ({ grant }) =>
    grant?.preclaim
      ? {
          status: 403,
          body: { detail: { code: 'workspace_unclaimed', message: 'Nobody has claimed it.' } },
        }
      : undefined;
};

test('a refused workspace that struct init would not resume gets the claim-token flow instead', async () => {
  const first = JSON.parse((await run(['init', '--json', '--no-wait'])).lines[0]);
  const second = JSON.parse((await run(['init', '--json', '--no-wait', '--new'])).lines[0]);
  assert.notEqual(first.workspace.id, second.workspace.id);
  // The pending claim now names the second workspace; go back to the first one's login.
  const switched = await run(['orgs', 'switch', first.workspace.id, '--json']);
  assert.equal(switched.code, 0, switched.stderr);
  refuseTemporaryKeys();

  const { code, lines } = await run(['members', 'list', '--json']);
  assert.equal(code, 1);
  const { error } = JSON.parse(lines.at(-1));
  assert.equal(error.code, 'workspace_unclaimed');
  assert.equal(error.nextCommand, undefined);
  assert.match(error.message, /`struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ init` would not resume it/);
  assert.match(error.message, /POST \/api\/agent\/identity\/claim/);
  assert.match(error.message, /\/auth\.md/);
});

test('a refused STRUCT_TOKEN gets the claim-token flow and is told to unset it after the claim', async () => {
  assert.equal((await run(['init', '--json', '--no-wait'])).code, 0);
  const [temporary] = await savedProfiles();
  refuseTemporaryKeys();

  const { code, lines } = await run(['members', 'list', '--json'], {
    STRUCT_TOKEN: temporary.accessToken,
  });
  assert.equal(code, 1);
  const { error } = JSON.parse(lines.at(-1));
  assert.equal(error.code, 'workspace_unclaimed');
  assert.equal(error.nextCommand, undefined);
  assert.match(error.message, /POST \/api\/agent\/identity\/claim/);
  assert.match(error.message, /STRUCT_TOKEN still overrides any saved login: unset it/);
  assert.ok(!error.message.includes(temporary.accessToken));
});

test('init --new leaves the waiting workspace and creates another', async () => {
  const first = JSON.parse((await run(['init', '--json', '--no-wait'])).lines[0]);
  const second = await run(['init', '--json', '--no-wait', '--new']);
  assert.equal(second.code, 0, second.stderr);
  assert.notEqual(JSON.parse(second.lines[0]).workspace.id, first.workspace.id);
  assert.match(second.stderr, /Leaving .* unclaimed/);
  assert.equal((await pendingClaims()).length, 1);
});

test('an expired code is replaced by a new link before the timeout', async () => {
  struct.state.claimCodeExpiresIn = 1;
  struct.state.claimAfterPolls = 1000; // nobody claims the first code
  const pending = run(['init', '--json'], { STRUCT_POLL_INTERVAL_MS: '200' });
  const deadline = Date.now() + 8000;
  while (Date.now() < deadline) {
    const claim = [...struct.state.claims.values()][0];
    if (claim?.codes >= 2) {
      claim.claimed = true;
      break;
    }
    await new Promise((r) => setTimeout(r, 100));
  }
  const { code, lines, stderr } = await pending;
  assert.equal(code, 0, stderr);
  const waiting = lines.filter((l) => JSON.parse(l).status === 'waiting_for_human');
  assert.ok(waiting.length >= 2);
  assert.notEqual(JSON.parse(waiting[0]).userCode, JSON.parse(waiting[1]).userCode);
  assert.match(stderr, /claim code expired; here is a new one/);
});

test('a claim nobody makes times out and keeps the workspace for a later run', async () => {
  struct.state.claimAfterPolls = 1000;
  const { code, lines } = await run(['init', '--json', '--timeout', '1']);
  assert.equal(code, 1);
  assert.equal(JSON.parse(lines.at(-1)).error.code, 'claim_timeout');
  assert.equal((await pendingClaims()).length, 1);
});

test('a claim-code transport request aborted at the deadline reports claim_timeout', async () => {
  struct.state.claimAfterPolls = 1000;
  struct.state.claimStartDelayMs = 1500;
  const { code, lines } = await run(['init', '--json', '--timeout', '1']);
  assert.equal(code, 1);
  assert.equal(JSON.parse(lines.at(-1)).error.code, 'claim_timeout');
  assert.equal((await pendingClaims()).length, 1);
});

test('the email lock is sent with the claim request only', async () => {
  const { code, stderr } = await run(['init', '--email', 'owner@acme.dev']);
  assert.equal(code, 0, stderr);
  const claim = struct.state.requests.find((r) => r.path === '/api/agent/identity/claim');
  assert.equal(JSON.parse(claim.body).email, 'owner@acme.dev');
  const usage = await run(['init', '--email', 'owner@acme.dev', '--no-wait']);
  assert.equal(usage.code, 2);
});

test('a server without agent signup and a spent budget fail clearly', async () => {
  struct.state.signupStatus = 404;
  const off = await run(['init', '--json']);
  assert.equal(off.code, 1);
  assert.equal(JSON.parse(off.lines.at(-1)).error.code, 'agent_signup_unavailable');

  for (const [status, code] of [
    [429, 'rate_limited'],
    [503, 'init_failed'],
  ]) {
    struct.state.signupStatus = status;
    struct.state.signupHeaders = { 'Retry-After': '86400' };
    const limited = await run(['init', '--json']);
    assert.equal(limited.code, 1);
    const { error } = JSON.parse(limited.lines.at(-1));
    assert.equal(error.code, code);
    assert.equal(error.retryAfterSeconds, 86400);
    assert.match(error.message, /86400 seconds/);
  }
  struct.state.signupStatus = 429;
  struct.state.signupHeaders = { 'Retry-After': 'not-a-delay' };
  const malformed = await run(['init', '--json']);
  assert.equal(JSON.parse(malformed.stdout).error.retryAfterSeconds, undefined);
  assert.doesNotMatch(malformed.stdout + malformed.stderr, /not-a-delay/);
  assert.deepEqual(await savedProfiles(), []);
  assert.deepEqual(await pendingClaims(), []);
});

test('a resumed workspace that can no longer be claimed says so and keeps nothing waiting', async () => {
  await run(['init', '--no-wait']);
  for (const claim of struct.state.claims.values()) claim.redeemed = true;
  const { code, lines } = await run(['init', '--json']);
  assert.equal(code, 1);
  const error = JSON.parse(lines.at(-1)).error;
  assert.equal(error.code, 'claim_expired');
  assert.match(error.message, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ login --admin --org/);
  assert.deepEqual(await pendingClaims(), []);
});

test('init still prints the claim link and waits when prompts are disabled', async () => {
  const { code, lines, stderr } = await run(['init', '--json'], { STRUCT_PROMPT_DISABLED: '1' });
  assert.equal(code, 0, stderr);
  assert.equal(JSON.parse(lines[0]).method, 'claim');
  assert.equal(JSON.parse(lines.at(-1)).claimed, true);
});

test('init on a machine that already has a login creates nothing unless --new', async () => {
  const first = await run(['init', '--json']);
  assert.equal(first.code, 0, first.stderr);
  const again = await run(['init', '--json']);
  assert.equal(again.code, 1);
  assert.equal(JSON.parse(again.lines.at(-1)).error.code, 'already_logged_in');
  assert.equal(struct.state.requests.filter((r) => r.path === '/api/agent/identity').length, 1);

  const another = await run(['init', '--json', '--new']);
  assert.equal(another.code, 0, another.stderr);
  assert.equal((await savedProfiles()).length, 2);
});

test('init requires --new when logout leaves multiple profiles without a selection', async () => {
  for (const args of [[], ['--new'], ['--new']]) {
    const login = await run(['init', '--json', ...args]);
    assert.equal(login.code, 0, login.stderr);
  }
  const logout = await run(['logout', '--json']);
  assert.equal(logout.code, 0, logout.stderr);
  assert.equal((await savedProfiles()).length, 2);
  const result = await run(['init', '--json', '--no-wait']);
  assert.equal(result.code, 1, result.stderr);
  assert.equal(JSON.parse(result.lines.at(-1)).error.code, 'already_logged_in');
  assert.equal(struct.state.requests.filter((r) => r.path === '/api/agent/identity').length, 3);
});

test('init accepts Unicode names and warns that an environment token still overrides the new login', async () => {
  const created = await run(['init', '--json', '--name', '🚀'.repeat(40), '--no-wait'], {
    STRUCT_TOKEN: 'synthetic-override',
  });
  assert.equal(created.code, 0, created.stderr);
  assert.match(created.stderr, /STRUCT_TOKEN is set.*until you unset it/);
  assert.ok(!created.stdout.includes('synthetic-override'));
  const claimed = await run(['init', '--json'], { STRUCT_TOKEN: 'synthetic-override' });
  assert.equal(claimed.code, 0, claimed.stderr);
  assert.match(claimed.stderr, /STRUCT_TOKEN is set.*until you unset it/);
});

test('pending access avoids commands for an overridden, unselected or past-due login', async () => {
  struct.state.claimAfterPolls = 100;
  const first = JSON.parse((await run(['init', '--no-wait', '--json'])).stdout);
  const second = await run(['init', '--new', '--no-wait', '--json'], {
    STRUCT_TOKEN: 'temporary-override',
  });
  assert.deepEqual(JSON.parse(second.stdout).temporaryAccess, {
    login: 'overridden_by_struct_token',
  });
  assert.doesNotMatch(second.stdout + second.stderr, /temporary-override|keys (?:ingest|deploy) create/);
  assert.equal((await run(['orgs', 'switch', first.workspace.id])).code, 0);
  const report = JSON.parse((await run(['init', '--status', '--json'])).stdout);
  assert.deepEqual(report.temporaryAccess, { login: 'not_selected' });

  const dir = path.join(home, '.struct', 'pending-claims');
  const pending = path.join(
    dir,
    (await readdir(dir)).find((f) => f.endsWith('.json'))
  );
  const data = JSON.parse(await readFile(pending, 'utf8'));
  for (const [change, window] of [
    [{ activeUntil: 'bad' }, 'unknown'],
    [{ activeUntil: new Date(0).toISOString() }, 'past_active_until'],
    [{ deleteAfter: new Date(0).toISOString() }, 'expired'],
  ]) {
    await writeFile(pending, JSON.stringify({ ...data, ...change }));
    const result = JSON.parse((await run(['init', '--no-wait', '--json'])).stdout);
    assert.deepEqual(result.temporaryAccess, { login: 'selected', window });
  }
  assert.equal(struct.state.requests.filter((r) => r.path === '/api/agent/identity').length, 2);
});

test('a replaced or expired temporary token hides key commands even in the same workspace', async () => {
  struct.state.claimAfterPolls = 100;
  const { configPath } = JSON.parse((await run(['init', '--no-wait', '--json'])).stdout);
  const [profile] = await savedProfiles();
  const [claim] = await pendingClaims();
  const dir = path.join(home, '.struct', 'pending-claims');
  const file = path.join(
    dir,
    (await readdir(dir)).find((f) => f.endsWith('.json'))
  );
  const other = 'other-token-in-same-workspace';
  const check = async (expected) => {
    for (const flag of ['--no-wait', '--status']) {
      const { stdout, stderr, code } = await run(['init', flag, '--json']);
      assert.equal(code, 0, stderr);
      assert.deepEqual(JSON.parse(stdout).temporaryAccess, expected);
      assert.doesNotMatch(stdout + stderr, /keys (?:ingest|deploy) create/);
      for (const secret of [other, claim.accessToken, claim.claimToken]) {
        assert.ok(!(stdout + stderr).includes(secret));
      }
    }
  };
  await writeFile(configPath, JSON.stringify({ ...profile, accessToken: other }));
  await check({ login: 'not_selected' });
  await writeFile(configPath, JSON.stringify(profile));
  const pending = JSON.parse(await readFile(file, 'utf8'));
  assert.ok(
    Date.parse(pending.activeUntil) > Date.now() && Date.parse(pending.deleteAfter) > Date.now()
  );
  await writeFile(
    file,
    JSON.stringify({ ...pending, accessTokenExpires: new Date(0).toISOString() })
  );
  await check({ login: 'selected', window: 'expired' });
  assert.equal(struct.state.requests.filter((r) => r.path === '/api/agent/identity').length, 1);
  assert.ok(!struct.state.requests.some((r) => r.path === '/api/agent/identity/claim'));
});

test('init --status reports a waiting workspace, then saves the login once it is claimed', async () => {
  const none = await run(['init', '--status', '--json']);
  assert.equal(JSON.parse(none.lines[0]).pending, false);
  assert.equal(JSON.parse(none.lines[0]).temporaryAccess, undefined);

  const created = JSON.parse((await run(['init', '--no-wait', '--json'])).stdout);
  const resumed = JSON.parse((await run(['init', '--no-wait', '--json'])).stdout);
  assert.deepEqual(resumed.temporaryAccess, created.temporaryAccess);
  assert.equal(struct.state.requests.length, 1);
  const waiting = await run(['init', '--status', '--json']);
  assert.equal(waiting.code, 0, waiting.stderr);
  const report = JSON.parse(waiting.lines[0]);
  assert.equal(report.pending, true);
  assert.equal(report.claimed, false);
  assert.deepEqual(report.temporaryAccess, created.temporaryAccess);
  assert.equal(struct.state.requests.length, 2);

  for (const claim of struct.state.claims.values()) claim.claimed = true;
  const claimed = await run(['init', '--status', '--json']);
  assert.equal(claimed.code, 0, claimed.stderr);
  assert.equal(JSON.parse(claimed.lines.at(-1)).claimed, true);
  assert.equal(JSON.parse(claimed.lines.at(-1)).temporaryAccess, undefined);
  const [profile] = await savedProfiles();
  assert.equal(profile.source, 'oauth');
  assert.deepEqual(await pendingClaims(), []);
});

test('two init runs at once create one workspace and keep its claim token', async () => {
  const [a, b] = await Promise.all([
    run(['init', '--json', '--no-wait']),
    run(['init', '--json', '--no-wait']),
  ]);
  assert.equal(a.code, 0, a.stderr);
  assert.equal(b.code, 0, b.stderr);
  assert.equal(struct.state.requests.filter((r) => r.path === '/api/agent/identity').length, 1);
  assert.equal(JSON.parse(a.lines[0]).workspace.id, JSON.parse(b.lines[0]).workspace.id);
  assert.equal((await pendingClaims()).length, 1);
  assert.equal((await savedProfiles()).length, 1);
});

test('concurrent claim polls preserve recovery when the winning login cannot be selected', async () => {
  await run(['init', '--json']);
  const oldState = await readFile(path.join(home, '.struct', 'state.json'));
  await run(['init', '--new', '--no-wait', '--json']);
  const [pending] = await pendingClaims();
  for (const claim of struct.state.claims.values()) claim.claimed = true;
  let entered, release;
  const atMe = new Promise((resolve) => {
    entered = resolve;
  });
  const continueMe = new Promise((resolve) => {
    release = resolve;
  });
  struct.state.beforeMe = async () => {
    entered();
    await continueMe;
  };
  const first = run(['init', '--status', '--json']);
  await atMe;
  const second = run(['init', '--status', '--json']);
  const statePath = path.join(home, '.struct', 'state.json');
  let during;
  try {
    // The loser formerly consumed invalid_grant and removed pending while /me was blocked.
    await Promise.race([second, new Promise((resolve) => setTimeout(resolve, 1000))]);
    during = await pendingClaims();
    await rm(statePath);
    await mkdir(statePath);
  } finally {
    release();
  }
  const outcomes = await Promise.all([first, second]);
  assert.equal(during.length, 1, 'pending remains until the winning login is safely selected');
  assert.ok(outcomes.every((outcome) => outcome.code === 1));
  assert.equal((await pendingClaims()).length, 1);
  await rm(statePath, { recursive: true });
  await writeFile(statePath, oldState);
  const requests = struct.state.requests.length;
  const recovered = await run(['init', '--json']);
  assert.equal(recovered.code, 0, recovered.stderr);
  assert.equal(JSON.parse(recovered.lines.at(-1)).workspace.id, pending.workspace.id);
  assert.equal(
    struct.state.requests.length,
    requests,
    'recovery neither redeems nor revokes again'
  );
  assert.deepEqual(await pendingClaims(), []);
});

test('concurrent waits keep the first claim link and email restriction until its owner finishes', async () => {
  struct.state.claimAfterPolls = 1000;
  const first = run(['init', '--json', '--email', 'owner@example.com', '--timeout', '10']);
  const readyDeadline = Date.now() + 8000;
  while (![...struct.state.claims.values()].some((claim) => claim.codes > 0)) {
    assert.ok(Date.now() < readyDeadline, 'first process requested its claim code');
    await new Promise((resolve) => setTimeout(resolve, 25));
  }
  let second;
  try {
    second = await run(['init', '--json', '--timeout', '1']);
  } finally {
    for (const claim of struct.state.claims.values()) claim.claimed = true;
  }
  const done = await first;
  assert.equal(done.code, 0, done.stderr);
  assert.equal(second.code, 1, second.stderr);
  assert.equal(JSON.parse(second.lines.at(-1)).error.code, 'claim_timeout');
  assert.ok(!second.lines.some((line) => JSON.parse(line).status === 'waiting_for_human'));
  const codes = struct.state.requests.filter(
    (request) => request.path === '/api/agent/identity/claim'
  );
  assert.equal(codes.length, 1, 'the second process cannot invalidate the advertised link');
  assert.equal(JSON.parse(codes[0].body).email, 'owner@example.com');
});

test('claim timeout bounds redemption lock waiting and sends no late token request', async () => {
  await run(['init', '--json', '--no-wait']);
  const [pending] = await pendingClaims();
  const originHash = crypto
    .createHash('sha256')
    .update(pending.serverOrigin)
    .digest('hex')
    .slice(0, 32);
  const claimHash = crypto.createHash('sha256').update(pending.claimToken).digest('hex');
  const lock = path.join(
    home,
    '.struct',
    'pending-claims',
    `${originHash}.${claimHash}.redeem.lock`
  );
  let entered, release;
  const ready = new Promise((resolve) => {
    entered = resolve;
  });
  const barrier = new Promise((resolve) => {
    release = resolve;
  });
  const owner = withFileLock(lock, async () => {
    entered();
    await barrier;
  });
  await ready;
  const before = struct.state.requests.length;
  const waiting = run(['init', '--json', '--timeout', '1']);
  let outcome;
  let guard;
  try {
    outcome = await Promise.race([
      waiting,
      new Promise((resolve) => {
        guard = setTimeout(() => resolve(null), 4000);
      }),
    ]);
  } finally {
    clearTimeout(guard);
    release();
    await owner;
    await waiting;
  }
  assert.ok(outcome, 'command ends at its deadline while the other process still owns the lock');
  assert.equal(JSON.parse(outcome.lines.at(-1)).error.code, 'claim_timeout');
  assert.equal(struct.state.requests.length, before, 'no token request starts after the deadline');
  assert.equal((await pendingClaims()).length, 1);
});

test('a grant redeemed before the deadline is still saved after the deadline', async () => {
  await run(['init', '--json', '--no-wait']);
  for (const claim of struct.state.claims.values()) claim.claimed = true;
  struct.state.beforeMe = async () => {
    await new Promise((resolve) => setTimeout(resolve, 1200));
  };
  const done = await run(['init', '--json', '--timeout', '1']);
  assert.equal(done.code, 0, done.stderr);
  assert.equal(JSON.parse(done.lines.at(-1)).claimed, true);
  assert.equal((await savedProfiles())[0].source, 'oauth');
  assert.deepEqual(await pendingClaims(), []);
  assert.ok(!struct.state.requests.some((request) => request.path === '/api/oauth/revoke'));
});

test('finishing an older init never removes a newer waiting workspace', async () => {
  struct.state.claimAfterPolls = 1000;
  const older = run(['init', '--json'], { STRUCT_POLL_INTERVAL_MS: '100' });
  while (![...struct.state.claims.values()].some((c) => c.codes > 0)) {
    await new Promise((r) => setTimeout(r, 50));
  }
  const [first] = [...struct.state.claims.values()];
  const newer = await run(['init', '--json', '--no-wait', '--new']);
  assert.equal(newer.code, 0, newer.stderr);
  first.claimed = true;
  const done = await older;
  assert.equal(done.code, 0, done.stderr);
  const [pending, ...rest] = await pendingClaims();
  assert.equal(rest.length, 0);
  assert.equal(pending.workspace.id, JSON.parse(newer.lines[0]).workspace.id);
});

test('a resume saves the temporary login again if it is missing', async () => {
  const created = JSON.parse((await run(['init', '--json', '--no-wait'])).lines[0]);
  await rm(path.join(home, '.struct', 'profiles'), { recursive: true, force: true });
  const resumed = await run(['init', '--json', '--no-wait']);
  assert.equal(resumed.code, 0, resumed.stderr);
  const [profile] = await savedProfiles();
  assert.equal(profile.source, 'token');
  assert.equal(profile.workspace.id, created.workspace.id);
});

test('a login that cannot be saved after the claim is revoked', async () => {
  struct.state.meStatus = 503;
  const { code, lines } = await run(['init', '--json']);
  assert.equal(code, 1);
  const error = JSON.parse(lines.at(-1)).error;
  assert.equal(error.code, 'login_failed');
  assert.match(error.message, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ login --admin --org/);
  assert.deepEqual(struct.activeGrants(), []);
});

test(
  'storage failing after the claim keeps its code and says how to log in again',
  { skip: process.getuid?.() === 0 },
  async () => {
    await run(['init', '--json', '--no-wait']);
    const profiles = path.join(home, '.struct', 'profiles');
    // Read after the claim token is spent, just before the claimer profile is saved.
    struct.state.onMe = () => chmod(profiles, 0o555);
    try {
      const { code, lines } = await run(['init', '--json']);
      assert.equal(code, 1);
      const { error } = JSON.parse(lines.at(-1));
      assert.equal(error.code, 'local_storage_unavailable');
      assert.match(error.message, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ login --admin --org/);
      assert.match(error.message, /run `struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ init` to recover a saved login/);
    } finally {
      await chmod(profiles, 0o755);
    }
    assert.ok([...struct.state.claims.values()].every((claim) => claim.redeemed));
    assert.deepEqual(struct.activeGrants(), [], 'the unsaved grant is revoked');
  }
);

test('a file where a config directory belongs is local_storage_unavailable', async () => {
  await mkdir(path.join(home, '.struct'), { recursive: true });
  await writeFile(path.join(home, '.struct', 'pending-claims'), '');
  const { code, lines } = await run(['init', '--json', '--no-wait']);
  assert.equal(code, 1);
  assert.equal(JSON.parse(lines.at(-1)).error.code, 'local_storage_unavailable');
  assert.equal(struct.state.requests.filter((r) => r.path === '/api/agent/identity').length, 0);
});

test('resume repairs selection after saving a new temporary profile failed to select it', async () => {
  await run(['init', '--json', '--no-wait']);
  const statePath = path.join(home, '.struct', 'state.json');
  const previousSelection = await readFile(statePath);
  await rm(statePath);
  await mkdir(statePath);
  const failed = await run(['init', '--json', '--no-wait', '--new']);
  assert.equal(failed.code, 1);
  const [pending] = await pendingClaims();
  await rm(statePath, { recursive: true });
  await writeFile(statePath, previousSelection);
  const resumed = await run(['init', '--json', '--no-wait']);
  assert.equal(resumed.code, 0, resumed.stderr);
  const state = JSON.parse(await readFile(statePath, 'utf8'));
  assert.equal(state.current[struct.origin()], pending.workspace.id);
  assert.equal(JSON.parse(resumed.lines[0]).workspace.id, pending.workspace.id);
  assert.equal(struct.state.requests.filter((r) => r.path === '/api/agent/identity').length, 2);
});

for (const args of [[], ['--status']]) {
  test(`resume ${args.join(' ')} preserves a claimer grant saved before selection failed`, async () => {
    await run(['init', '--json', '--no-wait']);
    const statePath = path.join(home, '.struct', 'state.json');
    await rm(statePath);
    await mkdir(statePath);
    for (const claim of struct.state.claims.values()) claim.claimed = true;
    const failed = await run(['init', '--status', '--json']);
    assert.equal(failed.code, 1);
    const [profile] = await savedProfiles();
    assert.equal(profile.source, 'oauth');
    const requests = struct.state.requests.length;
    await rm(statePath, { recursive: true });
    const resumed = await run(['init', ...args, '--json'], {
      STRUCT_PROMPT_DISABLED: '1',
      STRUCT_TOKEN: 'synthetic-override',
    });
    assert.equal(resumed.code, 0, resumed.stderr);
    assert.match(resumed.stderr, /STRUCT_TOKEN is set.*until you unset it/);
    assert.equal(JSON.parse(resumed.lines[0]).claimed, true);
    assert.deepEqual(await savedProfiles(), [profile]);
    assert.deepEqual(await pendingClaims(), []);
    assert.equal(
      struct.state.requests.length,
      requests,
      'no spent-claim poll, login, or revocation'
    );
    assert.equal(
      JSON.parse(await readFile(statePath, 'utf8')).current[struct.origin()],
      profile.workspace.id
    );
  });
}
