/** `struct telemetry services` against a local API fixture (built CLI, no terminal). */
import assert from 'node:assert/strict';
import { on } from 'node:events';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, runCli, startCli, startStruct, tempHome } from './helpers/fixture.mjs';
import { sinceSeconds } from '../dist/commands/telemetry.js';

let struct;
let home;
let queries;

const TOKEN = 'at-agent';
const DOCUMENT = {
  kind: 'query',
  range: { last: '1h' },
  result: 'scalar',
  queries: [{ name: 'A', signal: 'traces', aggregation: 'count()' }],
};
const DOC = JSON.stringify(DOCUMENT);
const minutesAgo = (minutes) => new Date(Date.now() - minutes * 60_000).toISOString();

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

function serve(response) {
  struct.state.api = async ({ method, path, query, grant }) => {
    if (method !== 'GET' || path !== '/api/telemetry/services' || !grant) return undefined;
    queries.push(Object.fromEntries(query));
    return typeof response === 'function' ? response() : { body: response };
  };
}

const run = (args, stdin = '') =>
  runCli(args, { home, server: struct.origin(), env: { STRUCT_TOKEN: TOKEN }, stdin });

test('services prints when each signal last arrived, and the response as JSON', async () => {
  const body = {
    since: minutesAgo(24 * 60),
    truncated: false,
    services: [
      {
        serviceName: 'checkout-api',
        traces: { lastSeenAt: minutesAgo(2), count: 300 },
        logs: { lastSeenAt: minutesAgo(5), count: 40 },
        metrics: { lastSeenAt: minutesAgo(0), count: 12 },
      },
      {
        serviceName: 'worker',
        traces: { lastSeenAt: minutesAgo(90), count: 3 },
        logs: null,
        metrics: null,
      },
    ],
  };
  serve(body);

  const text = await run(['telemetry', 'services']);
  assert.equal(text.code, 0);
  assert.equal(
    text.stdout,
    [
      'SERVICE       TRACES  LOGS    METRICS',
      'checkout-api  2m ago  5m ago  just now',
      'worker        1h ago  none    none',
      '',
    ].join('\n')
  );
  assert.deepEqual(queries[0], { since_seconds: '86400' });

  const json = await run(['telemetry', 'services', '--json']);
  assert.equal(json.code, 0);
  assert.equal(json.lines.length, 1);
  assert.deepEqual(JSON.parse(json.stdout), body);
});

test('--since sets the window and refuses one past 30 days', async () => {
  serve({
    since: minutesAgo(0),
    truncated: false,
    services: [
      {
        serviceName: 'api',
        traces: { lastSeenAt: minutesAgo(1), count: 1 },
        logs: null,
        metrics: null,
      },
    ],
  });

  assert.equal((await run(['telemetry', 'services', '--since', '7d'])).code, 0);
  assert.equal((await run(['telemetry', 'services', '--since', '30m'])).code, 0);
  assert.deepEqual(
    queries.map((q) => q.since_seconds),
    ['604800', '1800']
  );

  const tooFar = await run(['telemetry', 'services', '--since', '31d', '--json']);
  assert.equal(tooFar.code, 2);
  assert.equal(JSON.parse(tooFar.stdout).error.code, 'usage_error');
  assert.equal(queries.length, 2);
});

test('nothing arrived exits 1 with no_telemetry', async () => {
  serve({ since: minutesAgo(0), truncated: false, services: [] });

  const json = await run(['telemetry', 'services', '--json']);
  assert.equal(json.code, 1);
  const { error } = JSON.parse(json.stdout);
  assert.equal(error.code, 'no_telemetry');
  assert.match(error.message, /no telemetry records with timestamps in the last 24 hours/);
  assert.match(error.message, /docs\.struct\.ai\/send-your-data/);

  const text = await run(['telemetry', 'services', '--since', '7d']);
  assert.equal(text.code, 1);
  assert.equal(text.stdout, '');
  assert.match(text.stderr, /last 7 days/);
});

test('bare 404 stays not_found without probing /api/me or /api/monitors/templates', async () => {
  const paths = [];
  struct.state.api = async ({ path }) => {
    paths.push(path);
    return { status: 404, body: { detail: 'Not found' } };
  };
  const res = await run(['telemetry', 'services', '--json']);
  assert.equal(res.code, 1);
  assert.equal(JSON.parse(res.stdout).error.code, 'not_found');
  assert.deepEqual(paths, ['/api/telemetry/services']);
});

test('--since checks the exact age before rounding up', () => {
  const now = Date.parse('2026-10-26T12:00:00Z');
  assert.throws(
    () => sinceSeconds('2026-10-26T11:59:00.500Z', now),
    /between 1 minute and 30 days/
  );
  assert.equal(sinceSeconds('2026-10-26T11:58:59.500Z', now), 61);
  assert.equal(sinceSeconds(undefined, now), 86_400);
});

