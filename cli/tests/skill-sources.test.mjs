/** Built CLI against HTTP: external sources, partial reads and native compatibility. */
import assert from 'node:assert/strict';
import { beforeEach, afterEach, test } from 'node:test';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

const SOURCE = '11111111-1111-1111-1111-111111111111';
const ROOT = '22222222-2222-2222-2222-222222222222';
const PAGE = '33333333-3333-3333-3333-333333333333';
const REF = `notion:${SOURCE}:${PAGE}`;
const NATIVE = '44444444-4444-4444-4444-444444444444';
const ok = (body) => ({ status: 200, body });
const error = (status, code) => ({ status, body: { detail: { code, message: code } } });
let struct, home, source, calls, override;
const summary = (ref = REF) => ({ ref, provider: ref.startsWith('struct:') ? 'struct' : 'notion', sourceId: SOURCE,
  sourceName: 'Runbooks', title: 'Redis pool exhausted', url: `https://www.notion.so/${PAGE.replace(/-/g, '')}` });
const document = (extra = {}) => ({ ...summary(), markdownBody: 'First\n', revision: 'revision-1', readAt: '2026-11-01T00:00:00Z', complete: false, nextOffset: 6, notices: [], ...extra });
const run = async (args, json = true) => {
  const r = await runCli([...args, ...(json ? ['--json'] : [])], { home, server: struct.origin(), env: { STRUCT_TOKEN: 'cli-token' } });
  return { ...r, data: json ? JSON.parse(r.stdout.trim().split('\n').at(-1)) : null };
};
const success = (r) => { assert.equal(r.code, 0, r.stderr); return r.data; };
const writes = () => calls.filter((r) => r.method !== 'GET');

beforeEach(async () => {
  struct = await startStruct(); home = await tempHome(); calls = []; override = undefined;
  struct.state.envTokens = { 'cli-token': 't-acme' };
  source = { id: SOURCE, name: 'Runbooks', provider: 'notion', connectionId: 'notion-1', root: { pageId: ROOT }, generation: 3 };
  struct.state.api = (r) => {
    calls.push(r); const custom = override?.(r); if (custom) return custom;
    const { method, path, query, body } = r;
    if (path === '/api/skill-sources' && method === 'GET') return ok({ sources: [source], externalSourcesAvailable: true, nextOffset: 100 });
    if (path === '/api/skill-sources' && method === 'POST') {
      if (body.root.pageId === ROOT) return error(409, 'source_conflict');
      source = { ...source, ...body, name: 'Server-derived name', generation: 1 }; return ok(source);
    }
    if (path === `/api/skill-sources/${SOURCE}`) {
      if (method === 'GET') return ok(source);
      if (method === 'PATCH') {
        if (body.generation !== source.generation) return error(409, 'source_changed');
        source = { ...source, ...body, generation: source.generation + 1 }; return ok(source);
      }
      if (method === 'DELETE') return Number(query.get('generation')) === source.generation ? { status: 204 } : error(409, 'source_changed');
    }
    if (path === '/api/skills/search') return ok({ skills: [summary(`struct:${NATIVE}`)], sources: [{ sourceId: 'struct', state: 'available' }, { sourceId: SOURCE, state: 'unavailable', message: 'Reconnect Notion.' }], partial: true, nextSourceOffset: 4 });
    if (path === '/api/skills') return ok({ skills: [], containers: [{ pageId: PAGE, title: 'Databases', url: 'https://www.notion.so/' }], sources: [{ sourceId: SOURCE, state: 'partial', nextOffset: 20 }], partial: true });
    if (path === `/api/skills/${REF}`) return ok(query.get('offset') === '6' ? document({ markdownBody: 'Second\n', complete: true, nextOffset: null }) : document());
    if (path === `/api/skills/struct:${NATIVE}`) return ok(document({ ref: `struct:${NATIVE}`, provider: 'struct', nativeVersion: 4, complete: true, nextOffset: null }));
    if (path === `/api/skills/${NATIVE}`) return method === 'DELETE' ? { status: 204 } : ok(document({ ref: `struct:${NATIVE}`, provider: 'struct', nativeRunbookId: NATIVE, title: 'Native', nativeVersion: 4, markdownBody: 'Full native body\n', updatedAt: '2026-11-01T00:00:00Z', complete: true, nextOffset: null }));
  };
});
afterEach(async () => { await struct.close(); await removeHome(home); });

