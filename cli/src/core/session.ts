import { USER_AGENT } from '../constants.js';
import { configDir, writeFileAtomic, withFileLock } from '../config/files.js';
import { environmentToken, mismatch, selectedCommand, target } from '../config/target.js';
import axios from 'axios';
import { readFileSync } from 'node:fs';
import { rm } from 'node:fs/promises';
import path from 'node:path';
import { toCliError, useServerOrigin } from '../api/errors.js';
import { authRequiredError, CliError, shellArg } from '../cli/runtime.js';
import type { Credential, Operation } from '../observability/edition.js';
import { TIMEOUTS } from '../observability/timeouts.js';

/** A server and the key saved for it. */
export interface SavedKey {
  server: string;
  key: string;
  savedAt: string;
  name: string;
  mode: 'self-hosted';
}

/** What a command signs in with: the key, where it came from, and the server it goes to. */
interface KeyCredential {
  key: string;
  source: 'env' | 'saved';
  server: string;
}

export function keyFile(): string {
  return path.join(configDir(), 'key.json');
}

/** The saved server and key, or null when none is saved. */
export function readSavedKey(): SavedKey | null {
  let text: string;
  try {
    text = readFileSync(keyFile(), 'utf8');
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') return null;
    throw new CliError(
      'saved_key_unreadable',
      `Cannot read ${keyFile()} (${(error as NodeJS.ErrnoException).code ?? 'error'}).`
    );
  }
  let saved: Partial<SavedKey> | null = null;
  try {
    saved = JSON.parse(text) as Partial<SavedKey>;
  } catch {
    // reported below
  }
  const { name, origin } = target();
  if (
    !saved ||
    saved.mode !== 'self-hosted' ||
    saved.name !== name ||
    saved.server !== origin ||
    typeof saved.key !== 'string' ||
    !saved.key
  )
    mismatch();
  return saved as SavedKey;
}

export function serverOrigin() {
  return target().origin;
}

// Errors such as "Could not reach Struct at …" name this server.
useServerOrigin(serverOrigin);

/** The key for this command: STRUCT_TOKEN, else the key saved for this server. */
export async function resolveKey(): Promise<Credential> {
  const server = serverOrigin();
  const token = environmentToken();
  if (token) {
    return { key: token, source: 'env', server } satisfies KeyCredential as unknown as Credential;
  }
  const saved = target().name === 'default' ? null : readSavedKey();
  if (saved && saved.server === server) {
    return {
      key: saved.key,
      source: 'saved',
      server,
    } satisfies KeyCredential as unknown as Credential;
  }
  const login =
    target().name === 'default'
      ? `struct --profile local --mode self-hosted --server ${shellArg(server)} login`
      : `${selectedCommand()} login`;
  throw authRequiredError(`No key for this server. Run \`${login}\`.`);
}

/** Request options for the server's API with a key: no redirects, the default timeout. */
export function keyRequest(server: string, key: string) {
  return {
    baseURL: `${server}/api`,
    headers: { 'User-Agent': USER_AGENT, Authorization: `Bearer ${key}` },
    timeout: TIMEOUTS.DEFAULT_REQUEST_MS,
    maxRedirects: 0,
  };
}

/**
 * Run a generated operation with the command's key. A 401 means the server does not accept the
 * key (exit 4); every other refusal keeps the server's code (`toCliError`).
 */
export async function callWithKey<T>(operation: Operation<T>, credential: Credential): Promise<T> {
  const { key, source, server } = credential as unknown as KeyCredential;
  try {
    return (await operation(keyRequest(server, key))).data;
  } catch (error) {
    if (axios.isAxiosError(error) && error.response?.status === 401) {
      throw authRequiredError(
        source === 'env'
          ? `Struct at ${server} rejected STRUCT_TOKEN. Set it to a valid key, or unset it to use the saved key.`
          : `Struct at ${server} rejected the saved key. Run \`${selectedCommand()} login\` to save a valid one.`
      );
    }
    throw toCliError(error);
  }
}

export async function saveKey(server: string, key: string): Promise<void> {
  const saved: SavedKey = {
    name: target().name,
    mode: 'self-hosted',
    server,
    key,
    savedAt: new Date().toISOString(),
  };
  await withFileLock(keyFile() + '.lock', async () => {
    readSavedKey();
    await writeFileAtomic(keyFile(), JSON.stringify(saved) + '\n');
  });
}

export async function removeSavedKey() {
  return withFileLock(keyFile() + '.lock', async () => {
    const saved = readSavedKey();
    if (saved) await rm(keyFile());
    return saved;
  });
}
