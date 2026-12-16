/** Credential file primitives: atomic writes, the cross-process lock and the shared selection file. */
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { afterEach, beforeEach, mock, test } from 'node:test';

const { readJsonFile, removeFile, withFileLock, writeFileAtomic } =
  await import('../dist/config/files.js');

let dir;

beforeEach(async () => {
  dir = await fs.mkdtemp(path.join(os.tmpdir(), 'struct-cli-files-'));
});

afterEach(async () => {
  mock.restoreAll();
  await fs.rm(dir, { recursive: true, force: true });
});

for (const step of ['writeFile', 'sync', 'close']) {
  test(`a failed ${step} removes the temporary file and keeps the existing one`, async () => {
    const file = path.join(dir, 'profile.json');
    await fs.writeFile(file, 'old');
    const open = fs.open;
    mock.method(fs, 'open', async (...args) => {
      const handle = await open(...args);
      const original = handle[step].bind(handle);
      handle[step] = async (...rest) => {
        if (step === 'close') await original(...rest);
        throw new Error(`${step} failed`);
      };
      return handle;
    });
    await assert.rejects(writeFileAtomic(file, 'secret-token'), { message: `${step} failed` });
    mock.restoreAll();
    assert.deepEqual(await fs.readdir(dir), ['profile.json']);
    assert.equal(await fs.readFile(file, 'utf8'), 'old');
  });
}

test('a failed rename removes the temporary file', async () => {
  const target = path.join(dir, 'target');
  await fs.mkdir(path.join(target, 'not-empty'), { recursive: true }); // rename onto it fails
  await assert.rejects(writeFileAtomic(target, 'secret-token'));
  assert.deepEqual(await fs.readdir(dir), ['target']);
});

/** A pid on this host that no longer exists. */
const deadPid = () => spawnSync(process.execPath, ['-e', '']).pid;

/** Plant a lock owned by `token`; by default its owner on this host has exited, so it is stale. */
async function plantLock(
  lockPath,
  {
    token = 'dead0wner',
    pid = deadPid(),
    host = os.hostname(),
    ageMs = 0,
    content = JSON.stringify({ pid, host }),
  } = {}
) {
  await fs.mkdir(lockPath);
  const file = path.join(lockPath, token);
  await fs.writeFile(file, content);
  const time = new Date(Date.now() - ageMs);
  await fs.utimes(file, time, time);
}

const plantStaleLock = (lockPath) => plantLock(lockPath);

/** Resolve whether `promise` settles within `ms`. */
async function settlesWithin(promise, ms) {
  let settled = false;
  promise.then(
    () => (settled = true),
    () => (settled = true)
  );
  await new Promise((resolve) => setTimeout(resolve, ms));
  return settled;
}

test('a living owner on this host keeps its lock however old it is', async () => {
  const lockPath = path.join(dir, 'p.lock');
  // This process is alive; the lock's age is far past any timeout.
  await plantLock(lockPath, { pid: process.pid, ageMs: 24 * 3600_000 });
  let entered = false;
  const waiter = withFileLock(lockPath, async () => {
    entered = true;
  });
  assert.equal(await settlesWithin(waiter, 400), false);
  assert.equal(entered, false, 'the waiter did not overlap the living owner');
  // The owner releases: the waiter enters.
  // Remove only that owner's record, as a real release does. Recursive removal
  // could race with the waiter's rename into the newly empty directory.
  await fs.unlink(path.join(lockPath, 'dead0wner'));
  await waiter;
  assert.equal(entered, true);
});

for (const [owner, plant] of [
  ['owned on another host', { host: 'other-host', pid: 1 }],
  ['whose owner cannot be read', { content: 'not json' }],
]) {
  test(`a lock ${owner} is never taken over, however old`, async () => {
    // Its owner may be suspended, not gone: taking the lock would let it write over a newer login.
    const lockPath = path.join(dir, 'p.lock');
    await plantLock(lockPath, { ...plant, ageMs: 24 * 3600_000 });
    let entered = false;
    const started = Date.now();
    await assert.rejects(
      withFileLock(lockPath, async () => (entered = true), { waitMs: 300 }),
      (error) => {
        assert.equal(error.code, 'credential_locked');
        assert.ok(error.message.includes(lockPath), error.message);
        assert.match(error.message, /delete .* and try again/, error.message);
        return true;
      }
    );
    assert.ok(Date.now() - started >= 300, 'it waited for the owner first');
    assert.equal(entered, false);
    assert.equal((await fs.readdir(lockPath)).length, 1, 'the lock is left in place');
  });
}

test('waiting for a lock held by a living owner on this host ends in credential_locked', async () => {
  const lockPath = path.join(dir, 'p.lock');
  await plantLock(lockPath, { pid: process.pid });
  await assert.rejects(
    withFileLock(lockPath, async () => {}, { waitMs: 200 }),
    (error) => error.code === 'credential_locked' && /Try again/.test(error.message)
  );
  assert.equal((await fs.readdir(lockPath)).length, 1);
});

