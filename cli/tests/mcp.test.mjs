/** `struct mcp url|install` (built CLI, URL-only setup). */
import assert from 'node:assert/strict';
import {
  chmod,
  lstat,
  mkdir,
  readFile,
  readlink,
  realpath,
  stat,
  symlink,
  writeFile,
} from 'node:fs/promises';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import path from 'node:path';
import { pathToFileURL } from 'node:url';
import { afterEach, beforeEach, test } from 'node:test';
import { cli, removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

const { clientSpawn } = await import('../dist/commands/mcp.js');

const MCP_URL = 'https://public.example/mcp';
let struct;
let home;
let bin;

beforeEach(async () => {
  struct = await startStruct();
  home = await tempHome();
  bin = path.join(home, 'bin');
  await mkdir(bin);
});

afterEach(async () => {
  await struct.close();
  await removeHome(home);
});

async function json(args, env = {}) {
  const output = await runCli([...args, '--json'], {
    home,
    server: struct.origin(),
    env: { CODEX_HOME: undefined, CLAUDE_CONFIG_DIR: undefined, ...env },
  });
  return { ...output, data: JSON.parse(output.stdout) };
}

/** A stand-in agent CLI that records its arguments (and with `hang`, never exits on its own). */
async function fakeClient(name, { exitCode = 0, output = '', hang = false } = {}) {
  const file = path.join(bin, name);
  await writeFile(
    file,
    `#!/bin/sh\nprintf '%s\\n' "$@" > "${path.join(home, `${name}-args`)}"\nprintf '%s' '${output}'\n${hang ? 'exec sleep 60\n' : ''}exit ${exitCode}\n`
  );
  await chmod(file, 0o755);
}

test('mcp url prints the canonical URL from discovery, without a login or token', async () => {
  const { code, data } = await json(['mcp', 'url']);
  assert.equal(code, 0);
  assert.deepEqual(data, { url: MCP_URL });
  const human = await runCli(['mcp', 'url'], { home, server: struct.origin() });
  assert.equal(human.stdout, `${MCP_URL}\n`);
  assert.ok(struct.state.requests.every((r) => !r.authorization));
});

for (const [client, expected] of [
  ['claude', `claude mcp add --transport http --scope user struct ${MCP_URL}`],
]) {
  test(`mcp install --client ${client} --print prints the command and runs nothing`, async () => {
    await fakeClient(client);
    const { code, data } = await json(['mcp', 'install', '--client', client, '--print'], {
      PATH: `${bin}:${process.env.PATH}`,
    });
    assert.equal(code, 0);
    assert.deepEqual(data, { client, url: MCP_URL, installed: false, command: expected });
    await assert.rejects(stat(path.join(home, `${client}-args`)), { code: 'ENOENT' });
  });

  test(`mcp install --client ${client} runs the client's own command when it is installed`, async () => {
    await fakeClient(client);
    const { code, data, stdout, stderr } = await json(['mcp', 'install', '--client', client], {
      PATH: `${bin}:${process.env.PATH}`,
    });
    assert.equal(code, 0);
    assert.equal(data.installed, true);
    assert.equal(data.changed, true);
    assert.match(stderr, /for all your projects[\s\S]*Next, run \/mcp in Claude Code/);
    assert.equal(stdout.trim().split('\n').length, 1, 'client output does not reach stdout');
    const args = (await readFile(path.join(home, `${client}-args`), 'utf8')).trim().split('\n');
    assert.deepEqual(args, expected.split(' ').slice(1));
    assert.doesNotMatch(args.join(' '), /Bearer|Authorization|token/i);
  });

  test(`mcp install --client ${client} prints the command when ${client} is not installed`, async () => {
    const { code, data, stderr } = await json(['mcp', 'install', '--client', client], {
      PATH: bin,
    });
    assert.equal(code, 0);
    assert.equal(data.installed, false);
    assert.equal(data.command, expected);
    assert.match(stderr, /was not found on PATH/);
  });
}

test('Claude install checks execute permission without fs/promises.constants', async () => {
  const preload = path.join(home, 'legacy-fs.mjs');
  await writeFile(preload, "import fs from 'node:fs/promises'; delete fs.constants;\n");
  const env = { PATH: bin, NODE_OPTIONS: `--import=${pathToFileURL(preload).href}` };
  const install = () => json(['mcp', 'install', '--client', 'claude'], env);
  await fakeClient('claude');
  await chmod(path.join(bin, 'claude'), 0o600);
  assert.equal((await install()).data.installed, false);
  await chmod(path.join(bin, 'claude'), 0o700);
  const { code, data } = await install();
  assert.equal(code, 0);
  assert.equal(data.installed, true);
  assert.ok((await readFile(path.join(home, 'claude-args'), 'utf8')).includes(MCP_URL));
});

test('mcp install --client claude accepts its own entry, reports a different one and a failing client', async () => {
  const PATH = `${bin}:${process.env.PATH}`;
  await fakeClient('claude', {
    exitCode: 1,
    output: 'MCP server struct already exists in user config',
  });
  const exists = await json(['mcp', 'install', '--client', 'claude'], { PATH });
  assert.equal(exists.code, 1);
  assert.equal(exists.data.error.code, 'already_installed');
  assert.match(exists.data.error.message, /claude mcp remove struct --scope user/);

  // The same entry, in ~/.claude.json or under $CLAUDE_CONFIG_DIR: installed, nothing changed.
  const entry = (url) => JSON.stringify({ mcpServers: { struct: { type: 'http', url } } });
  await writeFile(path.join(home, '.claude.json'), entry(MCP_URL));
  const again = await json(['mcp', 'install', '--client', 'claude'], { PATH });
  assert.equal(again.code, 0);
  assert.equal(again.data.installed, true);
  assert.equal(again.data.changed, false);
  assert.match(again.stderr, /already uses Struct at https:\/\/public\.example\/mcp/);
  const configDir = path.join(home, 'claude-config');
  await mkdir(configDir);
  await writeFile(path.join(configDir, '.claude.json'), entry('https://old.example/mcp'));
  const other = await json(['mcp', 'install', '--client', 'claude'], {
    PATH,
    CLAUDE_CONFIG_DIR: configDir,
  });
  assert.equal(other.data.error.code, 'already_installed');
  await writeFile(path.join(configDir, '.claude.json'), entry(MCP_URL));
  const inConfigDir = await json(['mcp', 'install', '--client', 'claude'], {
    PATH,
    CLAUDE_CONFIG_DIR: configDir,
  });
  assert.equal(inConfigDir.code, 0);
  assert.equal(inConfigDir.data.changed, false);

  await fakeClient('claude', { exitCode: 3 });
  const failed = await json(['mcp', 'install', '--client', 'claude'], {
    PATH: `${bin}:${process.env.PATH}`,
  });
  assert.equal(failed.code, 1);
  assert.equal(failed.data.error.code, 'install_failed');
});

test('mcp install --client claude reads the legacy .config.json first, like Claude Code', async () => {
  const PATH = `${bin}:${process.env.PATH}`;
  await fakeClient('claude', {
    exitCode: 1,
    output: 'MCP server struct already exists in user config',
  });
  const entry = (url) => JSON.stringify({ mcpServers: { struct: { type: 'http', url } } });
  const install = (env = {}) => json(['mcp', 'install', '--client', 'claude'], { PATH, ...env });

  // ~/.claude/.config.json holds the same entry (no ~/.claude.json): installed, nothing changed.
  const legacy = path.join(home, '.claude', '.config.json');
  await mkdir(path.dirname(legacy));
  await writeFile(legacy, entry(MCP_URL));
  const inLegacy = await install();
  assert.equal(inLegacy.code, 0, inLegacy.stderr);
  assert.equal(inLegacy.data.changed, false);

  // A non-empty legacy file wins over ~/.claude.json, as in Claude Code.
  await writeFile(path.join(home, '.claude.json'), entry(MCP_URL));
  await writeFile(legacy, entry('https://old.example/mcp'));
  assert.equal((await install()).data.error.code, 'already_installed');
  // An empty legacy file is skipped when ~/.claude.json exists.
  await writeFile(legacy, '');
  assert.equal((await install()).data.changed, false);

  // Under $CLAUDE_CONFIG_DIR: $CLAUDE_CONFIG_DIR/.config.json.
  const configDir = path.join(home, 'claude-config');
  await mkdir(configDir);
  await writeFile(path.join(configDir, '.config.json'), entry(MCP_URL));
  const inConfigDir = await install({ CLAUDE_CONFIG_DIR: configDir });
  assert.equal(inConfigDir.code, 0, inConfigDir.stderr);
  assert.equal(inConfigDir.data.changed, false);
});

test('mcp install --client cursor merges a URL-only entry into ~/.cursor/mcp.json', async () => {
  const config = path.join(home, '.cursor', 'mcp.json');
  await mkdir(path.dirname(config));
  await writeFile(
    config,
    JSON.stringify({
      mcpServers: {
        other: { command: 'other-server' },
        struct: { url: MCP_URL, headers: { Authorization: 'Bearer old-token' } },
      },
      extra: true,
    }),
    { mode: 0o644 }
  );
  await chmod(config, 0o644);
  const first = await json(['mcp', 'install', '--client', 'cursor']);
  assert.equal(first.code, 0);
  assert.equal(first.data.replaced, true);
  const written = JSON.parse(await readFile(config, 'utf8'));
  assert.deepEqual(written, {
    mcpServers: { other: { command: 'other-server' }, struct: { url: MCP_URL } },
    extra: true,
  });
  assert.equal((await stat(config)).mode & 0o777, 0o644);
  const again = await json(['mcp', 'install', '--client', 'cursor']);
  assert.equal(again.data.changed, false);
});

test('mcp install --client cursor refuses to touch an invalid config file', async () => {
  const config = path.join(home, '.cursor', 'mcp.json');
  await mkdir(path.dirname(config));
  await writeFile(config, '{ not json');
  const { code, data } = await json(['mcp', 'install', '--client', 'cursor']);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'cursor_config_invalid');
  assert.equal(await readFile(config, 'utf8'), '{ not json');
});