test('source CRUD derives names, preserves omitted fields and checks generations without retry', async () => {
  const list = success(await run(['agent', 'skills', 'sources', 'list', '--offset', '100']));
  assert.equal(list.nextOffset, 100); assert.equal(calls.at(-1).query.get('offset'), '100');
  assert.equal(success(await run(['agent', 'skills', 'sources', 'show', SOURCE])).name, 'Runbooks');
  const duplicate = await run(['agent', 'skills', 'sources', 'add', 'notion', '--connection', 'notion-1', '--root', ROOT]);
  assert.equal(duplicate.data.error.code, 'source_conflict');
  const created = success(await run(['agent', 'skills', 'sources', 'add', 'notion', '--connection', 'notion-1', '--root', PAGE]));
  assert.equal(created.name, 'Server-derived name');
  assert.deepEqual(writes().at(-1).body, { provider: 'notion', connectionId: 'notion-1', root: { pageId: PAGE } });
  success(await run(['agent', 'skills', 'sources', 'update', SOURCE, '--connection', 'notion-2', '--expected-generation', '1']));
  assert.deepEqual(writes().at(-1).body, { provider: 'notion', connectionId: 'notion-2', root: { pageId: PAGE }, generation: 1 });
  const count = writes().length;
  const stale = await run(['agent', 'skills', 'sources', 'update', SOURCE, '--root', ROOT, '--expected-generation', '1']);
  assert.equal(stale.code, 1);
  assert.equal(stale.data.error.code, 'source_changed');
  assert.equal((await run(['agent', 'skills', 'sources', 'remove', SOURCE])).code, 2);
  assert.equal(writes().length, count);
  override = ({ method }) => method === 'PATCH' ? error(409, 'source_changed') : undefined;
  const conflict = await run(['agent', 'skills', 'sources', 'update', SOURCE, '--root', ROOT]);
  assert.equal(conflict.code, 1);
  assert.equal(conflict.data.error.code, 'source_changed');
  assert.equal(writes().length, count + 1);
  success(await run(['agent', 'skills', 'sources', 'remove', SOURCE, '--yes', '--expected-generation', '2']));
  assert.equal(writes().at(-1).query.get('generation'), '2');
});

test('all-source search retains native matches and partial status, and serializes repeated source filters', async () => {
  const found = success(await run(['agent', 'skills', 'search', 'redis']));
  assert.equal(found.skills[0].ref, `struct:${NATIVE}`); assert.equal(found.partial, true);
  assert.equal(calls.at(-1).query.has('source_ids'), false); assert.equal(found.nextSourceOffset, 4);
  const text = await run(['agent', 'skills', 'search', 'redis', '--source', 'struct', '--source', SOURCE, '--source-offset', '4'], false);
  assert.equal(text.code, 0); assert.deepEqual(calls.at(-1).query.getAll('source_ids'), ['struct', SOURCE]);
  assert.match(text.stderr, /Reconnect Notion/); assert.match(text.stderr, /not more hits/);
  assert.match(text.stderr, /--source struct/); assert.match(text.stderr, /--source-offset 4/);
  assert.equal((await run(['agent', 'skills', 'search', 'x'.repeat(501)])).code, 2);
});

