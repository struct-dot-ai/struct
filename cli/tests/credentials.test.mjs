/**
 * Login states (src/config/profiles.ts): every transition of a saved CLI login, including
 * filesystem failures and lost answers. After a lost answer only the token that was sent is
 * sent again, by this process or the next command, until a definite answer; it stays
 * available for revocation meanwhile. Only `invalid_grant` ends a login.
 */
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fsp, { mkdir, readFile, rm, stat, writeFile } from 'node:fs/promises';
import path from 'node:path';
import os from 'node:os';
import { afterEach, beforeEach, mock, test } from 'node:test';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

process.env.NO_PROXY = '127.0.0.1,localhost';
const { API_CONFIG, TIMEOUTS } = await import('../dist/constants.js');
const { ProfileStore, currentOrigin, isUsable } = await import('../dist/config/profiles.js');
const { accessToken, refreshProfile } = await import('../dist/auth/credentials.js');
const { saveAndSelect } = await import('../dist/commands/login.js');
const { ExitCode } = await import('../dist/cli/runtime.js');

let struct;
let home;

beforeEach(async () => {
  struct = await startStruct();
  home = await tempHome();
  mock.method(os, 'homedir', () => home);
  API_CONFIG.BASE_URL = struct.origin();
});

afterEach(async () => {
  mock.restoreAll();
  await struct.close();
  await removeHome(home);
});

/** A store whose first `failures` saves fail like a full disk. */
class FailingStore extends ProfileStore {
  constructor(failures) {
    super();
    this.failures = failures;
    this.saves = 0;
  }

  async save(profile) {
    this.saves += 1;
    if (this.saves <= this.failures) {
      throw Object.assign(new Error('ENOSPC: no space left on device, write'), { code: 'ENOSPC' });
    }
    return super.save(profile);
  }
}

const sha256 = (value) => crypto.createHash('sha256').update(value).digest('hex');
const profileFile = () => new ProfileStore().profilePath('t-acme');
const renewalFile = () => profileFile().replace(/\.json$/, '.renewing');
const readJson = async (file) => JSON.parse(await readFile(file, 'utf8'));
const exists = (file) =>
  stat(file).then(
    () => true,
    () => false
  );

/** A saved login for Acme whose grant (g1) and tokens exist on the fixture; expired unless `expiresIn`. */
async function savedLogin({ expiresIn = -1000 } = {}) {
  struct.state.grants.set('g1', { id: 'g1', workspace: 't-acme', revoked: false });
  struct.state.refresh.set('rt-old', { grant: 'g1', used: false });
  struct.state.access.set('at-old', 'g1');
  const store = new ProfileStore();
  await store.save({
    version: 2,
    serverOrigin: currentOrigin(),
    workspace: { id: 't-acme', name: 'Acme' },
    source: 'oauth',
    accessToken: 'at-old',
    refreshToken: 'rt-old',
    expiresAt: Date.now() + expiresIn,
    loginId: 'login-1',
    savedAt: Date.now(),
  });
  await store.select('t-acme');
}

/** The saved login's state as derived from disk: active, renewing, or removed. */
async function stateOf() {
  return (await new ProfileStore().loadLogin('t-acme'))?.state.kind ?? 'removed';
}

/** Let `ms` pass since Struct consumed the refresh tokens and issued the access tokens. */
const age = (ms) => struct.age(ms);

const MINUTES = 60_000;

/**
 * Make profile files refuse the given operations (EACCES, like a read-only directory) while
 * `blocked.on` is set. `only` limits it to paths ending with that suffix. Lock files keep working.
 */
function blockProfiles(ops = ['open', 'rename', 'unlink'], only = null) {
  const blocked = { on: false };
  const dir = path.join(home, '.struct', 'profiles');
  for (const name of ops) {
    const original = fsp[name];
    mock.method(fsp, name, async (...args) => {
      const target = String(name === 'rename' ? args[1] : args[0]);
      const matches = only ? target.endsWith(only) : !target.endsWith('.lock');
      if (blocked.on && path.dirname(target) === dir && matches) {
        throw Object.assign(new Error(`EACCES: permission denied, '${target}'`), {
          code: 'EACCES',
        });
      }
      return original.apply(fsp, args);
    });
  }
  return blocked;
}