test('mcp install never prints the contents of a config file it cannot parse', async () => {
  const secret = 'sk-abcd1234secret';
  const files = {
    cursor: [path.join(home, '.cursor', 'mcp.json'), [`{"token":${secret}}`, `{"a": "${secret}"`]],
    codex: [
      path.join(home, '.codex', 'config.toml'),
      [
        `token = ${secret}\n`,
        `token = "${secret}\n`,
        `[${secret}\n`,
        `token = 1${secret}\n`,
        `token = "${secret}" ${secret}\n`,
      ],
    ],
  };
  for (const [client, [config, texts]] of Object.entries(files)) {
    await mkdir(path.dirname(config), { recursive: true });
    for (const text of texts) {
      await writeFile(config, text);
      for (const args of [['--json'], []]) {
        const { code, stdout, stderr } = await runCli(
          ['mcp', 'install', '--client', client, ...args],
          {
            home,
            server: struct.origin(),
            env: { CODEX_HOME: undefined, CLAUDE_CONFIG_DIR: undefined },
          }
        );
        assert.equal(code, 1, text);
        assert.match(
          stdout + stderr,
          new RegExp(`${client}_config_invalid|${path.basename(config)}`)
        );
        assert.doesNotMatch(stdout + stderr, /sk-abcd|1234secret/, `${client}: ${text}`);
      }
      assert.equal(await readFile(config, 'utf8'), text);
    }
  }
});

