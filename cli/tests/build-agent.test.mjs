/** Fix agent settings commands against a local API fixture (built CLI, no terminal). */
import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import path from 'node:path';
import { pathToFileURL } from 'node:url';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

let struct;
let home;
let calls;

const TOKEN = 'at-agent';

function settings(overrides = {}) {
  return {
    provider: 'struct',
    triggerMode: 'manual',
    minConfidence: '4',
    autoBuildChannelIds: [],
    autoBuildDestinations: [],
    cursorApiKeyConfigured: false,
    devinApiKeyConfigured: false,
    devinOrgId: null,
    ...overrides,
  };
}

/** Route table for the fixture: `${METHOD} ${path}` → handler(request) → { status, body }. */
function routes(table) {
  struct.state.api = async (request) => {
    calls.push(request);
    const handler = table[`${request.method} ${request.path}`];
    return handler ? handler(request) : undefined;
  };
}

beforeEach(async () => {
  struct = await startStruct();
  struct.state.envTokens = { [TOKEN]: 't-acme' };
  home = await tempHome();
  calls = [];
});

afterEach(async () => {
  await struct.close();
  await removeHome(home);
});

async function run(args, { json = true, env = {}, stdin = '' } = {}) {
  const output = await runCli(json ? [...args, '--json'] : args, {
    home,
    server: struct.origin(),
    env: { STRUCT_TOKEN: TOKEN, ...env },
    stdin,
  });
  return { ...output, data: json && output.stdout ? JSON.parse(output.lines.at(-1)) : null };
}

test('settings show prints the settings with the provider name, and a summary for people', async () => {
  const stored = settings({
    provider: 'cursor',
    triggerMode: 'auto',
    cursorApiKeyConfigured: true,
    autoBuildDestinations: [{ scopeType: 'slack_channel', scopeId: 'C0ALERTS1' }],
  });
  routes({ 'GET /api/build-agent/settings': () => ({ body: stored }) });

  const { code, data, lines } = await run(['agent', 'jobs', 'build', 'settings', 'show']);
  assert.equal(code, 0);
  assert.equal(lines.length, 1);
  assert.deepEqual(data, { ...stored, providerName: 'Cursor' });

  const text = await run(['agent', 'jobs', 'build', 'settings', 'show'], { json: false });
  assert.equal(text.code, 0);
  assert.match(text.stdout, /Agent: Cursor \(cursor\)/);
  assert.match(text.stdout, /Opens pull requests: automatically \(auto\)/);
  assert.match(text.stdout, /Slack channel C0ALERTS1/);
  assert.match(text.stdout, /Cursor API key: configured/);
  assert.match(text.stdout, /Devin organization ID: not set/);
});

test('settings set sends only the flags given and prints the saved settings', async () => {
  routes({
    'PUT /api/build-agent/settings': ({ body }) => ({ body: settings({ ...body }) }),
  });

  const { code, data } = await run([
    'agent',
    'jobs',
    'build',
    'settings',
    'set',
    '--provider',
    'struct',
    '--trigger',
    'auto',
    '--min-confidence',
    '5',
  ]);
  assert.equal(code, 0);
  const put = calls.find((call) => call.method === 'PUT');
  assert.deepEqual(put.body, { provider: 'struct', triggerMode: 'auto', minConfidence: '5' });
  assert.equal(data.triggerMode, 'auto');
  assert.equal(data.minConfidence, '5');
  assert.equal(data.providerName, 'Struct Build Agent');
});

test('settings set refuses missing provider credentials with the server code', async () => {
  routes({
    'PUT /api/build-agent/settings': () => ({
      status: 400,
      body: {
        detail: {
          code: 'cursor_api_key_required',
          message: 'Add a Cursor API key to use Cursor as the Build agent.',
        },
      },
    }),
  });

  const { code, data } = await run(['agent', 'jobs', 'build', 'settings', 'set', '--provider', 'cursor']);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'cursor_api_key_required');
  assert.match(data.error.message, /Add a Cursor API key/);
  assert.match(data.error.message, /CURSOR_API_KEY/);
  assert.match(data.error.message, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ agent jobs build keys set cursor/);
  // Without --provider cursor or devin the environment keys are never sent.
  await run(['agent', 'jobs', 'build', 'settings', 'set', '--trigger', 'manual'], {
    env: { CURSOR_API_KEY: 'cur_unused_key', DEVIN_API_KEY: 'apk_unused_key' },
  });
  assert.deepEqual(calls.at(-1).body, { triggerMode: 'manual' });
});

/** A fixture that saves like Struct: keys are reported only as configured flags. */
function savingRoutes() {
  let stored = settings();
  routes({
    'PUT /api/build-agent/settings': ({ body }) => {
      const next = { ...stored };
      if (body.provider) next.provider = body.provider;
      if (body.devinOrgId !== undefined) next.devinOrgId = body.devinOrgId || null;
      if (body.cursorApiKey !== undefined) next.cursorApiKeyConfigured = Boolean(body.cursorApiKey);
      if (body.devinApiKey !== undefined) next.devinApiKeyConfigured = Boolean(body.devinApiKey);
      let notice = null;
      if (body.cursorApiKey === '' && stored.provider === 'cursor') {
        next.provider = 'struct';
        notice = 'Removed the Cursor key. Fixes now use the Struct Build Agent.';
      }
      stored = next;
      return {
        body: { ...next, providerSwitchedTo: notice ? 'struct' : null, notice },
      };
    },
  });
}

