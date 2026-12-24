/** `struct dashboards …` against a local fake of `/api/dashboards` (built CLI). */
import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import path from 'node:path';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, runCli, startCli, startStruct, tempHome } from './helpers/fixture.mjs';

let struct;
let home;
let store;

const ID = '4b7bccfe-0000-4000-8000-000000000001';
const SLUG = 'checkout';

/** A valid struct.dashboard/v1 document, from the server's reference panels. */
const DOCUMENT = `{
  "format": "struct.dashboard/v1",
  "id": "checkout",
  "title": "Checkout",
  "time": { "range": "3h" },
  "queries": {
    "errors": {
      "kind": "query",
      "result": "scalar",
      "queries": [
        { "name": "failed", "signal": "traces", "aggregation": "count()", "filter": "service.name = 'checkout-api' AND status = 'error'" }
      ]
    },
    "latency": {
      "kind": "query",
      "result": "time_series",
      "step": "1m",
      "queries": [
        { "name": "p95", "signal": "traces", "aggregation": "p95(duration)", "filter": "service.name = 'checkout-api'" }
      ]
    },
    "causes": {
      "kind": "query",
      "result": "raw",
      "queries": [
        { "name": "causes", "signal": "logs", "filter": "service.name = 'checkout-api' AND severity_number >= 17", "select": ["timestamp", "body"], "limit": 100 }
      ]
    },
    "slow": {
      "kind": "query",
      "result": "raw",
      "queries": [
        { "name": "slow", "signal": "traces", "filter": "service.name = 'checkout-api' AND duration > 2000", "select": ["timestamp", "span.name", "duration"], "limit": 50 }
      ]
    }
  },
  "panels": {
    "errors": { "type": "stat", "title": "Failed requests", "query": "errors" },
    "latency": { "type": "chart", "title": "p95 latency", "unit": "ms", "layers": [{ "mark": "line", "query": "latency" }] },
    "causes": { "type": "table", "title": "Error logs", "query": "causes" },
    "slow": { "type": "table", "title": "Slow requests", "query": "slow" }
  },
  "layout": [["errors", "latency"], ["causes", "slow"]]
}
`;

/** The server's `DashboardProbe` text for a panel the dashboard read budget stopped at its time. */
const TIMED_OUT =
  "The panel's read stopped at the dashboard read time limit (10 s per statement, 15 s in all), where the dashboard stops it too. Narrow its window or filter, or let a rollup serve it. A slow panel doesn't stop a save.";

/** How the save check read a query (DASH-SAVE-PLAN), as the server's `DashboardPanelRead`. */
const read = (query, source, readRows, seconds, reason = null, stopped = null) => ({
  query,
  source,
  reason,
  readRows,
  seconds,
  stopped,
});
const PERCENTILE =
  "R1 can't serve it: p95(duration) needs exact percentiles; rollups keep bucketed durations, which aren't exact";

const PANELS = [
  {
    panelId: 'errors',
    status: 'has_data',
    queries: ['errors'],
    message: null,
    reads: [read('errors', 'rollup', 120_000, 0.08)],
  },
  {
    panelId: 'latency',
    status: 'empty',
    queries: ['latency'],
    message: 'No rows in the last 1h.',
    reads: [read('latency', 'raw', 2_400_000, 3.2, PERCENTILE)],
  },
  {
    panelId: 'causes',
    status: 'error',
    queries: ['causes'],
    message: "The query failed: unknown\nfield 'x'",
    reads: [read('causes', null, null, null)],
  },
  {
    panelId: 'slow',
    status: 'timed_out',
    queries: ['slow'],
    message: TIMED_OUT,
    reads: [read('slow', 'mixed', 9_000_000, 14.5, 'trace operators read raw spans', 'time')],
  },
];

const person = { type: 'person', name: 'Priya', actor: { kind: 'person', userId: 'user_1' } };

function summary(dashboard) {
  return {
    id: dashboard.id,
    slug: dashboard.slug,
    title: dashboard.title,
    folder: dashboard.folder ?? null,
    visibility: dashboard.visibility,
    owner: person,
    latestVersion: dashboard.versions.length,
    panelCount: 4,
    createdAt: '2026-11-20T09:00:00Z',
    updatedAt: '2026-11-21T10:30:00Z',
    updatedBy: person,
    deletedAt: dashboard.deletedAt ?? null,
    link: `${struct.origin()}/dashboards/${dashboard.id}`,
  };
}

