/**
 * `struct mcp url|install`: point a coding agent at Struct's MCP server.
 *
 * Configuration contains only the server URL. Each MCP client runs its own
 * OAuth sign-in with Struct, so no token is ever written to client config.
 * The URL is the canonical MCP resource the server advertises. Installing never
 * waits on a client's sign-in: Cursor and Codex config files are written
 * directly, Claude Code's `claude mcp add` only writes its config, and the
 * person signs in from the client afterwards.
 */

import { spawn } from 'child_process';
import { constants } from 'fs';
import fs from 'fs/promises';
import os from 'os';
import path from 'path';
import chalk from 'chalk';
import { describeError, discoverMcpResource } from '../auth/oauth-flow.js';
import { CliError, info, PLAIN_ARGUMENT, result, shellArg } from '../cli/runtime.js';
import { setMcpServerUrl, TomlError } from '../config/codex-config.js';
import { readJsonFile, writeFileAtomic } from '../config/files.js';
import { selectedCommand } from '../config/target.js';

export const MCP_CLIENTS = ['claude', 'cursor', 'codex'] as const;
export type McpClient = (typeof MCP_CLIENTS)[number];

const SERVER_NAME = 'struct';
const CODEX_LOGIN = `codex mcp login ${SERVER_NAME}`;
const CLAUDE_SIGN_IN = 'run /mcp in Claude Code';
const CLIENT_NAMES: Record<McpClient, string> = {
  claude: 'Claude Code',
  cursor: 'Cursor',
  codex: 'Codex',
};

export interface McpInstallOptions {
  client: McpClient;
  print?: boolean;
}

async function mcpUrl(): Promise<string> {
  try {
    return await discoverMcpResource();
  } catch (error) {
    if (error instanceof CliError) throw error;
    throw new CliError(
      'mcp_discovery_failed',
      `Could not get the MCP URL: ${describeError(error)}`
    );
  }
}

export async function mcpUrlCommand(): Promise<void> {
  const url = await mcpUrl();
  result({ url }, url);
}

/** Full path of an executable on PATH, or null. On Windows only programs and batch files count. */
async function findExecutable(name: string): Promise<string | null> {
  const extensions =
    process.platform === 'win32'
      ? (process.env.PATHEXT ?? '.EXE;.CMD;.BAT')
          .split(';')
          .filter((extension) => /^\.(com|exe|bat|cmd)$/i.test(extension))
      : [''];
  for (const directory of (process.env.PATH ?? '').split(path.delimiter).filter(Boolean)) {
    for (const extension of extensions) {
      const candidate = path.join(directory, name + extension);
      try {
        await fs.access(candidate, constants.X_OK);
        if ((await fs.stat(candidate)).isFile()) {
          return candidate;
        }
      } catch {
        // keep looking
      }
    }
  }
  return null;
}

/** How to start a client without a shell: the executable and its arguments for spawn(). */
export interface ClientSpawn {
  command: string;
  args: string[];
  windowsVerbatimArguments?: boolean;
}

/**
 * Start `executable` with `args`, never through a shell. Programs run directly.
 * Windows batch files (such as the npm `.cmd` shim for `claude`) can only
 * run through cmd.exe, which re-parses the whole command line, so the path is
 * quoted (and refused if it contains `"` or `%`, which quotes do not protect),
 * and every argument must be plain (letters, digits and `_.:/@[]-`), leaving
 * nothing for cmd.exe to interpret.
 */