test('settings set --provider cursor sends CURSOR_API_KEY in the same write and never prints it', async () => {
  savingRoutes();
  const key = 'cur_live_key_123';

  const { code, data, stdout, stderr } = await run(
    ['agent', 'jobs', 'build', 'settings', 'set', '--provider', 'cursor'],
    { env: { CURSOR_API_KEY: ` ${key}\n`, DEVIN_API_KEY: 'unrelated' } }
  );
  assert.equal(code, 0, stderr);
  assert.deepEqual(calls.at(-1).body, { provider: 'cursor', cursorApiKey: key });
  assert.equal(data.provider, 'cursor');
  assert.equal(data.cursorApiKeyConfigured, true);
  assert.match(stderr, /Sending the Cursor API key from CURSOR_API_KEY/);
  assert.ok(!stdout.includes(key) && !stderr.includes(key));
});

test('settings set --provider devin sends DEVIN_API_KEY and --devin-org-id together', async () => {
  savingRoutes();

  const { code, data } = await run(
    ['agent', 'jobs', 'build', 'settings', 'set', '--provider', 'devin', '--devin-org-id', ' org-abc '],
    { env: { DEVIN_API_KEY: 'apk_devin', CURSOR_API_KEY: 'unrelated' } }
  );
  assert.equal(code, 0);
  assert.deepEqual(calls.at(-1).body, {
    provider: 'devin',
    devinOrgId: 'org-abc',
    devinApiKey: 'apk_devin',
  });
  assert.equal(data.devinOrgId, 'org-abc');
});

test('settings set reports a malformed Devin organization ID with the server code', async () => {
  routes({
    'PUT /api/build-agent/settings': () => ({
      status: 400,
      body: {
        detail: {
          code: 'invalid_devin_org_id',
          message: "A Devin organization ID starts with org- (find it in Devin's settings).",
        },
      },
    }),
  });

  const { code, data } = await run(['agent', 'jobs', 'build', 'settings', 'set', '--devin-org-id', 'acme']);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'invalid_devin_org_id');

  const blank = await run(['agent', 'jobs', 'build', 'settings', 'set', '--devin-org-id', ' ']);
  assert.equal(blank.code, 2);
  assert.equal(blank.data.error.message, '--devin-org-id needs a nonempty organization ID.');
  assert.equal(calls.length, 1);
});

test('keys set reads the key from the environment or stdin and prints only that it is saved', async () => {
  savingRoutes();

  const fromEnv = await run(['agent', 'jobs', 'build', 'keys', 'set', 'cursor'], {
    env: { CURSOR_API_KEY: 'cur_env_key' },
  });
  assert.equal(fromEnv.code, 0);
  assert.deepEqual(calls.at(-1).body, { cursorApiKey: 'cur_env_key' });
  assert.equal(fromEnv.data.cursorApiKeyConfigured, true);
  assert.equal(fromEnv.data.provider, 'struct');

  const fromStdin = await run(['agent', 'jobs', 'build', 'keys', 'set', 'devin', '--stdin'], {
    env: { DEVIN_API_KEY: 'ignored-env' },
    stdin: 'apk_stdin_key\n',
  });
  assert.equal(fromStdin.code, 0);
  assert.deepEqual(calls.at(-1).body, { devinApiKey: 'apk_stdin_key' });

  const text = await run(['agent', 'jobs', 'build', 'keys', 'set', 'devin', '--stdin'], {
    json: false,
    stdin: 'apk_stdin_key',
  });
  assert.equal(text.code, 0);
  assert.match(text.stdout, /Saved the Devin API key\./);
  assert.match(text.stdout, /Devin API key: configured/);
  for (const output of [fromEnv, fromStdin, text]) {
    assert.ok(!output.stdout.includes('cur_env_key') && !output.stdout.includes('apk_stdin_key'));
    assert.ok(!output.stderr.includes('cur_env_key') && !output.stderr.includes('apk_stdin_key'));
  }
});

test('keys set --stdin refuses a terminal on stdin, which would echo the key', async () => {
  routes({});
  // Stand in for a terminal: the child sees stdin as a TTY (the key is still piped, unread).
  const preload = path.join(home, 'stdin-tty.mjs');
  await writeFile(preload, 'process.stdin.isTTY = true;\n');
  const { code, data, stdout, stderr } = await run(
    ['agent', 'jobs', 'build', 'keys', 'set', 'cursor', '--stdin'],
    {
      env: { NODE_OPTIONS: `--import=${pathToFileURL(preload).href}` },
      stdin: 'cur_tty_key\n',
    }
  );
  assert.equal(code, 2);
  assert.equal(data.error.code, 'key_required');
  assert.equal(
    data.error.message,
    'Pipe the key on stdin, or omit --stdin to use the hidden prompt.'
  );
  assert.ok(!stdout.includes('cur_tty_key') && !stderr.includes('cur_tty_key'));
  assert.deepEqual(calls, []);
});

