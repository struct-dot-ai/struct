/** Built CLI processes with isolated homes, non-TTY stdio and local HTTP fixtures. */
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { afterEach, beforeEach, test } from 'node:test';

const cli = fileURLToPath(new URL('../dist/index.js', import.meta.url));
const packageJson = JSON.parse(await readFile(new URL('../package.json', import.meta.url), 'utf8'));
let home;
let requests;
let fixture;

beforeEach(async () => {
  home = await mkdtemp(path.join(os.tmpdir(), 'struct-cli-agent-'));
  requests = [];
  fixture = http.createServer((req, res) => {
    requests.push({ method: req.method, url: req.url, authorization: req.headers.authorization });
    res.setHeader('Content-Type', 'application/json');
    if (req.url === '/.well-known/oauth-protected-resource/mcp') {
      res.end(JSON.stringify({ resource: `${origin()}/mcp` }));
    } else {
      res.statusCode = 404;
      res.end('{}');
    }
  });
  fixture.listen(0, '127.0.0.1');
  await once(fixture, 'listening');
});

afterEach(async () => {
  fixture.closeAllConnections();
  await new Promise((resolve) => fixture.close(resolve));
  await rm(home, { recursive: true, force: true });
});

function origin() {
  return `http://127.0.0.1:${fixture.address().port}`;
}

/** Run the built CLI with piped (non-TTY) stdio, an empty cwd, and an isolated home. */
async function run(args, extraEnv = {}) {
  const env = {
    ...process.env,
    HOME: home,
    STRUCT_MODE: 'cloud', STRUCT_API_URL: origin(),
    NO_PROXY: '127.0.0.1,localhost',
    NO_COLOR: '1',
    ...extraEnv,
  };
  if (!('STRUCT_PROMPT_DISABLED' in extraEnv)) delete env.STRUCT_PROMPT_DISABLED;
  const child = spawn(process.execPath, [cli, ...args], {
    cwd: home,
    env,
    stdio: ['pipe', 'pipe', 'pipe'],
  });
  child.stdin.end();
  let stdout = '';
  let stderr = '';
  child.stdout.on('data', (chunk) => (stdout += chunk));
  child.stderr.on('data', (chunk) => (stderr += chunk));
  const timer = setTimeout(() => child.kill('SIGKILL'), 10000);
  const [code, signal] = await once(child, 'close');
  clearTimeout(timer);
  assert.equal(signal, null, `CLI must exit on its own (stderr: ${stderr})`);
  return { code, stdout, stderr };
}

test('help lists only the supported commands', async () => {
  const { code, stdout } = await run(['--help']);
  assert.equal(code, 0);
  const commands = [...stdout.matchAll(/^ {2}(\w[\w-]*)/gm)].map((match) => match[1]);
  assert.deepEqual(commands, [
    'profile',
    'quickstart',
    'docs',
    'feedback',
    'login',
    'init',
    'logout',
    'whoami',
    'orgs',
    'mcp',
    'connect',
    'agent',
    'deploys',
    'connections',
    'notion',
    'scrape-endpoints',
    'synthetic-monitors',
    'search',
    'dashboards',
    'members',
    'settings',
    'doctor',
    'telemetry',
    'monitors',
    'notification-groups',
    'phone-numbers',
    'keys',
    'collector',
    'github',
    'sentry',
    'slack',
    'observations',
    'help',
  ]);
  assert.match(stdout, /--json/);
  assert.match(stdout, /4 authentication required/);
});

test('version matches the package manifest', async () => {
  const { code, stdout } = await run(['--version']);
  assert.equal(code, 0);
  assert.equal(stdout.trim(), packageJson.version);
});

test('--json --version prints one JSON document', async () => {
  const { code, stdout } = await run(['--json', '--version']);
  assert.equal(code, 0);
  assert.deepEqual(JSON.parse(stdout), { version: packageJson.version });
});

for (const args of [
  ['--json', '--help'],
  ['login', '--json', '--help'],
]) {
  test(`${args.join(' ')} prints help as one JSON document`, async () => {
    const { code, stdout } = await run(args);
    assert.equal(code, 0);
    // JSON.parse fails on plain text or on more than one document.
    const { help, ...rest } = JSON.parse(stdout);
    assert.deepEqual(rest, {});
    assert.match(help, args[0] === 'login' ? /Usage: struct login/ : /Usage: struct /);
    if (args[0] !== 'login') assert.match(help, /4 authentication required/);
  });
}

