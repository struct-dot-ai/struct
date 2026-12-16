import assert from 'node:assert/strict';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

const TOKEN = 'sk-search-fixture';
let struct;
let home;
let queries;

function hit(type, id, title, context = {}) {
  return {
    type,
    id,
    title,
    context,
    url: `https://app.example/${type}/${id}`,
    updatedAt: '2026-11-25T12:00:00Z',
    snippet: null,
  };
}

beforeEach(async () => {
  struct = await startStruct();
  struct.state.envTokens = { [TOKEN]: 't-acme' };
  home = await tempHome();
  queries = [];
});

afterEach(async () => {
  await struct.close();
  await removeHome(home);
});

function serve(answer) {
  struct.state.api = ({ method, path, query, grant }) => {
    if (method !== 'GET' || path !== '/api/search') return undefined;
    if (!grant) return { status: 401, body: {} };
    assert.equal(grant.workspace, 't-acme');
    const params = Object.fromEntries(query);
    queries.push(params);
    return typeof answer === 'function' ? answer(params) : answer;
  };
}

const run = (args, token = TOKEN) =>
  runCli(['search', ...args], {
    home,
    server: struct.origin(),
    env: { STRUCT_TOKEN: token },
  });

test('search groups in REST order, reports omitted matches, and keeps skips non-fatal', async () => {
  serve({
    body: {
      results: [
        hit('observation', 'obs', 'Checkout\nslow', { service: 'checkout', environment: 'prod' }),
        hit('report', 'a', 'Checkout B'),
        hit('report', 'b', 'Checkout A'),
      ],
      counts: { dashboard: 3, report: 5, observation: 1 },
      skipped: [
        { type: 'issue', reason: 'timeout' },
        { type: 'monitor', reason: 'scope' },
      ],
      nextCursor: null,
    },
  });
  const output = await run(['checkout', '--limit', '3']);
  assert.equal(output.code, 0, output.stderr);
  assert.deepEqual(queries, [{ q: 'checkout', limit: '3' }]);
  assert.equal(
    output.stdout,
    [
      'Observations (1)',
      'Checkout slow · checkout / prod · https://app.example/observation/obs',
      '',
      'Reports (5)',
      'Checkout B · https://app.example/report/a',
      'Checkout A · https://app.example/report/b',
      '',
    ].join('\n')
  );
  assert.match(output.stderr, /Reports: 3 more \(use --type report\)\./);
  assert.match(output.stderr, /Dashboards: 3 more \(use --type dashboard\)\./);
  assert.match(output.stderr, /Skipped: Issues \(timeout\), Monitors \(scope\)\./);
  assert.doesNotMatch(output.stderr, /More: .*--cursor/);
});

test('search --json preserves the server body on one line', async () => {
  const raw =
    '{\n"results":[],"counts":{"report":9007199254740993},"skipped":[{"type":"issue","reason":"error"}],' +
    '"nextCursor":null,"future":{"fraction":1.0,"zero":-0.0}\n}';
  serve({ raw });
  const output = await run(['checkout & retry', '--json']);
  assert.equal(output.code, 0, output.stderr);
  assert.deepEqual(queries, [{ q: 'checkout & retry' }]);
  assert.equal(output.stdout, raw.replaceAll('\n', '') + '\n');
  assert.doesNotMatch(output.stderr, /Skipped:|more/);
});

test('search forwards a typed cursor and only counts more on the first page', async () => {
  const cursors = ['opaque+cursor', 'final-cursor'];
  serve(({ cursor }) => {
    const index = cursor === undefined ? 0 : cursors.indexOf(cursor) + 1;
    return {
      body: {
        results: [hit('issue', String(index), `Issue ${index}`)],
        counts: { issue: 3 },
        skipped: [],
        nextCursor: cursors[index] ?? null,
      },
    };
  });
  const args = ['checkout', '--type', 'issue', '--limit', '1'];
  const first = await run(args);
  const second = await run([...args, '--cursor', cursors[0]]);
  const last = await run([...args, '--cursor', cursors[1]]);
  assert.deepEqual([first.code, second.code, last.code], [0, 0, 0]);
  assert.deepEqual(
    queries,
    [undefined, ...cursors].map((cursor) => ({
      q: 'checkout',
      limit: '1',
      types: 'issue',
      ...(cursor === undefined ? {} : { cursor }),
    }))
  );
  assert.match(first.stderr, /Issues: 2 more\./);
  assert.match(first.stderr, /--type issue with --cursor opaque\+cursor\n/);
  assert.match(second.stdout, /^Issues \(3\)\nIssue 1 /);
  assert.match(second.stderr, /--cursor final-cursor\n/);
  assert.doesNotMatch(second.stderr, /\d+ more/);
  assert.match(last.stdout, /^Issues \(3\)\nIssue 2 /);
  assert.doesNotMatch(last.stderr, /More:|\d+ more/);
});

test('search rejects invalid flags without echoing input or contacting REST', async () => {
  serve({ status: 500, body: {} });
  for (const flags of [
    ['--type', 'service'],
    ['--limit', '51'],
    ['--cursor', 'private-input'],
  ]) {
    const output = await run(['checkout', ...flags, '--json']);
    assert.equal(output.code, 2);
    assert.equal(JSON.parse(output.stdout).error.code, 'usage_error');
    assert.doesNotMatch(output.stdout, /private-input/);
  }
  assert.deepEqual(queries, []);
});

test('search keeps REST validation and authentication error envelopes', async () => {
  serve({ status: 422, body: { detail: 'Invalid search cursor' } });
  const invalid = await run([
    'checkout',
    '--type',
    'report',
    '--cursor',
    'private-input',
    '--json',
  ]);
  assert.equal(invalid.code, 1);
  assert.deepEqual(JSON.parse(invalid.stdout), {
    error: { code: 'invalid_request', message: 'Invalid search cursor' },
  });
  assert.doesNotMatch(invalid.stdout + invalid.stderr, /private-input/);
  const unauthorized = await run(['checkout', '--json'], 'sk-refused-fixture');
  assert.equal(unauthorized.code, 4);
  assert.equal(JSON.parse(unauthorized.stdout).error.code, 'auth_required');
  assert.doesNotMatch(unauthorized.stdout + unauthorized.stderr, /sk-refused-fixture/);
});

test('search reports a malformed server response instead of printing invalid JSON', async () => {
  serve({ raw: 'unexpected-fixture-body' });
  const output = await run(['checkout', '--json']);
  assert.equal(output.code, 1);
  assert.deepEqual(JSON.parse(output.stdout), {
    error: { code: 'invalid_response', message: 'Struct did not return a Search result.' },
  });
  assert.doesNotMatch(output.stdout + output.stderr, /unexpected-fixture-body/);
});
