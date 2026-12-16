/**
 * `struct login` and `struct logout`: save, or remove, one Struct server's address and a key for
 * it. A key is the only way in: there is no browser or device sign-in and nothing to choose
 * between.
 *
 * `login` checks the key with the server before saving it, with a read every Struct server
 * answers (`GET /api/monitors/templates`): 401 means the key was rejected; a 2xx answer, or 403
 * for a key that may not read monitors, means the server knows it. Otherwise nothing is saved.
 * The key comes from stdin (`--with-token`) or a hidden prompt in a terminal, never from an
 * argument, and is never printed.
 */

import { bindLogin, selectedCommand } from '../config/target.js';
import axios from 'axios';
import type { Command } from 'commander';
import { listMonitorTemplatesMonitorsTemplatesGet } from '../generated/core.js';
import { toCliError } from '../api/errors.js';
import { readTextInput } from '../cli/input.js';
import {
  authRequiredError,
  canPrompt,
  CliError,
  info,
  result,
  usageError,
} from '../cli/runtime.js';
import { promptSecret } from '../cli/secrets.js';
import { keyRequest, removeSavedKey, saveKey, serverOrigin } from './session.js';

export interface LoginOptions {
  withToken?: boolean;
}

/** Longer than any key a Struct server makes; a longer input is not one. */
const MAX_KEY_BYTES = 4096;

async function readKey(options: LoginOptions, server: string): Promise<string> {
  let key: string;
  if (options.withToken) {
    // A terminal would echo a pasted key and wait for end of input: refuse before reading.
    if (process.stdin.isTTY) {
      throw usageError(
        `Pipe the key on stdin, for example: ${selectedCommand()} login --with-token < key.txt, or leave out --with-token to type it unseen.`
      );
    }
    key = await readTextInput('-', {
      maxBytes: MAX_KEY_BYTES,
      tooLarge: () => usageError('The input is longer than any Struct key.', 'invalid_key'),
    });
  } else if (canPrompt()) {
    key = await promptSecret(`Key for ${server}`);
  } else {
    throw usageError(
      'Cannot ask for the key without an interactive terminal (or with STRUCT_PROMPT_DISABLED set). Pipe it in with --with-token.',
      'prompt_required'
    );
  }
  key = key.trim();
  if (!key) throw usageError('No key was given.', 'key_required');
  // Never repeat the input: it is a secret, or a mistyped one.
  if (/\s/.test(key)) {
    throw usageError('A key is one word, with no spaces or line breaks.', 'invalid_key');
  }
  return key;
}

/** Check the key with the server before it is saved. */
async function checkKey(server: string, key: string): Promise<void> {
  try {
    await listMonitorTemplatesMonitorsTemplatesGet(keyRequest(server, key));
  } catch (error) {
    const status = axios.isAxiosError(error) ? error.response?.status : undefined;
    if (status === 403) {
      info('The server knows this key, but it may not read monitors.');
      return;
    }
    if (status === 401) {
      throw authRequiredError(`Struct at ${server} rejected the key. Nothing was saved.`);
    }
    if (status === 404) {
      throw new CliError(
        'not_struct_server',
        `${server} answered HTTP 404 where a Struct server answers. Check the address; nothing was saved.`
      );
    }
    if (axios.isAxiosError(error) && !error.response) {
      // Named here: the server is not saved yet, so the shared mapping could not name it.
      throw new CliError(
        'network_error',
        `Could not reach Struct at ${server}. Nothing was saved.`
      );
    }
    const mapped = toCliError(error);
    if (mapped instanceof CliError) {
      throw new CliError(
        mapped.code,
        `${mapped.message} Nothing was saved.`,
        mapped.exitCode,
        mapped.details
      );
    }
    throw mapped;
  }
}

export async function loginCommand(options: LoginOptions): Promise<void> {
  const server = serverOrigin();
  const key = await readKey(options, server);
  await checkKey(server, key);
  bindLogin();
  await saveKey(server, key);
  if (process.env.STRUCT_TOKEN?.trim()) {
    info('STRUCT_TOKEN is set and wins over the saved key until it is unset.');
  }
  result({ server, saved: true }, `Saved the key for ${server}.`);
}

export async function logoutCommand(): Promise<void> {
  const saved = await removeSavedKey();
  const server = saved?.server;
  if (!saved) {
    result({ removed: false }, 'No key is saved.');
    return;
  }
  result(
    { removed: true, server },
    `Removed the saved key${server ? ` for ${server}` : ''} from this computer. The key itself ` +
      `works until it is revoked on the server (\`${selectedCommand()} keys api revoke <id>\` for an API key).`
  );
}

/** `struct login` and `struct logout`. */
export function registerLoginCommands(program: Command): void {
  program
    .command('login')
    .description('Save the address of your Struct server and a key for it')
    .option('--with-token', 'read the key from stdin instead of asking for it')
    .addHelpText(
      'after',
      `
The server checks the key before it is saved (exit 4 when it is rejected). It is saved in
~/.struct/servers/<profile>/key.json and sent only to that server.
  struct login --profile local --mode self-hosted --server <url> --with-token < key.txt`
    )
    .action(async (options: LoginOptions) => {
      await loginCommand(options);
    });
  program
    .command('logout')
    .description('Remove the saved key from this computer')
    .action(async () => {
      await logoutCommand();
    });
}