for (const args of [
  ['local'],
  ['fix', 'id'],
  ['bridge', 'install'],
  ['connect', '--agent', 'nope'],
]) {
  test(`usage error for ${args.join(' ')} exits 2 with plain text on stderr`, async () => {
    const { code, stdout, stderr } = await run(args);
    assert.equal(code, 2);
    assert.equal(stdout, '');
    assert.match(stderr, /error: /i);
  });
}

test('missing command is a usage error', async () => {
  const { code, stdout } = await run(['--json']);
  assert.equal(code, 2);
  assert.equal(JSON.parse(stdout).error.code, 'usage_error');
});

test('--json usage errors print one JSON error document on stdout', async () => {
  const { code, stdout, stderr } = await run(['nope', '--json']);
  assert.equal(code, 2);
  assert.deepEqual(JSON.parse(stdout), {
    error: {
      code: 'usage_error',
      // A mistyped command can be a pasted secret: it is never repeated.
      message: `unknown command (not repeated, in case it holds a secret). Run \`struct --mode cloud --server ${origin()} --help\` for commands.`,
    },
  });
  // stderr carries only the custom-server notice; the error is not duplicated there.
  assert.equal(stderr.trim(), `Struct is using a custom server: ${origin()}`);
});

test("an invalid value is named by the failing command's own argument, with its choices", async () => {
  for (const command of ['set', 'remove']) {
    const json = await run(['agent', 'jobs', 'build', 'keys', command, 'nope', '--json']);
    assert.equal(json.code, 2);
    assert.equal(
      JSON.parse(json.stdout).error.message,
      'invalid value for <provider> (not repeated, in case it holds a secret). Allowed: cursor, devin, inspect.'
    );
    const text = await run(['agent', 'jobs', 'build', 'keys', command, 'nope']);
    assert.equal(text.code, 2);
    assert.match(
      text.stderr,
      /error: invalid value for <provider> .*Allowed: cursor, devin, inspect\./
    );
    assert.doesNotMatch(json.stdout + json.stderr + text.stdout + text.stderr, /nope/);
  }
});

