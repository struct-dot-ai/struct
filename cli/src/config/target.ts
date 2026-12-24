import { randomUUID } from 'node:crypto';
import { chmodSync, linkSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { join } from 'node:path';
import type { Command } from 'commander';
import { CliError, ExitCode, isJsonOutput, result, shellArg, usageError } from '../cli/runtime.js';
import { API_CONFIG, DEFAULT_API_URL, DEFAULT_OBSERVABILITY_API_URL } from '../constants.js';

type Mode = 'cloud' | 'self-hosted';
type Target = { name: string; mode: Mode; origin: string; observability?: string };
type Selection = Omit<Target, 'mode'> & { mode?: Mode; saved?: Target };

export let selection: Readonly<Selection> = {
  name: 'default',
  mode: 'cloud',
  origin: DEFAULT_API_URL,
};

export function originOf(value: string): string {
  if (/^https?:\/\/[^/?#@\\\s]+\/?$/i.test(value)) {
    try {
      const url = new URL(value);
      if (url.hostname) return url.origin;
    } catch {
      /* Report a fixed error without echoing input. */
    }
  }
  throw usageError(
    'Use an HTTP(S) origin without credentials, path, query or fragment.',
    'invalid_server'
  );
}

function modeOf(mode?: string): Mode | undefined {
  if (mode === undefined || mode === 'cloud' || mode === 'self-hosted') return mode;
  throw usageError('Choose --mode cloud or --mode self-hosted.', 'invalid_mode');
}

function directory(name: string) {
  return join(homedir(), '.struct', 'servers', name);
}

function lookup(name: string): Target | undefined {
  try {
    const value = JSON.parse(readFileSync(join(directory(name), 'target.json'), 'utf8'));
    if (
      value.name === name &&
      modeOf(value.mode) &&
      originOf(value.origin) === value.origin &&
      (value.observability === undefined ||
        (value.mode === 'cloud' && originOf(value.observability) === value.observability))
    )
      return value;
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') return undefined;
  }
  throw usageError('Unreadable server profile. Choose another name.', 'invalid_profile');
}

// Consume selectors before loading the command tree. Leave Notion's local --mode
// and all arguments following the option terminator to Commander.
export let args: string[] = [];
export function configure(input: string[]) {
  const flags = new Map<string, string>();
  const words: string[] = [];
  for (let i = 0; i < input.length; i++) {
    const arg = input[i];
    if (arg === '--') {
      words.push(...input.slice(i));
      break;
    }
    const match = /^--(mode|server|profile)(?:=(.*))?$/.exec(arg);
    if (
      !match ||
      (match[1] === 'mode' &&
        words
          .filter((word) => word !== '--json')
          .slice(0, 2)
          .join(' ') === 'notion configure')
    ) {
      words.push(arg);
      continue;
    }
    const key = match[1];
    const value = match[2] ?? input[++i];
    if (!value || value.startsWith('-') || flags.has(key))
      throw usageError('Give each selector once with a value.');
    flags.set(key, value);
  }
  const name = flags.get('profile') ?? process.env.STRUCT_PROFILE ?? 'default';
  if (!/^[a-z][a-z0-9_-]{0,47}$/.test(name)) {
    throw usageError('Use a lowercase profile name starting with a letter.', 'invalid_profile');
  }
  const saved = name === 'default' ? undefined : lookup(name);
  const commands = words.filter((word) => word !== '--json');
  const adding = commands[0] === 'profile' && commands[1] === 'add';
  if (
    !saved &&
    name !== 'default' &&
    !(flags.has('profile') && (adding || commands[0] === 'login'))
  ) {
    throw usageError(
      `Unknown profile. Run \`struct profile add --profile ${name}\` with --mode and --server.`,
      'unknown_profile'
    );
  }
  let mode = modeOf(flags.get('mode') ?? process.env.STRUCT_MODE) ?? saved?.mode;
  const server = flags.get('server') ?? process.env.STRUCT_API_URL ?? saved?.origin;
  const origin = server ?? (mode === 'self-hosted' ? '' : DEFAULT_API_URL);
  if (!mode && name === 'default') {
    try {
      if (originOf(origin) === DEFAULT_API_URL) mode = 'cloud';
    } catch {
      /* Offline help remains available. */
    }
  }
  const observability =
    mode === 'cloud'
      ? process.env.STRUCT_OBSERVABILITY_API_URL?.trim() || saved?.observability
      : undefined;
  if (
    saved &&
    (mode !== saved.mode ||
      originOf(origin) !== saved.origin ||
      (observability && originOf(observability) !== saved.observability))
  ) {
    throw usageError('Overrides conflict with the saved profile.', 'profile_mismatch');
  }
  selection = Object.freeze({ name, mode, origin, observability, saved });
  API_CONFIG.BASE_URL = origin;
  API_CONFIG.OBSERVABILITY_BASE_URL = observability;
  args = words;
}

function usableTarget(): Target | undefined {
  try {
    return target();
  } catch {
    return undefined;
  }
}

function overridden(variable: string, value?: string): boolean {
  return Boolean(process.env[variable]) && process.env[variable] !== value;
}

/**
 * The words that start a command for the selected server, even in a fresh shell. Offline commands
 * also run without a usable server: its address can hold a password, so it is left out.
 */
export function selectedWords(): string[] {
  const { name, mode, origin, saved } = selection;
  const words = ['struct'];
  if (name !== 'default' || overridden('STRUCT_PROFILE', name)) words.push('--profile', name);
  const server = usableTarget()?.origin;
  // A profile being created has no saved target yet.
  const implied =
    name === 'default'
      ? mode === 'cloud' && (server ?? DEFAULT_API_URL) === DEFAULT_API_URL
      : saved;
  if (implied && !overridden('STRUCT_MODE', mode) && !overridden('STRUCT_API_URL', origin)) {
    return words;
  }
  if (mode) words.push('--mode', mode);
  if (server) words.push('--server', server);
  return words;
}

/** The start of every command the CLI prints: run as printed, it reaches the selected server. */
export function selectedCommand(): string {
  const command = selectedWords().map(shellArg).join(' ');
  const observability = selection.saved ? undefined : usableTarget()?.observability;
  return observability
    ? `STRUCT_OBSERVABILITY_API_URL=${shellArg(observability)} ${command}`
    : command;
}

/** `selectedCommand` for text that `--json` also returns, where a command keeps its plain start. */
export function terminalCommand(): string {
  return isJsonOutput() ? 'struct' : selectedCommand();
}

/** A complete command from the server, such as `API_KEY=… struct connect datadog`. */
export function onSelectedServer(command: string): string {
  return command.replace(
    /^((?:\w+=\S* )*)struct(?= )/,
    (_start, environment: string) => environment + selectedCommand()
  );
}

export function target(): Target {
  const { name, mode, origin, observability } = selection;
  if (!origin)
    throw usageError('Self-hosted mode needs --server or STRUCT_API_URL.', 'server_required');
  const normalized = originOf(origin);
  if (!mode) throw usageError('Choose --mode cloud or --mode self-hosted.', 'mode_required');
  const value: Target = { name, mode, origin: normalized };
  if (observability) {
    const obs = originOf(observability);
    const standard = normalized === DEFAULT_API_URL ? DEFAULT_OBSERVABILITY_API_URL : normalized;
    if (obs !== standard && name === 'default') {
      throw usageError('Bind the observability origin to a named Cloud profile.', 'name_required');
    }
    if (name !== 'default') value.observability = obs;
  }
  return value;
}

// Publish the immutable definition before any credential is used. Concurrent
// creations cannot overwrite each other, even when the origins differ.
function add(value: Target) {
  if (value.name === 'default')
    throw usageError('Choose a name other than default.', 'reserved_profile');
  const dir = directory(value.name);
  // Explicit owner permissions also work with a restrictive umask. Never
  // change an existing directory's permissions.
  const base = join(homedir(), '.struct');
  for (const folder of [base, join(base, 'servers'), dir]) {
    if (mkdirSync(folder, { recursive: true, mode: 0o700 })) chmodSync(folder, 0o700);
  }
  const temp = join(dir, randomUUID());
  try {
    writeFileSync(temp, JSON.stringify(value) + '\n', { flag: 'wx', mode: 0o600 });
    chmodSync(temp, 0o600);
    linkSync(temp, join(dir, 'target.json'));
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'EEXIST') {
      throw usageError('Profile already exists.', 'profile_exists');
    }
    throw new CliError('profile_error', 'Cannot create server profile.');
  } finally {
    rmSync(temp, { force: true });
  }
}

export function mismatch(): never {
  throw new CliError(
    'credential_mismatch',
    'Credential does not match the selected profile, mode and server.',
    ExitCode.AuthRequired
  );
}

export function environmentToken(): string | undefined {
  const token = process.env.STRUCT_TOKEN?.trim();
  if (!token) return;
  const { name, mode, origin, observability } = target();
  const implicit = name === 'default' && mode === 'cloud' && origin === DEFAULT_API_URL;
  const boundMode = process.env.STRUCT_TOKEN_MODE ?? (implicit ? 'cloud' : undefined);
  const boundOrigin = process.env.STRUCT_TOKEN_ORIGIN ?? (implicit ? DEFAULT_API_URL : undefined);
  const boundObs = process.env.STRUCT_TOKEN_OBSERVABILITY_ORIGIN;
  try {
    if (
      boundMode === mode &&
      boundOrigin &&
      originOf(boundOrigin) === origin &&
      (boundObs ? originOf(boundObs) : undefined) === observability
    )
      return token;
  } catch {
    /* Invalid token bindings are authentication failures too. */
  }
  mismatch();
}

export function prepare(path: string) {
  const value = target();
  if (
    value.mode === 'self-hosted' &&
    value.name === 'default' &&
    ['login', 'logout'].includes(path)
  ) {
    throw usageError('Use --profile <name> to save or remove a key.', 'name_required');
  }
  environmentToken();
}

export function bindLogin() {
  if (!selection.saved && selection.name !== 'default') add(target());
}

export function registerProfiles(program: Command) {
  program
    .option('--profile <name>', 'server profile (STRUCT_PROFILE)')
    .option('--server <origin>', 'HTTP(S) origin (STRUCT_API_URL)')
    // Commander would otherwise take Notion's local --mode for the root.
    .addHelpText(
      'after',
      '\nSelect --mode cloud or --mode self-hosted (STRUCT_MODE) before the command.'
    );
  const profile = program.command('profile').description('Manage server profiles');
  function show(value: Target) {
    result(
      value,
      value.name +
        ' (' +
        value.mode +
        ') ' +
        value.origin +
        (value.observability ? '\nObservability API ' + value.observability : '')
    );
  }
  profile
    .command('show')
    .description('Show the target without reading a login')
    .action(() => show(target()));
  profile
    .command('add')
    .description('Bind --profile to --mode and --server')
    .action(() => {
      const value = target();
      add(value);
      show(value);
    });
}