const refresh = (store = new ProfileStore()) => refreshProfile(store, 't-acme');
/** 'ok', or the error's code. */
const outcome = (promise) =>
  promise.then(
    () => 'ok',
    (error) => error.code ?? String(error)
  );
/** The pair Struct issued for the old refresh token (what a resend of it returns). */
const issuedPair = () => struct.state.refresh.get('rt-old').pair;
/** The pair Struct issued for the issued pair's refresh token (its successor). */
const successorPair = () => struct.state.refresh.get(issuedPair().refresh_token).pair;
/** Run `struct whoami` in a new process (real API calls with the saved login): 'ok' or the error code. */
async function whoami() {
  const { code, stdout } = await runCli(['whoami', '--json'], { home, server: struct.origin() });
  return code === 0 ? 'ok' : JSON.parse(stdout.trim().split('\n').at(-1)).error.code;
}

/**
 * Each row walks one transition. `act` returns the outcomes of the commands it ran; `expect`
 * lists them and the end state: the derived state, how many refresh requests reached Struct,
 * whether the renewal record is left, whether grant g1 is still active, and which access token
 * is saved ('old', 'issued': the pair Struct issued for the old refresh token, 'successor': the
 * pair Struct issued for that pair's refresh token).
 */
const transitions = [
  {
    name: 'send, pair saved: active -> renewing -> active, record cleared',
    act: async () => [await outcome(refresh())],
    expect: { outcomes: ['ok'], state: 'active', sends: 1, record: false, saved: 'issued' },
  },
  {
    name: 'record cannot be written (read-only directory): nothing is sent, stays active',
    act: async () => {
      const blocked = blockProfiles();
      blocked.on = true;
      const first = await outcome(refresh());
      blocked.on = false;
      return [first, await outcome(refresh())];
    },
    expect: { outcomes: ['refresh_failed', 'ok'], state: 'active', sends: 1, saved: 'issued' },
  },
  {
    name: 'pair saved on the second try (write fails once)',
    act: async () => [await outcome(refresh(new FailingStore(1)))],
    expect: { outcomes: ['ok'], state: 'active', sends: 1, record: false, saved: 'issued' },
  },
  {
    name: 'pair not saved (write fails twice): stays renewing; the next command gets the same pair',
    act: async () => {
      const first = await outcome(refresh(new FailingStore(2)));
      assert.equal(await stateOf(), 'renewing');
      return [first, await outcome(refresh())];
    },
    expect: { outcomes: ['refresh_failed', 'ok'], state: 'active', sends: 2, saved: 'issued' },
  },
  {
    name: 'directory turns read-only after Struct consumed the token (write, rename, unlink fail): the next command, minutes later, gets the same pair',
    act: async () => {
      const blocked = blockProfiles();
      struct.state.onRefreshed = () => {
        blocked.on = true;
      };
      const first = await outcome(refresh());
      blocked.on = false;
      struct.state.onRefreshed = null;
      assert.equal((await readJson(profileFile())).refreshToken, 'rt-old', 'nothing could change');
      assert.equal(await stateOf(), 'renewing');
      age(10 * MINUTES);
      return [first, await outcome(refresh())];
    },
    expect: { outcomes: ['refresh_failed', 'ok'], state: 'active', sends: 2, saved: 'issued' },
  },
  {
    name: 'answer lost after consumption (connection dropped): resent once right away, same pair',
    arrange: () => {
      struct.state.loseRefreshAnswers = ['drop'];
    },
    act: async () => [await outcome(refresh())],
    expect: { outcomes: ['ok'], state: 'active', sends: 2, record: false, saved: 'issued' },
  },
  {
    name: 'answers lost twice: stays renewing; the next command gets the same pair',
    arrange: () => {
      struct.state.loseRefreshAnswers = ['drop', 'drop'];
    },
    act: async () => {
      const first = await outcome(refresh());
      assert.equal(await stateOf(), 'renewing');
      return [first, await outcome(refresh())];
    },
    expect: { outcomes: ['refresh_failed', 'ok'], state: 'active', sends: 3, saved: 'issued' },
  },
  {
    name: 'lost answer (HTTP 502 twice), retried minutes later: the same pair, grant kept',
    arrange: () => {
      struct.state.loseRefreshAnswers = [502, 502];
    },
    act: async () => {
      const first = await outcome(refresh());
      assert.equal(await stateOf(), 'renewing');
      age(10 * MINUTES);
      return [first, await outcome(refresh())];
    },
    expect: { outcomes: ['refresh_failed', 'ok'], state: 'active', sends: 3, saved: 'issued' },
  },
  {
    name: 'lost answer, and the pair was used elsewhere before the retry: invalid_grant, removed',
    arrange: () => {
      struct.state.loseRefreshAnswers = ['drop', 'drop'];
    },
    act: async () => {
      const first = await outcome(refresh());
      struct.state.usedAccess.add(issuedPair().access_token); // someone else holds the pair
      age(2 * MINUTES);
      return [first, await outcome(refresh())];
    },
    expect: {
      outcomes: ['refresh_failed', 'auth_required'],
      state: 'removed',
      sends: 3,
      record: false,
      grant: false,
    },
  },
  {
    name: "lost answer, retried after Struct's cap (a day): invalid_grant, removed",
    arrange: () => {
      struct.state.loseRefreshAnswers = ['drop', 'drop'];
    },
    act: async () => {
      const first = await outcome(refresh());
      age(25 * 60 * MINUTES);
      return [first, await outcome(refresh())];
    },
    expect: {
      outcomes: ['refresh_failed', 'auth_required'],
      state: 'removed',
      sends: 3,
      record: false,
      grant: false,
    },
  },
  {
    name: 'HTTP 503 before consumption: renewing; the next command renews normally',
    arrange: () => {
      struct.state.refreshStatus = 503;
    },
    act: async () => {
      const first = await outcome(refresh());
      struct.state.refreshStatus = null;
      return [first, await outcome(refresh())];
    },
    expect: { outcomes: ['refresh_failed', 'ok'], state: 'active', sends: 3, saved: 'issued' },
  },
  {
    name: 'another error answer (HTTP 400): unspent, renewing -> active',
    arrange: () => {
      struct.state.refreshStatus = 400;
    },
    act: async () => [await outcome(refresh())],
    expect: {
      outcomes: ['refresh_failed'],
      state: 'active',
      sends: 1,
      record: false,
      saved: 'old',
    },
  },
  {
    name: 'never sent (connection refused): unspent, renewing -> active',
    act: async () => {
      await struct.close();
      return [await outcome(refresh())];
    },
    expect: {
      outcomes: ['refresh_failed'],
      state: 'active',
      sends: 0,
      record: false,
      saved: 'old',
    },
  },
  {
    name: 'answer dropped after consumption, then the resend gets HTTP 400: active again; the next send of the same token gets the same pair',
    arrange: () => {
      struct.state.loseRefreshAnswers = ['drop'];
      struct.state.onRefreshed = () => {
        struct.state.refreshStatus = 400;
      };
    },
    act: async () => {
      const first = await outcome(refresh());
      assert.equal(await stateOf(), 'active', 'the 400 shows that send did not consume it');
      struct.state.refreshStatus = null;
      struct.state.onRefreshed = null;
      age(10 * MINUTES);
      return [first, await outcome(refresh())];
    },
    expect: { outcomes: ['refresh_failed', 'ok'], state: 'active', sends: 3, saved: 'issued' },
  },
  {
    name: 'resumed from renewing in a new process: it resends the same token and gets the same pair',
    arrange: () => {
      struct.state.loseRefreshAnswers = ['drop', 'drop'];
    },
    act: async () => {
      const first = await outcome(refresh());
      assert.equal(await stateOf(), 'renewing');
      return [first, await whoami()];
    },
    expect: { outcomes: ['refresh_failed', 'ok'], state: 'active', sends: 3, saved: 'issued' },
  },
  {
    name: "lost answer recovered after the access token's lifetime (2 h later): the recovered pair (expires_in 0) is saved and its refresh token renewed right away; the command succeeds",
    arrange: () => {
      struct.state.loseRefreshAnswers = ['drop', 'drop'];
    },
    act: async () => {
      const first = await outcome(refresh());
      age(120 * MINUTES);
      return [first, await whoami()];
    },
    expect: {
      outcomes: ['refresh_failed', 'ok'],
      state: 'active',
      sends: 4,
      record: false,
      saved: 'successor',
    },
  },
  {
    name: 'lost answer recovered after the lifetime, and the answers to the follow-up renewal are lost too: renewing with the successor; the next command resumes it',
    arrange: () => {
      struct.state.loseRefreshAnswers = ['drop', 'drop'];
    },
    act: async () => {
      const first = await outcome(refresh());
      age(120 * MINUTES);
      struct.state.loseRefreshAnswers = [null, 'drop', 'drop']; // the recovery is answered
      const second = await outcome(refresh());
      assert.equal(await stateOf(), 'renewing');
      assert.equal((await readJson(profileFile())).refreshToken, issuedPair().refresh_token);
      assert.equal(
        (await readJson(renewalFile())).refreshTokenSha256,
        sha256(issuedPair().refresh_token),
        'the record names the successor that was sent'
      );
      return [first, second, await whoami()];
    },
    expect: {
      outcomes: ['refresh_failed', 'refresh_failed', 'ok'],
      state: 'active',
      sends: 6,
      record: false,
      saved: 'successor',
    },
  },
  {
    name: 'invalid_grant: removed with its record, exit 4',
    arrange: () => {
      struct.state.grants.get('g1').revoked = true;
    },
    act: async () => [await outcome(refresh())],
    expect: {
      outcomes: ['auth_required'],
      state: 'removed',
      sends: 1,
      record: false,
      grant: false,
    },
  },
  {
    name: 'unreadable record: renewing; the saved token is sent',
    arrange: () => writeFile(renewalFile(), 'not json'),
    act: async () => [await outcome(refresh())],
    expect: { outcomes: ['ok'], state: 'active', sends: 1, record: false, saved: 'issued' },
  },
  {
    name: 'record from an earlier version (with a long-past send time): renewing; the same token is sent',
    arrange: () =>
      writeFile(
        renewalFile(),
        JSON.stringify({ version: 2, refreshTokenSha256: sha256('rt-old'), sentAt: 1 })
      ),
    act: async () => [await outcome(refresh())],
    expect: { outcomes: ['ok'], state: 'active', sends: 1, record: false, saved: 'issued' },
  },
  {
    name: 'record naming another token (left behind): active, renews',
    arrange: () =>
      writeFile(
        renewalFile(),
        JSON.stringify({ version: 3, refreshTokenSha256: sha256('rt-other') })
      ),
    act: async () => [await outcome(refresh())],
    expect: { outcomes: ['ok'], state: 'active', sends: 1, record: false, saved: 'issued' },
  },
  {
    name: 'renewing with a still-valid access token: the next command resumes it right away',
    login: { expiresIn: 60 * MINUTES },
    arrange: () =>
      writeFile(
        renewalFile(),
        JSON.stringify({ version: 3, refreshTokenSha256: sha256('rt-old') })
      ),
    act: async () => {
      const store = new ProfileStore();
      const profile = await store.current();
      assert.equal(profile.refreshToken, undefined, 'commands never hold a renewing refresh token');
      assert.equal(profile.revocationToken, 'rt-old', 'it is kept for revocation');
      assert.equal(isUsable(profile), true, 'login and orgs switch keep it');
      const token = await accessToken({ kind: 'profile', profile, store });
      assert.equal(token, issuedPair().access_token);
      return ['ok'];
    },
    expect: { outcomes: ['ok'], state: 'active', sends: 1, record: false, saved: 'issued' },
  },
];

