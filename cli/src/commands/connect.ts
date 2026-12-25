/**
 * `struct connect <provider>`: connect an observability tool with its API key in one step
 * (`POST /api/connections`). Struct checks the key with the provider, saves it with the
 * connection, and tests the saved connection; connecting the same account again updates it.
 *
 * Fields, flags and environment variables come from the server's connection catalog
 * (`GET /api/connections/catalog`), so they always match the server. Secrets come
 * from an environment variable, stdin (`--<secret>-stdin` or `--stdin`) or a hidden prompt; a
 * secret given as a flag works with a warning. Without a terminal nothing is asked: a missing
 * value is a usage error naming its flag and variable. Every check stays on the server.
 *
 * A field with a file flag in the catalog (`fileFlag`/`fileEnvVar`: Google Cloud's `--key-file` and
 * `GOOGLE_APPLICATION_CREDENTIALS`, Kubernetes `--ca-cert-file` and `--kubeconfig`) is read from that
 * file; the file's contents are sent, never its path. A flag that only one authentication method shows
 * picks that method when it was not given (`--kubeconfig` picks `kubeconfig`).
 *
 * A provider whose setup Struct makes (`setupCommands` in the catalog: AWS, Azure, Google Cloud,
 * Kubernetes) also takes `--print-commands`: the server makes the commands for this workspace from the
 * permission catalog, filled in with the values the catalog's `setupFields` name (the AWS region; Azure
 * the client ID, subscription, region and resource group; the Google Cloud project; the Kubernetes
 * namespace) and any value it generates
 * (the AWS External ID), and the CLI prints them for the person to run. The CLI never runs them.
 * A refusal the server marks as worth repeating (`permissions_propagating`) is repeated within the
 * server's window (`withPropagationRetry`).
 *
 */

import { open as openFile } from 'node:fs/promises';
import chalk from 'chalk';
import {
  createConnectionConnectionsPost,
  getConnectionCatalogConnectionsCatalogGet,
  prepareConnectionSetupConnectionsSetupPost,
  testConnectionFieldsConnectionsTestPost,
} from '../generated/cloud.js';
import type {
  ConnectionField,
  ConnectionSetup,
  ConnectionSetupMaterial,
  CreateConnectionResult,
} from '../generated/cloud.js';
import { withPropagationRetry } from '../api/retry.js';
import { callSetup } from '../api/setup.js';
import { type Credential, resolveCredential } from '../auth/credentials.js';
import { canPrompt, CliError, info, result, usageError } from '../cli/runtime.js';
import { promptSecret } from '../cli/secrets.js';
import { onSelectedServer, selectedCommand } from '../config/target.js';
import { TIMEOUTS } from '../constants.js';
import { authorizeCustomMcp } from './custom-mcp-oauth.js';
/** Providers `struct connect` connects today (for help text; the server decides). */
export const CONNECT_PROVIDERS = [
  'datadog',
  'grafana',
  'loki',
  'prometheus',
  'axiom',
  'betterstack',
  'mezmo',
  'sumologic',
  'render',
  'aws',
  'azure',
  'gcp',
  'kubernetes',
  'postgres',
  'planetscale',
  'bigquery',
  'snowflake',
  'custom-mcp',
] as const;

const PROVIDER = /^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$/;
const OPTION = /^--[a-z0-9][a-z0-9-]*$/;

type CreateBody = Parameters<typeof createConnectionConnectionsPost>[0];

export interface ConnectOptions {
  name?: string;
  instructions?: string;
  stdin?: boolean;
  printCommands?: boolean;
  testOnly?: boolean;
}

/** An environment variable name, as `--<secret-flag>-env` takes it. */
const ENV_NAME = /^[A-Za-z_][A-Za-z0-9_]{0,127}$/;

/** Options after the provider, as typed: `--flag value` or `--flag=value`, and bare switches. */
interface ParsedOptions {
  values: Map<string, string>;
  switches: Set<string>;
}

const SWITCHES = new Set(['--stdin', '--json']);

