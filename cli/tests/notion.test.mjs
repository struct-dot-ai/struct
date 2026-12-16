/** Built CLI against HTTP: consent, hierarchical browsing and versioned policy updates. */
import assert from 'node:assert/strict';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

const ROOT = '11111111-1111-1111-1111-111111111111';
const FOLDER = '22222222-2222-2222-2222-222222222222';
let struct, home, config, calls, override;
const ok = (body) => ({ status: 200, body });
const error = (status, code) => ({ status, body: { detail: { code, message: code } } });
const tool = (id, required, selected) => ({ id, name: id, permission: 'read', available: true, required, selected, contractRevision: 'contract-1' });
const catalog = () => ({ connectionId: 'notion-1', catalogRevision: 'catalog-1', policyRevision: config.revision,
  mode: config.mode, overrides: config.overrides,
  tools: [tool('notion-fetch', true, true), tool('notion-get-self', true, true), tool('notion-search', false, config.mode === 'read')] });
const run = (...args) => runCli([...args, '--json'], { home, server: struct.origin(), env: { STRUCT_TOKEN: 'cli-token' } });
const data = (r) => { assert.equal(r.code, 0, r.stderr); return JSON.parse(r.stdout.trim().split('\n').at(-1)); };

beforeEach(async () => {
  struct = await startStruct(); home = await tempHome();
  struct.state.envTokens = { 'cli-token': 't-acme' }; calls = []; override = undefined;
  config = { type: 'notion', configured: true, roots: [{ pageId: ROOT, title: 'Runbooks' }], mode: 'read', overrides: {}, revision: 3 };
  struct.state.api = (request) => {
    calls.push(request);
    const custom = override?.(request);
    if (custom) return custom;
    const { method, path, body, query } = request;
    if (path === '/api/connect-sessions' && method === 'POST') return ok({ id: 'session-1', provider: 'notion', status: 'waiting_for_browser', url: 'https://app.test/approve', pollInterval: 0.05 });
    if (path === '/api/connect-sessions/session-1') return ok({ id: 'session-1', provider: 'notion', status: 'connected', connection: { id: 'notion-1', provider: 'notion', account: 'Acme' } });
    if (path === '/api/connections/notion-1') return ok({ id: 'notion-1', provider: 'notion', kind: 'oauth_app', name: 'Acme', config });
    if (path === '/api/connections/notion-1/tools') return ok(catalog());
    if (path === '/api/connections/notion-1/notion/pages') return ok({
      pages: query.get('parent_id') === ROOT ? [{ pageId: FOLDER, kind: 'folder', title: 'Operations', selectable: false, browseUrl: 'https://notion.so/folder?view=abc' }] : [{ pageId: ROOT, title: 'Runbooks', kind: 'page', selectable: true }],
      nextCursor: null,
    });
    if (path === '/api/oauth/connections/notion-1/configuration' && method === 'PUT') {
      if (body.revision !== config.revision) return error(409, 'notion_configuration_changed');
      config = { ...body, configured: true, revision: config.revision + 1 };
      return ok({ id: 'notion-1', customConfiguration: config });
    }
  };
});
afterEach(async () => { await struct.close(); await removeHome(home); });

test('Notion consent distinguishes authorization from page configuration and supports reauth', async () => {
  config.configured = false;
  const first = await run('connect', 'notion', '--no-browser', '--reauth');
  const lines = first.stdout.trim().split('\n').map(JSON.parse);
  assert.equal(lines[0].status, 'waiting_for_human');
  assert.equal(data(first).configurationRequired, true);
  assert.deepEqual(calls[0].body, { provider: 'notion', reauth: true });
  config.configured = true;
  override = ({ path }) => path === '/api/connect-sessions' ? ok({ status: 'already_connected', connection: { id: 'notion-1' } }) : undefined;
  assert.equal(data(await run('connect', 'notion', '--no-browser')).configurationRequired, false);
  override = ({ path }) => path === '/api/connections/notion-1' ? error(503, 'unavailable') : undefined;
  const uncertain = data(await run('connect', 'notion', '--no-browser'));
  assert.equal(uncertain.status, 'connected'); assert.equal(uncertain.configurationRequired, null);
});