test('query, describe and guide use typed APIs and return structured data', async () => {
  const requests = [];
  struct.state.api = async ({ method, path, body, query: params, grant }) => {
    if (!grant || !path.startsWith('/api/telemetry/')) return undefined;
    requests.push({ method, path, body, params: Object.fromEntries(params) });
    return {
      body: path.endsWith('/query')
        ? {
            ok: true,
            errors: [],
            result: { rows: [{ group: '', values: { A: 7 } }], ordered: false },
          }
        : path.includes('/describe')
          ? { signal: 'traces', fields: [{ name: 'service.name' }] }
          : {
              version: 'struct-condition/1',
              guide: 'the guide',
              examples: { top_n: 'top routes' },
            },
    };
  };
  const query = await run(['telemetry', 'query', '--document', DOC, '--json']);
  assert.equal(query.code, 0);
  assert.deepEqual(JSON.parse(query.stdout).result.rows, [{ group: '', values: { A: 7 } }]);
  const describe = await run([
    'telemetry',
    'describe',
    'traces',
    '--search',
    'route',
    '--page-size',
    '50',
    '--json',
  ]);
  assert.equal(describe.code, 0);
  assert.deepEqual(JSON.parse(describe.stdout).fields, [{ name: 'service.name' }]);
  const guide = await run(['telemetry', 'guide']);
  assert.equal(guide.code, 0);
  assert.match(guide.stdout, /the guide/);
  assert.match(guide.stdout, /top_n: top routes/);
  assert.deepEqual(
    requests.map(({ method, path }) => [method, path]),
    [
      ['POST', '/api/telemetry/query'],
      ['GET', '/api/telemetry/describe'],
      ['GET', '/api/telemetry/guide'],
    ]
  );
  assert.deepEqual(requests[0].body, { document: DOCUMENT });
  assert.deepEqual(requests[1].params, { signal: 'traces', search: 'route', pageSize: '50' });
});

test('span and log run a raw select ["*"] query document and return the whole row', async () => {
  const requests = [];
  let rows = [{ id: 'span', fields: { SpanId: 'span', SpanAttributes: { detail: 'full' } } }];
  struct.state.api = async ({ method, path, body, grant }) => {
    if (!grant || path !== '/api/telemetry/query') return undefined;
    requests.push({ method, body });
    return { body: { ok: true, errors: [], result: { rows, ordered: true } } };
  };
  const span = await run(['telemetry', 'span', 'trace-1', 'span', '--json']);
  assert.equal(span.code, 0);
  assert.deepEqual(JSON.parse(span.stdout).result.rows, rows);
  assert.deepEqual(requests[0].body.document, {
    version: 'struct-condition/1',
    kind: 'query',
    range: { last: '86400s' },
    result: 'raw',
    queries: [
      {
        name: 'row',
        signal: 'traces',
        filter: "trace_id = 'trace-1' AND span_id = 'span'",
        select: ['*'],
        limit: 1,
      },
    ],
  });
  rows = [{ id: '9f86d081884c7d65', fields: { Body: 'boom' } }];
  const log = await run(['telemetry', 'log', '9f86d081884c7d65', '--since', '7d', '--json']);
  assert.equal(log.code, 0);
  assert.deepEqual(JSON.parse(log.stdout).result.rows, rows);
  const { range, queries } = requests[1].body.document;
  assert.deepEqual(range, { last: '604800s' });
  assert.deepEqual(queries[0], {
    name: 'row',
    signal: 'logs',
    filter: "id = '9f86d081884c7d65'",
    select: ['*'],
    limit: 1,
  });
  rows = [];
  const missing = await run(['telemetry', 'log', '9f86d081884c7d65', '--json']);
  assert.equal(missing.code, 1);
  const error = JSON.parse(missing.stdout).error;
  assert.equal(error.code, 'not_found');
  assert.match(error.message, /last 1 hour.*--at/);
  rows = [{ id: '9f86d081884c7d65', fields: { Body: 'old' } }];
  const old = await run([
    'telemetry',
    'log',
    '9f86d081884c7d65',
    '--at',
    '2026-11-01T10:00:00.123456Z',
    '--json',
  ]);
  assert.equal(old.code, 0);
  assert.deepEqual(requests.at(-1).body.document.range, {
    start: '2026-11-01T09:59:59.123Z',
    end: '2026-11-01T10:00:01.123Z',
  });
  const sent = requests.length;
  for (const args of [
    ['--at', '2026-11-01T10:00:00Z', '--since', '6h'],
    ['--at', 'yesterday'],
    ['--at', '2026-11-01T10:00:00'],
    ['--at', '2026-02-30T10:00:00Z'],
  ]) {
    const refused = await run(['telemetry', 'log', '9f86d081884c7d65', ...args, '--json']);
    assert.equal(refused.code, 2, args.join(' '));
  }
  assert.equal(requests.length, sent);
});

test('SQL flags are refused with a pointer and send nothing', async () => {
  const query = await run(['telemetry', 'query', '--sql', 'SELECT 1', '--json']);
  assert.equal(query.code, 2);
  assert.match(JSON.parse(query.stdout).error.message, /no longer runs SQL.*query-language/);
  // CLI 6: `log` takes a row id; an old timestamp_ns is refused before any request.
  const log = await run(['telemetry', 'log', '2026-10-27 00:00:00.123456789', '--json']);
  assert.equal(log.code, 2);
  assert.equal(JSON.parse(log.stdout).error.code, 'invalid_id');
  assert.match(JSON.parse(log.stdout).error.message, /`id` of a raw logs row/);
  assert.equal(struct.state.requests.length, 0);
  const help = await run(['telemetry', 'query', '--help']);
  assert.doesNotMatch(help.stdout, /--sql|SELECT/);
});