test('mcp install --client cursor refuses a JSON null file or mcpServers, keeping file and mode', async () => {
  const config = path.join(home, '.cursor', 'mcp.json');
  await mkdir(path.dirname(config));
  for (const text of ['null\n', '{"mcpServers": null}\n', '[]\n', '"x"\n']) {
    await writeFile(config, text);
    await chmod(config, 0o644);
    const { code, data } = await json(['mcp', 'install', '--client', 'cursor']);
    assert.equal(code, 1, text);
    assert.equal(data.error.code, 'cursor_config_invalid');
    assert.equal(await readFile(config, 'utf8'), text);
    assert.equal((await stat(config)).mode & 0o777, 0o644);
  }
});

test('mcp install --client cursor --print gives the deep link and changes nothing', async () => {
  // This URL's base64 config ends in `=` padding.
  struct.state.mcpResource = 'https://public.example:8443/mcp';
  const { code, data } = await json(['mcp', 'install', '--client', 'cursor', '--print']);
  assert.equal(code, 0);
  const link = new URL(data.deepLink);
  assert.equal(link.protocol, 'cursor:');
  // Base64 `+`, `/` and `=` are percent-encoded, so the query decodes to the same value.
  assert.match(data.deepLink.split('config=')[1], /^[A-Za-z0-9%]+$/);
  assert.deepEqual(JSON.parse(Buffer.from(link.searchParams.get('config'), 'base64')), {
    url: 'https://public.example:8443/mcp',
  });
  await assert.rejects(stat(path.join(home, '.cursor')), { code: 'ENOENT' });
});

