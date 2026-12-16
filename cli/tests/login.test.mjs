/** Login flows through the built CLI: link first, loopback on any port, device code, tokens. */
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import crypto from 'node:crypto';
import { once } from 'node:events';
import { chmod, mkdir, mkdtemp, readdir, readFile, rm, stat, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { afterEach, beforeEach, test } from 'node:test';
import {
  approveInBrowser,
  loginApproving as login,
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

const loginApproving = (args, extra = {}) => login(args, opts(extra));

async function profileFiles() {
  try {
    return (await readdir(path.join(home, '.struct', 'profiles'))).filter((f) =>
      f.endsWith('.json')
    );
  } catch {
    return [];
  }
}

async function savedProfile() {
  const [file] = await profileFiles();
  return JSON.parse(await readFile(path.join(home, '.struct', 'profiles', file), 'utf8'));
}

test('login --json prints the link first as JSON Lines, then one result, on an ephemeral loopback port', async () => {
  const { code, lines, stderr, callbacks } = await loginApproving(['--json', '--no-browser']);
  assert.equal(code, 0, stderr);
  assert.equal(lines.length, 2);
  const waiting = JSON.parse(lines[0]);
  assert.equal(waiting.status, 'waiting_for_human');
  assert.equal(waiting.method, 'browser');
  const authorize = new URL(waiting.url);
  assert.equal(authorize.origin, struct.origin());
  assert.equal(authorize.pathname, '/api/oauth/authorize');
  const redirect = new URL(authorize.searchParams.get('redirect_uri'));
  assert.equal(redirect.hostname, '127.0.0.1');
  assert.equal(redirect.pathname, '/callback');
  assert.notEqual(redirect.port, '8765');
  assert.ok(Number(redirect.port) > 0);
  assert.equal(authorize.searchParams.get('code_challenge_method'), 'S256');
  assert.ok(Date.parse(waiting.expiresAt) > Date.now());

  const done = JSON.parse(lines[1]);
  assert.equal(done.status, 'ok');
  assert.equal(done.method, 'browser');
  assert.deepEqual(done.workspace, { id: 't-acme', name: 'Acme' });
  assert.equal(done.user.email, 'agent@struct.ai');
  assert.equal(done.role, 'admin');
  assert.equal(done.server, struct.origin());
  assert.equal(done.activated, true);
  assert.equal(callbacks[0].status, 200);
  assert.match(callbacks[0].body, /close this tab/);
  // The human text went to stderr, never stdout.
  assert.match(stderr, /Open this link to sign in/);
  const [file] = await profileFiles();
  assert.equal((await stat(path.join(home, '.struct', 'profiles', file))).mode & 0o777, 0o600);
  assert.equal(done.configPath, path.join(home, '.struct', 'profiles', file));
});

test('login without --json keeps stdout empty and prints the link on stderr first', async () => {
  let sawLinkBeforeApproval = false;
  const run = startCli(['login', '--no-browser'], opts());
  // Wait for the link on stderr, then approve it.
  const link = await new Promise((resolve) => {
    let buffer = '';
    run.child.stderr.on('data', (chunk) => {
      buffer += chunk;
      const match = buffer.match(/(http:\/\/127\.0\.0\.1:\d+\/api\/oauth\/authorize\S+)/);
      if (match) resolve(match[1]);
    });
  });
  sawLinkBeforeApproval = struct.state.codes.size === 0;
  await approveInBrowser(link);
  const { code, stdout } = await run.done;
  assert.equal(code, 0);
  assert.equal(stdout, '');
  assert.ok(sawLinkBeforeApproval);
});

test('device login with --device uses only the advertised path on the configured server', async () => {
  const { code, lines, stderr } = await runCli(['login', '--device', '--json'], opts());
  assert.equal(code, 0, stderr);
  const waiting = JSON.parse(lines[0]);
  assert.deepEqual(
    {
      status: waiting.status,
      method: waiting.method,
      userCode: waiting.userCode,
      url: waiting.url,
      verificationUri: waiting.verificationUri,
    },
    {
      status: 'waiting_for_human',
      method: 'device',
      userCode: 'BCDF-GHJK',
      url: `${struct.origin()}/device?user_code=BCDF-GHJK`,
      verificationUri: `${struct.origin()}/device`,
    }
  );
  assert.equal(JSON.parse(lines.at(-1)).method, 'device');
  // With --json the code stays on the stdout line; stderr only points to it.
  assert.ok(!stderr.includes('BCDF-GHJK'), stderr);
  assert.match(stderr, /on the waiting_for_human line on stdout/);
  const deviceRequest = struct.state.requests.find((r) => r.path === '/api/oauth/device/authorize');
  const { version } = JSON.parse(await readFile(new URL('../package.json', import.meta.url), 'utf8'));
  const metadata = struct.state.requests.filter((r) => r.path.startsWith('/.well-known/'));
  assert.ok(metadata.length > 0);
  for (const request of [...metadata, deviceRequest]) {
    assert.equal(request.userAgent, `struct-cli/${version}`);
  }
  assert.equal(deviceRequest.form.client_id, 'struct-cli');
  assert.match(deviceRequest.form.device_name, /^Struct CLI on /);
  const polls = struct.state.requests.filter(
    (r) => r.form.grant_type === 'urn:ietf:params:oauth:grant-type:device_code'
  );
  assert.ok(polls.length >= 2, 'polls through authorization_pending');
  for (const request of polls) assert.equal(request.userAgent, `struct-cli/${version}`);
});

test('--device fails clearly when the server does not advertise device login', async () => {
  struct.state.deviceEnabled = false;
  const { code, lines } = await runCli(['login', '--device', '--json'], opts());
  assert.equal(code, 1);
  assert.equal(lines.length, 1);
  assert.equal(JSON.parse(lines[0]).error.code, 'device_login_unsupported');
});

for (const [name, env] of [
  ['SSH_CONNECTION', { SSH_CONNECTION: '10.0.0.1 1 10.0.0.2 22', DISPLAY: ':0' }],
  ['SSH_TTY', { SSH_TTY: '/dev/pts/0', DISPLAY: ':0' }],
  ['no display on Linux', {}],
]) {
  test(
    `device login is selected automatically (${name})`,
    { skip: name.includes('Linux') && process.platform !== 'linux' },
    async () => {
      const { code, lines, stderr } = await runCli(['login', '--json'], opts({ env }));
      assert.equal(code, 0, stderr);
      assert.equal(JSON.parse(lines[0]).method, 'device');
      assert.match(stderr, /signing in with a device code/);
    }
  );
}

test(
  'headless without device support falls back to printing the browser link',
  { skip: process.platform !== 'linux' },
  async () => {
    struct.state.deviceEnabled = false;
    const { code, lines, stderr } = await loginApproving(['--json']);
    assert.equal(code, 0, stderr);
    assert.equal(JSON.parse(lines[0]).method, 'browser');
    assert.match(stderr, /does not offer device login/);
  }
);

test(
  'a browser that fails to open switches to a device code',
  { skip: process.platform !== 'linux' },
  async () => {
    const emptyPath = await mkdtemp(path.join(os.tmpdir(), 'struct-no-browser-'));
    try {
      // A display is set, but no opener can run: xdg-open exits with an error.
      const { code, lines, stderr } = await runCli(
        ['login', '--json'],
        opts({ env: { DISPLAY: ':99999', PATH: emptyPath } })
      );
      assert.equal(code, 0, stderr);
      const events = lines.map((line) => JSON.parse(line));
      // Only the device link is announced: the abandoned loopback link is never printed.
      const waiting = events.filter((e) => e.status === 'waiting_for_human');
      assert.equal(waiting.length, 1);
      assert.equal(waiting[0].method, 'device');
      assert.deepEqual(
        events.map((e) => e.method),
        ['device', 'device']
      );
      assert.match(stderr, /switching to a device code/);
      assert.doesNotMatch(stderr, /oauth\/authorize/);
    } finally {
      await rm(emptyPath, { recursive: true, force: true });
    }
  }
);

test(
  'a browser that opens gets the browser link once, after the open attempt',
  { skip: process.platform !== 'linux' },
  async () => {
    // xdg-open hands the link to $BROWSER, which "opens" it and exits 0.
    const { code, lines, stderr, callbacks } = await loginApproving(['--json'], {
      env: { DISPLAY: ':99999', BROWSER: '/bin/true' },
    });
    assert.equal(code, 0, stderr);
    const events = lines.map((line) => JSON.parse(line));
    assert.deepEqual(
      events.map((e) => [e.status, e.method]),
      [
        ['waiting_for_human', 'browser'],
        ['ok', 'browser'],
      ]
    );
    assert.equal(callbacks[0].status, 200);
    assert.match(stderr, /Opened this link in your browser/);
    assert.doesNotMatch(stderr, /device code/);
  }
);

test('denied approval exits 1 with access_denied and saves nothing', async () => {
  struct.state.deny = true;
  const { code, lines } = await loginApproving(['--json', '--no-browser']);
  assert.equal(code, 1);
  assert.equal(JSON.parse(lines.at(-1)).error.code, 'access_denied');
  assert.deepEqual(await profileFiles(), []);
});

test('login times out with a clear error', async () => {
  const { code, lines } = await runCli(
    ['login', '--json', '--no-browser', '--timeout', '1'],
    opts()
  );
  assert.equal(code, 1);
  assert.equal(JSON.parse(lines[0]).status, 'waiting_for_human');
  assert.equal(JSON.parse(lines.at(-1)).error.code, 'login_timeout');
});

test('invalid --timeout is a usage error', async () => {
  const { code, lines } = await runCli(['login', '--json', '--timeout', 'soon'], opts());
  assert.equal(code, 2);
  assert.equal(JSON.parse(lines[0]).error.code, 'usage_error');
});

test('login --org fails, revokes the new grant and saves nothing when another workspace is approved', async () => {
  struct.state.approve = 't-acme';
  const { code, lines, stderr, callbacks } = await loginApproving([
    '--json',
    '--no-browser',
    '--org',
    'DemoCo',
  ]);
  assert.equal(code, 1);
  assert.equal(JSON.parse(lines[0]).workspace, 'DemoCo');
  assert.match(stderr, /Choose the workspace "DemoCo"/);
  const { error } = JSON.parse(lines.at(-1));
  assert.equal(error.code, 'workspace_mismatch');
  assert.match(error.message, /Acme/);
  assert.deepEqual(await profileFiles(), []);
  assert.deepEqual(struct.activeGrants(), []);
  // The browser is told the same, never that it signed in.
  assert.equal(callbacks[0].status, 400);
  assert.match(callbacks[0].body, /Sign-in failed/);
  assert.match(
    callbacks[0].body,
    /You approved Acme \(t-acme\), but --org asked for &quot;DemoCo&quot;\. Nothing was saved\./
  );
  assert.match(callbacks[0].body, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ login --org DemoCo/);
  assert.doesNotMatch(callbacks[0].body, /signed in/);
});

test('the browser page says signed in only once the login is saved', async () => {
  let page;
  const { code, stderr } = await startCli(['login', '--json', '--no-browser'], {
    ...opts(),
    onLine: (line) => {
      const event = JSON.parse(line);
      if (event.status !== 'waiting_for_human') return;
      page = approveInBrowser(event.url).then(async (callback) => ({
        ...callback,
        savedFirst: (await profileFiles()).length === 1,
      }));
    },
  }).done;
  assert.equal(code, 0, stderr);
  const callback = await page;
  assert.equal(callback.status, 200);
  assert.match(callback.body, /You are signed in to the Struct CLI/);
  assert.ok(callback.savedFirst, 'the profile was saved before the page was sent');
});

test('a failed code exchange shows a failure page in the browser and saves nothing', async () => {
  struct.state.codeExchangeStatus = 503;
  const { code, lines, callbacks } = await loginApproving(['--json', '--no-browser']);
  assert.equal(code, 1);
  assert.equal(JSON.parse(lines.at(-1)).error.code, 'login_failed');
  assert.equal(callbacks[0].status, 400);
  assert.match(callbacks[0].body, /Sign-in failed/);
  assert.match(
    callbacks[0].body,
    /Struct could not finish signing in \(Struct responded with HTTP 503\)/
  );
  assert.doesNotMatch(callbacks[0].body, /signed in to the Struct CLI/);
  assert.deepEqual(await profileFiles(), []);
});

test('login --org succeeds when the person approves that workspace (name match ignores case)', async () => {
  struct.state.approve = 't-demo';
  const { code, lines } = await loginApproving(['--json', '--no-browser', '--org', 'democo']);
  assert.equal(code, 0);
  assert.deepEqual(JSON.parse(lines.at(-1)).workspace, { id: 't-demo', name: 'DemoCo' });
});

test('already logged in: no prompt without a terminal (exit 2), JSON keeps one document', async () => {
  assert.equal((await loginApproving(['--no-browser'])).code, 0);
  for (const args of [['login'], ['login', '--json']]) {
    const { code, stdout, stderr } = await runCli(args, opts());
    assert.equal(code, 2);
    assert.doesNotMatch(stdout + stderr, /\? Do you want/);
    if (args.includes('--json')) {
      const { error } = JSON.parse(stdout);
      assert.equal(error.code, 'prompt_required');
      assert.match(error.message, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ logout/);
    } else {
      assert.equal(stdout, '');
    }
  }
});

test('login asks only for read write unless --admin adds the key-management permission', async () => {
  const plain = await loginApproving(['--json', '--no-browser']);
  assert.equal(plain.code, 0, plain.stderr);
  assert.equal(new URL(JSON.parse(plain.lines[0]).url).searchParams.get('scope'), 'read write');
  assert.equal((await savedProfile()).scope, 'read write');

  // --admin on a login without the permission logs in again (no prompt) and replaces it.
  const admin = await loginApproving(['--json', '--no-browser', '--admin']);
  assert.equal(admin.code, 0, admin.stderr);
  assert.equal(
    new URL(JSON.parse(admin.lines[0]).url).searchParams.get('scope'),
    'read write admin'
  );
  const done = JSON.parse(admin.lines.at(-1));
  assert.equal(done.scope, 'read write admin');
  assert.equal(done.reauthenticated, true);
  assert.equal((await savedProfile()).scope, 'read write admin');

  // Already an admin login: --admin again behaves like any repeated login (prompt refused).
  const again = await runCli(['login', '--admin', '--json'], opts());
  assert.equal(again.code, 2);
  assert.equal(JSON.parse(again.stdout).error.code, 'prompt_required');
});

test('login --admin replaces a --with-token login without prompting (fresh consent)', async () => {
  struct.state.envTokens = { 'piped-token': 't-acme' };
  const saved = await runCli(['login', '--with-token', '--json'], opts({ stdin: 'piped-token\n' }));
  assert.equal(saved.code, 0, saved.stderr);
  const admin = await loginApproving(['--json', '--no-browser', '--admin']);
  assert.equal(admin.code, 0, admin.stderr);
  const done = JSON.parse(admin.lines.at(-1));
  assert.equal(done.method, 'browser');
  assert.equal(done.scope, 'read write admin');
  assert.equal(done.reauthenticated, true);
  const profile = await savedProfile();
  assert.equal(profile.source, 'oauth');
  assert.equal(profile.scope, 'read write admin');
});

test('--admin cannot be combined with --with-token', async () => {
  const { code, stdout } = await runCli(
    ['login', '--with-token', '--admin', '--json'],
    opts({ stdin: 'piped-token\n' })
  );
  assert.equal(code, 2);
  assert.match(JSON.parse(stdout).error.message, /--admin/);
  assert.deepEqual(await profileFiles(), []);
});

test('device login --admin sends the admin scope', async () => {
  const { code, lines, stderr } = await runCli(['login', '--device', '--admin', '--json'], opts());
  assert.equal(code, 0, stderr);
  const deviceRequest = struct.state.requests.find((r) => r.path === '/api/oauth/device/authorize');
  assert.equal(deviceRequest.form.scope, 'read write admin');
  assert.equal(JSON.parse(lines.at(-1)).scope, 'read write admin');
});

test('a login for another workspace is a separate profile with its own grant', async () => {
  assert.equal((await loginApproving(['--no-browser'])).code, 0);
  const [first] = struct.activeGrants();
  // A different workspace is not "already logged in", so --org starts a new login.
  struct.state.approve = 't-demo';
  assert.equal((await loginApproving(['--no-browser', '--org', 'DemoCo'])).code, 0);
  assert.equal((await profileFiles()).length, 2);
  assert.equal(struct.activeGrants().length, 2);
  assert.ok(struct.activeGrants().some((g) => g.id === first.id));
  assert.equal(struct.activeGrants().filter((g) => g.workspace === 't-acme').length, 1);
});

/** Leave the saved login renewing: a renewal of its refresh token was sent, answer lost. */
async function markRenewing() {
  const [file] = await profileFiles();
  const { refreshToken } = await savedProfile();
  const refreshTokenSha256 = crypto.createHash('sha256').update(refreshToken).digest('hex');
  await writeFile(
    path.join(home, '.struct', 'profiles', file.replace(/\.json$/, '.renewing')),
    JSON.stringify({ version: 3, refreshTokenSha256 })
  );
}

/** Leave the saved login unusable: its access token expired and it has no refresh token. */
async function markUnusable() {
  const [file] = await profileFiles();
  const profile = await savedProfile();
  delete profile.refreshToken;
  await writeFile(
    path.join(home, '.struct', 'profiles', file),
    JSON.stringify({ ...profile, expiresAt: Date.now() - 1000 })
  );
}

test('replacing a workspace login revokes the replaced CLI grant', async () => {
  assert.equal((await loginApproving(['--no-browser'])).code, 0);
  const [first] = struct.activeGrants();
  await markUnusable(); // so login replaces it without asking
  const { code, lines, stderr } = await loginApproving(['--no-browser', '--json']);
  assert.equal(code, 0, stderr);
  assert.equal(JSON.parse(lines.at(-1)).reauthenticated, true);
  assert.equal(struct.activeGrants().length, 1);
  assert.notEqual(struct.activeGrants()[0].id, first.id, 'the replaced grant was revoked');
  assert.equal((await profileFiles()).length, 1);
});

test('--with-token replaces an earlier --with-token login without revoking anything', async () => {
  struct.state.envTokens = { 'acme-token': 't-acme', 'acme-token-2': 't-acme' };
  assert.equal((await runCli(['login', '--with-token'], opts({ stdin: 'acme-token' }))).code, 0);
  const { code, stdout } = await runCli(
    ['login', '--with-token', '--json'],
    opts({ stdin: 'acme-token-2' })
  );
  assert.equal(code, 0);
  assert.equal(JSON.parse(stdout).reauthenticated, true);
  assert.equal((await savedProfile()).accessToken, 'acme-token-2');
  assert.ok(!struct.state.requests.some((r) => r.path === '/api/oauth/revoke'));
});

test('--with-token saves a profile from stdin after checking it, and never prints the token', async () => {
  struct.state.envTokens = { 'piped-secret-token': 't-demo' };
  const { code, stdout, stderr } = await runCli(
    ['login', '--with-token', '--json'],
    opts({ stdin: 'piped-secret-token\n' })
  );
  assert.equal(code, 0, stderr);
  const done = JSON.parse(stdout);
  assert.equal(done.method, 'token');
  assert.deepEqual(done.workspace, { id: 't-demo', name: 'DemoCo' });
  assert.doesNotMatch(stdout + stderr, /piped-secret-token/);
  const [file] = await profileFiles();
  const saved = JSON.parse(await readFile(path.join(home, '.struct', 'profiles', file), 'utf8'));
  assert.equal(saved.source, 'token');
  assert.equal(saved.accessToken, 'piped-secret-token');
  assert.equal(saved.serverOrigin, struct.origin());
});

test('--with-token rejects an invalid token (exit 4) and saves nothing', async () => {
  const { code, stdout } = await runCli(
    ['login', '--with-token', '--json'],
    opts({ stdin: 'not-valid' })
  );
  assert.equal(code, 4);
  assert.equal(JSON.parse(stdout).error.code, 'auth_required');
  assert.deepEqual(await profileFiles(), []);
});

test('--with-token needs one token on stdin and cannot be combined with --device', async () => {
  assert.equal((await runCli(['login', '--with-token'], opts({ stdin: '' }))).code, 2);
  assert.equal((await runCli(['login', '--with-token'], opts({ stdin: 'a b' }))).code, 2);
  assert.equal((await runCli(['login', '--with-token', '--device'], opts())).code, 2);
});

/**
 * `struct login --with-token` with `token` is refused for the workspace's saved browser
 * login (`oauth_login_exists`, exit 1) and changes nothing: the login file, the renewal
 * record, the selection and every grant are left as they were.
 */
async function assertImportRefused(token) {
  const [file] = await profileFiles();
  const profilePath = path.join(home, '.struct', 'profiles', file);
  const snapshot = async () =>
    Promise.all(
      [
        profilePath,
        profilePath.replace(/\.json$/, '.renewing'),
        path.join(home, '.struct', 'state.json'),
      ].map((f) => readFile(f, 'utf8').catch(() => null))
    );
  const before = await snapshot();
  const grants = struct.activeGrants().map((g) => g.id);
  const { code, lines, stderr } = await runCli(
    ['login', '--with-token', '--json'],
    opts({ stdin: token })
  );
  assert.equal(code, 1, stderr);
  const { error } = JSON.parse(lines.at(-1));
  assert.equal(error.code, 'oauth_login_exists');
  assert.match(error.message, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ logout --org t-acme/);
  assert.match(error.message, /independently issued token/);
  assert.deepEqual(await snapshot(), before, 'nothing was saved, cleared or selected');
  assert.deepEqual(
    struct.activeGrants().map((g) => g.id),
    grants,
    'nothing was revoked'
  );
  assert.ok(!struct.state.requests.some((r) => r.path === '/api/oauth/revoke'));
}

test("--with-token refuses a workspace with a saved browser login: the login's own access token", async () => {
  assert.equal((await loginApproving(['--no-browser'])).code, 0);
  await assertImportRefused((await savedProfile()).accessToken);
  assert.equal((await runCli(['whoami'], opts())).code, 0);
});

test('--with-token refuses a workspace with a saved browser login: another token for it', async () => {
  assert.equal((await loginApproving(['--no-browser'])).code, 0);
  struct.state.envTokens = { 'acme-token': 't-acme' };
  await assertImportRefused('acme-token');
});

test('--with-token refuses a workspace with a saved browser login: a renewing one', async () => {
  assert.equal((await loginApproving(['--no-browser'])).code, 0);
  await markRenewing();
  await assertImportRefused((await savedProfile()).accessToken);
  assert.equal(struct.state.refreshCalls, 0, 'the import never renews the saved login');
});

test('the replaced grant is still revoked when selecting the new login fails', async () => {
  assert.equal((await loginApproving(['--no-browser'])).code, 0);
  assert.equal(struct.activeGrants().length, 1);
  const [first] = struct.activeGrants();
  const before = await savedProfile();
  await markUnusable();
  // state.json cannot be replaced (a non-empty directory), so selection fails after the save.
  const state = path.join(home, '.struct', 'state.json');
  await rm(state);
  await mkdir(path.join(state, 'blocked'), { recursive: true });
  const { code } = await loginApproving(['--no-browser']);
  assert.equal(code, 1);
  assert.notEqual(
    (await savedProfile()).accessToken,
    before.accessToken,
    'the new login was saved'
  );
  assert.equal(struct.activeGrants().length, 1, 'the new grant is kept');
  assert.notEqual(struct.activeGrants()[0].id, first.id, 'the overwritten CLI grant was revoked');
});

test('login --org with a name shared by several saved workspaces is a usage error', async () => {
  struct.state.workspaces['t-demo'].name = 'Acme';
  struct.state.envTokens = { 'acme-token': 't-acme', 'demo-token': 't-demo' };
  for (const token of ['acme-token', 'demo-token']) {
    assert.equal((await runCli(['login', '--with-token'], opts({ stdin: token }))).code, 0);
  }
  const { code, lines } = await runCli(['login', '--org', 'acme', '--json'], opts());
  assert.equal(code, 2);
  assert.match(JSON.parse(lines.at(-1)).error.message, /matches several saved workspaces/);
});

/**
 * A stand-in browser for xdg-open's $BROWSER: a Node script run with the link as its argument.
 * (The fixture isolates the XDG desktop configuration, so xdg-open falls back to $BROWSER.)
 */
async function fakeBrowser(name, body) {
  const file = path.join(home, `${name}.mjs`);
  await writeFile(file, `#!${process.execPath}\nconst url = process.argv[2];\n${body}\n`);
  await chmod(file, 0o755);
  return { DISPLAY: ':99999', BROWSER: file };
}

const approveInFakeBrowser = `
const authorize = await fetch(url, { redirect: 'manual' });
await fetch(authorize.headers.get('location'));`;

const tokenExchanges = () =>
  struct.state.requests.filter((r) => r.form.grant_type === 'authorization_code');

test(
  'a browser that comes back although its opener failed keeps that login and starts no device code',
  { skip: process.platform !== 'linux' },
  async () => {
    // The browser completes the login, then its opener reports failure.
    const env = await fakeBrowser('approve-then-fail', `${approveInFakeBrowser}\nprocess.exit(1);`);
    const { code, lines, stderr } = await runCli(['login', '--json'], opts({ env }));
    assert.equal(code, 0, stderr);
    const events = lines.map((line) => JSON.parse(line));
    assert.deepEqual(
      events.map((e) => [e.status, e.method]),
      [['ok', 'browser']],
      'nothing is left for a person to approve, so no link is announced'
    );
    assert.ok(!struct.state.requests.some((r) => r.path === '/api/oauth/device/authorize'));
    assert.doesNotMatch(stderr, /switching to a device code/);
    assert.equal(struct.activeGrants().length, 1, 'one grant, and it is the saved one');
    assert.equal((await savedProfile()).accessToken, [...struct.state.access.keys()][0]);
  }
);

test(
  'a browser that comes back after login switched to a device code is refused and gets no grant',
  { skip: process.platform !== 'linux' },
  async () => {
    const urlFile = path.join(home, 'opened-url');
    // The opener fails at once; the browser only comes back once the device code is shown.
    const env = await fakeBrowser(
      'fail-then-approve',
      `(await import('node:fs')).writeFileSync(${JSON.stringify(urlFile)}, url);\nprocess.exit(1);`
    );
    let late;
    const { code, lines, stderr } = await startCli(['login', '--json'], {
      ...opts({ env }),
      onLine: (line) => {
        if (JSON.parse(line).method !== 'device' || late) return;
        late = (async () => {
          const authorize = await fetch(await readFile(urlFile, 'utf8'), { redirect: 'manual' });
          const callback = await fetch(authorize.headers.get('location')).catch(() => null);
          return callback?.status ?? 'refused';
        })();
      },
    }).done;
    assert.equal(code, 0, stderr);
    assert.notEqual(await late, 200, 'the late callback is not accepted');
    assert.equal(JSON.parse(lines.at(-1)).method, 'device');
    assert.deepEqual(tokenExchanges(), [], 'the late browser code was never exchanged');
    assert.equal(struct.activeGrants().length, 1);
  }
);

test(
  '--timeout starts when the link is announced, not before a slow browser open',
  { skip: process.platform !== 'linux' },
  async () => {
    // The opener takes 1.5 s, longer than the whole --timeout, then succeeds.
    const env = await fakeBrowser(
      'slow-open',
      'await new Promise((resolve) => setTimeout(resolve, 1500));'
    );
    let callback;
    const { code, lines, stderr } = await startCli(['login', '--json', '--timeout', '1'], {
      ...opts({ env }),
      onLine: (line) => {
        const event = JSON.parse(line);
        if (event.status === 'waiting_for_human') {
          assert.ok(Date.parse(event.expiresAt) > Date.now(), 'the announced link has not expired');
          callback = approveInBrowser(event.url).catch((error) => error);
        }
      },
    }).done;
    assert.equal(code, 0, stderr);
    assert.equal((await callback).status, 200, 'the announced listener was still open');
    assert.equal(JSON.parse(lines.at(-1)).method, 'browser');
  }
);

/** Log in, then make the saved login expire within a minute so the next command renews it. */
async function loginAboutToExpire() {
  assert.equal((await loginApproving(['--no-browser'])).code, 0);
  const [file] = await profileFiles();
  const before = { ...(await savedProfile()), expiresAt: Date.now() + 60_000 };
  await writeFile(path.join(home, '.struct', 'profiles', file), JSON.stringify(before));
  return before;
}

/** The saved CLI login survived, with its refresh token, and nothing was revoked. */
async function assertLoginKept() {
  const saved = await savedProfile();
  assert.equal(saved.source, 'oauth', 'ownership is kept, so logout still revokes it');
  assert.ok(saved.refreshToken, 'the login can still be renewed');
  assert.equal(struct.activeGrants().length, 1, 'nothing was revoked');
  assert.ok(!struct.state.requests.some((r) => r.path === '/api/oauth/revoke'));
  assert.equal((await runCli(['whoami'], opts())).code, 0);
}

test('--with-token refuses the previous access token of a browser login renewed before the lookup', async () => {
  const before = await loginAboutToExpire();
  // Another command renews the login first; Struct still accepts the previous access token.
  assert.equal((await runCli(['whoami'], opts())).code, 0);
  assert.equal(struct.state.refreshCalls, 1);
  assert.notEqual((await savedProfile()).accessToken, before.accessToken);
  await assertImportRefused(before.accessToken);
  await assertLoginKept();
});

test('--with-token refuses a browser login renewed by another process during the check', async () => {
  const before = await loginAboutToExpire();
  let renewal;
  struct.state.beforeMe = async (req) => {
    if (renewal || req.headers.authorization !== `Bearer ${before.accessToken}`) return;
    // While Struct checks the token, another struct process renews the saved login.
    renewal = runCli(['whoami'], opts());
    assert.equal((await renewal).code, 0);
  };
  const { code, lines, stderr } = await runCli(
    ['login', '--with-token', '--json'],
    opts({ stdin: before.accessToken })
  );
  assert.equal(code, 1, stderr);
  assert.equal(JSON.parse(lines.at(-1)).error.code, 'oauth_login_exists');
  assert.equal(struct.state.refreshCalls, 1);
  await assertLoginKept();
});

/**
 * Run `call` in a process where a logout of the same workspace (under its
 * profile lock) starts the moment the command selects it. Returns whether the
 * profile still existed when it was selected.
 */
async function selectRacingLogout(call, stdin = '') {
  const profiles = new URL('../dist/config/profiles.js', import.meta.url).href;
  const script = `
    const { ProfileStore } = await import(${JSON.stringify(profiles)});
    const select = ProfileStore.prototype.select;
    let logout;
    ProfileStore.prototype.select = async function (id) {
      if (id && !logout) {
        logout = this.withLock(id, () => this.remove(id));
        await new Promise((resolve) => setTimeout(resolve, 300));
        process.stderr.write('PROFILE_AT_SELECT=' + Boolean(await this.load(id)) + '\\n');
      }
      return select.call(this, id);
    };
    ${call}
    await logout;
  `;
  const child = spawn(process.execPath, ['--input-type=module', '-e', script], {
    cwd: home,
    env: {
      ...process.env,
      HOME: home,
      STRUCT_MODE: 'cloud', STRUCT_API_URL: struct.origin(),
      NO_PROXY: '127.0.0.1,localhost',
      NO_COLOR: '1',
    },
    stdio: ['pipe', 'ignore', 'pipe'],
  });
  child.stdin.end(stdin);
  let stderr = '';
  child.stderr.on('data', (chunk) => (stderr += chunk));
  const [exitCode] = await once(child, 'close');
  assert.equal(exitCode, 0, stderr);
  return stderr.match(/PROFILE_AT_SELECT=(\w+)/)?.[1];
}

test('login selects the saved profile before a concurrent logout can remove it', async () => {
  struct.state.envTokens = { 'acme-token': 't-acme' };
  const login = new URL('../dist/commands/login.js', import.meta.url).href;
  const atSelect = await selectRacingLogout(
    `await (await import(${JSON.stringify(login)})).loginCommand({ withToken: true });`,
    'acme-token'
  );
  assert.equal(atSelect, 'true');
});

test('orgs switch selects the saved profile before a concurrent logout can remove it', async () => {
  struct.state.envTokens = { 'acme-token': 't-acme', 'demo-token': 't-demo' };
  for (const token of ['acme-token', 'demo-token']) {
    assert.equal((await runCli(['login', '--with-token'], opts({ stdin: token }))).code, 0);
  }
  const orgs = new URL('../dist/commands/orgs.js', import.meta.url).href;
  const atSelect = await selectRacingLogout(
    `await (await import(${JSON.stringify(orgs)})).orgsSwitchCommand('Acme', {});`
  );
  assert.equal(atSelect, 'true');
});

test('a named Cloud login keeps logout and token retry instructions on the same workspace', async () => {
  const profile = ['--profile', 'work'];
  const signedIn = await loginApproving([...profile, '--no-browser']);
  assert.equal(signedIn.code, 0, signedIn.stderr);
  struct.state.envTokens = { 'replacement-token': 't-acme' };
  const result = await runCli(
    [...profile, 'login', '--with-token', '--json'],
    opts({ stdin: 'replacement-token' })
  );
  assert.equal(result.code, 1);
  const { error } = JSON.parse(result.stdout);
  assert.equal(error.code, 'oauth_login_exists');
  assert.ok(error.message.includes('`struct --profile work logout --org t-acme`'));
  assert.ok(error.message.includes('`struct --profile work login --with-token --org t-acme`'));
});