test('ids that are not plain ids are refused before any request', async () => {
  struct.state.api = async ({ path }) =>
    path === '/api/monitors/templates' ? { body: { templates: [] } } : undefined;
  for (const [traceId, spanId] of [
    ['../../monitors', 'templates'],
    ['trace', '../../monitors/templates'],
    ['%2e%2e', 'span'],
    ['trace', 'span?extra=1'],
    ['trace#fragment', 'span'],
    ['trace', '..\\templates'],
    ['.', 'span'],
    ['trace', ''],
    ["trace' OR span_id != '", 'span'],
  ]) {
    const refused = await run(['telemetry', 'span', traceId, spanId, '--json']);
    assert.equal(refused.code, 2);
    assert.equal(JSON.parse(refused.stdout).error.code, 'invalid_id');
    assert.equal(struct.state.requests.length, 0);
  }
  for (const id of ['2026-10-27 00:00:00.123456789', "row' OR id != '", 'x'.repeat(129), '']) {
    const refused = await run(['telemetry', 'log', id, '--json']);
    assert.equal(refused.code, 2, id);
    assert.equal(JSON.parse(refused.stdout).error.code, 'invalid_id');
    assert.equal(struct.state.requests.length, 0);
  }
});

test('query requires exactly one source and preserves paused refusal', async () => {
  assert.equal((await run(['telemetry', 'query', '--json'])).code, 2);
  assert.equal(
    (await run(['telemetry', 'query', '--document', DOC, '--file', 'unused', '--json'])).code,
    2
  );
  struct.state.api = async () => ({
    status: 403,
    body: { detail: { code: 'workspace_paused', message: 'Claim the workspace to resume.' } },
  });
  const response = await run(['telemetry', 'query', '--document', DOC, '--json']);
  assert.equal(response.code, 1);
  assert.equal(JSON.parse(response.stdout).error.code, 'workspace_paused');
});

test("a workspace past its query limits exits 1 with the server's code, message and when to retry", async () => {
  const message =
    'Telemetry query rate limit reached: this workspace may run 300 telemetry queries a minute. ' +
    'Try again in 2 seconds.';
  let calls = 0;
  struct.state.api = async () => {
    calls++;
    return {
      status: 429,
      headers: { 'Retry-After': '2', 'X-RateLimit-Name': 'requests', 'X-RateLimit-Remaining': '0' },
      body: {
        detail: {
          code: 'telemetry_query_rate_limited',
          message,
          limit: 'requests',
          retryAfterSeconds: 2,
        },
      },
    };
  };
  const refused = await run(['telemetry', 'query', '--document', DOC, '--json']);
  assert.equal(refused.code, 1);
  assert.deepEqual(JSON.parse(refused.stdout).error, {
    code: 'telemetry_query_rate_limited',
    message,
    retryAfterSeconds: 2,
  });
  const text = await run(['telemetry', 'describe', 'traces']);
  assert.equal(text.code, 1);
  assert.match(text.stderr, /Try again in 2 seconds\./);
  assert.equal(calls, 2); // no retry on its own
  // Too many of the workspace's MCP and CLI queries at once: the same code, the concurrency limit's words.
  const busy =
    'Telemetry query concurrency limit reached: this workspace may run 4 MCP and CLI telemetry queries at once, ' +
    'and all 4 were still running after this one waited 10 seconds. Try again in 5 seconds, or send fewer at once.';
  struct.state.api = async () => {
    calls++;
    return {
      status: 429,
      headers: {
        'Retry-After': '5',
        'X-RateLimit-Name': 'requests',
        'X-RateLimit-Remaining': '296',
      },
      body: {
        detail: {
          code: 'telemetry_query_rate_limited',
          message: busy,
          limit: 'concurrent_requests',
          retryAfterSeconds: 5,
        },
      },
    };
  };
  const atOnce = await run(['telemetry', 'query', '--document', DOC, '--json']);
  assert.equal(atOnce.code, 1);
  assert.deepEqual(JSON.parse(atOnce.stdout).error, {
    code: 'telemetry_query_rate_limited',
    message: busy,
    retryAfterSeconds: 5,
  });
  const atOnceText = await run(['telemetry', 'query', '--document', DOC]);
  assert.equal(atOnceText.code, 1);
  assert.ok(atOnceText.stderr.includes(busy));
  assert.equal(calls, 4); // no retry on its own
  struct.state.api = async () => ({ status: 429, headers: { 'Retry-After': '30' }, body: {} });
  const untyped = JSON.parse(
    (await run(['telemetry', 'query', '--document', DOC, '--json'])).stdout
  );
  assert.equal(untyped.error.code, 'rate_limited');
  assert.equal(untyped.error.retryAfterSeconds, 30);
});