function detail(dashboard, version = dashboard.versions.length) {
  return {
    dashboard: summary(dashboard),
    version: {
      version,
      savedAt: `2026-11-2${version}T10:30:00Z`,
      author: person,
      basedOnVersion: version > 1 ? version - 1 : null,
    },
    documentText: dashboard.versions[version - 1],
  };
}

const saveResult = (extra) => ({
  panels: PANELS,
  warnings: [{ where: '/owner', problem: 'owner is set by Struct; this one is ignored.' }],
  changes: null,
  ...extra,
});

/** A fake of the dashboard routes: one store per test, the requests it saw, and switches. */
function fakeDashboards() {
  const state = { dashboards: [], seen: [], disabled: false, invalid: false, drop: false };
  const find = (idOrSlug, { slug = true } = {}) =>
    state.dashboards.find((d) => d.id === idOrSlug || (slug && d.slug === idOrSlug));
  struct.state.api = async ({ method, path: requestPath, query, body, grant }) => {
    if (!requestPath.startsWith('/api/dashboards')) return undefined;
    if (!grant) return { status: 401, body: { detail: 'Unauthorized' } };
    state.seen.push({ method, path: requestPath, query: Object.fromEntries(query), body });
    if (state.disabled) {
      return {
        status: 404,
        body: {
          detail: {
            code: 'dashboards_disabled',
            message: 'Dashboards are not enabled for this workspace.',
          },
        },
      };
    }
    if (state.drop && method !== 'GET') return { drop: true };
    const notFound = {
      status: 404,
      body: { detail: { code: 'dashboard_not_found', message: 'Dashboard not found' } },
    };
    const [, , , id, action] = requestPath.split('/');
    if (state.invalid && (method === 'POST' || method === 'PUT') && !action) {
      return {
        status: 422,
        body: {
          detail: {
            code: 'dashboard_invalid',
            message: 'The dashboard has problems; nothing was saved. Fix each one and try again.',
            errors: [
              {
                where: '/queries/errors/where',
                problem: "unknown field 'peer.service' for traces; did you mean 'service.name'?",
              },
            ],
            warnings: [{ where: '/owner', problem: 'owner is set by Struct.' }],
          },
        },
      };
    }
    if (!id && method === 'GET') {
      const deleted = query.get('deleted') === 'true';
      const listed = state.dashboards.filter((d) => Boolean(d.deletedAt) === deleted);
      const limit = Number(query.get('limit'));
      const start = Number(query.get('cursor') ?? 0);
      return {
        body: {
          dashboards: listed.slice(start, start + limit).map(summary),
          nextCursor: start + limit < listed.length ? String(start + limit) : null,
        },
      };
    }
    if (!id && method === 'POST') {
      if (body.dryRun)
        return { body: saveResult({ dryRun: true, changed: true, dashboard: null, link: null }) };
      const created = {
        id: ID,
        slug: JSON.parse(body.document).id,
        title: JSON.parse(body.document).title,
        visibility: 'private',
        versions: [body.document],
      };
      state.dashboards.push(created);
      return {
        status: 201,
        body: saveResult({
          dryRun: false,
          changed: true,
          dashboard: detail(created),
          link: summary(created).link,
        }),
      };
    }
    // Like the server: reads and saves take the id or the slug, delete and restore the id only.
    const dashboard = find(id, { slug: method === 'GET' || method === 'PUT' });
    if (!dashboard) return notFound;
    if (action === 'restore' && method === 'POST') {
      if (!dashboard.deletedAt) return notFound;
      dashboard.deletedAt = null;
      return { body: summary(dashboard) };
    }
    if (dashboard.deletedAt) return notFound;
    if (method === 'GET') {
      const version = query.get('version') ? Number(query.get('version')) : undefined;
      if (version && !dashboard.versions[version - 1]) return notFound;
      return { body: detail(dashboard, version) };
    }
    const latest = dashboard.versions.length;
    const expected =
      method === 'DELETE' ? Number(query.get('expectedVersion')) : body.expectedVersion;
    if (expected !== latest) {
      return {
        status: 409,
        body: {
          detail: {
            code: 'dashboard_conflict',
            message: `Dashboard changed since version ${expected}: it is at version ${latest}. Read it again and reapply your change.`,
          },
        },
      };
    }
    if (method === 'DELETE') {
      dashboard.deletedAt = '2026-11-25T12:00:00Z';
      return { body: summary(dashboard) };
    }
    // Like the server: an identical document changes nothing, and a committed save takes
    // the document's title; a dry run keeps the current summary.
    const unchanged = body.document === dashboard.versions.at(-1);
    const changes = {
      fromVersion: latest,
      toVersion: body.dryRun || unchanged ? null : latest + 1,
      changes: unchanged ? [] : [{ path: '/title', kind: 'changed' }],
      summary: { added: 0, removed: 0, changed: unchanged ? 0 : 1 },
    };
    if (!body.dryRun && !unchanged) {
      dashboard.versions.push(body.document);
      dashboard.title = JSON.parse(body.document).title ?? dashboard.title;
    }
    return {
      body: saveResult({
        dryRun: Boolean(body.dryRun),
        changed: !unchanged,
        dashboard: detail(dashboard),
        changes,
        link: summary(dashboard).link,
      }),
    };
  };
  return state;
}