test('an owner that lost its lock never writes or removes credentials', async () => {
  const lockPath = path.join(dir, 'p.lock');
  const file = path.join(dir, 'profile.json');
  await fs.writeFile(file, 'newer owner');
  await withFileLock(lockPath, async () => {
    // The lock was deleted by hand (and another process may now hold its own).
    const [token] = await fs.readdir(lockPath);
    await fs.unlink(path.join(lockPath, token));
    await assert.rejects(writeFileAtomic(file, 'stale-token'), { code: 'credential_locked' });
    await assert.rejects(removeFile(file), { code: 'credential_locked' });
  });
  assert.equal(await fs.readFile(file, 'utf8'), 'newer owner');
  const left = (await fs.readdir(dir)).filter((name) => name !== 'p.lock');
  assert.deepEqual(left, ['profile.json'], 'no temporary file is left');
});

test('writes are checked against every lock held, including an outer one', async () => {
  const outer = path.join(dir, 'outer.lock');
  const file = path.join(dir, 'state.json');
  await withFileLock(outer, async () => {
    const [token] = await fs.readdir(outer);
    await withFileLock(path.join(dir, 'inner.lock'), async () => {
      await writeFileAtomic(file, 'ok'); // both locks held
      await fs.unlink(path.join(outer, token));
      await assert.rejects(writeFileAtomic(file, 'late'), { code: 'credential_locked' });
    });
  });
  assert.equal(await fs.readFile(file, 'utf8'), 'ok');
});

test('many waiters recovering the same stale lock still enter one at a time', async () => {
  const lockPath = path.join(dir, 'p.lock');
  for (let round = 0; round < 10; round += 1) {
    await plantStaleLock(lockPath);
    let inside = 0;
    let most = 0;
    await Promise.all(
      Array.from({ length: 8 }, () =>
        withFileLock(lockPath, async () => {
          inside += 1;
          most = Math.max(most, inside);
          await new Promise((resolve) => setTimeout(resolve, 2));
          inside -= 1;
        })
      )
    );
    assert.equal(most, 1, `round ${round}`);
    await assert.rejects(fs.stat(lockPath), { code: 'ENOENT' });
  }
  assert.deepEqual(await fs.readdir(dir), [], 'no staging directories are left behind');
});

test('an owner releasing after its lock was recovered never removes the new owner’s lock', async () => {
  const lockPath = path.join(dir, 'p.lock');
  let releaseSecond;
  let secondInside;
  const secondEntered = new Promise((resolve) => (secondInside = resolve));
  let second;
  await withFileLock(lockPath, async () => {
    // Make this owner recoverable: it now looks like an owner on this host that exited.
    const [token] = await fs.readdir(lockPath);
    await fs.writeFile(
      path.join(lockPath, token),
      JSON.stringify({ pid: deadPid(), host: os.hostname() })
    );
    second = withFileLock(lockPath, async () => {
      secondInside();
      await new Promise((resolve) => (releaseSecond = resolve));
    });
    await secondEntered;
  });
  // The first owner has released; the second must still hold its lock.
  const entries = await fs.readdir(lockPath);
  assert.equal(entries.length, 1);
  let third = false;
  const waiting = withFileLock(lockPath, async () => {
    third = true;
  });
  await new Promise((resolve) => setTimeout(resolve, 300));
  assert.equal(third, false, 'a third process waits for the second owner');
  releaseSecond();
  await second;
  await waiting;
  assert.equal(third, true);
});

test('concurrent selections from several processes are all kept in state.json', async () => {
  const profiles = new URL('../dist/config/profiles.js', import.meta.url).href;
  const script = `
    const { ProfileStore } = await import(${JSON.stringify(profiles)});
    const store = new ProfileStore();
    for (let i = 0; i < 10; i += 1) await store.select('w-' + process.env.N + '-' + i);
  `;
  const children = Array.from({ length: 6 }, (_, n) => {
    const child = spawn(process.execPath, ['--input-type=module', '-e', script], {
      env: { ...process.env, HOME: dir, N: String(n), STRUCT_API_URL: `https://s${n}.example` },
      stdio: ['ignore', 'ignore', 'inherit'],
    });
    return once(child, 'close');
  });
  for (const [code] of await Promise.all(children)) assert.equal(code, 0);
  const state = JSON.parse(await fs.readFile(path.join(dir, '.struct', 'state.json'), 'utf8'));
  assert.deepEqual(
    state.current,
    Object.fromEntries(Array.from({ length: 6 }, (_, n) => [`https://s${n}.example`, `w-${n}-9`]))
  );
});

test('a file that is not valid JSON is refused without quoting its contents', async () => {
  const file = path.join(dir, 'state.json');
  await fs.writeFile(file, '{"token":sk-abcd1234secret}');
  await assert.rejects(readJsonFile(file), (error) => {
    assert.doesNotMatch(String(error.message), /sk-abcd|1234secret/);
    assert.match(error.message, /does not contain valid JSON/);
    return true;
  });
});
