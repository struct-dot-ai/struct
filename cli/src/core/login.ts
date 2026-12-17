/**
 * `struct login` and `struct logout`: save, or remove, one Struct server's address and a key for
 * it. The key is one an admin made, or, with `--device`, the token of a CLI session that the
 * person signed in to the server's web app approves (RFC 8628): it acts with that person's role.
 *
 * `login` checks the key with the server before saving it, with a read every Struct server
 * answers (`GET /api/monitors/templates`): 401 means the key was rejected; a 2xx answer, or 403
 * for a key that may not read monitors, means the server knows it. Otherwise nothing is saved.
 * The key comes from stdin (`--with-token`) or a hidden prompt in a terminal, never from an
 * argument, and is never printed.
 *
 * `--device` asks the server for a device code only when its metadata advertises a device
 * endpoint; a server without one is told apart from a refusal. `logout` of a CLI session's token
 * also ends that session on the server.
 */

import { bindLogin, selectedCommand } from '../config/target.js';
import axios from 'axios';
import type { Command } from 'commander';
import {
  discoverDeviceAuthorizationEndpoint,
  pollDeviceToken,
  startDeviceAuthorization,
} from '../auth/oauth-flow.js';
import { parseTimeoutSeconds } from '../cli/validation.js';
import { TIMEOUTS, USER_AGENT } from '../constants.js';
import { listMonitorTemplatesMonitorsTemplatesGet } from '../generated/core.js';
import { toCliError } from '../api/errors.js';
import { readTextInput } from '../cli/input.js';
import {
  authRequiredError,
  canPrompt,
  CliError,
  info,
  isJsonOutput,
  result,
  usageError,
  waitingEvent,
} from '../cli/runtime.js';
import { promptSecret } from '../cli/secrets.js';
import { keyRequest, removeSavedKey, saveKey, serverOrigin } from './session.js';

export interface LoginOptions {
  withToken?: boolean;
  device?: boolean;
  timeout?: string;
}

/** How a CLI session's token starts; any other key is one an admin made. */
const CLI_TOKEN_PREFIX = 'ut-';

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

/** A CLI session's token from a device code the person approves in the server's web app. */
async function deviceKey(server: string, timeout: string | undefined): Promise<string> {
  const timeoutMs = parseTimeoutSeconds(timeout, TIMEOUTS.LOGIN_DEFAULT_SECONDS);
  if (timeoutMs === null) {
    throw usageError('--timeout must be a whole number of seconds between 1 and 3600.');
  }
  const endpoint = await discoverDeviceAuthorizationEndpoint();
  if (!endpoint) {
    throw new CliError(
      'device_login_unsupported',
      `${server} does not offer device login. Ask an admin for a key and run \`${selectedCommand()} login --with-token\`.`
    );
  }
  const authorization = await startDeviceAuthorization(endpoint, timeoutMs);
  const waiting = authorization.waiting;
  waitingEvent({ ...waiting });
  if (isJsonOutput()) {
    info('The link and code are on the waiting_for_human line on stdout.');
  } else {
    info('Open this link, sign in to Struct and confirm the code:');
    info(`  ${waiting.url}`);
    info(`  Code: ${waiting.userCode}`);
  }
  info('\nWaiting for approval...');
  return (await pollDeviceToken(authorization)).access_token;
}

export async function loginCommand(options: LoginOptions): Promise<void> {
  const server = serverOrigin();
  if (options.device && options.withToken) {
    throw usageError('Use --device or --with-token, not both.');
  }
  if (!options.device && options.timeout !== undefined) {
    throw usageError('--timeout applies only to --device.');
  }
  const key = options.device
    ? await deviceKey(server, options.timeout)
    : await readKey(options, server);
  await checkKey(server, key);
  bindLogin();
  await saveKey(server, key);
  if (process.env.STRUCT_TOKEN?.trim()) {
    info('STRUCT_TOKEN is set and wins over the saved key until it is unset.');
  }
  if (options.device) {
    result(
      { server, saved: true, method: 'device' },
      `Signed in to ${server} with a device code. The CLI acts with your role there.`
    );
    return;
  }
  result({ server, saved: true }, `Saved the key for ${server}.`);
}

/** End a CLI session on its server; whether the server confirmed it. */
async function signOut(server: string, key: string): Promise<boolean> {
  try {
    await axios.post(`${server}/api/auth/sign-out`, undefined, {
      headers: { Authorization: `Bearer ${key}`, 'User-Agent': USER_AGENT },
      timeout: TIMEOUTS.DEFAULT_REQUEST_MS,
      maxRedirects: 0,
    });
    return true;
  } catch {
    // Already ended (401) or unreachable: the local copy is removed either way.
    return false;
  }
}

export async function logoutCommand(): Promise<void> {
  const saved = await removeSavedKey();
  const server = saved?.server;
  if (!saved) {
    result({ removed: false }, 'No key is saved.');
    return;
  }
  if (server && saved.key.startsWith(CLI_TOKEN_PREFIX)) {
    const ended = await signOut(server, saved.key);
    result(
      { removed: true, server, signedOut: ended },
      ended
        ? `Signed out of ${server} and removed the saved login from this computer.`
        : `Removed the saved login from this computer. ${server} did not confirm the sign-out; the session ends on its own after 30 days unused.`
    );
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
    .option('--device', 'sign in with a code you confirm in the Struct web app, as yourself')
    .option('--timeout <seconds>', 'with --device: how long to wait for approval (default 900)')
    .addHelpText(
      'after',
      `
The server checks the key before it is saved (exit 4 when it is rejected). It is saved in
~/.struct/servers/<profile>/key.json and sent only to that server.
  struct login --profile local --mode self-hosted --server <url> --with-token < key.txt
With --device, open the link it prints, sign in to Struct and confirm the code. The CLI then acts
with your role (admin or member) until you log out or the session ends.
  struct login --profile local --mode self-hosted --server <url> --device`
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