beforeEach(async () => {
  struct = await startStruct();
  home = await tempHome();
  struct.state.envTokens = { at_acme: 't-acme' };
  store = fakeDashboards();
});

afterEach(async () => {
  await struct.close();
  await removeHome(home);
});

const opts = (extra = {}) => ({
  home,
  server: struct.origin(),
  env: { STRUCT_TOKEN: 'at_acme' },
  ...extra,
});

async function json(args, extra) {
  const output = await runCli([...args, '--json'], opts(extra));
  assert.equal(output.lines.length, output.stdout ? 1 : 0, output.stdout);
  return { ...output, data: output.stdout ? JSON.parse(output.stdout) : null };
}

async function documentFile(text = DOCUMENT, name = 'dashboard.json') {
  const file = path.join(home, name);
  await writeFile(file, text);
  return file;
}

const saves = () => store.seen.filter((r) => r.method !== 'GET');

test('a workspace without dashboards keeps the server refusal', async () => {
  store.disabled = true;
  const off = await json(['dashboards', 'list']);
  assert.equal(off.code, 1);
  assert.deepEqual(off.data.error, {
    code: 'dashboards_disabled',
    message: 'Dashboards are not enabled for this workspace.',
  });
  assert.equal(store.seen.length, 1);
});

test('dashboard help explains validation without a workspace feature gate', async () => {
  const help = await runCli(['dashboards', '--help'], opts());
  assert.equal(help.code, 0, help.stderr);
  assert.match(help.stdout, /dashboard_invalid/);
  assert.match(help.stdout, /During preview, dashboard availability depends on your workspace/);
  assert.doesNotMatch(help.stdout, /dashboards_disabled|dashboards are in preview/i);
  assert.deepEqual(store.seen, []);
});

test('create --dry-run sends the exact text, saves nothing and reports every panel and how it read', async () => {
  const file = await documentFile();
  const dry = await runCli(['dashboards', 'create', '--file', file, '--dry-run'], opts());
  assert.equal(dry.code, 0, dry.stderr);
  assert.deepEqual(saves(), [
    {
      method: 'POST',
      path: '/api/dashboards',
      query: {},
      body: { document: DOCUMENT, dryRun: true },
    },
  ]);
  assert.equal(
    dry.stdout,
    [
      'Dry run: the dashboard can be created; nothing was saved.',
      'Panels:',
      '  errors   has_data',
      '           errors: rollups, 120,000 rows read in 0.08 s',
      '  latency  empty      No rows in the last 1h.',
      `           latency: raw rows, 2,400,000 rows read in 3.2 s (${PERCENTILE})`,
      "  causes   error      The query failed: unknown field 'x'",
      '           causes: not planned',
      `  slow     timed_out  ${TIMED_OUT}`,
      '           slow: rollups and raw rows, 9,000,000 rows read in 14.5 s, stopped at the dashboard time limit (trace operators read raw spans)',
      '',
    ].join('\n')
  );
  assert.doesNotMatch(dry.stdout + dry.stderr, /\bsaved anyway\b/);
  assert.match(dry.stderr, /Warnings:\n {2}\/owner: owner is set by Struct; this one is ignored\./);
  assert.equal(store.dashboards.length, 0);

  const asJson = await json(['dashboards', 'create', '--file', file, '--dry-run']);
  assert.equal(asJson.code, 0);
  assert.equal(asJson.data.dryRun, true);
  assert.deepEqual(
    asJson.data.panels.map((panel) => panel.status),
    ['has_data', 'empty', 'error', 'timed_out']
  );
});