export function clientSpawn(
  executable: string,
  args: string[],
  platform: NodeJS.Platform = process.platform,
  comspec: string = process.env.ComSpec || 'cmd.exe'
): ClientSpawn {
  if (platform !== 'win32' || !/\.(bat|cmd)$/i.test(executable)) {
    return { command: executable, args };
  }
  if (/["%\r\n]/.test(executable)) {
    throw new CliError(
      'install_failed',
      `Cannot run ${executable} safely through cmd.exe. Use --print and run the command yourself.`
    );
  }
  const unsafe = args.find((arg) => !PLAIN_ARGUMENT.test(arg));
  if (unsafe !== undefined) {
    throw new CliError(
      'install_failed',
      `Cannot pass ${JSON.stringify(unsafe)} safely to ${executable}. Use --print and run the command yourself.`
    );
  }
  // /d: no AutoRun commands. /v:off: no !delayed! expansion. /s /c "<line>": run <line> as is.
  return {
    command: comspec,
    args: ['/d', '/v:off', '/s', '/c', `""${executable}" ${args.join(' ')}"`],
    windowsVerbatimArguments: true,
  };
}

/**
 * Claude Code's settings file, chosen the way Claude Code chooses it: the legacy
 * `.config.json` in its config directory (`$CLAUDE_CONFIG_DIR`, by default
 * `~/.claude`) when that is a regular file that is non-empty, or empty but
 * writable while the current file does not exist; otherwise the current file,
 * `$CLAUDE_CONFIG_DIR/.claude.json`, by default `~/.claude.json`.
 */
async function claudeConfigPath(): Promise<string> {
  const configDir = process.env.CLAUDE_CONFIG_DIR?.trim();
  const legacy = path.join(
    configDir ? path.resolve(configDir) : path.join(os.homedir(), '.claude'),
    '.config.json'
  );
  const current = path.join(configDir ? path.resolve(configDir) : os.homedir(), '.claude.json');
  try {
    const stats = await fs.stat(legacy);
    if (stats.isFile()) {
      if (stats.size > 0) return legacy;
      const writable = (stats.mode & 0o222) !== 0;
      const currentExists = await fs.stat(current).then(
        () => true,
        () => false
      );
      if (writable && !currentExists) return legacy;
    }
  } catch {
    // No legacy file: the current one is used.
  }
  return current;
}

/** Whether Claude Code's user scope already has exactly this Struct entry. Only reads the file. */
async function claudeHasStruct(url: string): Promise<boolean> {
  try {
    const config = await readJsonFile<{ mcpServers?: Record<string, unknown> }>(
      await claudeConfigPath()
    );
    const entry = config?.mcpServers?.[SERVER_NAME] as Record<string, unknown> | undefined;
    return (
      typeof entry === 'object' &&
      entry !== null &&
      Object.keys(entry).length === 2 &&
      entry.type === 'http' &&
      entry.url === url
    );
  } catch {
    return false; // unreadable: report the existing entry instead
  }
}

/**
 * Add Struct to Claude Code's user scope (every project) with `claude mcp add`, which
 * only writes Claude Code's config. Prints the command when asked or when `claude` is
 * missing. An identical existing entry counts as installed.
 */
async function installClaude(url: string, options: McpInstallOptions): Promise<void> {
  const client = 'claude';
  const argv = ['claude', 'mcp', 'add', '--transport', 'http', '--scope', 'user', SERVER_NAME, url];
  // cmd.exe passes POSIX quotes through literally; the arguments are plain words and
  // validated URLs, so on Windows they are shown unquoted.
  const command = process.platform === 'win32' ? argv.join(' ') : argv.map(shellArg).join(' ');
  const executable = options.print ? null : await findExecutable(argv[0]);
  if (!executable) {
    info(
      options.print
        ? `Run this command to add Struct to ${CLIENT_NAMES[client]}:`
        : `${argv[0]} was not found on PATH. Run this command where ${CLIENT_NAMES[client]} is installed:`
    );
    result({ client, url, installed: false, command }, command);
    return;
  }

  info(chalk.dim(`Running: ${command}`));
  const start = clientSpawn(executable, argv.slice(1));
  const child = spawn(start.command, start.args, {
    stdio: ['ignore', 'pipe', 'pipe'],
    windowsVerbatimArguments: start.windowsVerbatimArguments,
  });
  let output = '';
  const collect = (chunk: Buffer) => {
    output += chunk.toString();
    process.stderr.write(chunk); // the client's own output is progress, not CLI data
  };
  child.stdout.on('data', collect);
  child.stderr.on('data', collect);
  const code = await new Promise<number | null>((resolve, reject) => {
    child.once('error', reject);
    child.once('close', resolve);
  });
  let changed = true;
  if (code !== 0) {
    if (!/already exists/i.test(output)) {
      throw new CliError('install_failed', `\`${command}\` exited with code ${code}.`);
    }
    if (!(await claudeHasStruct(url))) {
      throw new CliError(
        'already_installed',
        `${CLIENT_NAMES[client]} already has a different MCP server named "${SERVER_NAME}". ` +
          `Remove it first (\`${argv[0]} mcp remove ${SERVER_NAME} --scope user\`), then run \`${selectedCommand()} mcp install --client ${client}\` again.`
      );
    }
    changed = false;
  }
  info(
    chalk.green(
      changed
        ? `Added Struct to ${CLIENT_NAMES[client]} for all your projects.`
        : `${CLIENT_NAMES[client]} already uses Struct at ${url}.`
    )
  );
  info(
    changed
      ? `Next, ${CLAUDE_SIGN_IN} to sign in to Struct.`
      : `If ${CLIENT_NAMES[client]} is not signed in to Struct yet, ${CLAUDE_SIGN_IN}.`
  );
  result({ client, url, installed: true, command, changed });
}

function cursorDeepLink(url: string): string {
  const config = Buffer.from(JSON.stringify({ url })).toString('base64');
  return `cursor://anysphere.cursor-deeplink/mcp/install?name=${SERVER_NAME}&config=${encodeURIComponent(config)}`;
}

type FileClient = 'cursor' | 'codex';

function configError(client: FileClient, problem: string): CliError {
  return new CliError(
    `${client}_config_invalid`,
    `${problem} Fix it, or run \`${selectedCommand()} mcp install --client ${client} --print\` and add the entry yourself.`
  );
}

function unreadableConfig(client: FileClient, configPath: string, error: unknown): CliError {
  return configError(client, `${configPath} could not be read (${describeError(error)}).`);
}

/**
 * The file to write for a client's config file. A symlinked config is written
 * through to its destination, so the link stays in place, including a link
 * whose destination does not exist yet. A link that cannot be followed is an
 * error, never replaced by a plain file.
 */
async function configFilePath(client: FileClient, configPath: string): Promise<string> {
  try {
    return await fs.realpath(configPath);
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== 'ENOENT') {
      throw unreadableConfig(client, configPath, error);
    }
  }
  try {
    if (!(await fs.lstat(configPath)).isSymbolicLink()) {
      return configPath;
    }
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') {
      return configPath; // not there yet: create it
    }
    throw unreadableConfig(client, configPath, error);
  }
  // A dangling link: create the file it points to, if its directory exists.
  const destination = path.resolve(path.dirname(configPath), await fs.readlink(configPath));
  try {
    await fs.lstat(destination);
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') {
      try {
        return path.join(await fs.realpath(path.dirname(destination)), path.basename(destination));
      } catch {
        // its directory is missing too
      }
    }
  }
  throw configError(
    client,
    `${configPath} is a symlink to ${destination}, which cannot be created.`
  );
}