test('search continuation preserves a leading-dash query and reports result-limit partials', async () => {
  override = ({ path }) => path === '/api/skills/search' ? ok({ skills: [summary()],
    sources: [{ sourceId: SOURCE, state: 'available' }], partial: true, nextSourceOffset: 4 }) : undefined;
  const first = await run(['agent', 'skills', 'search', '--source', SOURCE, '--limit', '1', '--', '-redis'], false);
  assert.equal(first.code, 0, first.stderr);
  assert.match(first.stderr, /result limit was reached/);
  const continuation = first.stderr.match(/struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ agent skills search[^\n]+/)[0];
  assert.match(continuation, /--source-offset 4 -- -redis$/);
  // This query and fixture IDs need no shell quoting; execute the emitted argv.
  const next = await run(continuation.split(' ').slice(1), false);
  assert.equal(next.code, 0, next.stderr);
  assert.equal(calls.at(-1).query.get('q'), '-redis');
  assert.equal(calls.at(-1).query.get('source_offset'), '4');
  assert.deepEqual(calls.at(-1).query.getAll('source_ids'), [SOURCE]);
  assert.equal(calls.at(-1).query.get('limit'), '1');
});

test('browsing container-only and empty batches keeps source continuation', async () => {
  const r = await run(['agent', 'skills', 'browse', '--source', SOURCE, '--parent', ROOT, '--offset', '20'], false);
  assert.equal(r.code, 0); assert.match(r.stdout, /Container: Databases/);
  assert.match(r.stdout, new RegExp(`--parent ${PAGE}`));
  assert.match(r.stderr, new RegExp(`--parent ${ROOT} --offset 20`));
  assert.equal(calls.at(-1).query.get('parent_page_id'), ROOT);
  assert.equal((await run(['agent', 'skills', 'browse', '--parent', ROOT])).code, 2);
  override = ({ path }) => path === '/api/skills' ? ok({ skills: [], containers: [], partial: true, sources: [{ sourceId: SOURCE, state: 'partial', nextOffset: 40 }] }) : undefined;
  const empty = await run(['agent', 'skills', 'browse', '--source', SOURCE], false);
  assert.match(empty.stderr, /--offset 40/);
});

test('reference reads expose one chunk with provenance and revision; native ids keep full-body output', async () => {
  const chunk = success(await run(['agent', 'skills', 'show', REF]));
  assert.equal(chunk.complete, false); assert.equal(chunk.revision, 'revision-1'); assert.equal(chunk.nextOffset, 6);
  assert.equal(chunk.sourceName, 'Runbooks'); assert.equal(chunk.readAt, '2026-11-01T00:00:00Z');
  const next = success(await run(['agent', 'skills', 'show', REF, '--offset', '6', '--revision', 'revision-1']));
  assert.equal(next.complete, true); assert.equal(calls.at(-1).query.get('revision'), 'revision-1');
  assert.equal(success(await run(['agent', 'skills', 'show', `struct:${NATIVE}`])).nativeVersion, 4);
  assert.equal((await run(['agent', 'skills', 'show', NATIVE, '--markdown'], false)).stdout, 'Full native body\n');
  const exported = await run(['agent', 'skills', 'show', REF, '--markdown'], false);
  assert.equal(exported.code, 0); assert.equal(exported.stdout, 'First\nSecond\n');
  assert.doesNotMatch(exported.stderr, /Warning:|not confirmed/);
  assert.equal(calls.at(-1).query.get('revision'), 'revision-1');
});

test('Markdown export warns for unknown completeness after collecting all same-revision chunks', async () => {
  for (const complete of [null, undefined]) {
    for (const chunked of [false, true]) {
      const last = document({ markdownBody: 'Last\n', complete, nextOffset: null });
      override = ({ path, query }) => path === `/api/skills/${REF}` && (!chunked || query.get('offset') === '6') ? ok(last) : undefined;
      const exported = await run(['agent', 'skills', 'show', REF, '--markdown'], false);
      assert.equal(exported.code, 0, exported.stderr);
      assert.equal(exported.stdout, chunked ? 'First\nLast\n' : 'Last\n');
      assert.match(exported.stderr, /Warning:.*not confirmed.*complete/);
      if (chunked) assert.equal(calls.at(-1).query.get('revision'), 'revision-1');
    }
  }
  override = ({ path }) => path === `/api/skills/${REF}` ? ok(document({ complete: null, nextOffset: null })) : undefined;
  const json = await run(['agent', 'skills', 'show', REF, '--markdown']);
  assert.equal(success(json).complete, null);
  assert.doesNotMatch(json.stderr, /Warning:|not confirmed/);
});