test('create saves version 1 and prints each panel and the link; --json is the save result', async () => {
  const saved = await json(['dashboards', 'create', '--file', '-'], { stdin: DOCUMENT });
  assert.equal(saved.code, 0, saved.stderr);
  assert.equal(saved.data.dryRun, false);
  assert.equal(saved.data.changed, true);
  assert.equal(saved.data.dashboard.dashboard.id, ID);
  assert.equal(saved.data.link, `${struct.origin()}/dashboards/${ID}`);
  assert.deepEqual(saves()[0].body, { document: DOCUMENT, dryRun: false });

  store.dashboards = [];
  const text = await runCli(['dashboards', 'create', '--file', await documentFile()], opts());
  assert.equal(text.code, 0, text.stderr);
  const lines = text.stdout.trimEnd().split('\n');
  assert.equal(lines[0], `Created "Checkout" (${ID}), version 1.`);
  assert.equal(lines[1], 'Panels:');
  assert.equal(lines.at(-1), `${struct.origin()}/dashboards/${ID}`);
});

test('get prints the document as saved, a version with --version, and the full answer with --json', async () => {
  store.dashboards = [
    { id: ID, slug: SLUG, title: 'Checkout', visibility: 'team', versions: ['{"v":1}', DOCUMENT] },
  ];
  const text = await runCli(['dashboards', 'get', SLUG], opts());
  assert.equal(text.code, 0, text.stderr);
  assert.equal(text.stdout, DOCUMENT);
  assert.match(
    text.stderr,
    /Checkout\nteam, version 2 of 2, saved 2026-11-22 10:30 UTC by Priya\n/
  );

  // A saved version is described by its own title, not the latest one's.
  store.dashboards[0].versions[0] = '{"title": "Checkout v1"}';
  const old = await runCli(['dashboards', 'get', ID, '--version', '1'], opts());
  assert.equal(old.stdout, '{"title": "Checkout v1"}');
  assert.match(old.stderr, /\nCheckout v1\nteam, version 1 of 2, /);
  store.dashboards[0].versions[0] = '{"v":1}';

  const pinned = await json(['dashboards', 'get', ID, '--version', '1']);
  assert.equal(pinned.code, 0);
  assert.equal(pinned.data.documentText, '{"v":1}');
  assert.equal(pinned.data.version.version, 1);
  assert.deepEqual(store.seen.at(-1).query, { version: '1' });
});

test('get > file saves the stored text byte for byte, so a 500,000-character document updates back unchanged', async () => {
  // Valid JSON padded with whitespace to exactly the limit, ending without a newline.
  const full = DOCUMENT.trimEnd() + ' '.repeat(500_000 - [...DOCUMENT.trimEnd()].length);
  assert.equal([...full].length, 500_000);
  store.dashboards = [
    { id: ID, slug: SLUG, title: 'Checkout', visibility: 'team', versions: [full] },
  ];
  const exported = await runCli(['dashboards', 'get', ID], opts());
  assert.equal(exported.code, 0, exported.stderr);
  assert.equal(exported.stdout, full);
  const file = await documentFile(exported.stdout);
  const back = await json(['dashboards', 'update', ID, '--file', file, '--expected-version', '1']);
  assert.equal(back.code, 0, JSON.stringify(back.data));
  assert.equal(back.data.changed, false);
  assert.equal(saves().at(-1).body.document, full);
  assert.equal(store.dashboards[0].versions.length, 1);
});