for (const row of transitions) {
  test(`login states: ${row.name}`, async () => {
    await savedLogin(row.login);
    await row.arrange?.();
    assert.deepEqual(await row.act(), row.expect.outcomes);
    const { state, sends, record, grant = true, saved } = row.expect;
    assert.equal(await stateOf(), state, 'state');
    assert.equal(struct.state.refreshCalls, sends, 'refresh requests that reached Struct');
    if (record !== undefined) assert.equal(await exists(renewalFile()), record, 'renewal record');
    assert.equal(!struct.state.grants.get('g1').revoked, grant, 'grant g1 active');
    if (saved) {
      const expected = {
        old: () => 'at-old',
        issued: () => issuedPair().access_token,
        successor: () => successorPair().access_token,
      }[saved]();
      assert.equal((await readJson(profileFile())).accessToken, expected, 'saved access token');
    }
  });
}

test('the lock wait outlasts the longest renewal one command makes under the lock', async () => {
  // Worst case: the old token's answer is lost and the resend recovers an expired pair, then
  // both answers for that pair's refresh token are lost too.
  await savedLogin();
  struct.state.loseRefreshAnswers = ['drop', 'drop'];
  await outcome(refresh());
  age(120 * MINUTES);
  struct.state.loseRefreshAnswers = ['drop', null, 'drop', 'drop'];
  const before = struct.state.refreshCalls;
  assert.equal(await outcome(refresh()), 'refresh_failed');
  assert.equal(struct.state.refreshCalls - before, TIMEOUTS.REFRESH_SENDS_PER_LOCK);
  assert.ok(
    TIMEOUTS.LOCK_WAIT_MS > TIMEOUTS.REFRESH_SENDS_PER_LOCK * TIMEOUTS.REFRESH_REQUEST_MS,
    'a waiting command outlasts every refresh request timing out'
  );
  assert.ok(TIMEOUTS.LOCK_WAIT_MS > TIMEOUTS.DEFAULT_REQUEST_MS, 'and a revocation');
});

