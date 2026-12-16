/** STRUCT.md commands against a local API fixture (built CLI, no terminal). */
import assert from 'node:assert/strict';
import { readdir, readFile, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { afterEach, beforeEach, test } from 'node:test';
import { loginApproving, removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

let struct;
let home;
let calls;

const TOKEN = 'at-agent';
const BY_SLUG = 'GET /api/memories/by-slug/struct-md';

function memory(overrides = {}) {
  return {
    id: 'mem-1',
    slug: 'struct-md',
    title: 'STRUCT.md',
    body: 'We sell observability.\n',
    version: 3,
    versionId: 'ver-3',
    enabled: true,
    writePolicy: 'admin_only',
    tags: ['business-context'],
    createdByType: 'user',
    createdById: 'user-1',
    createdAt: '2026-10-01T00:00:00Z',
    updatedAt: '2026-10-01T00:00:00Z',
    bootstrapStatus: null,
    bootstrapStartedAt: null,
    bootstrapFinishedAt: null,
    bootstrapError: null,
    canBootstrap: false,
    ...overrides,
  };
}

const refused = (status, code, message) => ({ status, body: { detail: { code, message } } });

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

async function run(args, { json = true, stdin } = {}) {
  const output = await runCli(json ? [...args, '--json'] : args, {
    home,
    server: struct.origin(),
    env: { STRUCT_TOKEN: TOKEN },
    stdin,
  });
  return { ...output, data: json && output.stdout ? JSON.parse(output.lines.at(-1)) : null };
}

test('show prints the memory as JSON, and only the body on stdout for people', async () => {
  routes({ [BY_SLUG]: () => ({ body: memory() }) });

  const { code, data, lines } = await run(['agent', 'memory', 'struct-md', 'show']);
  assert.equal(code, 0);
  assert.equal(lines.length, 1);
  assert.equal(data.version, 3);
  assert.equal(data.body, 'We sell observability.\n');

  const text = await run(['agent', 'memory', 'struct-md', 'show'], { json: false });
  assert.equal(text.code, 0);
  assert.equal(text.stdout, 'We sell observability.\n');
  assert.match(text.stderr, /STRUCT\.md "STRUCT\.md" \(version 3\)/);
});

test('show maps a disabled feature to memories_not_enabled, from typed and older servers', async () => {
  routes({
    [BY_SLUG]: () =>
      refused(404, 'memories_not_enabled', 'Memories are not enabled for this workspace.'),
  });
  const typed = await run(['agent', 'memory', 'struct-md', 'show']);
  assert.equal(typed.code, 1);
  assert.equal(typed.data.error.code, 'memories_not_enabled');

  routes({ [BY_SLUG]: () => ({ status: 404, body: { detail: 'Not found' } }) });
  const legacy = await run(['agent', 'memory', 'struct-md', 'show']);
  assert.equal(legacy.code, 1);
  assert.equal(legacy.data.error.code, 'memories_not_enabled');
  assert.match(legacy.data.error.message, /not enabled/);
});

test('edit reads the current version, sends title, body and reason, and prints the result', async () => {
  const file = path.join(home, 'STRUCT.md');
  await writeFile(file, '# Acme\nPayments for dentists.\n');
  routes({
    [BY_SLUG]: () => ({ body: memory() }),
    'PUT /api/memories/mem-1': ({ body }) => ({
      body: memory({ title: body.title, body: body.body, version: 4 }),
    }),
  });

  const { code, data } = await run([
    'agent',
    'memory',
    'struct-md',
    'edit',
    '--title',
    'Acme context',
    '--file',
    file,
    '--reason',
    'Added the product line',
  ]);
  assert.equal(code, 0);
  const put = calls.find((call) => call.method === 'PUT');
  assert.deepEqual(put.body, {
    expectedVersion: 3,
    changeReason: 'Added the product line',
    title: 'Acme context',
    body: '# Acme\nPayments for dentists.\n',
  });
  assert.equal(data.version, 4);
});

test('edit reads the body from stdin and defaults the change reason to the CLI', async () => {
  routes({
    [BY_SLUG]: () => ({ body: memory() }),
    'PUT /api/memories/mem-1': ({ body }) => ({ body: memory({ body: body.body, version: 4 }) }),
  });

  const { code } = await run(['agent', 'memory', 'struct-md', 'edit', '--file', '-'], {
    stdin: 'From stdin\n',
  });
  assert.equal(code, 0);
  const put = calls.find((call) => call.method === 'PUT');
  assert.equal(put.body.body, 'From stdin\n');
  assert.equal(put.body.changeReason, 'Updated from the Struct CLI');
  assert.equal(put.body.title, undefined);
});

test('edit with --expected-version reports a stale version as memory_version_conflict', async () => {
  routes({
    [BY_SLUG]: () => ({ body: memory({ version: 5 }) }),
    'PUT /api/memories/mem-1': () =>
      refused(409, 'memory_version_conflict', 'expected version 3, current 5'),
  });

  const { code, data } = await run([
    'agent',
    'memory',
    'struct-md',
    'edit',
    '--title',
    'New',
    '--expected-version',
    '3',
  ]);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'memory_version_conflict');
  assert.match(data.error.message, /changed after version 3/);
  assert.equal(calls.find((call) => call.method === 'PUT').body.expectedVersion, 3);
});

test('edit refuses while STRUCT.md is generating, before and during the write', async () => {
  routes({ [BY_SLUG]: () => ({ body: memory({ bootstrapStatus: 'in_progress', body: '' }) }) });
  const before = await run(['agent', 'memory', 'struct-md', 'edit', '--title', 'New']);
  assert.equal(before.code, 1);
  assert.equal(before.data.error.code, 'struct_md_generating');
  assert.equal(
    calls.some((call) => call.method === 'PUT'),
    false
  );

  // Generation started between the read and the write: the server's 409 keeps its code.
  routes({
    [BY_SLUG]: () => ({ body: memory() }),
    'PUT /api/memories/mem-1': () =>
      refused(409, 'struct_md_generating', "Memory 'struct-md' is being generated."),
  });
  const during = await run(['agent', 'memory', 'struct-md', 'edit', '--title', 'New']);
  assert.equal(during.code, 1);
  assert.equal(during.data.error.code, 'struct_md_generating');
});

test('edit needs a change and a readable file, without calling Struct', async () => {
  routes({});
  const empty = await run(['agent', 'memory', 'struct-md', 'edit']);
  assert.equal(empty.code, 2);
  assert.equal(empty.data.error.code, 'usage_error');

  const missing = await run(['agent', 'memory', 'struct-md', 'edit', '--file', path.join(home, 'nope.md')]);
  assert.equal(missing.code, 2);
  assert.equal(missing.data.error.code, 'file_unreadable');

  const badVersion = await run([
    'agent',
    'memory',
    'struct-md',
    'edit',
    '--title',
    'x',
    '--expected-version',
    'two',
  ]);
  assert.equal(badVersion.code, 2);
  assert.deepEqual(calls, []);
});

test('generate starts generation and returns at once without --wait', async () => {
  routes({
    'POST /api/memories/struct-md/bootstrap': () => ({
      status: 202,
      body: memory({ body: '', version: 1, bootstrapStatus: 'in_progress' }),
    }),
  });

  const { code, data, lines } = await run(['agent', 'memory', 'struct-md', 'generate']);
  assert.equal(code, 0);
  assert.equal(lines.length, 1);
  assert.equal(data.bootstrapStatus, 'in_progress');
});

test('generate --wait polls until generation completes and prints one result', async () => {
  let polls = 0;
  routes({
    'POST /api/memories/struct-md/bootstrap': () => ({
      status: 202,
      body: memory({ body: '', version: 1, bootstrapStatus: 'in_progress' }),
    }),
    [BY_SLUG]: () => {
      polls += 1;
      return {
        body:
          polls < 2
            ? memory({ body: '', version: 1, bootstrapStatus: 'in_progress' })
            : memory({ body: 'Generated.', version: 2, bootstrapStatus: 'completed' }),
      };
    },
  });

  const { code, data, lines } = await run([
    'agent',
    'memory',
    'struct-md',
    'generate',
    '--wait',
    '--interval',
    '0.05',
  ]);
  assert.equal(code, 0, JSON.stringify(data));
  assert.equal(lines.length, 1);
  assert.equal(data.bootstrapStatus, 'completed');
  assert.equal(polls, 2);
});

test('generate --wait follows a run that is already going and reports a failure', async () => {
  routes({
    'POST /api/memories/struct-md/bootstrap': () =>
      refused(409, 'struct_md_generating', 'STRUCT.md is already being generated.'),
    [BY_SLUG]: () => ({
      body: memory({ body: '', bootstrapStatus: 'failed', bootstrapError: 'Timed out' }),
    }),
  });

  const { code, data } = await run(['agent', 'memory', 'struct-md', 'generate', '--wait']);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'struct_md_generation_failed');
  assert.match(data.error.message, /Timed out/);
});

