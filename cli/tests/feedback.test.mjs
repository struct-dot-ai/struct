import assert from 'node:assert/strict';
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { afterEach, beforeEach, test } from 'node:test';
import { pathToFileURL } from 'node:url';
import { loginApproving, removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

const PATH = '/api/product-feedback';
const KEY = 'sk-test-synthetic0123456789abcdef012345';
const REPORT = { category: 'bug', summary: 'Unexpected label', details: 'A test label survived.' };
const RECEIPT = {
  reportId: 'fdb_6fe99d9c-5099-4c2a-a59c-46e9ef59f886',
  status: 'accepted',
  nextStep: 'Struct received the report for internal triage.',
};
const FLAGS = [
  '--category',
  REPORT.category,
  '--summary',
  REPORT.summary,
  '--details',
  REPORT.details,
];
let struct;
let home;

beforeEach(async () => {
  struct = await startStruct();
  home = await tempHome();
  struct.state.api = (request) =>
    request.method === 'POST' && request.path === PATH ? { status: 201, body: RECEIPT } : undefined;
});

afterEach(async () => {
  await struct.close();
  await removeHome(home);
});

const opts = (extra) => ({ home, server: struct.origin(), ...extra });

async function feedback(args, extra) {
  const output = await runCli(['feedback', ...args, '--json'], opts(extra));
  assert.equal(output.lines.length, 1, output.stderr);
  return { ...output, data: JSON.parse(output.lines[0]) };
}

function assertError(output, exitCode, code) {
  assert.equal(output.code, exitCode, output.stdout);
  assert.equal(output.data.error.code, code);
}

test('flags send one authenticated report with automatic diagnostics and print only the receipt', async () => {
  let source;
  struct.state.api = (request) => {
    assert.equal(request.method, 'POST');
    assert.equal(request.path, PATH);
    source = request.feedbackSource;
    return { status: 201, body: RECEIPT };
  };
  const env = { STRUCT_TOKEN: KEY, STRUCT_PROMPT_DISABLED: '1' };
  const args = [...FLAGS, '--repro-step', 'Run one', '--repro-step', 'Run two'];
  const output = await feedback(args, { env });
  assert.equal(output.code, 0);
  assert.deepEqual(output.data, RECEIPT);
  assert.equal(struct.state.requests.length, 1);
  assert.equal(source, 'cli');
  assert.equal(struct.state.requests[0].authorization, 'Bearer ' + KEY);
  const body = JSON.parse(struct.state.requests[0].body);
  const version = await runCli(['--version', '--json'], opts());
  assert.equal(body.context.cliVersion, JSON.parse(version.stdout).version);
  assert.equal(body.context.runtimeVersion, process.version);
  assert.match(body.context.os, new RegExp('^' + process.platform + ' .+ ' + process.arch + '$'));
  assert.deepEqual(body, {
    ...REPORT,
    reproductionSteps: ['Run one', 'Run two'],
    context: {
      cliVersion: body.context.cliVersion,
      runtimeVersion: process.version,
      os: body.context.os,
    },
  });
  assert.ok(!output.stdout.includes(KEY));
});

test('structured stdin preserves evidence and caller context; preview matches wire bytes without auth', async () => {
  const sdk = join(home, 'node_modules/@struct-ai/sdk');
  await mkdir(sdk, { recursive: true });
  await writeFile(
    join(sdk, 'package.json'),
    '{"name":"@struct-ai/sdk","version":"1.2.3","privateData":"fixture"}'
  );
  const report = {
    ...REPORT,
    context: { runtimeVersion: 'v20.0.0', docsUrl: 'https://example.test/guide', exitCode: 2 },
    evidence: [
      {
        kind: 'source',
        label: '/example/path that is never opened:12',
        text: '  count("🧪");\r\n\n',
      },
      { kind: 'log', text: 'ERROR exact output\n\tat check (/example/repro.ts:9:7)\n' },
    ],
  };
  const stdin = JSON.stringify(report);
  const preview = await feedback(['--stdin', '--dry-run'], { stdin, server: 'not a URL' });
  assert.equal(preview.code, 0);
  assert.deepEqual(struct.state.requests, []);
  assert.deepEqual(preview.data.evidence, report.evidence);
  assert.deepEqual(preview.data.context, {
    cliVersion: preview.data.context.cliVersion,
    os: preview.data.context.os,
    sdkName: '@struct-ai/sdk',
    sdkVersion: '1.2.3',
    ...report.context,
  });
  assert.ok(!preview.stdout.includes('privateData'));

  const duplicate = { ...RECEIPT, status: 'duplicate' };
  struct.state.api = () => ({ status: 200, body: duplicate });
  const ingestKey = 'pk-v2.synthetic.kid.nonce01234567890.tag012345678912345678901';
  const submitted = await feedback(['--stdin'], { stdin, env: { STRUCT_TOKEN: ingestKey } });
  assert.equal(submitted.code, 0);
  assert.deepEqual(submitted.data, duplicate);
  assert.equal(struct.state.requests.length, 1);
  assert.equal(struct.state.requests[0].body, preview.lines[0]);
  assert.equal(struct.state.requests[0].authorization, 'Bearer ' + ingestKey);
});

test('offline preview detects the SDK when file reads require an explicit length', async () => {
  const sdk = join(home, 'node_modules/@struct-ai/sdk');
  await mkdir(sdk, { recursive: true });
  await writeFile(join(sdk, 'package.json'), '{"name":"@struct-ai/sdk","version":"1.2.3"}');
  const preload = join(home, 'legacy-read.mjs');
  await writeFile(preload, `
    import { open } from 'node:fs/promises';
    const file = await open(new URL(import.meta.url));
    const handle = Object.getPrototypeOf(file);
    await file.close();
    const read = handle.read;
    handle.read = function (buffer, ...args) {
      if (Buffer.isBuffer(buffer) && !args.length) return Promise.resolve({ bytesRead: 0, buffer });
      return read.call(this, buffer, ...args);
    };
  `);
  const { code, data } = await feedback([...FLAGS, '--dry-run'], {
    env: { NODE_OPTIONS: `--import=${pathToFileURL(preload).href}` },
  });
  assert.equal(code, 0);
  assert.equal(data.context.sdkName, '@struct-ai/sdk');
  assert.equal(data.context.sdkVersion, '1.2.3');
  assert.deepEqual(struct.state.requests, []);
});

test('a selected saved login refreshes normally without probing workspace capabilities', async () => {
  const loggedIn = await loginApproving(['--no-browser'], opts());
  assert.equal(loggedIn.code, 0, loggedIn.stderr);
  const { configPath } = JSON.parse(loggedIn.lines.at(-1));
  const profile = JSON.parse(await readFile(configPath, 'utf8'));
  await writeFile(configPath, JSON.stringify({ ...profile, expiresAt: Date.now() - 1000 }));
  struct.state.requests.length = 0;
  const submitted = await feedback(FLAGS);
  assert.equal(submitted.code, 0, submitted.stdout);
  assert.equal(struct.state.refreshCalls, 1);
  assert.deepEqual(
    struct.state.requests.map(({ path }) => path),
    ['/api/oauth/token', PATH]
  );
  assert.notEqual(struct.state.requests[1].authorization, 'Bearer ' + profile.accessToken);
});

test('rejects non-loopback HTTP before refreshing a saved login or sending a token', async () => {
  const server = 'http://feedback.test';
  // Route this name to the fixture even though it is outside the loopback allowlist.
  const env = { http_proxy: struct.origin(), no_proxy: 'localhost,127.0.0.1' };
  const login = await runCli(['login', '--device', '--json'], opts({ server, env }));
  assert.equal(login.code, 0, login.stderr);
  const { configPath } = JSON.parse(login.lines.at(-1));
  const profile = JSON.parse(await readFile(configPath, 'utf8'));
  assert.equal(profile.serverOrigin, server);
  await writeFile(configPath, JSON.stringify({ ...profile, expiresAt: Date.now() - 1000 }));
  struct.state.requests.length = 0;
  for (const credentials of [env, { ...env, STRUCT_TOKEN: KEY }]) {
    const output = await feedback(FLAGS, { server, env: credentials });
    assertError(output, 2, 'usage_error');
    assert.match(output.data.error.message, /HTTPS/);
  }
  assert.equal(struct.state.refreshCalls, 0);
  assert.deepEqual(struct.state.requests, []);
});

test('no credentials: fails once with help and no login, discovery, or submission', async () => {
  const output = await feedback(FLAGS);
  assertError(output, 4, 'auth_required');
  assert.match(output.data.error.message, /No report was filed.*https:\/\/struct\.ai\/help/);
  assert.deepEqual(struct.state.requests, []);
});

test('a missing flag value cannot turn a preview or help request into a submission', async () => {
  for (const args of [
    [...FLAGS.slice(0, -1), '--dry-run'],
    [...FLAGS, '--repro-step', '--dry-run'],
    [...FLAGS, '--summary', '--help', '--summary', 'another summary'],
    [...FLAGS, 'unexpected'],
  ]) {
    const output = await feedback(args, { env: { STRUCT_TOKEN: KEY } });
    assert.equal(output.code, 2, output.stdout);
  }
  assert.deepEqual(struct.state.requests, []);
});

test('rejects bad input and recognizable credentials before preview, auth or sending', async () => {
  const env = { STRUCT_TOKEN: KEY };
  const signed = `sk-v1.local.k1.${'A'.repeat(43)}.${'B'.repeat(42)}Q`;
  const cases = [
    ['{not JSON}', 'feedback_invalid'],
    [{ ...REPORT, unknown: 'not forwarded' }, 'feedback_invalid'],
    [{ ...REPORT, summary: '   ' }, 'feedback_invalid'],
    [{ ...REPORT, details: 'before\0after' }, 'feedback_invalid'],
    [{ ...REPORT, summary: '🧪'.repeat(161) }, 'feedback_invalid'],
    [{ ...REPORT, context: { exitCode: 1.5 } }, 'feedback_invalid'],
    [{ ...REPORT, evidence: [{ kind: 'log', path: '/not/read' }] }, 'feedback_invalid'],
    [{ ...REPORT, evidence: [{ kind: 'log', text: 'x'.repeat(16001) }] }, 'feedback_invalid'],
    [
      { ...REPORT, evidence: Array(8).fill({ kind: 'log', text: '🧪'.repeat(5000) }) },
      'feedback_too_large',
    ],
    [{ ...REPORT, details: 'Auth used ' + KEY }, 'feedback_credentials_in_payload'],
    [
      { ...REPORT, evidence: [{ kind: 'log', text: `trace_${signed}` }] },
      'feedback_credentials_in_payload',
    ],
    [{ ...REPORT, details: 'Bearer syntheticfixturetoken' }, 'feedback_credentials_in_payload'],
    [
      { ...REPORT, details: 'https://hooks.slack.com/services/T000/B000/fixture' },
      'feedback_credentials_in_payload',
    ],
    [
      { ...REPORT, context: { failedCommand: 'curl -H "Authorization: Bearer abcdefgh1234"' } },
      'feedback_credentials_in_payload',
    ],
    [
      { ...REPORT, evidence: [{ kind: 'log', text: 'client_secret="not-an-actual-credential"' }] },
      'feedback_credentials_in_payload',
    ],
  ];
  for (const [report, code] of cases) {
    const stdin = typeof report === 'string' ? report : JSON.stringify(report);
    const output = await feedback(['--stdin'], { stdin, env });
    assertError(output, 2, code);
    assert.doesNotMatch(
      output.stdout + output.stderr,
      new RegExp(KEY + '|not-an-actual-credential|abcdefgh1234|A{43}|B{42}')
    );
  }
  for (const key of [KEY, signed]) {
    const preview = await feedback(['--stdin', '--dry-run'], {
      stdin: JSON.stringify({ ...REPORT, details: key }),
    });
    assertError(preview, 2, 'feedback_credentials_in_payload');
    assert.ok(!preview.stdout.includes(key));
  }
  assert.equal((await feedback(['--stdin', ...FLAGS], { env })).code, 2);
  assert.equal((await feedback([], { env })).code, 2);
  assert.deepEqual(struct.state.requests, []);
});

test('bounds stdin before EOF and bounds the final encoded body after adding diagnostics', async () => {
  const oversized = await feedback(['--stdin'], {
    stdin: ' '.repeat(128 * 1024 + 1),
    keepStdinOpen: true,
  });
  assertError(oversized, 2, 'feedback_too_large');
  const evidence = Array(8).fill({ kind: 'other', text: '漢'.repeat(5446) });
  const stdin = JSON.stringify({ ...REPORT, evidence });
  assert.ok(Buffer.byteLength(stdin) < 128 * 1024);
  assert.ok(Buffer.byteLength(stdin) > 128 * 1024 - 100);
  assertError(await feedback(['--stdin', '--dry-run'], { stdin }), 2, 'feedback_too_large');
  assert.deepEqual(struct.state.requests, []);
});

test('refusals return stable input-free JSON errors with retry hints, without automatically retrying', async () => {
  const refusals = [
    [401, 4, 'auth_required'],
    [403, 4, 'feedback_not_permitted'],
    [413, 2, 'feedback_too_large'],
    [422, 2, 'feedback_invalid'],
    [429, 1, 'feedback_rate_limited', 24],
    [503, 1, 'feedback_unavailable', 60],
  ];
  for (const [status, exitCode, code, retryAfterSeconds] of refusals) {
    struct.state.api = () => ({
      status,
      body: { detail: { code: KEY, message: 'Do not echo me: ' + KEY } },
      headers: retryAfterSeconds === undefined ? {} : { 'Retry-After': String(retryAfterSeconds) },
    });
    const output = await feedback(FLAGS, { env: { STRUCT_TOKEN: KEY } });
    assertError(output, exitCode, code);
    assert.equal(output.data.error.retryAfterSeconds, retryAfterSeconds);
    assert.ok(!(output.stdout + output.stderr).includes(KEY));
  }
  assert.equal(struct.state.requests.length, refusals.length);
  struct.state.api = () => ({
    status: 422,
    body: { detail: { code: 'feedback_credentials_in_payload', message: KEY } },
  });
  const refused = await feedback(FLAGS, { env: { STRUCT_TOKEN: KEY } });
  assertError(refused, 2, 'feedback_credentials_in_payload');
  assert.ok(!(refused.stdout + refused.stderr).includes(KEY));
  struct.state.api = () => ({ status: 429, body: { detail: { retryAfterSeconds: 12 } } });
  const limited = await feedback(FLAGS, { env: { STRUCT_TOKEN: KEY } });
  assertError(limited, 1, 'feedback_rate_limited');
  assert.equal(limited.data.error.retryAfterSeconds, 12);
});

test('accepts a receipt at 128 KiB but refuses larger responses without echo or retry', async () => {
  const env = { STRUCT_TOKEN: KEY };
  const limit = 128 * 1024;
  const receipt = JSON.stringify(RECEIPT);
  struct.state.api = () => ({ status: 201, raw: receipt.padEnd(limit) });
  assert.deepEqual((await feedback(FLAGS, { env })).data, RECEIPT);
  for (const size of [limit + 1, 1024 * 1024]) {
    struct.state.api = () => ({ status: 201, raw: receipt.padEnd(size) });
    const output = await feedback(FLAGS, { env });
    assertError(output, 1, 'network_error');
    for (const text of [KEY, REPORT.summary, REPORT.details, RECEIPT.reportId]) {
      assert.ok(!(output.stdout + output.stderr).includes(text));
    }
  }
  assert.equal(struct.state.requests.length, 3);
});

test('does not follow an off-origin redirect or accept an invalid receipt', async () => {
  const alternate = await startStruct();
  try {
    const env = { STRUCT_TOKEN: KEY };
    struct.state.api = () => ({
      status: 307,
      body: {},
      headers: { Location: alternate.origin() + PATH },
    });
    assertError(await feedback(FLAGS, { env }), 1, 'feedback_unavailable');
    assert.deepEqual(alternate.state.requests, []);
    const invalidReceipts = [
      { ...RECEIPT, nextStep: 'Bearer ' + KEY },
      { ...RECEIPT, reportId: 'invalid' },
      { ...RECEIPT, nextStep: REPORT.details },
      { ...RECEIPT, status: 'duplicate' },
    ];
    for (const body of invalidReceipts) {
      struct.state.api = () => ({ status: 201, body });
      const malformed = await feedback(FLAGS, { env });
      assertError(malformed, 1, 'feedback_invalid_receipt');
      assert.ok(!malformed.stdout.includes(KEY));
      assert.ok(!malformed.stdout.includes(REPORT.details));
    }
    struct.state.api = () => ({ drop: true });
    assertError(await feedback(FLAGS, { env }), 1, 'network_error');
    assert.equal(struct.state.requests.length, invalidReceipts.length + 2);
  } finally {
    await alternate.close();
  }
});