test('browse defaults to configured scope and preserves page/folder metadata across expansion', async () => {
  const root = data(await run('notion', 'pages', 'notion-1'));
  assert.equal(calls.at(-1).query.get('connection_scope'), 'true');
  const at = root.pages[0].browseCommand.split('--at ')[1];
  const folder = data(await run('notion', 'pages', 'notion-1', '--at', at));
  assert.equal(folder.pages[0].selectable, false);
  const folderAt = folder.pages[0].browseCommand.split('--at ')[1];
  data(await run('notion', 'pages', 'notion-1', '--at', folderAt));
  const q = calls.at(-1).query;
  assert.equal(q.get('parent_kind'), 'folder');
  assert.equal(q.get('parent_url'), 'https://notion.so/folder?view=abc');
  assert.deepEqual(JSON.parse(q.get('scope_path')).map((p) => p.pageId), [ROOT, FOLDER]);
  const before = calls.length;
  assert.equal((await run('notion', 'pages', 'other-connection', '--at', at)).code, 2);
  assert.equal((await run('notion', 'pages', 'notion-1', '--at', at, '--scope', 'workspace')).code, 2);
  assert.equal(calls.length, before);
});

test('workspace search and empty batches keep continuation plus provider notices', async () => {
  override = ({ path }) => path.endsWith('/notion/pages') ? ok({ pages: [], nextCursor: 'cursor with spaces', notice: 'More results remain.' }) : undefined;
  const result = data(await run('notion', 'pages', 'notion-1', '--scope', 'workspace', '--section', 'shared', '--query', 'redis'));
  assert.equal(calls.at(-1).query.get('connection_scope'), 'false');
  assert.equal(calls.at(-1).query.get('query'), 'redis');
  assert.equal(result.pages.length, 0); assert.match(result.nextCommand, /--query redis/);
  assert.match(result.nextCommand, /--cursor='cursor with spaces'/); assert.equal(result.notice, 'More results remain.');
});

test('continuation cursors count Unicode code points and round-trip without truncation', async () => {
  const cursor = 'a'.repeat(3999) + '😀';
  override = ({ path }) => path.endsWith('/notion/pages') ? ok({ pages: [], nextCursor: cursor }) : undefined;
  const first = data(await run('notion', 'pages', 'notion-1'));
  const args = first.nextCommand.slice('struct '.length).split(' ');
  assert.equal(args.pop(), `--cursor='${cursor}'`);
  // The fixture cursor contains no whitespace or quotes; remove its shell quotes.
  args.push(`--cursor=${cursor}`);
  data(await run(...args));
  assert.equal(calls.at(-1).query.get('cursor'), cursor);
  const before = calls.length;
  assert.equal((await run('notion', 'pages', 'notion-1', '--cursor', cursor + 'b')).code, 2);
  assert.equal(calls.length, before);
});

test('browse commands respect decoder URL and encoded location limits without truncation', async () => {
  for (const length of [2048, 2049]) {
    const prefix = 'https://notion.so/?q=';
    const browseUrl = prefix + 'x'.repeat(length - prefix.length);
    override = ({ path }) => path.endsWith('/notion/pages') ? ok({ pages: [{ pageId: FOLDER, kind: 'folder', selectable: false, browseUrl }] }) : undefined;
    const page = data(await run('notion', 'pages', 'notion-1')).pages[0];
    assert.equal(page.browseUrl, browseUrl);
    if (length === 2049) assert.equal(page.browseCommand, null);
    else {
      data(await run('notion', 'pages', 'notion-1', '--at', page.browseCommand.split('--at ')[1]));
      assert.equal(calls.at(-1).query.get('parent_url'), browseUrl);
    }
  }
  const browseUrl = 'https://notion.so/?q=' + '\u0800'.repeat(1500);
  override = ({ path }) => path.endsWith('/notion/pages') ? ok({ pages: [{ pageId: FOLDER, kind: 'folder', selectable: false, browseUrl }] }) : undefined;
  let at;
  for (let depth = 0; depth < 6; depth++) {
    const page = data(await run('notion', 'pages', 'notion-1', ...(at ? ['--at', at] : ['--scope', 'workspace']))).pages[0];
    if (depth === 5) assert.equal(page.browseCommand, null);
    else {
      at = page.browseCommand.split('--at ')[1];
      assert.ok(at.length <= 32000);
    }
  }
});