/**
 * Options after the provider. `valueFlags` are the options that take a value (the catalog's flags,
 * `--name`, `--instructions`), `stdinFlags` the `--<secret>-stdin` switches. Errors name only
 * Struct's own words: a stray argument or an unknown option can be a pasted secret, so it is
 * checked against the known options before any message could mention it.
 */
export function parseOptions(
  words: string[],
  stdinFlags: Set<string>,
  valueFlags: Set<string>,
  provider: string,
  // What a stray word follows and where help is, for the message (connect's by default).
  usage: { after: string; help: string } = {
    after: 'the provider',
    help: `${selectedCommand()} connect --help`,
  }
): ParsedOptions {
  const values = new Map<string, string>();
  const switches = new Set<string>();
  for (let index = 0; index < words.length; index++) {
    const word = words[index];
    const equals = word.indexOf('=');
    const name = equals > 0 ? word.slice(0, equals) : word;
    if (!OPTION.test(name)) {
      throw usageError(
        `Unexpected argument after ${usage.after}. Give values as --flag value; run \`${usage.help}\`.`
      );
    }
    if (!SWITCHES.has(name) && !stdinFlags.has(name) && !valueFlags.has(name)) {
      throw usageError(
        `Unknown option for ${provider}. Options: ${[...valueFlags, ...stdinFlags, '--stdin'].join(', ')}. ` +
          `Run \`${selectedCommand()} connections catalog ${provider}\` for each field.`
      );
    }
    if (SWITCHES.has(name) || stdinFlags.has(name)) {
      if (equals > 0) {
        throw usageError(`${name} takes no value.`);
      }
      switches.add(name);
      continue;
    }
    if (equals > 0) {
      values.set(name, word.slice(equals + 1));
      continue;
    }
    const next = words[index + 1];
    if (next === undefined || (next.startsWith('--') && OPTION.test(next.split('=')[0]))) {
      throw usageError(`${name} needs a value.`);
    }
    values.set(name, next);
    index++;
  }
  return { values, switches };
}

/** Whether `field` applies, given the other values (as the server's `visible`). */
function visible(field: ConnectionField, values: Record<string, string>): boolean {
  return Object.entries(field.showIf ?? {}).every(([name, allowed]) =>
    (allowed as string[]).includes(values[name] ?? '')
  );
}

/**
 * A select value as typed (`grafana-cloud`, `header`) as the option it names: dashes become
 * underscores, then a unique option that starts with it or has it as a word. Anything else is
 * sent unchanged and the server says which values it takes.
 */
export function optionValue(field: ConnectionField, typed: string): string {
  const options = (field.options ?? []).map((option) => option.value);
  if (!options.length || options.includes(typed)) {
    return typed;
  }
  const normal = typed.trim().toLowerCase().replace(/-/g, '_');
  if (options.includes(normal)) {
    return normal;
  }
  const matches = options.filter(
    (option) => option.startsWith(normal) || option.split('_').includes(normal)
  );
  return matches.length === 1 ? matches[0] : typed;
}

/**
 * A secret piped on stdin. A terminal is refused: what is pasted there is echoed (and it waits for
 * end of input); the hidden prompt is the way to type a secret in a terminal.
 */
export async function readStdin(
  input: NodeJS.ReadableStream & { isTTY?: boolean } = process.stdin
): Promise<string> {
  if (input.isTTY) {
    throw usageError('Pipe the secret on stdin, or omit the stdin flag to use the hidden prompt.');
  }
  const chunks: Buffer[] = [];
  for await (const chunk of input) {
    chunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(String(chunk)));
  }
  // One trailing newline (from `echo` or a file) is not part of the secret.
  return Buffer.concat(chunks)
    .toString('utf8')
    .replace(/\r?\n$/, '');
}