test('keys set without a key and without a terminal is a usage error and calls nothing', async () => {
  routes({});
  const missing = await run(['agent', 'jobs', 'build', 'keys', 'set', 'cursor']);
  assert.equal(missing.code, 2);
  assert.equal(missing.data.error.code, 'key_required');
  assert.match(missing.data.error.message, /CURSOR_API_KEY/);

  const empty = await run(['agent', 'jobs', 'build', 'keys', 'set', 'cursor', '--stdin'], { stdin: '  \n' });
  assert.equal(empty.code, 2);
  assert.equal(empty.data.error.code, 'key_required');

  const unknown = await run(['agent', 'jobs', 'build', 'keys', 'set', 'claude']);
  assert.equal(unknown.code, 2);
  assert.deepEqual(calls, []);
});

test('keys remove clears the key and shows the switch back to the Struct Build Agent', async () => {
  savingRoutes();
  await run(['agent', 'jobs', 'build', 'settings', 'set', '--provider', 'cursor'], {
    env: { CURSOR_API_KEY: 'cur_key' },
  });

  const { code, data, stderr } = await run(['agent', 'jobs', 'build', 'keys', 'remove', 'cursor']);
  assert.equal(code, 0);
  assert.deepEqual(calls.at(-1).body, { cursorApiKey: '' });
  assert.equal(data.provider, 'struct');
  assert.equal(data.providerSwitchedTo, 'struct');
  assert.equal(data.cursorApiKeyConfigured, false);
  assert.match(stderr, /Fixes now use the Struct Build Agent/);
});

test('keys commands as a member report the server refusal as forbidden', async () => {
  routes({
    'PUT /api/build-agent/settings': () => ({
      status: 403,
      body: { detail: 'Forbidden: requires org admin' },
    }),
  });
  const { code, data } = await run(['agent', 'jobs', 'build', 'keys', 'remove', 'devin']);
  assert.equal(code, 1);
  assert.deepEqual(data.error, { code: 'forbidden', message: 'Forbidden: requires org admin' });
});

test('settings set as a member reports the server refusal as forbidden', async () => {
  routes({
    'PUT /api/build-agent/settings': () => ({
      status: 403,
      body: { detail: 'Forbidden: requires org admin' },
    }),
  });

  const { code, data } = await run(['agent', 'jobs', 'build', 'settings', 'set', '--trigger', 'manual']);
  assert.equal(code, 1);
  assert.deepEqual(data.error, { code: 'forbidden', message: 'Forbidden: requires org admin' });
});

test('settings set needs at least one change and validates choices without calling Struct', async () => {
  routes({});
  const empty = await run(['agent', 'jobs', 'build', 'settings', 'set']);
  assert.equal(empty.code, 2);
  assert.equal(empty.data.error.code, 'usage_error');

  const bad = await run(['agent', 'jobs', 'build', 'settings', 'set', '--provider', 'claude']);
  assert.equal(bad.code, 2);
  assert.equal(bad.data.error.code, 'usage_error');

  const badConfidence = await run(['agent', 'jobs', 'build', 'settings', 'set', '--min-confidence', '3']);
  assert.equal(badConfidence.code, 2);
  assert.deepEqual(calls, []);
});

test('settings show without a login exits 4', async () => {
  const output = await runCli(['agent', 'jobs', 'build', 'settings', 'show', '--json'], {
    home,
    server: struct.origin(),
  });
  assert.equal(output.code, 4);
  assert.equal(JSON.parse(output.stdout).error.code, 'auth_required');
});

test('Inspect setup sends a write-only key and workspace, and key removal uses the same API', async () => {
  routes({
    'PUT /api/build-agent/settings': ({ body }) => ({
      body: settings({
        provider: body.inspectApiKey === '' ? 'struct' : 'inspect',
        inspectApiKeyConfigured: body.inspectApiKey !== '',
        inspectWorkspace: 'demo',
      }),
    }),
  });
  const saved = await run(
    ['agent', 'jobs', 'build', 'settings', 'set', '--provider', 'inspect', '--inspect-workspace', 'demo'],
    {
      env: { INSPECT_API_KEY: 'ris_synthetic_key' },
    }
  );
  assert.equal(saved.code, 0, saved.stderr);
  assert.deepEqual(calls.find((call) => call.method === 'PUT').body, {
    provider: 'inspect',
    inspectWorkspace: 'demo',
    inspectApiKey: 'ris_synthetic_key',
  });
  assert.equal(saved.data.providerName, 'Inspect');
  assert.ok(!(saved.stdout + saved.stderr).includes('ris_synthetic_key'));
  const removed = await run(['agent', 'jobs', 'build', 'keys', 'remove', 'inspect']);
  assert.equal(removed.code, 0, removed.stderr);
  assert.deepEqual(calls.filter((call) => call.method === 'PUT').at(-1).body, {
    inspectApiKey: '',
  });
});
