/**
 * Credential file primitives: the config directory, atomic writes and a
 * cross-process lock. Credential files are only ever replaced by rename, so a
 * reader never sees a partially written file.
 */

import { selection } from './target.js';
import { AsyncLocalStorage } from 'async_hooks';
import crypto from 'crypto';
import fs from 'fs/promises';
import os from 'os';
import path from 'path';
import { CliError } from '../cli/runtime.js';
import { LOCAL_CONFIG, TIMEOUTS } from '../constants.js';

/** Keep named sessions, locks and selection state separate from the default Cloud store. */
export function configDir(): string {
  const root = path.join(os.homedir(), LOCAL_CONFIG.CONFIG_DIR);
  return selection.name === 'default' ? root : path.join(root, 'servers', selection.name);
}

/** Filesystem refusals that mean this machine cannot hold the CLI's files where it looks. */
const UNWRITABLE_CODES = new Set([
  'EACCES',
  'EPERM',
  'EROFS',
  'ENOENT',
  'ENOTDIR',
  'EEXIST', // a regular file sitting where a directory belongs
  'EISDIR', // a directory sitting where a regular file belongs
  'ENOSPC',
  'EDQUOT',
]);

/**
 * When `target` is in the config directory, a filesystem refusal becomes `local_storage_unavailable`,
 * which names the directory, instead of a bare `ENOENT ... mkdir`. Other files (an MCP client's
 * configuration) and other errors stay as they are.
 */
function asStorageError(target: string, error: unknown): unknown {
  const code = (error as NodeJS.ErrnoException).code;
  const relative = path.relative(configDir(), target);
  const inConfigDir = !relative.startsWith('..') && !path.isAbsolute(relative);
  if (!code || !UNWRITABLE_CODES.has(code) || !inConfigDir) return error;
  return new CliError(
    'local_storage_unavailable',
    `Struct could not save its files on this computer: saving ${target} failed (${code}). ` +
      `The CLI keeps logins in ${configDir()}; run it where that directory can be created ` +
      'and written (an agent sandbox may need write access there), or set HOME to a ' +
      'writable directory.'
  );
}

/** Run a step that creates or writes a directory or file; see {@link asStorageError}. */
async function saveLocally<T>(target: string, step: () => Promise<T>): Promise<T> {
  try {
    return await step();
  } catch (error) {
    throw asStorageError(target, error);
  }
}

/**
 * Read a JSON file, or null when it does not exist. A file holding JSON `null`
 * also reads as null, so a caller that writes the file back must not use this.
 * Invalid JSON throws an error naming only the file: the parser's message quotes
 * the contents, which may be credentials.
 */
export async function readJsonFile<T>(file: string): Promise<T | null> {
  let data: string;
  try {
    data = await fs.readFile(file, 'utf-8');
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') {
      return null;
    }
    throw error;
  }
  try {
    return JSON.parse(data) as T;
  } catch {
    throw new Error(`${file} does not contain valid JSON`);
  }
}

/**
 * Write `data` to a temporary file in the same directory, then rename it into
 * place. On any failure the temporary file (which may hold credentials) is
 * removed and the existing file is left as it was.
 */
export async function writeFileAtomic(file: string, data: string, mode = 0o600): Promise<void> {
  const directory = path.dirname(file);
  await saveLocally(directory, () => fs.mkdir(directory, { recursive: true, mode: 0o700 }));
  await assertLocksHeld();
  const temporary = `${file}.${process.pid}.${crypto.randomBytes(6).toString('hex')}.tmp`;
  const handle = await saveLocally(file, () => fs.open(temporary, 'wx', mode));
  try {
    try {
      await saveLocally(file, async () => {
        // The creation mode is filtered by the umask; set it explicitly.
        await handle.chmod(mode);
        await handle.writeFile(data); // a full disk can fail here, after the open worked
        await handle.sync();
      });
    } finally {
      await handle.close();
    }
    await assertLocksHeld(); // right before the file changes
    await saveLocally(file, () => fs.rename(temporary, file));
  } catch (error) {
    await fs.rm(temporary, { force: true }).catch(() => {});
    throw error;
  }
}

