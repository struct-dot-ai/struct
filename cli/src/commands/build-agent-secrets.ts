/**
 * `struct agent jobs build secrets list|set|remove`: the environment variables the Struct Build
 * Agent gets when it works on the workspace's repositories (Fix settings > Secrets in the web
 * app; they apply to every agent configuration).
 *
 * - Workspace admins, with an ordinary login (no `--admin`): Fix agent secrets are normal
 *   configuration, not credentials that let something into Struct. Struct checks the
 *   current role on every request (`admin_required` for a member).
 * - Values are write-only. Struct returns variable names only, and the CLI never prints a
 *   value. `set` reads it from stdin (`--stdin`), from an environment variable the caller
 *   names (`--from-env VAR`; never implicitly, so `set HOME` cannot send the caller's own
 *   HOME), or from a hidden prompt in a terminal.
 */

import {
  createUpdateAgentSecretRouteAgentsSecretPut,
  deleteAgentSecretRouteAgentsSecretDelete,
  getAgentSecretRouteAgentsSecretGet,
} from '../generated/cloud.js';
import { ApiError } from '../api/errors.js';
import { callSetup } from '../api/setup.js';
import { resolveCredential } from '../auth/credentials.js';
import {
  CliError,
  canPrompt,
  info,
  isJsonOutput,
  plainText,
  result,
  usageError,
} from '../cli/runtime.js';
import { promptSecret } from '../cli/secrets.js';
import { selectedCommand, terminalCommand } from '../config/target.js';

/** The workspace secret the Struct Build Agent reads (the web app's Secrets editor). */
export const AGENT_SECRET_NAME = 'code-agent-env';
/**
 * Names the Build Agent can use: environment variable names, as Struct enforces on save.
 * Checked first so a typo never reaches a request.
 */
const VARIABLE_NAME = /^[A-Za-z_][A-Za-z0-9_]*$/;
/** Removal accepts any saved name (older ones may not follow the rule), one plain word. */
const SAVED_NAME = /^[^\s\p{Cc}]+$/u;

function checkName(name: string): string {
  if (!VARIABLE_NAME.test(name)) {
    throw usageError(
      `"${plainText(name)}" is not an environment variable name: start with a letter or ` +
        'underscore, then use letters, digits or underscores.',
      // The same code Struct answers with, so callers branch on one name.
      'invalid_secret_name'
    );
  }
  return name;
}

function checkSavedName(name: string): string {
  if (!SAVED_NAME.test(name)) {
    throw usageError(`"${plainText(name)}" is not a saved name.`);
  }
  return name;
}

/** Saved variable names; a workspace that never saved one has none (Struct answers 404). */
async function savedNames(
  credential: Awaited<ReturnType<typeof resolveCredential>>
): Promise<string[]> {
  try {
    const metadata = await callSetup(
      (request) => getAgentSecretRouteAgentsSecretGet({ secretName: AGENT_SECRET_NAME }, request),
      credential
    );
    return metadata.keys;
  } catch (error) {
    if (error instanceof ApiError && error.status === 404) return [];
    throw error;
  }
}

export async function buildAgentSecretsListCommand(): Promise<void> {
  const credential = await resolveCredential();
  const names = await savedNames(credential);
  if (isJsonOutput()) {
    result({ secrets: names });
    return;
  }
  if (names.length === 0) {
    info(`No secrets. Add one with \`${selectedCommand()} agent jobs build secrets set <NAME>\`.`);
    return;
  }
  result(null, names.join('\n'));
}

export interface BuildAgentSecretsSetOptions {
  stdin?: boolean;
  fromEnv?: string;
}

async function readStdin(): Promise<string> {
  const chunks: Buffer[] = [];
  for await (const chunk of process.stdin) {
    chunks.push(typeof chunk === 'string' ? Buffer.from(chunk) : chunk);
  }
  // `echo value |` adds one line ending; anything else in the value is kept as given.
  return Buffer.concat(chunks)
    .toString('utf8')
    .replace(/\r?\n$/, '');
}

/** The value from stdin (--stdin), a named environment variable (--from-env), or a prompt. */
async function readValue(
  name: string,
  options: BuildAgentSecretsSetOptions,
  env: NodeJS.ProcessEnv,
  beforePrompt: () => Promise<unknown>
): Promise<string> {
  let value: string | undefined;
  if (options.stdin) {
    // A terminal would echo the secret as it is typed or pasted.
    if (process.stdin.isTTY) {
      throw usageError('Pipe a value, or omit --stdin for the hidden prompt.', 'value_required');
    }
    value = await readStdin();
  } else if (options.fromEnv !== undefined) {
    value = env[options.fromEnv];
    // An unset name can still resolve an inherited property (toString, __proto__).
    if (typeof value !== 'string' || !value) {
      throw usageError(
        `The environment variable ${options.fromEnv} is not set or empty.`,
        'value_required'
      );
    }
  } else if (canPrompt()) {
    // Ask Struct first, so a member is refused before typing a secret.
    await beforePrompt();
    value = await promptSecret(name, { mask: '*' });
  } else {
    throw usageError(
      `Give the value of ${name} on stdin with --stdin, or name an environment variable with --from-env.`,
      'value_required'
    );
  }
  if (!value) {
    throw usageError(`The value of ${name} is empty.`, 'value_required');
  }
  return value;
}

export async function buildAgentSecretsSetCommand(
  name: string,
  options: BuildAgentSecretsSetOptions,
  env: NodeJS.ProcessEnv = process.env
): Promise<void> {
  checkName(name);
  if (options.stdin && options.fromEnv !== undefined) {
    throw usageError('Use either --stdin or --from-env, not both.');
  }
  // The login first: a signed-out caller is refused before giving a value.
  const credential = await resolveCredential();
  const value = await readValue(name, options, env, () => savedNames(credential));
  const saved = await callSetup(
    (request) =>
      createUpdateAgentSecretRouteAgentsSecretPut(
        { secretName: AGENT_SECRET_NAME, entries: [{ key: name, value }] },
        request
      ),
    credential
  );
  info(`Saved ${name}. Struct will not show its value again.`);
  result({ name, saved: true, secrets: saved.keys });
}

export async function buildAgentSecretsRemoveCommand(name: string): Promise<void> {
  checkSavedName(name);
  const credential = await resolveCredential();
  try {
    await callSetup(
      (request) =>
        deleteAgentSecretRouteAgentsSecretDelete(
          { secretName: AGENT_SECRET_NAME, key: name },
          request
        ),
      credential
    );
  } catch (error) {
    if (error instanceof ApiError && error.status === 404) {
      throw new CliError(
        'secret_not_found',
        `No secret named ${name}. Run \`${terminalCommand()} agent jobs build secrets list\` to see the saved names.`
      );
    }
    throw error;
  }
  info(`Removed ${name}.`);
  result({ name, removed: true });
}