/** A value typed in a terminal: a secret hidden (nothing echoed), a choice from its options. */
export async function prompt(field: ConnectionField): Promise<string> {
  if (field.secret) return promptSecret(field.label);
  const { default: inquirer } = await import('inquirer');
  const ask = inquirer.createPromptModule({ output: process.stderr });
  const choices = field.options?.length ? field.options.map((option) => option.value) : null;
  const { value } = await ask<{ value: string }>([
    choices
      ? { type: 'list', name: 'value', message: `${field.label}:`, choices }
      : { type: 'input', name: 'value', message: `${field.label}:` },
  ]);
  return value;
}

/**
 * The most a value file may hold (a Google Cloud key file is about 2 KB; a kubeconfig with inline
 * certificates a few KB). Exported for tests.
 */
export const SECRET_FILE_LIMIT = 1024 * 1024;

/**
 * At most `limit + 1` bytes of a file (enough to tell it is too large), the handle closed on every
 * exit. Exported for tests.
 */
export async function readAtMost(path: string, limit: number): Promise<Buffer> {
  const handle = await openFile(path, 'r');
  try {
    const buffer = Buffer.alloc(limit + 1);
    let filled = 0;
    while (filled < buffer.length) {
      const { bytesRead } = await handle.read(buffer, filled, buffer.length - filled, null);
      if (bytesRead === 0) break;
      filled += bytesRead;
    }
    return buffer.subarray(0, filled);
  } finally {
    await handle.close();
  }
}

/**
 * A value file's contents (`fileFlag`, `fileEnvVar`, `--field-file`). Errors name the flag or variable,
 * never the path or the contents (a mistyped path can be a pasted secret).
 */
export async function readSecretFile(
  path: string,
  source: string,
  read: (path: string) => Promise<Buffer> = (file) => readAtMost(file, SECRET_FILE_LIMIT)
): Promise<string> {
  let bytes: Buffer;
  try {
    bytes = await read(path);
  } catch {
    throw usageError(
      `Could not read the file named by ${source}. Check the path.`,
      'file_unreadable'
    );
  }
  if (bytes.length > SECRET_FILE_LIMIT) {
    throw usageError(`The file named by ${source} is larger than 1 MB.`, 'file_too_large');
  }
  return bytes.toString('utf8');
}

function camel(key: string): string {
  return key.replace(/_([a-z0-9])/g, (_, letter: string) => letter.toUpperCase());
}

/**
 * Catalog field values from flags, environment variables, stdin and (in a terminal) prompts.
 * Exported for tests.
 */