test('Custom snapshots current selections, preserves roots, and rejects disabling required tools', async () => {
  data(await run('notion', 'configure', 'notion-1', '--deny', 'notion-search'));
  assert.equal(config.mode, 'custom');
  assert.equal(config.roots[0].pageId, ROOT);
  assert.equal(config.overrides['notion-search'].enabled, false);
  assert.equal(config.overrides['notion-fetch'], undefined);
  config.mode = 'none';
  config.overrides = {};
  data(await run('notion', 'configure', 'notion-1', '--mode', 'custom'));
  assert.deepEqual(config.overrides, { 'notion-search': { enabled: false, contractRevision: 'contract-1' } });
  assert.equal(config.roots[0].pageId, ROOT);
  data(await run('notion', 'configure', 'notion-1', '--allow', 'notion-search'));
  assert.equal(config.overrides['notion-search'].enabled, true);
  const writes = () => calls.filter((r) => r.method === 'PUT').length;
  const before = writes();
  assert.equal((await run('notion', 'configure', 'notion-1', '--deny', 'notion-fetch')).code, 2);
  assert.equal(writes(), before);
  data(await run('notion', 'configure', 'notion-1', '--mode', 'write'));
  assert.deepEqual(config.overrides, {}); assert.equal(config.mode, 'write');
});

test('entering Custom omits unavailable tools and uses the default when they recover', async () => {
  config.mode = 'none';
  let available = false;
  override = ({ path }) => {
    if (!path.endsWith('/tools')) return;
    const value = catalog();
    value.tools[2] = { ...value.tools[2], available,
      selected: available && (config.mode === 'custom' ? config.overrides['notion-search']?.enabled ?? true : config.mode === 'read') };
    return ok(value);
  };
  data(await run('notion', 'configure', 'notion-1', '--mode', 'custom'));
  assert.deepEqual(config.overrides, {});
  available = true;
  assert.equal(data(await run('connections', 'tools', 'notion-1')).tools[2].selected, true);
  data(await run('notion', 'configure', 'notion-1', '--deny', 'notion-search'));
  assert.equal(config.overrides['notion-search'].enabled, false);
});

test('root replacement preserves Custom choices; stale revisions and unavailable catalogs never save', async () => {
  config.mode = 'custom'; config.overrides = { 'notion-search': { enabled: false, contractRevision: 'contract-1' } };
  data(await run('notion', 'configure', 'notion-1', '--root', FOLDER, '--expected-revision', '3'));
  assert.deepEqual(config.roots, [{ pageId: FOLDER }]); assert.equal(config.overrides['notion-search'].enabled, false);
  let r = await run('notion', 'configure', 'notion-1', '--mode', 'read', '--expected-revision', '3');
  assert.equal(JSON.parse(r.stdout).error.code, 'configuration_changed');
  override = ({ path }) => path.endsWith('/tools') ? error(404, 'notion_catalog_unavailable') : undefined;
  r = await run('notion', 'configure', 'notion-1', '--mode', 'read');
  assert.equal(JSON.parse(r.stdout).error.code, 'notion_catalog_unavailable');
  assert.equal(calls.filter((c) => c.method === 'PUT').length, 1);
  override = ({ method }) => method === 'PUT' ? error(409, 'notion_configuration_changed') : undefined;
  r = await run('notion', 'configure', 'notion-1', '--mode', 'read');
  assert.equal(JSON.parse(r.stdout).error.code, 'notion_configuration_changed');
  assert.equal(calls.filter((c) => c.method === 'PUT').length, 2); // no automatic retry
});

test('tool selections remain distinct from readiness; permission errors retain codes', async () => {
  config.configured = false;
  assert.equal(data(await run('connections', 'tools', 'notion-1')).tools[2].selected, true);
  const show = await runCli(['connections', 'show', 'notion-1'], { home, server: struct.origin(), env: { STRUCT_TOKEN: 'cli-token' } });
  assert.match(show.stdout, /Page scope: not configured/); assert.match(show.stdout, /Runbooks/);
  override = () => error(403, 'connection_configure_forbidden');
  assert.equal(JSON.parse((await run('notion', 'pages', 'notion-1')).stdout).error.code, 'connection_configure_forbidden');
});