test('query document limits and structured query failures are stable', async () => {
  let calls = 0;
  let response = { body: { ok: true, errors: [], error: 'Code: 159. Timeout exceeded' } };
  struct.state.api = async () => {
    calls++;
    return response;
  };
  const pad = (length) =>
    JSON.stringify({ ...DOCUMENT, note: 'x'.repeat(length - DOC.length - 10) });
  const tooLong = await run(['telemetry', 'query', '--document', pad(65537), '--json']);
  assert.equal(tooLong.code, 2);
  assert.equal(JSON.parse(tooLong.stdout).error.code, 'usage_error');
  for (const notADocument of ['SELECT 1', '[]', '7', 'null', '   ']) {
    const refused = await run(['telemetry', 'query', '--document', notADocument, '--json']);
    assert.equal(refused.code, 2, notADocument);
  }
  assert.equal(calls, 0);
  const rejected = await run(['telemetry', 'query', '--document', pad(65536), '--json']);
  assert.equal(rejected.code, 1);
  assert.equal(JSON.parse(rejected.stdout).error.code, 'telemetry_query_rejected');
  response = {
    body: { ok: false, errors: ["queries[A].filter: unknown field 'http.rout'; use http.route"] },
  };
  const invalid = await run(['telemetry', 'query', '--file', '-', '--json'], DOC);
  assert.equal(invalid.code, 1);
  const refusal = JSON.parse(invalid.stdout).error;
  assert.equal(refusal.code, 'query_invalid');
  assert.match(refusal.message, /use http\.route/);
  assert.equal(refusal.errors.length, 1);
  response = { body: { ok: true, errors: [], error: 'Code: 159. Timeout exceeded' } };
  const detail = await run(['telemetry', 'log', 'abc123', '--json']);
  assert.equal(detail.code, 1);
  assert.equal(JSON.parse(detail.stdout).error.code, 'telemetry_query_rejected');
  response = { body: { error: "no example named 'nope'", examples: { top_n: 'top routes' } } };
  const topic = await run(['telemetry', 'guide', 'nope', '--json']);
  assert.equal(topic.code, 1);
  assert.equal(JSON.parse(topic.stdout).error.code, 'unknown_topic');
  response = { body: { error: 'Code: 241. Memory limit exceeded' } };
  const catalog = await run(['telemetry', 'describe', 'logs', '--json']);
  assert.equal(catalog.code, 1);
  assert.equal(JSON.parse(catalog.stdout).error.code, 'telemetry_query_rejected');
  const before = calls;
  assert.equal((await run(['telemetry', 'describe', 'spans', '--json'])).code, 2);
  assert.equal(
    (await run(['telemetry', 'describe', 'logs', '--page-size', '1', '--json'])).code,
    2
  );
  assert.equal(calls, before);
});

test('a result with more pages says on stderr how to read the next one', async () => {
  const result = {
    rows: [{ id: 'a', fields: {} }],
    ordered: true,
    truncated: true,
    nextCursor: 'tok',
  };
  struct.state.api = async () => ({ body: { ok: true, errors: [], result } });
  const cut = await run(['telemetry', 'query', '--document', DOC, '--json']);
  assert.equal(cut.code, 0);
  assert.equal(JSON.parse(cut.stdout).result.nextCursor, 'tok');
  assert.match(cut.stderr, /"cursor" set to result\.nextCursor/);
  struct.state.api = async () => ({ body: { ok: true, errors: [], result: { rows: [] } } });
  const whole = await run(['telemetry', 'query', '--document', DOC, '--json']);
  assert.equal(whole.code, 0);
  assert.doesNotMatch(whole.stderr, /nextCursor/);
});

test('a range older than Struct holds says so on stderr per query; the result still exits 0', async () => {
  const note =
    'logs: part or all of 2026-09-20T10:00:00Z to 2026-10-26T18:04:05Z is missing (raw rows are deleted after 30 days); complete from 2026-10-26T18:04:05Z';
  const plan = {
    queries: [],
    estimatedRows: null,
    summary: 'logs: raw rows',
    historyNotes: [note],
  };
  struct.state.api = async () => ({ body: { ok: true, errors: [], result: { rows: [] }, plan } });
  const old = await run(['telemetry', 'query', '--document', DOC, '--json']);
  assert.equal(old.code, 0);
  assert.deepEqual(JSON.parse(old.stdout).plan.historyNotes, [note]);
  assert.ok(old.stderr.includes(`Query history: ${note}`), old.stderr);
  struct.state.api = async () => ({
    body: { ok: true, errors: [], result: { rows: [] }, plan: { queries: [], summary: '' } },
  });
  const recent = await run(['telemetry', 'query', '--document', DOC, '--json']);
  assert.equal(recent.code, 0);
  assert.doesNotMatch(recent.stderr, /Query history/);
});