export async function collectConnectFields(
  setup: ConnectionSetup,
  parsed: ParsedOptions,
  {
    env = process.env,
    stdin = readStdin,
    interactive = canPrompt(),
    ask = prompt,
    readFile,
  }: {
    env?: NodeJS.ProcessEnv;
    stdin?: () => Promise<string>;
    interactive?: boolean;
    ask?: (field: ConnectionField) => Promise<string>;
    readFile?: (path: string) => Promise<Buffer>;
  } = {}
): Promise<Record<string, string>> {
  const fields = setup.fields ?? [];
  const byFlag = new Map(fields.map((field) => [field.flag, field]));
  const byFileFlag = new Map(
    fields.filter((field) => field.fileFlag).map((field) => [field.fileFlag as string, field])
  );
  // `--<secret-flag>-env NAME` (`--connection-string-env PG_URL`): the secret is read from the named
  // variable, so neither it nor its value is in the shell history.
  const byEnvFlag = new Map(
    fields.filter((field) => field.secret).map((field) => [`${field.flag}-env`, field])
  );
  const values: Record<string, string> = {};
  const given = new Set<string>();

  for (const [flag, value] of parsed.values) {
    const fromEnvName = byEnvFlag.get(flag);
    if (fromEnvName) {
      // Neither the name nor the value is repeated: a pasted secret can land in either.
      if (!ENV_NAME.test(value)) {
        throw usageError(`${flag} takes the name of an environment variable, like PG_URL.`);
      }
      if (given.has(fromEnvName.key)) {
        throw usageError(
          `Give ${fromEnvName.key} one way: ${flag}, ${fromEnvName.flag} or a file.`
        );
      }
      // An own string only: process.env also answers inherited names (constructor, __proto__).
      const named = Object.prototype.hasOwnProperty.call(env, value) ? env[value] : undefined;
      if (typeof named !== 'string' || !named) {
        throw usageError(
          `The environment variable named by ${flag} is not set or is empty.`,
          'missing_fields'
        );
      }
      values[fromEnvName.key] = named;
      given.add(fromEnvName.key);
      continue;
    }
    const fromFile = byFileFlag.get(flag);
    if (fromFile) {
      if (given.has(fromFile.key)) {
        throw usageError(`Give ${fromFile.flag} or ${flag}, not both.`);
      }
      values[fromFile.key] = await readSecretFile(value, flag, readFile);
      given.add(fromFile.key);
      continue;
    }
    const field = byFlag.get(flag);
    if (!field) {
      throw usageError(
        `Unknown option for ${setup.provider}. Options: ${[...byFlag.keys(), ...byFileFlag.keys(), '--name', '--instructions'].join(', ')}. ` +
          `Run \`${selectedCommand()} connections catalog ${setup.provider}\` for each field.`
      );
    }
    if (given.has(field.key)) {
      throw usageError(`Give ${flag} or ${field.fileFlag}, not both.`);
    }
    if (field.secret) {
      info(
        chalk.yellow(
          `Warning: ${flag} may be saved in your shell history. Prefer ${field.envVar}${field.fileFlag ? `, ${field.fileFlag}` : ''} or ${flag}-stdin.`
        )
      );
    }
    values[field.key] = value;
    given.add(field.key);
  }
  // A flag only one authentication method or deployment shows picks it, unless that was given too
  // (`--kubeconfig` and `--kubeconfig-yaml-stdin` pick kubeconfig). Environment variables never pick
  // one. Flags of two different methods are refused rather than one silently dropped.
  const picked = new Map<string, Set<string>>();
  for (const field of fields.filter(
    (candidate) => given.has(candidate.key) || parsed.switches.has(`${candidate.flag}-stdin`)
  )) {
    for (const [selector, allowed] of Object.entries(field.showIf ?? {})) {
      if ((allowed as string[]).length === 1 && !given.has(selector)) {
        picked.set(selector, (picked.get(selector) ?? new Set()).add((allowed as string[])[0]));
      }
    }
  }
  for (const [selector, choices] of picked) {
    if (choices.size > 1) {
      const selectorFlag = fields.find((field) => field.key === selector)?.flag ?? selector;
      throw usageError(
        `These options belong to different authentication methods (${[...choices].join(', ')}). ` +
          `Give the options of one method, or choose it with ${selectorFlag}.`
      );
    }
    values[selector] = [...choices][0];
    given.add(selector);
  }
  for (const field of fields) {
    const fromEnv = env[field.envVar];
    if (!given.has(field.key) && fromEnv) {
      values[field.key] = fromEnv;
    }
  }
  // Aliases (`--auth header`, `--deployment bearer`) become option values before any `showIf`
  // decision, such as which secret `--stdin` holds.
  for (const field of fields) {
    if (field.options?.length && values[field.key]) {
      values[field.key] = optionValue(field, values[field.key]);
    }
  }

  // stdin: one secret per run.
  const stdinFields = fields.filter(
    (field) => field.secret && parsed.switches.has(`${field.flag}-stdin`)
  );
  if (stdinFields.length + (parsed.switches.has('--stdin') ? 1 : 0) > 1) {
    throw usageError('stdin holds one secret per run. Give the others as environment variables.');
  }
  const withDefaults = (): Record<string, string> => {
    const filled = { ...values };
    for (const field of fields) {
      if (!filled[field.key] && field.default) {
        filled[field.key] = field.default;
      }
    }
    return filled;
  };
  if (parsed.switches.has('--stdin')) {
    const current = withDefaults();
    const open = fields.filter(
      (field) =>
        field.secret && visible(field, current) && !given.has(field.key) && !values[field.key]
    );
    if (open.length !== 1) {
      const forms = fields.filter((field) => field.secret).map((field) => `${field.flag}-stdin`);
      throw usageError(
        open.length
          ? `--stdin cannot tell which secret it holds. Use one of: ${forms.join(', ')}.`
          : 'No secret is left to read from --stdin.'
      );
    }
    stdinFields.push(open[0]);
  }
  for (const field of stdinFields) {
    if (given.has(field.key)) {
      throw usageError(`${field.flag} was given twice: once on stdin and once as a flag or file.`);
    }
    values[field.key] = await stdin();
    given.add(field.key);
  }
  // A file named by an environment variable (GOOGLE_APPLICATION_CREDENTIALS) comes last: a value
  // given any other way wins, so a variable set for other tools never blocks --stdin.
  for (const field of fields) {
    const path = field.fileEnvVar ? env[field.fileEnvVar] : undefined;
    if (!given.has(field.key) && !values[field.key] && path) {
      info(`Reading ${field.label} from the file named by ${field.fileEnvVar}.`);
      values[field.key] = await readSecretFile(path, field.fileEnvVar as string, readFile);
    }
  }

  const filled = withDefaults();
  for (const field of fields) {
    if (field.options?.length && filled[field.key]) {
      filled[field.key] = optionValue(field, filled[field.key]);
    }
  }

  // A value Struct generates (the AWS External ID) comes from `--print-commands`, never a prompt.
  const ungenerated = fields.filter(
    (field) => field.required && field.generated && visible(field, filled) && !filled[field.key]
  );
  if (ungenerated.length) {
    throw usageError(
      `Missing ${ungenerated.map((field) => `${field.flag} (or ${field.envVar})`).join(', ')}: Struct ` +
        `generates it for each new connection. Run \`${selectedCommand()} connect ${setup.provider} --print-commands\` for it ` +
        'and the setup commands, run those, then connect with the command it prints.',
      'missing_fields'
    );
  }
  const missing = fields.filter(
    (field) => field.required && !field.generated && visible(field, filled) && !filled[field.key]
  );
  if (missing.length && !interactive) {
    throw usageError(
      `Missing for ${setup.provider}: ${missing
        .map((field) =>
          field.secret
            ? field.fileFlag
              ? `${field.fileFlag} (or ${[field.fileEnvVar, field.envVar].filter(Boolean).join(', ')}, ${field.flag}-stdin)`
              : `${field.envVar} (or ${field.flag}-stdin)`
            : `${field.flag} (or ${field.envVar})`
        )
        .join(', ')}. ` +
        `Run \`${selectedCommand()} connections catalog ${setup.provider}\` for every field.`,
      'missing_fields'
    );
  }
  for (const field of missing) {
    filled[field.key] = field.options?.length
      ? optionValue(field, await ask(field))
      : await ask(field);
  }

  // Only the fields that apply to the chosen deployment or auth method.
  return Object.fromEntries(
    fields
      .filter((field) => visible(field, filled) && filled[field.key])
      .map((field) => [field.key, filled[field.key]])
  );
}