const CODEX_LOGIN = 'codex mcp login struct';
const CODEX_TABLE = `[mcp_servers.struct]\nurl = "${MCP_URL}"\n`;

test('mcp install --client codex writes config.toml directly and never runs codex', async () => {
  // `codex mcp add` starts Codex's own browser sign-in and waits for it.
  await fakeClient('codex', { hang: true });
  const env = { PATH: `${bin}:${process.env.PATH}` };
  const config = path.join(home, '.codex', 'config.toml');
  const { code, data, lines, stderr } = await json(['mcp', 'install', '--client', 'codex'], env);
  assert.equal(code, 0, stderr);
  assert.equal(lines.length, 1);
  assert.deepEqual(data, {
    client: 'codex',
    url: MCP_URL,
    installed: true,
    configPath: config,
    changed: true,
    replaced: false,
    nextStep: CODEX_LOGIN,
  });
  assert.equal(await readFile(config, 'utf8'), CODEX_TABLE);
  assert.equal((await stat(config)).mode & 0o777, 0o600);
  await assert.rejects(stat(path.join(home, 'codex-args')), { code: 'ENOENT' });

  const human = await runCli(['mcp', 'install', '--client', 'codex'], {
    home,
    server: struct.origin(),
    env: { ...env, CODEX_HOME: undefined },
  });
  assert.equal(human.code, 0);
  assert.equal(human.stdout, '');
  assert.match(human.stderr, /Codex already uses Struct/);
  assert.match(human.stderr, /codex mcp login struct/);
  assert.doesNotMatch(human.stderr, /will ask you to sign in/);
  await assert.rejects(stat(path.join(home, 'codex-args')), { code: 'ENOENT' });
});

test('mcp install --client codex keeps other settings and replaces only the struct entry', async () => {
  const config = path.join(home, '.codex', 'config.toml');
  await mkdir(path.dirname(config));
  const before = [
    '# my settings',
    'model = "gpt-5"',
    'approval_policy = "on-request"',
    '',
    '[mcp_servers.docs]',
    'command = "npx"',
    'args = ["-y", "docs-mcp"]',
    '',
    '[mcp_servers.struct]',
    'url = "https://old.example/mcp"',
    'bearer_token_env_var = "OLD_TOKEN"',
    '',
    '[mcp_servers.struct.http_headers]',
    'Authorization = "Bearer old-token"',
    '',
    '# keep me with the next table',
    '[profiles.fast]',
    'model = "gpt-5-mini"',
    '',
  ].join('\n');
  await writeFile(config, before, { mode: 0o644 });
  await chmod(config, 0o644);
  const first = await json(['mcp', 'install', '--client', 'codex']);
  assert.equal(first.code, 0, first.stderr);
  assert.equal(first.data.changed, true);
  assert.equal(first.data.replaced, true);
  const written = await readFile(config, 'utf8');
  assert.equal(
    written,
    before.replace(
      [
        '[mcp_servers.struct]',
        'url = "https://old.example/mcp"',
        'bearer_token_env_var = "OLD_TOKEN"',
        '',
        '[mcp_servers.struct.http_headers]',
        'Authorization = "Bearer old-token"',
        '',
      ].join('\n'),
      CODEX_TABLE
    )
  );
  assert.doesNotMatch(written, /old-token|OLD_TOKEN/);
  assert.equal((await stat(config)).mode & 0o777, 0o644);

  const again = await json(['mcp', 'install', '--client', 'codex']);
  assert.equal(again.code, 0);
  assert.equal(again.data.changed, false);
  assert.equal(again.data.replaced, false);
  assert.equal(again.data.nextStep, CODEX_LOGIN);
  assert.equal(await readFile(config, 'utf8'), written);
  assert.equal(written.split('[mcp_servers.struct]').length, 2, 'one entry');
});