test('names the server could not check are a warning on stderr; the result still exits 0', async () => {
  const namesUnchecked = {
    names: [{ signal: 'traces', name: 'http.route', reason: 'busy' }],
    hint: 'Confirm them with describe_telemetry before trusting an empty result.',
  };
  struct.state.api = async () => ({
    body: {
      ok: true,
      errors: [],
      result: { rows: [] },
      evalTime: '2026-11-12T00:00:00Z',
      namesUnchecked,
    },
  });
  const checked = await run(['telemetry', 'query', '--document', DOC, '--json']);
  assert.equal(checked.code, 0);
  assert.deepEqual(JSON.parse(checked.stdout).namesUnchecked, namesUnchecked);
  assert.match(
    checked.stderr,
    /couldn't check these names against your telemetry: http\.route \(traces, busy\)/
  );
  assert.match(
    checked.stderr,
    /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ telemetry describe/
  );
  struct.state.api = async () => ({ body: { ok: true, errors: [], result: { rows: [] } } });
  const clean = await run(['telemetry', 'query', '--document', DOC, '--json']);
  assert.equal(clean.code, 0);
  assert.doesNotMatch(clean.stderr, /couldn't check/);
});

// ---------------------------------------------------------------- query --all

const RAW = {
  kind: 'query',
  range: { last: '1h' },
  result: 'raw',
  queries: [
    { name: 'slow', signal: 'traces', filter: 'duration > 1000', groupBy: ['trace_id'] },
    {
      name: 'logs',
      signal: 'logs',
      filter: "trace_id IN query('slow')",
      select: ['body'],
      limit: 1000,
    },
  ],
  output: 'logs',
};
const rowsOf = (n) =>
  Array.from({ length: n }, (_, i) => ({ id: `r${i}`, fields: { body: `line ${i}` } }));

/**
 * A query route that pages `rows` like Struct: `pageSize` rows a page, `nextCursor` "c<offset>" while
 * more follow. `answer(request, n)` may answer the n-th request itself (a refusal, a hang).
 */
function pager(rows, { pageSize = 200, answer } = {}) {
  const requests = [];
  struct.state.api = async ({ path, body, grant }) => {
    if (!grant || path !== '/api/telemetry/query') return undefined;
    requests.push(body.document);
    const own = answer && (await answer(body.document, requests.length));
    if (own) return own;
    const cursors = body.document.queries.map((query) => query.cursor).filter(Boolean);
    const offset = cursors.length ? Number(cursors[0].slice(1)) : 0;
    const page = rows.slice(offset, offset + pageSize);
    const more = offset + pageSize < rows.length;
    const result = { rows: page, ordered: true };
    if (more) Object.assign(result, { truncated: true, nextCursor: `c${offset + pageSize}` });
    return { body: { ok: true, errors: [], result, evalTime: '2026-11-25T18:00:00Z', plan: {} } };
  };
  return requests;
}

test('query --all prints every row once, in order, one JSON line each, following nextCursor', async () => {
  const rows = rowsOf(450);
  const requests = pager(rows);
  const all = await run(['telemetry', 'query', '--document', JSON.stringify(RAW), '--all']);
  assert.equal(all.code, 0, all.stderr);
  assert.deepEqual(
    all.lines.map((line) => JSON.parse(line)),
    rows
  );
  assert.equal(all.stderr.trim().split('\n').at(-1), 'End of result: 450 rows in 3 pages.');
  // The first page is the document as written; then each nextCursor goes into the first query, unchanged otherwise.
  assert.deepEqual(requests[0], RAW);
  assert.deepEqual(
    requests.map((document) => document.queries.map((query) => query.cursor)),
    [
      [undefined, undefined],
      ['c200', undefined],
      ['c400', undefined],
    ]
  );
  assert.deepEqual(requests[2].queries[1], RAW.queries[1]);
  // With --json the rows are the same lines, and the last line is the end of the stream.
  const json = await run([
    'telemetry',
    'query',
    '--document',
    JSON.stringify(RAW),
    '--all',
    '--json',
  ]);
  assert.equal(json.code, 0);
  assert.equal(json.lines.length, 451);
  assert.deepEqual(
    json.lines.slice(0, 450).map((line) => JSON.parse(line)),
    rows
  );
  assert.deepEqual(JSON.parse(json.lines.at(-1)), { complete: true, rows: 450, pages: 3 });
  // A document that already carries a cursor continues from it, writing the next ones in that query.
  const resumed = { ...RAW, queries: [RAW.queries[0], { ...RAW.queries[1], cursor: 'c400' }] };
  const resume = pager(rows);
  const rest = await run(['telemetry', 'query', '--document', JSON.stringify(resumed), '--all']);
  assert.equal(rest.code, 0);
  assert.deepEqual(
    rest.lines.map((line) => JSON.parse(line)),
    rows.slice(400)
  );
  assert.deepEqual(
    resume[0].queries.map((query) => query.cursor),
    [undefined, 'c400']
  );
});

test('query --all stops at the row cap, at a page end, with the cursor to continue from', async () => {
  pager(rowsOf(1000));
  const capped = await run([
    'telemetry',
    'query',
    '--document',
    JSON.stringify(RAW),
    '--all',
    '--max-rows',
    '300',
  ]);
  assert.equal(capped.code, 1);
  assert.equal(capped.lines.length, 400); // pages are never cut: the cap stops after the page that reaches it
  const last = capped.stderr.trim().split('\n').at(-1);
  assert.equal(
    last,
    'Error: Stopped at the row cap (--max-rows 300) with more rows to read after 400 rows in 2 pages. ' +
      'To continue, run the same document with --all and "cursor": "c400" in query "slow".'
  );
  const json = await run([
    'telemetry',
    'query',
    '--document',
    JSON.stringify(RAW),
    '--all',
    '--max-rows',
    '300',
    '--json',
  ]);
  assert.equal(json.code, 1);
  const { error } = JSON.parse(json.lines.at(-1));
  assert.deepEqual(
    {
      code: error.code,
      rows: error.rows,
      pages: error.pages,
      cursor: error.cursor,
      cursorQuery: error.cursorQuery,
    },
    { code: 'row_cap_reached', rows: 400, pages: 2, cursor: 'c400', cursorQuery: 'slow' }
  );
  assert.match(
    json.stderr.trim().split('\n').at(-1),
    /^Stopped at the row cap .* "cursor": "c400" in query "slow"\.$/
  );
  // The default cap is 10,000 rows; the flag needs --all and a whole number from 1.
  pager(rowsOf(10_500), { pageSize: 1000 });
  const byDefault = await run(['telemetry', 'query', '--document', JSON.stringify(RAW), '--all']);
  assert.equal(byDefault.code, 1);
  assert.equal(byDefault.lines.length, 10_000);
  for (const args of [
    ['--max-rows', '5'],
    ['--all', '--max-rows', '0'],
    ['--all', '--max-rows', 'many'],
  ]) {
    const refused = await run(['telemetry', 'query', '--document', DOC, ...args]);
    assert.equal(refused.code, 2, args.join(' '));
  }
});

test('query --all waits out a 429 or 503 for its Retry-After, a bounded number of times', async () => {
  const rows = rowsOf(450);
  const busy = (status, code) => ({
    status,
    headers: { 'Retry-After': '0' },
    body: { detail: { code, message: `${code} for now.` } },
  });
  pager(rows, {
    answer: (_, n) =>
      n === 2
        ? busy(429, 'telemetry_query_rate_limited')
        : n === 3
          ? busy(503, 'telemetry_query_busy')
          : undefined,
  });
  const waited = await run(['telemetry', 'query', '--document', JSON.stringify(RAW), '--all']);
  assert.equal(waited.code, 0, waited.stderr);
  assert.deepEqual(
    waited.lines.map((line) => JSON.parse(line)),
    rows
  ); // each row once
  assert.match(
    waited.stderr,
    /HTTP 429 \(telemetry_query_rate_limited\) for page 2; waiting 0 s, then trying again \(1 of 5\)/
  );
  assert.match(
    waited.stderr,
    /HTTP 503 \(telemetry_query_busy\) for page 2; waiting 0 s, then trying again \(2 of 5\)/
  );
  // Busy on every try: five waits, then it stops where it was, with the cursor of the page it couldn't read.
  const requests = pager(rows, {
    answer: (_, n) => (n > 1 ? busy(503, 'telemetry_query_busy') : undefined),
  });
  const gaveUp = await run([
    'telemetry',
    'query',
    '--document',
    JSON.stringify(RAW),
    '--all',
    '--json',
  ]);
  assert.equal(gaveUp.code, 1);
  assert.equal(requests.length, 7); // the first page, then page 2 once and five times again
  const { error } = JSON.parse(gaveUp.lines.at(-1));
  assert.equal(error.code, 'telemetry_query_busy');
  assert.equal(error.cursor, 'c200');
  assert.equal(gaveUp.lines.length, 201);
  // A wait longer than a minute isn't waited: it stops at once.
  const long = pager(rows, {
    answer: (_, n) =>
      n === 2
        ? {
            status: 429,
            headers: { 'Retry-After': '3600' },
            body: {
              detail: { code: 'telemetry_query_rate_limited', message: 'Try again in 1 hour.' },
            },
          }
        : undefined,
  });
  const stopped = await run(['telemetry', 'query', '--document', JSON.stringify(RAW), '--all']);
  assert.equal(stopped.code, 1);
  assert.equal(long.length, 2);
  assert.match(
    stopped.stderr,
    /Try again in 1 hour\. Stopped after 200 rows in 1 page\. To continue, .*"cursor": "c200"/
  );
});

test('query --all refuses results that come back whole, and stops on one it cannot continue', async () => {
  const requests = pager(rowsOf(10));
  const scalar = await run(['telemetry', 'query', '--document', DOC, '--all']);
  assert.equal(scalar.code, 2);
  assert.match(
    scalar.stderr,
    /--all reads raw, table and trace_summary results page by page; a scalar result comes back whole/
  );
  assert.equal(requests.length, 0);
  struct.state.api = async () => ({
    body: {
      ok: true,
      errors: [],
      result: { rows: [{ group: 'a', values: { n: 1 } }], ordered: true, truncated: true },
    },
  });
  const table = { ...DOCUMENT, result: 'table' };
  const stuck = await run([
    'telemetry',
    'query',
    '--document',
    JSON.stringify(table),
    '--all',
    '--json',
  ]);
  assert.equal(stuck.code, 1);
  assert.equal(JSON.parse(stuck.lines.at(-1)).error.code, 'telemetry_query_incomplete');
  assert.doesNotMatch(stuck.stderr, /To continue/);
  struct.state.api = async () => ({
    body: { ok: false, errors: ['queries[A].filter: bad; fix it'] },
  });
  const invalid = await run([
    'telemetry',
    'query',
    '--document',
    JSON.stringify(table),
    '--all',
    '--json',
  ]);
  assert.equal(invalid.code, 1);
  assert.deepEqual(JSON.parse(invalid.stdout).error.code, 'query_invalid'); // as without --all
});

test('interrupting query --all leaves whole JSON lines and says where to continue', async () => {
  const rows = rowsOf(450);
  pager(rows, {
    answer: (_, n) =>
      n === 2 ? new Promise((done) => setTimeout(() => done({ drop: true }), 3000)) : undefined,
  });
  let signalled = false;
  const { done } = startCli(['telemetry', 'query', '--document', JSON.stringify(RAW), '--all'], {
    home,
    server: struct.origin(),
    env: { STRUCT_TOKEN: TOKEN },
    onLine: (line, child) => {
      if (!signalled) {
        signalled = true;
        setTimeout(() => child.kill('SIGINT'), 200); // while page 2 is in flight
      }
    },
  });
  const interrupted = await done;
  assert.equal(interrupted.code, 1);
  assert.deepEqual(
    interrupted.lines.map((line) => JSON.parse(line)),
    rows.slice(0, 200)
  );
  assert.match(
    interrupted.stderr.trim().split('\n').at(-1),
    /Stopped by a signal after 200 rows in 1 page\. To continue, run the same document with --all and "cursor": "c200" in query "slow"\.$/
  );
});

test('query --all writes the next cursor into the query that carries one, even beside a null cursor', async () => {
  const rows = rowsOf(700);
  const requests = pager(rows);
  // The server reads `cursor: null` as no cursor, so query 1's token is the one that continues.
  const resumed = {
    ...RAW,
    queries: [
      { ...RAW.queries[0], cursor: null },
      { ...RAW.queries[1], cursor: 'c200' },
    ],
  };
  const rest = await run(['telemetry', 'query', '--document', JSON.stringify(resumed), '--all']);
  assert.equal(rest.code, 0, rest.stderr);
  assert.deepEqual(
    rest.lines.map((line) => JSON.parse(line)),
    rows.slice(200)
  );
  assert.deepEqual(
    requests.map((document) => document.queries.map((query) => query.cursor)),
    [
      [null, 'c200'],
      [null, 'c400'],
      [null, 'c600'],
    ]
  );
});

test('a failure after the first page keeps its rows, is not retried, and says where to continue', async () => {
  const rows = rowsOf(450);
  const failures = {
    auth_required: [4, { status: 401, body: { detail: 'Unauthorized' } }],
    server_error: [1, { status: 500, body: { detail: 'Internal server error' } }],
    network_error: [1, { drop: true }],
    query_invalid: [1, { body: { ok: false, errors: ['queries[logs]: refused; fix it'] } }],
    telemetry_query_rejected: [
      1,
      { body: { ok: true, errors: [], error: 'Code: 241. Memory limit exceeded' } },
    ],
  };
  for (const [code, [exit, answer]] of Object.entries(failures)) {
    const requests = pager(rows, { answer: (_, n) => (n === 2 ? answer : undefined) });
    const failed = await run([
      'telemetry',
      'query',
      '--document',
      JSON.stringify(RAW),
      '--all',
      '--json',
    ]);
    assert.equal(failed.code, exit, code);
    assert.equal(requests.length, 2, code); // never retried
    assert.deepEqual(
      failed.lines.slice(0, -1).map((line) => JSON.parse(line)),
      rows.slice(0, 200),
      code
    );
    const { error } = JSON.parse(failed.lines.at(-1));
    assert.deepEqual(
      [error.code, error.rows, error.pages, error.cursor, error.cursorQuery],
      [code, 200, 1, 'c200', 'slow'],
      code
    );
    assert.match(
      failed.stderr,
      /Stopped after 200 rows in 1 page\. To continue, .*"cursor": "c200" in query "slow"\./,
      code
    );
  }
  // With the failure gone, the printed cursor reads the rest: together, every row once.
  pager(rows);
  const resumed = { ...RAW, queries: [{ ...RAW.queries[0], cursor: 'c200' }, RAW.queries[1]] };
  const rest = await run(['telemetry', 'query', '--document', JSON.stringify(resumed), '--all']);
  assert.equal(rest.code, 0);
  assert.deepEqual(
    rest.lines.map((line) => JSON.parse(line)),
    rows.slice(200)
  );
  // A later page that is cut without a cursor names none to continue from.
  pager(rows, {
    answer: (_, n) =>
      n === 2
        ? {
            body: {
              ok: true,
              errors: [],
              result: { rows: rows.slice(200, 400), ordered: true, truncated: true },
            },
          }
        : undefined,
  });
  const stuck = await run([
    'telemetry',
    'query',
    '--document',
    JSON.stringify(RAW),
    '--all',
    '--json',
  ]);
  assert.equal(stuck.code, 1);
  const { error } = JSON.parse(stuck.lines.at(-1));
  assert.deepEqual([error.code, error.rows, error.pages], ['telemetry_query_incomplete', 400, 2]);
  assert.equal('cursor' in error || 'cursorQuery' in error, false);
});

test('a 429 without Retry-After is waited out for 5 seconds', async () => {
  const rows = rowsOf(250);
  pager(rows, {
    answer: (_, n) =>
      n === 2
        ? {
            status: 429,
            body: { detail: { code: 'telemetry_query_rate_limited', message: 'Slow down.' } },
          }
        : undefined,
  });
  const started = Date.now();
  const waited = await run(['telemetry', 'query', '--document', JSON.stringify(RAW), '--all']);
  assert.equal(waited.code, 0, waited.stderr);
  assert.ok(Date.now() - started >= 5000);
  assert.match(
    waited.stderr,
    /HTTP 429 \(telemetry_query_rate_limited\) for page 2; waiting 5 s, then trying again \(1 of 5\)/
  );
  assert.deepEqual(
    waited.lines.map((line) => JSON.parse(line)),
    rows
  );
});

test('a signal while a slow reader holds a page continues from that page’s cursor, or from nothing after the last', async () => {
  const stdoutObserver = new URL('./helpers/observe-stdout.mjs', import.meta.url);
  const big = Array.from({ length: 450 }, (_, i) => ({
    id: `r${i}`,
    fields: { body: `${i} `.padEnd(8 * 1024, 'x') },
  }));
  const interruptDuringDrain = async (rows, pageSize) => {
    const requests = pager(rows, { pageSize });
    const pageBytes = rows
      .slice(0, pageSize)
      .reduce((bytes, row) => bytes + Buffer.byteLength(JSON.stringify(row)) + 1, 0);
    const run = startCli(
      ['telemetry', 'query', '--document', JSON.stringify(RAW), '--all', '--json'],
      {
        home,
        server: struct.origin(),
        env: { STRUCT_TOKEN: TOKEN, NODE_OPTIONS: `--import=${stdoutObserver.href}` },
        holdStdout: true,
        ipc: true,
      }
    );
    const writes = on(run.child, 'message', { signal: AbortSignal.timeout(15_000) });
    const exited = run.done.then(({ stderr }) =>
      assert.fail(`CLI exited before acknowledging SIGINT with stdout held: ${stderr}`)
    );
    const nextWrite = async () => (await Promise.race([writes.next(), exited])).value[0];
    try {
      const page = await nextWrite();
      assert.equal(page.bytes, pageBytes, 'the first stdout write must be the first page');
      assert.ok(
        !page.accepted && page.queuedBytes > 0,
        `the first page must block on stdout: ${JSON.stringify(page)}`
      );
      assert.equal(requests.length, 1);
      assert.ok(run.child.kill('SIGINT'));
      const cancelled = await nextWrite();
      assert.equal(cancelled.errorCode, 'cancelled');
      assert.ok(cancelled.queuedBytes > cancelled.bytes, 'the page must still be queued at SIGINT');
    } finally {
      run.release();
      await writes.return();
      await run.done;
    }
    const done = await run.done;
    return { ...done, requests };
  };
  // A page with a next cursor: the held rows arrive, and its nextCursor continues exactly after them.
  const middle = await interruptDuringDrain(big, 200);
  assert.equal(middle.code, 1);
  assert.equal(middle.requests.length, 1);
  const { error } = JSON.parse(middle.lines.at(-1));
  assert.deepEqual(
    [error.code, error.rows, error.pages, error.cursor],
    ['cancelled', 200, 1, 'c200']
  );
  assert.deepEqual(
    middle.lines.slice(0, -1).map((line) => JSON.parse(line)),
    big.slice(0, 200)
  );
  // The last page (no next cursor): its rows arrive, and nothing is offered to continue from.
  const last = await interruptDuringDrain(big.slice(0, 200), 200);
  assert.equal(last.code, 1);
  assert.equal(last.requests.length, 1);
  const end = JSON.parse(last.lines.at(-1)).error;
  assert.deepEqual([end.code, end.rows, end.pages, 'cursor' in end], ['cancelled', 200, 1, false]);
  assert.doesNotMatch(last.stderr, /To continue/);
  assert.equal(last.lines.length, 201);
  assert.deepEqual(
    last.lines.slice(0, -1).map((line) => JSON.parse(line)),
    big.slice(0, 200)
  );
});

test('query --all pages a trace_summary result, whose rows are its traces', async () => {
  const traces = Array.from({ length: 250 }, (_, i) => ({ traceId: `t${i}`, spans: 1 }));
  const requests = [];
  struct.state.api = async ({ path, body, grant }) => {
    if (!grant || path !== '/api/telemetry/query') return undefined;
    requests.push(body.document);
    const cursor = body.document.queries[0].cursor;
    const offset = cursor ? Number(cursor.slice(1)) : 0;
    const result = { traces: traces.slice(offset, offset + 100) };
    if (offset + 100 < traces.length)
      Object.assign(result, { truncated: true, nextCursor: `c${offset + 100}` });
    return { body: { ok: true, errors: [], result } };
  };
  const summary = {
    kind: 'query',
    range: { last: '1h' },
    result: 'trace_summary',
    queries: [{ name: 'slow', signal: 'traces', filter: 'duration > 1000' }],
  };
  const all = await run(['telemetry', 'query', '--document', JSON.stringify(summary), '--all']);
  assert.equal(all.code, 0, all.stderr);
  assert.deepEqual(
    all.lines.map((line) => JSON.parse(line)),
    traces
  );
  assert.equal(requests.length, 3);
  assert.equal(all.stderr.trim().split('\n').at(-1), 'End of result: 250 rows in 3 pages.');
});

test('query --all says a range older than Struct holds once, from the first page', async () => {
  const note =
    'logs: part or all of 2026-10-20T10:00:00Z to 2026-10-31T18:04:05Z is missing (raw rows are deleted after 30 days); complete from 2026-10-31T18:04:05Z';
  const rows = rowsOf(450);
  const requests = pager(rows);
  const plain = struct.state.api;
  struct.state.api = async (request) => {
    const answer = await plain(request);
    if (answer?.body) answer.body.plan = { queries: [], historyNotes: [note] };
    return answer;
  };
  const all = await run(['telemetry', 'query', '--document', JSON.stringify(RAW), '--all']);
  assert.equal(all.code, 0, all.stderr);
  assert.equal(requests.length, 3);
  assert.deepEqual(
    all.lines.map((line) => JSON.parse(line)),
    rows
  );
  assert.equal(all.stderr.split(`Query history: ${note}`).length - 1, 1);
  assert.equal(all.stderr.trim().split('\n').at(-1), 'End of result: 450 rows in 3 pages.');
});