/** The contents and mode of a config file; `exists: false`, empty, with mode 0600 when there is none. */
async function readConfigFile(
  client: FileClient,
  configPath: string
): Promise<{ text: string; mode: number; exists: boolean }> {
  try {
    return {
      text: await fs.readFile(configPath, 'utf8'),
      mode: (await fs.stat(configPath)).mode & 0o777,
      exists: true,
    };
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') {
      return { text: '', mode: 0o600, exists: false };
    }
    throw unreadableConfig(client, configPath, error);
  }
}

function isJsonObject(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

/** Add or update the `struct` entry in ~/.cursor/mcp.json, keeping everything else. */
async function installCursor(url: string, options: McpInstallOptions): Promise<void> {
  const deepLink = cursorDeepLink(url);
  const snippet = { mcpServers: { [SERVER_NAME]: { url } } };
  if (options.print) {
    info(
      'Open this link to add Struct to Cursor, or add the configuration below to ~/.cursor/mcp.json:'
    );
    info(JSON.stringify(snippet, null, 2));
    result({ client: 'cursor', url, installed: false, deepLink, config: snippet }, deepLink);
    return;
  }

  const configPath = await configFilePath('cursor', path.join(os.homedir(), '.cursor', 'mcp.json'));
  // A missing file is created; an existing one must hold a JSON object (JSON `null` is
  // not a missing file), and only a missing "mcpServers" is created.
  const { text, mode, exists } = await readConfigFile('cursor', configPath);
  let config: Record<string, unknown> = {};
  if (exists) {
    let parsed: unknown;
    try {
      parsed = JSON.parse(text);
    } catch {
      // Never the parser's message: it quotes the file, which may hold secrets.
      throw configError('cursor', `${configPath} does not contain valid JSON.`);
    }
    if (!isJsonObject(parsed)) {
      throw configError('cursor', `${configPath} does not contain a JSON object.`);
    }
    config = parsed;
  }
  const servers = config.mcpServers === undefined ? {} : config.mcpServers;
  if (!isJsonObject(servers)) {
    throw configError('cursor', `${configPath} has an invalid "mcpServers" value.`);
  }
  const previous = servers[SERVER_NAME];
  const unchanged = JSON.stringify(previous) === JSON.stringify({ url });
  if (!unchanged) {
    config.mcpServers = { ...servers, [SERVER_NAME]: { url } };
    await writeFileAtomic(configPath, JSON.stringify(config, null, 2) + '\n', mode);
  }
  info(
    chalk.green(
      unchanged
        ? `Cursor already uses Struct at ${url} (${configPath}).`
        : `${previous === undefined ? 'Added' : 'Updated'} Struct in ${configPath}. Cursor will ask you to sign in to Struct.`
    )
  );
  result({
    client: 'cursor',
    url,
    installed: true,
    configPath,
    changed: !unchanged,
    replaced: previous !== undefined && !unchanged,
    deepLink,
  });
}

/** Codex's config.toml: `$CODEX_HOME/config.toml`, by default `~/.codex/config.toml`. */
function codexConfigPath(): string {
  const codexHome = process.env.CODEX_HOME?.trim();
  return path.join(
    codexHome ? path.resolve(codexHome) : path.join(os.homedir(), '.codex'),
    'config.toml'
  );
}

/**
 * Add or update `[mcp_servers.struct]` in Codex's config.toml, keeping everything
 * else. The file is written directly rather than with `codex mcp add`, which starts
 * Codex's own browser sign-in and waits for it; signing in is the next step.
 */
async function installCodex(url: string, options: McpInstallOptions): Promise<void> {
  const snippet = `[mcp_servers.${SERVER_NAME}]\nurl = ${JSON.stringify(url)}\n`;
  if (options.print) {
    info(`Add this to ${codexConfigPath()}, then run \`${CODEX_LOGIN}\` to sign in to Struct:`);
    result(
      {
        client: 'codex',
        url,
        installed: false,
        configPath: codexConfigPath(),
        config: snippet,
        nextStep: CODEX_LOGIN,
      },
      snippet.trimEnd()
    );
    return;
  }

  const configPath = await configFilePath('codex', codexConfigPath());
  const { text, mode } = await readConfigFile('codex', configPath);
  let edit;
  try {
    edit = setMcpServerUrl(text, SERVER_NAME, url);
  } catch (error) {
    if (error instanceof TomlError) {
      throw configError('codex', `${configPath} ${error.message}.`);
    }
    throw error;
  }
  if (edit.changed) {
    await writeFileAtomic(configPath, edit.text, mode);
  }
  info(
    chalk.green(
      edit.changed
        ? `${edit.replaced ? 'Updated' : 'Added'} Struct in ${configPath}.`
        : `Codex already uses Struct at ${url} (${configPath}).`
    )
  );
  info(
    edit.changed
      ? `Next, run \`${CODEX_LOGIN}\` to sign in to Struct.`
      : `If Codex is not signed in to Struct yet, run \`${CODEX_LOGIN}\`.`
  );
  result({
    client: 'codex',
    url,
    installed: true,
    configPath,
    changed: edit.changed,
    replaced: edit.replaced,
    nextStep: CODEX_LOGIN,
  });
}

export async function mcpInstallCommand(options: McpInstallOptions): Promise<void> {
  const url = await mcpUrl();
  if (options.client === 'cursor') {
    await installCursor(url, options);
  } else if (options.client === 'claude') {
    await installClaude(url, options);
  } else {
    await installCodex(url, options);
  }
}