test('mcp install --client codex appends to a config without a struct entry', async () => {
  const config = path.join(home, '.codex', 'config.toml');
  await mkdir(path.dirname(config));
  await writeFile(config, 'model = "gpt-5"\n[mcp_servers.docs]\nurl = "https://docs.example/mcp"');
  const { code, data } = await json(['mcp', 'install', '--client', 'codex']);
  assert.equal(code, 0);
  assert.equal(data.replaced, false);
  assert.equal(
    await readFile(config, 'utf8'),
    `model = "gpt-5"\n[mcp_servers.docs]\nurl = "https://docs.example/mcp"\n\n${CODEX_TABLE}`
  );
});

test('mcp install --client codex refuses a config.toml it cannot edit and leaves it untouched', async () => {
  const config = path.join(home, '.codex', 'config.toml');
  await mkdir(path.dirname(config));
  for (const text of [
    'model = "gpt-5\n',
    '[mcp_servers.docs\nurl = "x"\n',
    'model = gpt-5\n',
    'mcp_servers = { struct = { url = "https://old.example/mcp" } }\n',
  ]) {
    await writeFile(config, text);
    const { code, data } = await json(['mcp', 'install', '--client', 'codex']);
    assert.equal(code, 1, text);
    assert.equal(data.error.code, 'codex_config_invalid');
    assert.match(data.error.message, /config\.toml/);
    assert.equal(await readFile(config, 'utf8'), text);
  }
});

test('mcp install --client codex uses CODEX_HOME when it is set', async () => {
  const codexHome = path.join(home, 'codex-home');
  const { code, data } = await json(['mcp', 'install', '--client', 'codex'], {
    CODEX_HOME: codexHome,
  });
  assert.equal(code, 0);
  assert.equal(data.configPath, path.join(codexHome, 'config.toml'));
  assert.equal(await readFile(data.configPath, 'utf8'), CODEX_TABLE);
  await assert.rejects(stat(path.join(home, '.codex')), { code: 'ENOENT' });
});

test('mcp install --client codex --print gives the table and the sign-in step, changing nothing', async () => {
  const { code, data } = await json(['mcp', 'install', '--client', 'codex', '--print']);
  assert.equal(code, 0);
  assert.deepEqual(data, {
    client: 'codex',
    url: MCP_URL,
    installed: false,
    configPath: path.join(home, '.codex', 'config.toml'),
    config: CODEX_TABLE,
    nextStep: CODEX_LOGIN,
  });
  const human = await runCli(['mcp', 'install', '--client', 'codex', '--print'], {
    home,
    server: struct.origin(),
    env: { CODEX_HOME: undefined },
  });
  assert.equal(human.stdout, CODEX_TABLE);
  assert.match(human.stderr, /codex mcp login struct/);
  await assert.rejects(stat(path.join(home, '.codex')), { code: 'ENOENT' });
});

test('mcp install requires --client from the supported list', async () => {
  assert.equal((await runCli(['mcp', 'install'], { home, server: struct.origin() })).code, 2);
  assert.equal(
    (await runCli(['mcp', 'install', '--client', 'vim'], { home, server: struct.origin() })).code,
    2
  );
});

test('invalid MCP discovery metadata is refused', async () => {
  for (const resource of [
    'https://user:secret@bad.example/mcp',
    'https://bad.example/api',
    'javascript:x',
    'https://a&calc&b.example/mcp',
    'http://public.example/mcp',
  ]) {
    struct.state.mcpResource = resource;
    const { code, data } = await json(['mcp', 'url']);
    assert.equal(code, 1);
    assert.equal(data.error.code, 'mcp_discovery_failed');
  }
});

test('mcp url keeps a valid advertised resource exactly as advertised', async () => {
  for (const resource of ['https://Public.Example:443/mcp', 'https://[2001:db8::1]/mcp']) {
    struct.state.mcpResource = resource;
    const { code, data } = await json(['mcp', 'url']);
    assert.equal(code, 0);
    assert.equal(data.url, resource);
  }
});

test('mcp install --client cursor writes through a dangling ~/.cursor/mcp.json symlink', async () => {
  const config = path.join(home, '.cursor', 'mcp.json');
  await mkdir(path.dirname(config));
  await mkdir(path.join(home, 'dotfiles'));
  await symlink('../dotfiles/cursor-mcp.json', config);
  const { code, data } = await json(['mcp', 'install', '--client', 'cursor']);
  assert.equal(code, 0);
  assert.ok((await lstat(config)).isSymbolicLink(), 'the link stays in place');
  assert.equal(await readlink(config), '../dotfiles/cursor-mcp.json');
  assert.deepEqual(JSON.parse(await readFile(config, 'utf8')), {
    mcpServers: { struct: { url: MCP_URL } },
  });
  assert.equal(data.configPath, path.join(await realpath(home), 'dotfiles', 'cursor-mcp.json'));
});