function describe(created: CreateConnectionResult): string {
  const connection = created.connection;
  const health = connection.health;
  return [
    created.message,
    `ID: ${connection.id}`,
    `Name: ${connection.name}`,
    `Health: ${health?.status ?? 'unknown'}${health?.detail ? ` (${health.detail})` : ''}`,
  ].join('\n');
}

/** The setup Struct made, then the command that uses it, for the selected server. */
export function printSetup(material: ConnectionSetupMaterial, then = 'Then connect:'): void {
  const connectCommand = onSelectedServer(material.connectCommand);
  const lines: string[] = [];
  for (const command of material.commands ?? []) {
    lines.push(`# ${command.title}`, command.text, '');
  }
  for (const [key, value] of Object.entries(material.generated ?? {})) {
    lines.push(`# ${key}: ${value}`);
  }
  lines.push(`# ${then}`, `# ${connectCommand}`);
  result({ ...material, connectCommand }, lines.join('\n'));
  for (const note of material.notes ?? []) {
    info(note);
  }
}

/**
 * `--print-commands`: the setup commands Struct made for this workspace, printed, never run. The
 * values the setup takes (the catalog's `setupFields`: AWS the region; Azure the client ID,
 * subscription, region and resource group; Google Cloud the project) come from their flags, else from
 * their environment variables, as for the connect itself, so the printed follow-up names the same
 * values. A secret is never one of them.
 */