test('a renewal that could not be saved keeps the login and says to run the command again', async () => {
  await savedLogin();
  await assert.rejects(refresh(new FailingStore(2)), (error) => {
    assert.equal(error.code, 'refresh_failed');
    assert.equal(error.exitCode, ExitCode.Error);
    assert.match(error.message, /could not be saved \(ENOSPC/);
    assert.ok(error.message.includes(profileFile()), 'names the file to fix');
    return true;
  });
});

test('a renewal keeps the login id', async () => {
  await savedLogin();
  await refresh();
  const saved = await readJson(profileFile());
  assert.notEqual(saved.refreshToken, 'rt-old');
  assert.equal(saved.loginId, 'login-1');
});

test('a rejected login is removed with exit 4 even when its selection cannot be cleared', async () => {
  await savedLogin();
  struct.state.grants.get('g1').revoked = true; // the refresh gets invalid_grant
  // state.json cannot be replaced (a non-empty directory), so clearing the selection fails.
  const state = path.join(home, '.struct', 'state.json');
  await rm(state);
  await mkdir(path.join(state, 'blocked'), { recursive: true });
  await assert.rejects(refresh(), { code: 'auth_required', exitCode: ExitCode.AuthRequired });
  await assert.rejects(stat(profileFile()), { code: 'ENOENT' }, 'the dead credential is deleted');
});

// Logout and replacement: which token revokes the grant in each state.

/** Leave the login renewing: Struct consumed rt-old and both answers were lost. */
async function renewingLogin() {
  await savedLogin();
  struct.state.loseRefreshAnswers = [502, 502];
  await assert.rejects(refresh(), { code: 'refresh_failed' });
  assert.equal(await stateOf(), 'renewing');
}

const logout = () => runCli(['logout', '--json'], { home, server: struct.origin() });

test('logout of a renewing login revokes the grant with its consumed refresh token after cleanup removed the access token', async () => {
  await renewingLogin();
  struct.state.access.delete('at-old'); // expired and cleaned up: Struct no longer knows it
  const { code, stdout, stderr } = await logout();
  assert.equal(code, 0, stderr);
  assert.equal(JSON.parse(stdout).workspaces[0].revocation, 'revoked');
  assert.equal(struct.state.grants.get('g1').revoked, true, 'the grant really is revoked');
  assert.equal(struct.state.refreshCalls, 2, 'logout never renews');
  assert.equal(await exists(profileFile()), false);
  assert.equal(await exists(renewalFile()), false);
});

/** A new CLI login for Acme with its own grant (g2), as `struct login` would save it. */
function newLogin() {
  struct.state.grants.set('g2', { id: 'g2', workspace: 't-acme', revoked: false });
  struct.state.refresh.set('rt-new', { grant: 'g2', used: false });
  struct.state.access.set('at-new', 'g2');
  return {
    version: 2,
    serverOrigin: currentOrigin(),
    workspace: { id: 't-acme', name: 'Acme' },
    source: 'oauth',
    accessToken: 'at-new',
    refreshToken: 'rt-new',
    expiresAt: Date.now() + 3_600_000,
    loginId: 'login-2',
    savedAt: Date.now(),
  };
}

test('a disk that fills up during a write is local_storage_unavailable and leaves no temporary file', async () => {
  const { writeFileAtomic } = await import('../dist/config/files.js');
  const file = path.join(home, '.struct', 'full-disk-check.json');
  const open = fsp.open;
  mock.method(fsp, 'open', async (...args) => {
    const handle = await open.apply(fsp, args);
    handle.writeFile = async () => {
      throw Object.assign(new Error('ENOSPC: no space left on device'), { code: 'ENOSPC' });
    };
    return handle;
  });
  await assert.rejects(writeFileAtomic(file, '{}'), {
    code: 'local_storage_unavailable',
    message: /saving .*full-disk-check\.json failed \(ENOSPC\)/,
  });
  mock.restoreAll();
  const left = await fsp.readdir(path.dirname(file));
  assert.deepEqual(
    left.filter((name) => name.startsWith('full-disk-check')),
    []
  );
});

test('a full disk while installing a lock is local_storage_unavailable and leaves no staging directory', async () => {
  const { configDir, withFileLock } = await import('../dist/config/files.js');
  const directory = path.join(configDir(), 'lock-install-check');
  await mkdir(directory, { recursive: true });
  const lock = path.join(directory, 'profile.lock');
  mock.method(fsp, 'rename', async () => {
    throw Object.assign(new Error('ENOSPC: no space left on device, rename'), { code: 'ENOSPC' });
  });
  await assert.rejects(
    withFileLock(lock, async () => assert.fail('the lock was not taken')),
    { code: 'local_storage_unavailable', message: /saving .*profile\.lock failed \(ENOSPC\)/ }
  );
  mock.restoreAll();
  assert.deepEqual(await fsp.readdir(directory), []);
});

test('a directory where a file belongs is local_storage_unavailable and leaves no temporary file', async () => {
  const { configDir, writeFileAtomic } = await import('../dist/config/files.js');
  const directory = path.join(configDir(), 'directory-collision-check');
  const file = path.join(directory, 'state.json');
  await mkdir(file, { recursive: true });
  await assert.rejects(writeFileAtomic(file, '{}'), {
    code: 'local_storage_unavailable',
    message: /saving .*state\.json failed \(EISDIR\)/,
  });
  assert.deepEqual(await fsp.readdir(directory), ['state.json']);
});

test('a refused final rename is local_storage_unavailable and leaves no temporary file', async () => {
  const { writeFileAtomic } = await import('../dist/config/files.js');
  const file = path.join(home, '.struct', 'read-only-replace.json');
  mock.method(fsp, 'rename', async () => {
    throw Object.assign(new Error('EACCES: permission denied'), { code: 'EACCES' });
  });
  await assert.rejects(writeFileAtomic(file, '{}'), {
    code: 'local_storage_unavailable',
    message: /saving .*read-only-replace\.json failed \(EACCES\)/,
  });
  mock.restoreAll();
  const left = await fsp.readdir(path.dirname(file));
  assert.deepEqual(
    left.filter((name) => name.startsWith('read-only-replace')),
    []
  );
});

test('a replacement whose save fails keeps the old login renewing and revokes only the new grant', async () => {
  await renewingLogin();
  struct.state.access.delete('at-old');
  const blocked = blockProfiles(['open', 'rename']); // the record could still be removed
  blocked.on = true;
  await assert.rejects(saveAndSelect(new ProfileStore(), newLogin()), {
    code: 'local_storage_unavailable',
  });
  blocked.on = false;
  assert.equal(await exists(renewalFile()), true, 'the record was not cleared before the save');
  assert.equal(await stateOf(), 'renewing', 'the old login still resumes its renewal');
  assert.equal(struct.state.grants.get('g2').revoked, true, 'the unsaved new grant is revoked');
  assert.equal(struct.state.grants.get('g1').revoked, false, 'the kept old login is not revoked');
  assert.equal(await outcome(refresh()), 'ok', 'it resumes with the same token');
  assert.equal(struct.state.refreshCalls, 3);
  assert.equal((await readJson(profileFile())).accessToken, issuedPair().access_token);
});

test('a replacement saved whose old renewal record cannot be removed keeps the new grant and revokes the old one', async () => {
  await renewingLogin();
  struct.state.access.delete('at-old');
  const blocked = blockProfiles(['unlink'], '.renewing');
  blocked.on = true;
  const saved = await saveAndSelect(new ProfileStore(), newLogin());
  blocked.on = false;
  assert.equal(saved.replaced, true);
  assert.equal((await readJson(profileFile())).refreshToken, 'rt-new');
  assert.equal(await stateOf(), 'active', 'the record left behind names the old token');
  assert.equal(struct.state.grants.get('g2').revoked, false, 'the saved new grant is kept');
  assert.equal(
    struct.state.grants.get('g1').revoked,
    true,
    'the old grant is revoked by its consumed refresh token'
  );
});