test('Markdown export reads at most 128 chunks and accepts a complete 128th chunk', async () => {
  for (const finalComplete of [true, false]) {
    let reads = 0;
    override = ({ path }) => {
      if (path !== `/api/skills/${REF}`) return;
      reads += 1;
      const complete = finalComplete && reads === 128;
      return ok(document({ markdownBody: 'x', complete, nextOffset: complete ? null : reads }));
    };
    const result = await run(['agent', 'skills', 'show', REF, '--markdown'], false);
    assert.equal(result.code, finalComplete ? 0 : 1, result.stderr);
    assert.equal(result.stdout, finalComplete ? 'x'.repeat(128) : '');
    if (!finalComplete) assert.match(result.stderr, /complete skill within the export limits/);
    assert.equal(reads, 128);
  }
});

test('Markdown export never emits a partial document on changed, incomplete or looping content', async () => {
  for (const next of [
    document({ revision: 'revision-2', complete: true, nextOffset: null }),
    document({ complete: false, nextOffset: null }),
    document({ complete: false, nextOffset: 6 }),
  ]) {
    override = ({ path, query }) => path === `/api/skills/${REF}` && query.get('offset') === '6' ? ok(next) : undefined;
    const r = await run(['agent', 'skills', 'show', REF, '--markdown'], false);
    assert.equal(r.code, 1); assert.equal(r.stdout, '');
    assert.match(r.stderr, /changed|complete skill/);
  }
  override = ({ path }) => path === `/api/skills/${REF}` ? error(409, 'skill_content_changed') : undefined;
  assert.equal((await run(['agent', 'skills', 'show', REF, '--revision', 'old'])).data.error.code, 'skill_content_changed');
});

test('native aliases remain writable; external references cannot enter any native mutation', async () => {
  success(await run(['agent', 'skills', 'edit', `struct:${NATIVE}`, '--title', 'Updated', '--expected-version', '4']));
  assert.equal(writes().at(-1).path, `/api/skills/${NATIVE}`);
  success(await run(['agent', 'skills', 'delete', `struct:${NATIVE}`, '--yes']));
  calls = [];
  for (const args of [ ['edit', REF, '--file', '/does-not-exist'], ['delete', REF, '--yes'] ]) {
    const r = await run(['agent', 'skills', ...args]);
    assert.equal(r.data.error.code, 'external_skill_read_only'); assert.match(r.data.error.url, /notion.so/);
  }
  for (const ref of ['notion:secret', `struct:${NATIVE}:extra`, `notion:${SOURCE}:../../members`]) {
    const r = await run(['agent', 'skills', 'show', ref]);
    assert.equal(r.code, 2); assert.ok(!r.stdout.includes(ref));
  }
  assert.equal(calls.length, 0);
});

test('external feature and permission refusals remain errors instead of empty results', async () => {
  override = () => error(403, 'external_sources_disabled');
  assert.equal((await run(['agent', 'skills', 'browse', '--source', SOURCE])).data.error.code, 'external_sources_disabled');
  override = ({ method }) => method === 'POST' ? error(403, 'write_login_required') : undefined;
  const r = await run(['agent', 'skills', 'sources', 'add', 'notion', '--connection', 'notion-1', '--root', PAGE]);
  assert.equal(r.code, 4); assert.equal(r.data.error.code, 'write_login_required');
});