async function printSetupCommands(
  setup: ConnectionSetup,
  values: Map<string, string>,
  credential: Credential,
  env: NodeJS.ProcessEnv = process.env
): Promise<void> {
  if (!setup.setupCommands) {
    throw new CliError(
      'setup_not_supported',
      `Struct makes no setup commands for ${setup.provider}. Run \`${selectedCommand()} connections catalog ${setup.provider}\` for what it needs.`
    );
  }
  // Only what the setup uses (the catalog's setupFields: AWS --region, Google Cloud --project, Kubernetes
  // --namespace); a secret is never sent for setup. An older server lists no setupFields: its non-secret
  // choices (AWS: --region) are what it takes.
  const choices = (
    setup.setupFields?.length
      ? setup.setupFields
      : (setup.fields ?? []).filter((field) => field.options?.length)
  ).filter((field) => !field.secret);
  const fields: Record<string, string> = {};
  for (const [flag, value] of values) {
    const field = choices.find((candidate) => candidate.flag === flag);
    if (!field) {
      throw usageError(
        `--print-commands takes only ${choices.map((f) => f.flag).join(', ') || 'no other options'}.`
      );
    }
    fields[field.key] = optionValue(field, value);
  }
  for (const field of choices) {
    const fromEnv = env[field.envVar];
    if (fields[field.key] === undefined && fromEnv) {
      fields[field.key] = optionValue(field, fromEnv);
    }
  }
  const material = await callSetup(
    (request) =>
      prepareConnectionSetupConnectionsSetupPost({ provider: setup.provider, fields }, request),
    credential
  );
  printSetup(material);
}

const UNKNOWN_PROVIDER = `No connection catalog entry for this provider. Run \`${selectedCommand()} connect --help\` for the providers it connects.`;

/**
 * `rest` holds the words after the provider as Commander kept them; `operands` how many of its last
 * words came after a `--` terminator (Commander drops the terminator itself). Those are refused,
 * before anything is sent: they are not options, and a pasted secret can be one of them.
 */