export async function removeFile(file: string): Promise<boolean> {
  await assertLocksHeld();
  try {
    await fs.unlink(file);
    return true;
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') {
      return false;
    }
    throw error;
  }
}

function processIsAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return (error as NodeJS.ErrnoException).code === 'EPERM';
  }
}

/*
 * Cross-process lock.
 *
 * A held lock is a directory at `lockPath` containing exactly one file, named
 * by its owner's random token (contents: pid and host). It is installed whole:
 * the owner prepares `<lockPath>.<token>.tmp/<token>` and renames the directory
 * into place, which fails while another lock is there. So a held lock is never
 * empty and is always identified by its token.
 *
 * Every removal (the owner's release, or a waiter recovering a stale lock)
 * unlinks `<lockPath>/<token>` for the token it saw. A token's file can be
 * unlinked only once and only while that lock is the one in place, so two
 * waiters recovering the same stale lock, or an owner releasing after its
 * lock was recovered, can never remove a newer owner's lock. The emptied
 * directory is then removed with rmdir, which only removes an empty directory:
 * it fails harmlessly if a new lock has already replaced it.
 *
 * A lock is recovered only when its owner is known to be gone: an owner on
 * this host whose pid no longer exists. A dead process cannot resume, so it can
 * never write after its lock was recovered. Nothing else is ever taken over:
 * not a living owner on this host however old its lock, and not an owner on
 * another host sharing this home directory, or one whose lock file cannot be
 * read. Such an owner may only be suspended, and a check before each write
 * cannot stop a suspended owner whose rename is already under way, so taking
 * its lock could let it overwrite a newer login. Waiting for it ends after
 * LOCK_WAIT_MS with `credential_locked`, naming the lock to delete once no
 * struct command is running on the other computer.
 *
 * Writes and removals made under locks still check that each lock's token file
 * is there (`assertLocksHeld`), so a lock deleted by hand mid-command stops
 * that command's later writes.
 */

interface LockOwner {
  pid?: unknown;
  host?: unknown;
}

type LockState =
  | { kind: 'missing' }
  | { kind: 'empty' }
  | { kind: 'held'; token: string; owner: LockOwner | null; stale: boolean };

async function readLock(lockPath: string): Promise<LockState> {
  let entries: string[];
  try {
    entries = await fs.readdir(lockPath);
  } catch (error) {
    const code = (error as NodeJS.ErrnoException).code;
    if (code === 'ENOENT') return { kind: 'missing' };
    if (code === 'ENOTDIR') return { kind: 'held', token: '', owner: null, stale: false }; // not ours: wait, never remove
    throw error;
  }
  const token = entries[0];
  if (!token) {
    return { kind: 'empty' };
  }
  let owner: LockOwner | null = null;
  try {
    const parsed = JSON.parse(await fs.readFile(path.join(lockPath, token), 'utf-8')) as unknown;
    if (parsed && typeof parsed === 'object') owner = parsed as LockOwner;
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') {
      return { kind: 'missing' }; // released meanwhile: try again
    }
    // An owner that cannot be read cannot be checked: it is kept.
  }
  const stale =
    owner?.host === os.hostname() && typeof owner.pid === 'number' && !processIsAlive(owner.pid);
  return { kind: 'held', token, owner, stale };
}

/** Why waiting for `lockPath` failed, and what the person can do about it. */
function lockedError(lockPath: string, lock: LockState): CliError {
  const owner = lock.kind === 'held' ? lock.owner : null;
  const pid = typeof owner?.pid === 'number' ? owner.pid : null;
  if (owner?.host === os.hostname() && pid !== null) {
    return new CliError(
      'credential_locked',
      `Another struct process (pid ${pid}) is still using the saved login (lock: ${lockPath}). Try again when it finishes.`
    );
  }
  const holder =
    typeof owner?.host === 'string'
      ? `a struct process on ${owner.host}${pid !== null ? ` (pid ${pid})` : ''}`
      : 'a struct process this computer cannot identify';
  return new CliError(
    'credential_locked',
    `The saved login is locked by ${holder} (lock: ${lockPath}). A lock held on another computer ` +
      'that shares this home directory is never taken over, since that process may only be paused. ' +
      `If no struct command is running there, delete ${lockPath} and try again.`
  );
}