test('mcp install --client cursor refuses a symlink whose destination cannot be created', async () => {
  const config = path.join(home, '.cursor', 'mcp.json');
  await mkdir(path.dirname(config));
  await symlink('../missing-dir/mcp.json', config);
  const { code, data } = await json(['mcp', 'install', '--client', 'cursor']);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'cursor_config_invalid');
  assert.equal(await readlink(config), '../missing-dir/mcp.json');
});

test('clients start without a shell; Windows batch shims get a quoted cmd.exe line', () => {
  const args = ['mcp', 'add', '--transport', 'http', 'struct', MCP_URL];
  assert.deepEqual(clientSpawn('/usr/bin/claude', args, 'linux'), {
    command: '/usr/bin/claude',
    args,
  });
  assert.deepEqual(clientSpawn('C:\\Tools\\claude.exe', args, 'win32'), {
    command: 'C:\\Tools\\claude.exe',
    args,
  });
  const exe = 'C:\\Users\\Jo Smith & Co (x86)\\npm\\claude.CMD';
  assert.deepEqual(clientSpawn(exe, args, 'win32', 'C:\\Windows\\system32\\cmd.exe'), {
    command: 'C:\\Windows\\system32\\cmd.exe',
    args: ['/d', '/v:off', '/s', '/c', `""${exe}" mcp add --transport http struct ${MCP_URL}"`],
    windowsVerbatimArguments: true,
  });
  assert.equal(
    clientSpawn(
      'C:\\npm\\codex.bat',
      ['mcp', 'add', 'struct', '--url', 'http://[::1]:5001/mcp'],
      'win32'
    ).args[4],
    '""C:\\npm\\codex.bat" mcp add struct --url http://[::1]:5001/mcp"'
  );
  for (const arg of [
    'https://a&calc&b.example/mcp',
    'a b',
    '%PATH%',
    '"x"',
    'a^b',
    'a|b',
    'a<b',
    '!x!',
  ]) {
    assert.throws(() => clientSpawn('C:\\npm\\claude.cmd', ['mcp', arg], 'win32'), {
      code: 'install_failed',
    });
  }
  for (const exe of ['C:\\%USERNAME%\\claude.cmd', 'C:\\a"b\\claude.cmd']) {
    assert.throws(() => clientSpawn(exe, ['mcp'], 'win32'), { code: 'install_failed' });
  }
});

/** Run the built CLI in a process that reports `platform` as its platform. */
async function runAs(platform, args) {
  const script = path.join(home, 'as-platform.mjs');
  await writeFile(
    script,
    `Object.defineProperty(process, 'platform', { value: ${JSON.stringify(platform)} });
    process.argv = [process.execPath, ${JSON.stringify(cli)}, ...${JSON.stringify(args)}];
    await import(${JSON.stringify(pathToFileURL(cli).href)});`
  );
  const child = spawn(process.execPath, [script], {
    cwd: home,
    env: { ...process.env, HOME: home, STRUCT_MODE: 'cloud', STRUCT_API_URL: struct.origin(), NO_PROXY: '127.0.0.1' },
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  let stdout = '';
  child.stdout.on('data', (chunk) => (stdout += chunk));
  const [code] = await once(child, 'close');
  return { code, data: JSON.parse(stdout) };
}

test('mcp install --print quotes for POSIX shells but not for Windows cmd.exe', async () => {
  struct.state.mcpResource = 'https://[2001:db8::1]/mcp';
  const args = ['mcp', 'install', '--client', 'claude', '--print', '--json'];
  const windows = await runAs('win32', args);
  assert.equal(windows.code, 0);
  assert.equal(
    windows.data.command,
    'claude mcp add --transport http --scope user struct https://[2001:db8::1]/mcp'
  );
  const posix = await runAs('linux', args);
  assert.equal(posix.code, 0);
  assert.equal(
    posix.data.command,
    "claude mcp add --transport http --scope user struct 'https://[2001:db8::1]/mcp'"
  );
});