test('--json after the -- option terminator is an operand, so output stays plain text', async () => {
  const { code, stdout, stderr } = await run(['nope', '--', '--json']);
  assert.equal(code, 2);
  assert.equal(stdout, '');
  assert.match(stderr, /error: unknown command \(not repeated/);
  assert.doesNotMatch(stderr, /nope/);
});

test('STRUCT_PROMPT_DISABLED refuses browser approval with exit 4 before any request', async () => {
  for (const value of ['1', 'true']) {
    const { code, stdout } = await run(['orgs', 'switch', 'Acme', '--json'], {
      STRUCT_PROMPT_DISABLED: value,
    });
    assert.equal(code, 4);
    assert.equal(JSON.parse(stdout).error.code, 'auth_required');
  }
  assert.deepEqual(requests, []);
});

test('--json output is compact JSON Lines: one line per document', async () => {
  const { code, stdout } = await run(['mcp', 'url', '--json']);
  assert.equal(code, 0);
  assert.equal(stdout, `${JSON.stringify({ url: `${origin()}/mcp` })}\n`);
});

test('nested commands without a subcommand are usage errors', async () => {
  for (const args of [
    ['orgs'],
    ['mcp'],
    ['agent'],
    ['agent', 'jobs'],
    ['agent', 'jobs', 'monitoring'],
    ['agent', 'jobs', 'triage'],
    ['agent', 'jobs', 'build'],
    ['agent', 'jobs', 'build', 'settings'],
    ['agent', 'jobs', 'build', 'keys'],
    ['agent', 'jobs', 'build', 'repos'],
    ['agent', 'jobs', 'build', 'scripts'],
    ['agent', 'jobs', 'build', 'prompt'],
    ['agent', 'memory', 'struct-md'],
    ['agent', 'automations'],
  ]) {
    const { code, stdout } = await run([...args, '--json']);
    assert.equal(code, 2);
    assert.equal(JSON.parse(stdout).error.code, 'usage_error');
  }
  assert.deepEqual(requests, []);
});

test('an invalid Agent argument never reaches the API or appears in output', async () => {
  const value = 'invalid-provider-fixture';
  const { code, stdout, stderr } = await run([
    'agent',
    'jobs',
    'build',
    'keys',
    'set',
    value,
    '--json',
  ]);
  assert.equal(code, 2);
  assert.equal(JSON.parse(stdout).error.code, 'usage_error');
  assert.ok(!(stdout + stderr).includes(value));
  assert.deepEqual(requests, []);
});

// The shipped paths are an independent compatibility checklist. In particular, the two
// Auto Monitors routing branches follow Triage, while settings and providers follow Monitoring.
const agentMoves = [
  [
    'automonitors',
    'agent jobs monitoring',
    [
      'enable',
      'disable',
      'settings get',
      'settings set',
      'providers enable',
      'providers disable',
      'check',
    ],
  ],
  [
    'automonitors channels',
    'agent jobs triage channels',
    ['list', 'add', 'remove', 'search', 'edit', 'set-default', 'clear-default', 'replay'],
  ],
  ['automonitors monitors', 'agent jobs triage monitors', ['route']],
  ['triage', 'agent jobs triage', ['get', 'slack add', 'slack set', 'slack remove']],
  [
    'build-agent',
    'agent jobs build',
    [
      'settings show',
      'settings set',
      'secrets list',
      'secrets set',
      'secrets remove',
      'keys set',
      'keys remove',
      'repos list',
      'repos available',
      'repos add',
      'repos set',
      'repos remove',
      'scripts show',
      'scripts set',
      'scripts delete',
      'prompt show',
      'prompt set',
      'prompt delete',
    ],
  ],
  ['memory', 'agent memory', ['struct-md show', 'struct-md generate', 'struct-md edit']],
  [
    'skills',
    'agent skills',
    [
      'sources list',
      'sources show',
      'sources add notion',
      'sources update',
      'sources remove',
      'browse',
      'list',
      'search',
      'show',
      'create',
      'edit',
      'delete',
    ],
  ],
  [
    'automations',
    'agent automations',
    ['list', 'show', 'runs', 'presets', 'create', 'edit', 'enable', 'disable', 'run', 'delete'],
  ],
  [
    'artifacts',
    'agent artifacts',
    ['list', 'show', 'versions', 'pdf', 'attachment', 'visibility', 'create', 'append'],
  ],
];

test('all 71 moved Agent actions have a unique current path and no legacy root', async () => {
  const oldPaths = new Set();
  const newPaths = new Set();
  async function help(path) {
    const { code, stdout } = await run([...path.split(' '), '--help', '--json']);
    assert.equal(code, 0, path);
    const { help } = JSON.parse(stdout);
    const prefix = `Usage: struct ${path} `;
    assert.ok(help.startsWith(prefix), help);
  }
  for (const [from, to, actions] of agentMoves) {
    for (const action of actions) {
      const oldPath = `${from} ${action}`;
      const newPath = `${to} ${action}`;
      assert.ok(!oldPaths.has(oldPath), oldPath);
      assert.ok(!newPaths.has(newPath), newPath);
      oldPaths.add(oldPath);
      newPaths.add(newPath);
      await help(newPath);
    }
  }
  assert.equal(oldPaths.size, 71);
  for (const root of new Set([...oldPaths].map((path) => path.split(' ')[0]))) {
    const { code, stdout } = await run([root, '--json']);
    assert.equal(code, 2, root);
    const error = JSON.parse(stdout).error;
    assert.equal(error.code, 'usage_error', root);
    assert.match(error.message, /unknown command/i, root);
  }
  assert.deepEqual(requests, []);
});

test('Agent help exposes the three jobs and existing controls only', async () => {
  for (const [path, expected] of [
    ['agent', ['jobs', 'memory', 'automations', 'artifacts', 'skills']],
    ['agent jobs', ['monitoring', 'triage', 'build']],
    ['agent jobs monitoring', ['settings', 'providers', 'check', 'enable', 'disable']],
    ['agent jobs triage', ['channels', 'monitors', 'get', 'slack']],
    ['agent jobs build', ['settings', 'secrets', 'keys', 'repos', 'scripts', 'prompt']],
  ]) {
    const { code, stdout } = await run(['--json', ...path.split(' '), '--help']);
    assert.equal(code, 0, path);
    const names = [...JSON.parse(stdout).help.matchAll(/^ {2}(\w[\w-]*)/gm)].map((m) => m[1]);
    assert.deepEqual(names, [...expected, 'help'], path);
  }
  assert.deepEqual(requests, []);
});