test('generate --wait gives up after --timeout with a timeout error', async () => {
  routes({
    'POST /api/memories/struct-md/bootstrap': () => ({
      status: 202,
      body: memory({ body: '', bootstrapStatus: 'in_progress' }),
    }),
    [BY_SLUG]: () => ({ body: memory({ body: '', bootstrapStatus: 'in_progress' }) }),
  });

  const { code, data } = await run([
    'agent',
    'memory',
    'struct-md',
    'generate',
    '--wait',
    '--timeout',
    '0.2',
    '--interval',
    '0.05',
  ]);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'timeout');
});

test('generate when STRUCT.md already has content keeps the server code', async () => {
  routes({
    'POST /api/memories/struct-md/bootstrap': () =>
      refused(
        409,
        'struct_md_generation_not_allowed',
        'STRUCT.md already has content; generation only bootstraps an empty document.'
      ),
  });

  const { code, data } = await run(['agent', 'memory', 'struct-md', 'generate']);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'struct_md_generation_not_allowed');
});

test('generate --wait bounds each poll by the time left and reports timeout', async () => {
  let polls = 0;
  routes({
    'POST /api/memories/struct-md/bootstrap': () => ({
      status: 202,
      body: memory({ body: '', bootstrapStatus: 'in_progress' }),
    }),
    // A slow answer that would arrive (as completed) long after the budget.
    [BY_SLUG]: async () => {
      polls += 1;
      await new Promise((resolve) => setTimeout(resolve, 3000));
      return { body: memory({ body: 'Late.', version: 2, bootstrapStatus: 'completed' }) };
    },
  });

  const started = Date.now();
  const { code, data } = await run([
    'agent',
    'memory',
    'struct-md',
    'generate',
    '--wait',
    '--timeout',
    '0.3',
    '--interval',
    '0.05',
  ]);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'timeout');
  assert.equal(polls, 1);
  assert.ok(Date.now() - started < 2500, 'the slow poll was cut off at the budget');
});