test('update saves over --expected-version, shows the changes, and a dry run saves nothing', async () => {
  store.dashboards = [
    { id: ID, slug: SLUG, title: 'Checkout', visibility: 'team', versions: [DOCUMENT] },
  ];
  const edited = DOCUMENT.replace('"Checkout"', '"Checkout API"');
  const file = await documentFile(edited);
  const dry = await runCli(
    ['dashboards', 'update', SLUG, '--file', file, '--expected-version', '1', '--dry-run'],
    opts()
  );
  assert.equal(dry.code, 0, dry.stderr);
  assert.match(dry.stdout, /^Dry run: would save version 2 of "Checkout" \(4b7bccfe-/);
  assert.match(dry.stdout, /\nChanges: 0 added, 0 removed, 1 changed\.\n/);
  assert.equal(store.dashboards[0].versions.length, 1);

  const saved = await runCli(
    ['dashboards', 'update', SLUG, '--file', file, '--expected-version', '1'],
    opts()
  );
  assert.equal(saved.code, 0, saved.stderr);
  assert.match(saved.stdout, /^Saved version 2 of "Checkout API" \(4b7bccfe-/);
  assert.deepEqual(saves().at(-1), {
    method: 'PUT',
    path: `/api/dashboards/${SLUG}`,
    query: {},
    body: { document: edited, expectedVersion: 1, dryRun: false },
  });

  const same = await runCli(
    ['dashboards', 'update', ID, '--file', file, '--expected-version', '2'],
    opts()
  );
  assert.match(
    same.stdout,
    /^No change: "Checkout API" \(4b7bccfe-[^)]+\) is already at version 2\.\n[\s\S]*Changes: 0 added, 0 removed, 0 changed\.\n/
  );

  const stale = await json(['dashboards', 'update', ID, '--file', file, '--expected-version', '1']);
  assert.equal(stale.code, 1);
  assert.equal(stale.data.error.code, 'dashboard_conflict');
  assert.match(stale.data.error.message, /it is at version 2/);
  assert.equal(store.dashboards[0].versions.length, 2);

  const sent = store.seen.length;
  const missing = await json(['dashboards', 'update', ID, '--file', file]);
  assert.equal(missing.code, 2);
  assert.equal(missing.data.error.code, 'usage_error');
  assert.match(missing.data.error.message, /^--expected-version is required/);
  assert.equal(store.seen.length, sent);
});

test('a document Struct cannot save lists each problem at its pointer, in text and JSON', async () => {
  store.invalid = true;
  const file = await documentFile();
  const asJson = await json(['dashboards', 'create', '--file', file, '--dry-run']);
  assert.equal(asJson.code, 1);
  assert.equal(asJson.data.error.code, 'dashboard_invalid');
  assert.deepEqual(asJson.data.error.errors, [
    {
      where: '/queries/errors/where',
      problem: "unknown field 'peer.service' for traces; did you mean 'service.name'?",
    },
  ]);
  assert.equal(asJson.data.error.warnings.length, 1);

  const text = await runCli(['dashboards', 'create', '--file', file], opts());
  assert.equal(text.code, 1);
  assert.match(
    text.stderr,
    /nothing was saved\. Fix each one and try again\.\n {2}\/queries\/errors\/where: unknown field 'peer\.service'.*\nWarnings:\n {2}\/owner: owner is set by Struct\./
  );
});

test('list prints one row per dashboard, the next-page hint, and deleted ones with --deleted', async () => {
  store.dashboards = [
    {
      id: ID,
      slug: SLUG,
      title: 'Checkout',
      folder: 'payments',
      visibility: 'team',
      versions: [DOCUMENT, DOCUMENT],
    },
    {
      id: 'b'.repeat(36),
      slug: 'mine',
      title: 'Mine',
      visibility: 'private',
      versions: [DOCUMENT],
    },
  ];
  const page = await runCli(['dashboards', 'list', '--limit', '1', '--search', "it's"], opts());
  assert.equal(page.code, 0, page.stderr);
  assert.equal(page.stdout, `${ID}  2026-11-21 10:30  team  v2  4 panels  payments/Checkout\n`);
  assert.match(
    page.stderr,
    /More: struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ dashboards list --search 'it'\\''s' --limit 1 --cursor 1\n/
  );
  assert.deepEqual(store.seen.at(-1).query, { search: "it's", limit: '1' });

  const all = await json(['dashboards', 'list']);
  assert.equal(all.data.dashboards.length, 2);
  assert.equal(all.data.nextCursor, null);

  store.dashboards[1].deletedAt = '2026-11-25T12:00:00Z';
  const deleted = await runCli(['dashboards', 'list', '--deleted'], opts());
  assert.equal(
    deleted.stdout,
    `${'b'.repeat(36)}  2026-11-25 12:00  private  v1  4 panels  Mine\n`
  );
  assert.equal(store.seen.at(-1).query.deleted, 'true');
});

test('delete needs --yes without a terminal, deletes the latest version reviewed, and restore undoes it', async () => {
  store.dashboards = [
    { id: ID, slug: SLUG, title: 'Checkout', visibility: 'team', versions: [DOCUMENT, DOCUMENT] },
  ];
  const asked = await json(['dashboards', 'delete', SLUG]);
  assert.equal(asked.code, 2);
  assert.equal(asked.data.error.code, 'prompt_required');
  assert.match(asked.data.error.message, /Pass --yes to delete without asking\./);
  assert.equal(store.dashboards[0].deletedAt, undefined);

  const stale = await json(['dashboards', 'delete', SLUG, '--yes', '--expected-version', '1']);
  assert.equal(stale.data.error.code, 'dashboard_conflict');
  assert.equal(store.dashboards[0].deletedAt, undefined);

  // By slug: the read turns it into the id the delete needs, at the latest version it read.
  const deleted = await runCli(['dashboards', 'delete', SLUG, '--yes'], opts());
  assert.equal(deleted.code, 0, deleted.stderr);
  assert.deepEqual(saves().at(-1), {
    method: 'DELETE',
    path: `/api/dashboards/${ID}`,
    query: { expectedVersion: '2' },
    body: undefined,
  });
  assert.equal(
    deleted.stdout,
    `Deleted "Checkout" (${ID}). Restore it within 30 days with \`struct --mode cloud --server ${struct.origin()} dashboards restore ${ID}\`.\n`
  );

  const restored = await json(['dashboards', 'restore', ID]);
  assert.equal(restored.code, 0, restored.stderr);
  assert.equal(restored.data.deletedAt, null);
  assert.equal(restored.data.latestVersion, 2);

  // Someone saves a version between the delete's read and the delete itself.
  const fake = struct.state.api;
  struct.state.api = async (request) => {
    const answer = await fake(request);
    if (request.method === 'GET') store.dashboards[0].versions.push(DOCUMENT);
    return answer;
  };
  const raced = await json(['dashboards', 'delete', SLUG, '--yes']);
  assert.equal(raced.code, 1);
  assert.equal(raced.data.error.code, 'dashboard_conflict');
  assert.match(raced.data.error.message, /changed since version 2: it is at version 3/);
  assert.equal(store.dashboards[0].deletedAt, null);
});

test('a missing dashboard, a read-only login and a lost save answer have stable codes', async () => {
  const file = await documentFile();
  const missing = await json(['dashboards', 'get', 'sk-live-0123456789SECRET']);
  assert.equal(missing.data.error.code, 'dashboard_not_found');
  assert.doesNotMatch(missing.stdout + missing.stderr, /SECRET/);

  struct.state.api = async () => ({
    status: 403,
    body: { detail: { code: 'write_login_required', message: 'This login can only read.' } },
  });
  const readOnly = await json(['dashboards', 'create', '--file', file]);
  assert.equal(readOnly.code, 4);
  assert.equal(readOnly.data.error.code, 'write_login_required');

  store = fakeDashboards();
  store.drop = true;
  const lost = await json(['dashboards', 'create', '--file', file]);
  assert.equal(lost.code, 1);
  assert.equal(lost.data.error.code, 'network_error');
  assert.match(
    lost.data.error.message,
    /Struct may still have saved the dashboard: check with `struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ dashboards list` before trying again\./
  );
  const lostDry = await json(['dashboards', 'create', '--file', file, '--dry-run']);
  assert.doesNotMatch(lostDry.data.error.message, /may still have saved/);
});

test('list sends --folder and --search exactly as given and counts characters, not UTF-16 units', async () => {
  const spaced = await runCli(['dashboards', 'list', '--folder', ' Payments '], opts());
  assert.equal(spaced.code, 0, spaced.stderr);
  assert.equal(store.seen.at(-1).query.folder, ' Payments ');

  const emoji = '😀'.repeat(61);
  const wide = await runCli(['dashboards', 'list', '--folder', emoji], opts());
  assert.equal(wide.code, 0, wide.stderr);
  assert.equal(store.seen.at(-1).query.folder, emoji);

  const long = await json(['dashboards', 'list', '--folder', '😀'.repeat(121)]);
  assert.equal(long.code, 2);
  assert.equal(long.data.error.message, '--folder must be 1 to 120 characters.');
});

test('an id that is not one is refused with fixed text that never repeats it', async () => {
  const jwt = 'eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJTRUNSRVQifQ.c2lnbmF0dXJlU0VDUkVU';
  for (const args of [
    ['dashboards', 'get', jwt],
    ['dashboards', 'delete', jwt, '--yes'],
  ]) {
    const refused = await runCli(args, opts());
    assert.equal(refused.code, 2);
    assert.equal(
      refused.stderr.trim().split('\n').at(-1),
      `Error: Not a dashboard id or slug. Run \`struct --mode cloud --server ${struct.origin()} dashboards list\` to find one.`
    );
    assert.doesNotMatch(refused.stderr, /eyJ|SECRET/);
    const asJson = await json(args);
    assert.equal(asJson.data.error.code, 'invalid_id');
    assert.doesNotMatch(asJson.stdout + asJson.stderr, /eyJ|SECRET/);
  }
  assert.equal(store.seen.length, 0);
});

test("a proxy's 502 or 504 on a save may have saved it: say how to check, never resend", async () => {
  const file = await documentFile();
  store.dashboards = [
    { id: ID, slug: SLUG, title: 'Checkout', visibility: 'team', versions: [DOCUMENT] },
  ];
  const fake = struct.state.api;
  for (const status of [502, 504]) {
    // The save goes through, then the proxy answers with its own page instead of Struct's.
    struct.state.api = async (request) => {
      const answer = await fake(request);
      return request.method === 'GET' ? answer : { status, raw: '<html>Bad gateway</html>' };
    };
    const before = saves().length;
    const created = await json(['dashboards', 'create', '--file', file]);
    assert.equal(created.code, 1);
    assert.deepEqual(created.data.error, {
      code: 'server_error',
      message: `Struct answered HTTP ${status} without saying whether it saved. Struct may still have saved the dashboard: check with \`struct --mode cloud --server ${struct.origin()} dashboards list\` before trying again.`,
    });
    assert.equal(saves().length, before + 1);

    const updated = await json([
      'dashboards',
      'update',
      ID,
      '--file',
      file,
      '--expected-version',
      String(store.dashboards.find((d) => d.id === ID).versions.length),
    ]);
    assert.match(
      updated.data.error.message,
      /may still have saved the dashboard: check with `struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ dashboards get 4b7bccfe-[^`]+ --json` before trying again\.$/
    );

    const dry = await json(['dashboards', 'create', '--file', file, '--dry-run']);
    assert.equal(dry.data.error.code, 'server_error');
    assert.doesNotMatch(dry.data.error.message, /may still have saved/);
  }
  // The one there, plus one per create: each create was sent once.
  assert.equal(store.dashboards.length, 3);

  // A JSON detail that isn't one of Struct's refusals says nothing about the save either.
  for (const [status, detail] of [
    [500, 'Internal Server Error'],
    [502, 'Bad gateway'],
  ]) {
    struct.state.api = async (request) => {
      const answer = await fake(request);
      return request.method === 'GET' ? answer : { status, body: { detail } };
    };
    const created = await json(['dashboards', 'create', '--file', file]);
    assert.equal(created.code, 1);
    assert.equal(created.data.error.code, 'server_error');
    assert.match(created.data.error.message, /may still have saved the dashboard/);
  }
  assert.equal(store.dashboards.length, 5);

  // Struct's own refusal was decided before saving: its code and text as sent.
  struct.state.api = async () => ({
    status: 503,
    body: { detail: { code: 'telemetry_unavailable', message: 'Telemetry is unavailable.' } },
  });
  const refused = await json(['dashboards', 'create', '--file', file]);
  assert.deepEqual(refused.data.error, {
    code: 'telemetry_unavailable',
    message: 'Telemetry is unavailable.',
  });
});

test("saves wait for the server's save check; reads keep the default timeout", async () => {
  const { TIMEOUTS } = await import('../dist/constants.js');
  // The 30 s panel deadline, name lookups and the write, as a monitor preview allows.
  assert.equal(TIMEOUTS.DASHBOARD_SAVE_MS, 60_000);
  assert.equal(TIMEOUTS.DEFAULT_REQUEST_MS, 30_000);
});

for (const [args, stdin] of [
  [['dashboards', 'create'], ''],
  [['dashboards', 'create', '--file', '-'], ''],
  [['dashboards', 'create', '--file', '-'], '{"title": '],
  [['dashboards', 'create', '--file', '-'], '[1, 2]'],
  [['dashboards', 'create', '--file', '/nonexistent/d.json'], ''],
  [['dashboards', 'update', ID, '--file', '-'], DOCUMENT],
  [['dashboards', 'update', ID, '--file', '-', '--expected-version', '0'], DOCUMENT],
  [['dashboards', 'update', '../oauth/revoke', '--file', '-', '--expected-version', '1'], DOCUMENT],
  [['dashboards', 'get', 'a/b'], ''],
  [['dashboards', 'get', ID, '--version', '0'], ''],
  [['dashboards', 'delete', '..', '--yes'], ''],
  [['dashboards', 'restore', 'a%2Fb'], ''],
  [['dashboards', 'list', '--limit', '101'], ''],
  [['dashboards', 'list', '--visibility', 'public'], ''],
  [['dashboards', 'list', '--search', ' '], ''],
  [['dashboards', 'list', '--cursor', ''], ''],
]) {
  test(`dashboards ${args.slice(1).join(' ').slice(0, 70)} is a usage error that sends nothing`, async () => {
    const { code, data } = await json(args, { stdin });
    assert.equal(code, 2, JSON.stringify(data));
    assert.equal(store.seen.length, 0);
  });
}

test('a document longer than Struct keeps is refused before sending', async () => {
  const big = JSON.stringify({ title: 'x'.repeat(500_000) });
  const { code, data } = await json(['dashboards', 'create', '--file', '-'], { stdin: big });
  assert.equal(code, 2);
  assert.equal(data.error.code, 'dashboard_too_large');
  assert.equal(store.seen.length, 0);
});

test('an oversized file or a pipe that never closes is refused while reading', async () => {
  // Over 2,000,000 bytes: more than 500,000 characters can take in UTF-8.
  const flood = ' '.repeat(2_100_000);
  const file = await documentFile(flood, 'huge.json');
  const fromFile = await json(['dashboards', 'create', '--file', file]);
  assert.equal(fromFile.code, 2);
  assert.equal(fromFile.data.error.code, 'dashboard_too_large');

  const open = startCli(['dashboards', 'create', '--file', '-', '--json'], {
    ...opts(),
    stdin: flood,
    keepStdinOpen: true,
  });
  const piped = await open.done;
  assert.equal(piped.code, 2, piped.stderr);
  assert.equal(JSON.parse(piped.stdout).error.code, 'dashboard_too_large');
  assert.equal(store.seen.length, 0);

  // The most a document can be: 500,000 four-byte characters (2,000,000 bytes) is accepted.
  const widest = `{"title": "${'😀'.repeat(500_000 - 13)}"}`;
  assert.equal([...widest].length, 500_000);
  const accepted = await json(['dashboards', 'create', '--file', '-', '--dry-run'], {
    stdin: widest,
  });
  assert.equal(accepted.code, 0, JSON.stringify(accepted.data));
  assert.equal(saves().at(-1).body.document, widest);
});