/** Remove the lock identified by `token`, and nothing else (see above). */
async function removeLock(lockPath: string, token: string): Promise<void> {
  try {
    await fs.unlink(path.join(lockPath, token));
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') {
      return; // already removed; whatever is there now belongs to someone else
    }
    throw error;
  }
  await fs.rmdir(lockPath).catch(() => {});
}

/** The locks this async context holds, so writes can check they are still owned. */
const heldLocks = new AsyncLocalStorage<HeldLock[]>();

interface HeldLock {
  lockPath: string;
  token: string;
  /** Set once released, for async work that outlives the lock it started under. */
  released: boolean;
}

/** Fail instead of writing when a lock this process took is gone (deleted by hand; see above). */
async function assertLocksHeld(): Promise<void> {
  for (const { lockPath, token, released } of heldLocks.getStore() ?? []) {
    if (released) continue;
    try {
      await fs.access(path.join(lockPath, token));
    } catch {
      throw new CliError(
        'credential_locked',
        `The lock on the saved login was removed while this command held it (lock: ${lockPath}); nothing was written. Try again.`
      );
    }
  }
}

/**
 * Run `fn` while holding an exclusive lock. Other CLI processes wait (bounded)
 * instead of acting on the same credentials at the same time.
 */
export async function withFileLock<T>(
  lockPath: string,
  fn: () => Promise<T>,
  { waitMs = TIMEOUTS.LOCK_WAIT_MS }: { waitMs?: number } = {}
): Promise<T> {
  const directory = path.dirname(lockPath);
  await saveLocally(directory, () => fs.mkdir(directory, { recursive: true, mode: 0o700 }));
  const token = crypto.randomBytes(16).toString('hex');
  const staging = `${lockPath}.${token}.tmp`;
  const stagedFile = path.join(staging, token);
  await saveLocally(lockPath, () => fs.mkdir(staging, { mode: 0o700 }));
  try {
    await saveLocally(lockPath, () =>
      fs.writeFile(stagedFile, JSON.stringify({ pid: process.pid, host: os.hostname() }), {
        mode: 0o600,
      })
    );
    const deadline = Date.now() + waitMs;
    let lock: LockState = { kind: 'missing' };
    for (;;) {
      try {
        await fs.rename(staging, lockPath);
        break;
      } catch (error) {
        const code = (error as NodeJS.ErrnoException).code ?? '';
        // Held (EEXIST/ENOTEMPTY), or a directory Windows will not replace (EPERM/EACCES).
        if (!['EEXIST', 'ENOTEMPTY', 'EPERM', 'EACCES', 'ENOTDIR'].includes(code)) {
          throw asStorageError(lockPath, error);
        }
      }
      if (Date.now() > deadline) {
        throw lockedError(lockPath, lock);
      }
      lock = await readLock(lockPath);
      if (lock.kind === 'empty') {
        // A release or recovery between its unlink and rmdir, or one that crashed there.
        await fs.rmdir(lockPath).catch(() => {});
      } else if (lock.kind === 'held' && lock.stale) {
        await removeLock(lockPath, lock.token);
      } else if (lock.kind === 'held') {
        await new Promise((resolve) => setTimeout(resolve, 50 + Math.random() * 50));
      }
    }
  } catch (error) {
    await fs.rm(staging, { recursive: true, force: true }).catch(() => {});
    throw error;
  }
  const held: HeldLock = { lockPath, token, released: false };
  try {
    return await heldLocks.run([...(heldLocks.getStore() ?? []), held], fn);
  } finally {
    held.released = true;
    // Best effort: a lock left behind by a failed release is recovered once this process exits.
    await removeLock(lockPath, token).catch(() => {});
  }
}