export async function connectCommand(
  provider: string | undefined,
  options: ConnectOptions,
  rest: string[] = [],
  operands = 0
): Promise<void> {
  if (operands > 0) {
    throw usageError(
      `Unexpected argument after \`--\`. Give values as --flag value after the provider; run \`${selectedCommand()} connect --help\`.`
    );
  }
  if (!provider || rest.some((word) => word.split('=')[0] === '--agent')) {
    throw usageError(
      `Give the provider first: ${selectedCommand()} connect <provider> [options]. For MCP use ${selectedCommand()} mcp install.`
    );
  }
  if (!PROVIDER.test(provider)) {
    throw usageError(
      `Give the provider first: ${selectedCommand()} connect <provider> [options]. Run \`${selectedCommand()} connect --help\` for providers.`
    );
  }

  const credential = await resolveCredential();
  // The whole catalog, matched here: the argument is never sent (a pasted secret would land in
  // request logs) and never repeated (the error is Struct's own words).
  const catalog = await callSetup(
    (request) => getConnectionCatalogConnectionsCatalogGet(undefined, request),
    credential
  );
  const key = provider.toLowerCase().replace(/-/g, '_');
  const entry = catalog.providers.find(
    (candidate) => candidate.provider === key || candidate.permissionProvider === key
  );
  if (!entry) {
    throw new CliError('unknown_provider', UNKNOWN_PROVIDER);
  }
  const setup = entry.connection;
  if (!setup.connectSupported) {
    throw new CliError(
      'provider_not_supported',
      setup.browserRequired
        ? `${setup.provider} connects in a browser. Connect it in the Struct web app for now.`
        : `\`${selectedCommand()} connect ${setup.provider}\` is not available yet. Connect it in the Struct web app for now.`
    );
  }

  const stdinFlags = new Set(
    (setup.fields ?? []).filter((field) => field.secret).map((field) => `${field.flag}-stdin`)
  );
  const valueFlags = new Set([
    ...(setup.fields ?? []).flatMap((field) => [
      field.flag,
      ...(field.fileFlag ? [field.fileFlag] : []),
      ...(field.secret ? [`${field.flag}-env`] : []),
    ]),
    // `--print-commands` also takes the values its commands are filled in with (Azure: --resource-group).
    ...(options.printCommands ? (setup.setupFields ?? []).map((field) => field.flag) : []),
    '--name',
    '--instructions',
  ]);
  const parsed = parseOptions(rest, stdinFlags, valueFlags, setup.provider);
  // Provider-specific options left in Commander's arguments are read here.
  const name = parsed.values.get('--name') ?? options.name;
  const instructions = parsed.values.get('--instructions') ?? options.instructions;
  parsed.values.delete('--name');
  parsed.values.delete('--instructions');
  if (options.printCommands && options.testOnly) {
    throw usageError('Give --print-commands or --test-only, not both.');
  }
  if (options.printCommands) {
    if (name !== undefined || instructions !== undefined || options.stdin || parsed.switches.size) {
      throw usageError(
        '--print-commands takes no name, instructions or secrets: it only prints the setup.'
      );
    }
    await printSetupCommands(setup, parsed.values, credential);
    return;
  }
  // Refused before anything else (an OAuth authorization could otherwise wait minutes first).
  if (options.testOnly && (name !== undefined || instructions !== undefined)) {
    throw usageError('--test-only saves nothing, so it takes no --name or --instructions.');
  }
  if (options.stdin) {
    parsed.switches.add('--stdin');
  }
  const values = await collectConnectFields(setup, parsed);
  if (setup.provider === 'custom_mcp') {
    // An OAuth client the server's admin created for Struct only starts the authorization.
    const client = {
      clientId: values.oauth_client_id,
      clientSecret: values.oauth_client_secret,
      clientAuthMethod: values.oauth_client_auth_method,
    };
    delete values.oauth_client_id;
    delete values.oauth_client_secret;
    delete values.oauth_client_auth_method;
    if (values.auth_type === 'oauth' && !values.oauth_session_id) {
      // The MCP server's own OAuth, in a browser: the test or the connect uses the finished authorization.
      values.oauth_session_id = await authorizeCustomMcp(values.url ?? '', credential, client);
    }
  }
  if (options.testOnly) {
    // The same checks a connect runs (the SSH host key included), with nothing saved.
    const test = await withPropagationRetry(() =>
      callSetup(
        (request) =>
          testConnectionFieldsConnectionsTestPost(
            { provider: setup.provider, fields: values },
            { ...request, timeout: TIMEOUTS.CONNECTION_TEST_MS }
          ),
        credential
      )
    );
    result(test, `${test.ok ? 'Test passed' : 'Test failed'}: ${test.message}`);
    return;
  }

  const body = {
    provider: setup.provider,
    // The published schema's names (camelCase); the server also takes the catalog keys.
    fields: Object.fromEntries(Object.entries(values).map(([key, value]) => [camel(key), value])),
    ...(name !== undefined ? { name } : {}),
    ...(instructions !== undefined ? { instructions } : {}),
  } as unknown as CreateBody;
  const created = await withPropagationRetry(() =>
    callSetup(
      (request) =>
        createConnectionConnectionsPost(body, {
          ...request,
          timeout: TIMEOUTS.CONNECTION_TEST_MS,
        }),
      credential
    )
  );
  result(created, describe(created));
}