test('generate --wait does not report success when a saved body won the race', async () => {
  // An older server answers the lost admission as "generating"; nothing was admitted.
  routes({
    'POST /api/memories/struct-md/bootstrap': () =>
      refused(409, 'struct_md_generating', 'STRUCT.md generation was already requested.'),
    [BY_SLUG]: () => ({ body: memory({ body: '# Saved by hand', bootstrapStatus: null }) }),
  });
  const legacy = await run(['agent', 'memory', 'struct-md', 'generate', '--wait']);
  assert.equal(legacy.code, 1);
  assert.equal(legacy.data.error.code, 'struct_md_generation_not_allowed');

  // This server classifies the race itself.
  calls = [];
  routes({
    'POST /api/memories/struct-md/bootstrap': () =>
      refused(
        409,
        'struct_md_generation_not_allowed',
        'STRUCT.md already has content; generation only bootstraps an empty document.'
      ),
  });
  const typed = await run(['agent', 'memory', 'struct-md', 'generate', '--wait']);
  assert.equal(typed.code, 1);
  assert.equal(typed.data.error.code, 'struct_md_generation_not_allowed');
  assert.equal(
    calls.some((call) => call.method === 'GET'),
    false
  );
});

test('generate --wait reports a reset generation instead of success', async () => {
  routes({
    'POST /api/memories/struct-md/bootstrap': () => ({
      status: 202,
      body: memory({ body: '', bootstrapStatus: 'in_progress' }),
    }),
    // A Struct admin reset the run: the status is cleared and the body stays empty.
    [BY_SLUG]: () => ({ body: memory({ body: '', bootstrapStatus: null }) }),
  });

  const { code, data } = await run([
    'agent',
    'memory',
    'struct-md',
    'generate',
    '--wait',
    '--interval',
    '0.05',
  ]);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'struct_md_generation_cancelled');
  assert.match(data.error.message, /reset/);
});

test('generate --wait bounds a slow login renewal by --timeout and keeps the renewal resumable', async () => {
  // A saved browser login whose access token enters the renewal window during the wait:
  // valid for the start request, expiring before the first poll.
  struct.state.approve = 't-acme';
  const login = await loginApproving(['--no-browser', '--org', 'Acme'], {
    home,
    server: struct.origin(),
  });
  assert.equal(login.code, 0, login.stderr);
  const configPath = JSON.parse(login.lines.at(-1)).configPath;
  const saved = JSON.parse(await readFile(configPath, 'utf8'));
  await writeFile(
    configPath,
    JSON.stringify({ ...saved, expiresAt: Date.now() + 5 * 60 * 1000 + 6000 }),
    { mode: 0o600 }
  );
  struct.state.refreshDelayMs = 15000;
  routes({
    'POST /api/memories/struct-md/bootstrap': () => ({
      status: 202,
      body: memory({ body: '', bootstrapStatus: 'in_progress' }),
    }),
    [BY_SLUG]: () => ({ body: memory({ body: 'Done.', bootstrapStatus: 'completed' }) }),
  });

  const started = Date.now();
  const output = await runCli(
    ['agent', 'memory', 'struct-md', 'generate', '--wait', '--interval', '8', '--timeout', '9', '--json'],
    { home, server: struct.origin() }
  );
  const data = JSON.parse(output.lines.at(-1));
  assert.equal(output.code, 1, output.stderr);
  assert.equal(data.error.code, 'timeout');
  assert.equal(struct.state.refreshCalls, 1, 'the renewal had started when the budget ran out');
  assert.ok(Date.now() - started < 14000, 'the command did not wait for the slow renewal');
  assert.equal(
    calls.some((call) => call.method === 'GET'),
    false,
    'no poll was sent after the budget'
  );

  // The renewal record stays for the next command, which resumes the same renewal.
  const files = await readdir(path.dirname(configPath));
  assert.ok(
    files.some((name) => name.endsWith('.renewing')),
    files.join(',')
  );
  struct.state.refreshDelayMs = 0;
  const after = await runCli(['whoami', '--json'], { home, server: struct.origin() });
  assert.equal(after.code, 0, after.stderr);
  assert.equal(struct.activeGrants().length, 1, 'the resumed renewal kept the grant');
});
