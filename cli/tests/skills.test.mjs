/** `struct agent skills` against a local API fixture (built CLI, no terminal). */
import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import path from 'node:path';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

let struct;
let home;
let calls;
let skills;

const TOKEN = 'at-agent';
const ID = '12345678-1234-1234-1234-123456789abc';
const BODY = '## Step 1: Check the pool\n\nCompare connections in use with capacity.\n';

const CHANNEL = 'C0DEMO001';
const SCOPE = { agentType: 'slack_channel_teammate', scopeType: 'slack_channel', scopeId: CHANNEL };

function skill(overrides = {}) {
  return {
    id: ID,
    title: 'Restart the pool',
    description: '5xx with pool exhaustion',
    markdownBody: BODY,
    version: 3,
    createdBy: 'user-1',
    updatedBy: 'user-1',
    createdAt: '2026-10-01T09:00:00Z',
    updatedAt: '2026-10-02T09:00:00Z',
    scope: null,
    ...overrides,
  };
}

/** How /api/skills sends a native skill. */
function apiDocument(item) {
  const { id, version, ...rest } = item;
  return {
    ...rest,
    ref: `struct:${id}`,
    provider: 'struct',
    sourceId: 'struct',
    sourceName: 'Struct',
    url: `https://app.test/skills/${id}`,
    nativeRunbookId: id,
    nativeVersion: version,
    revision: String(version),
    readAt: '2026-10-03T09:00:00Z',
    complete: true,
    nextOffset: null,
    notices: [],
  };
}

const refused = (status, code, message) => ({ status, body: { detail: { code, message } } });
const notFound = () => refused(404, 'skill_not_found', 'Skill not found.');

/** A fake of Struct's skill routes, keeping the server's optimistic version check. */
function struct_like() {
  struct.state.api = async (request) => {
    calls.push(request);
    const { method, path: url, body, query } = request;
    if (method === 'GET' && url === '/api/skills') {
      const offset = Number(query.get('offset') ?? 0);
      const limit = Number(query.get('limit') ?? 20);
      const all = [...skills.values()];
      return {
        body: {
          skills: all.slice(offset, offset + limit).map((item) => ({
            ref: `struct:${item.id}`,
            provider: 'struct',
            sourceId: 'struct',
            sourceName: 'Struct',
            url: `https://app.test/skills/${item.id}`,
            nativeRunbookId: item.id,
            title: item.title,
            description: item.description,
            createdAt: item.createdAt,
            updatedAt: item.updatedAt,
            scope: item.scope,
          })),
          total: all.length,
          containers: [],
          partial: offset + limit < all.length,
          sources: [{ sourceId: 'struct', state: 'available' }],
        },
      };
    }
    if (method === 'GET' && url === '/api/skills/search') {
      const matches = [...skills.values()]
        .filter((item) => item.markdownBody.includes(query.get('q')))
        .map((item) => ({
          ref: `struct:${item.id}`,
          provider: 'struct',
          sourceId: 'struct',
          sourceName: 'Struct',
          url: `https://app.test/skills/${item.id}`,
          title: item.title,
          description: item.description,
          matchedSnippet: item.markdownBody,
          score: 0.9,
        }));
      return {
        body: {
          skills: matches,
          sources: [{ sourceId: 'struct', state: 'available' }],
          partial: false,
          nextSourceOffset: null,
        },
      };
    }
    if (method === 'POST' && url === '/api/skills') {
      const created = skill({
        id: 'abcdefab-1234-1234-1234-123456789abc',
        title: body.title,
        description: body.description ?? null,
        markdownBody: body.markdownBody,
        version: 1,
        scope: body.scope ?? null,
      });
      skills.set(created.id, created);
      return { status: 201, body: apiDocument(created) };
    }
    const one = /^\/api\/skills\/([^/]+)$/.exec(url);
    if (!one) return undefined;
    const current = skills.get(one[1]);
    if (!current) return notFound();
    if (method === 'GET') return { body: apiDocument(current) };
    if (method === 'PUT') {
      if (body.version !== current.version) {
        return refused(
          409,
          'skill_version_conflict',
          'This skill changed since the version you sent.'
        );
      }
      if (body.title !== undefined) current.title = body.title;
      if ('description' in body) current.description = body.description || null;
      if (body.markdownBody !== undefined) current.markdownBody = body.markdownBody;
      if ('scope' in body) current.scope = body.scope;
      current.version += 1;
      return { body: apiDocument(current) };
    }
    if (method === 'DELETE') {
      skills.delete(one[1]);
      return { status: 204 };
    }
    return undefined;
  };
}

beforeEach(async () => {
  struct = await startStruct();
  struct.state.envTokens = { [TOKEN]: 't-acme' };
  home = await tempHome();
  calls = [];
  skills = new Map([[ID, skill()]]);
  struct_like();
});

afterEach(async () => {
  await struct.close();
  await removeHome(home);
});

async function run(args, { json = true, stdin = '' } = {}) {
  const output = await runCli(json ? [...args, '--json'] : args, {
    home,
    server: struct.origin(),
    env: { STRUCT_TOKEN: TOKEN },
    stdin,
  });
  return { ...output, data: json && output.stdout ? JSON.parse(output.lines.at(-1)) : null };
}

const writes = () => calls.filter((call) => call.method !== 'GET');

test('list prints the page as JSON, and one row per skill with a next-page hint for people', async () => {
  for (let i = 0; i < 3; i += 1) {
    const id = `0000000${i}-1234-1234-1234-123456789abc`;
    skills.set(id, skill({ id, title: `Skill ${i}`, description: null }));
  }

  const { code, data, lines } = await run(['agent', 'skills', 'list', '--limit', '2']);
  assert.equal(code, 0);
  assert.equal(lines.length, 1);
  assert.equal(data.data.length, 2);
  assert.equal(data.pagination.totalItems, 4);
  assert.deepEqual(data.pagination, {
    page: 0,
    limit: 2,
    totalItems: 4,
    totalPages: 2,
    hasNext: true,
    hasPrevious: false,
  });
  assert.deepEqual(Object.keys(data.data[0]), ['id', 'title', 'description', 'createdAt', 'scope']);
  assert.equal(calls[0].path, '/api/skills');
  assert.equal(calls[0].query.get('source_id'), 'struct');
  assert.equal(calls[0].query.get('offset'), '0');
  assert.equal(calls[0].query.get('limit'), '2');

  const text = await run(['agent', 'skills', 'list', '--limit', '2', '--page', '1'], { json: false });
  assert.equal(text.code, 0);
  assert.equal(text.stdout.trim().split('\n').length, 2);
  assert.match(text.stdout, /^00000001-[^ ]+ {2}2026-10-01 09:00 {2}Skill 1$/m);
  assert.match(text.stderr, /Page 1 of pages 0 to 1 \(4 skills\)/);
  assert.doesNotMatch(text.stderr, /More:/);

  const first = await run(['agent', 'skills', 'list', '--limit', '2'], { json: false });
  assert.match(first.stdout, /Restart the pool — 5xx with pool exhaustion/);
  assert.match(first.stderr, /More: struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ agent skills list --page 1 --limit 2/);
});

test('a page past what Struct can list is refused, never answered with another page', async () => {
  const limitOnly = struct.state.api;
  struct.state.api = async (request) => {
    if (request.path === '/api/skills' && Number(request.query.get('offset')) > 100_000) {
      calls.push(request);
      return {
        status: 422,
        body: {
          detail: [
            { loc: ['query', 'offset'], msg: 'Input should be less than or equal to 100000' },
          ],
        },
      };
    }
    return limitOnly(request);
  };

  const past = await run(['agent', 'skills', 'list', '--page', '501', '--limit', '200']);
  assert.equal(past.code, 1);
  assert.equal(calls.at(-1).query.get('offset'), '100001');
  assert.equal(past.data.error.code, 'invalid_request');
  assert.match(past.data.error.message, /--page 501 with --limit 200 starts past the first 100000 skills/);
  assert.equal(past.data.data, undefined);

  const last = await run(['agent', 'skills', 'list', '--page', '500', '--limit', '200']);
  assert.equal(last.code, 0);
  assert.equal(calls.at(-1).query.get('offset'), '100000');
});

test('list says how to create the first skill, and checks --page and --limit', async () => {
  skills.clear();
  const empty = await run(['agent', 'skills', 'list'], { json: false });
  assert.equal(empty.code, 0);
  assert.equal(empty.stdout, '');
  assert.match(empty.stderr, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ agent skills create/);

  calls = [];
  const bad = await run(['agent', 'skills', 'list', '--limit', '500']);
  assert.equal(bad.code, 2);
  assert.equal(bad.data.error.code, 'usage_error');
  assert.match(bad.data.error.message, /--limit must be a whole number from 1 to 200/);
  assert.deepEqual(calls, []);
});

test('search sends the query and limit and shows a snippet', async () => {
  const { code, data } = await run(['agent', 'skills', 'search', ' capacity ', '--limit', '5']);
  assert.equal(code, 0);
  assert.equal(calls[0].query.get('q'), 'capacity');
  assert.equal(calls[0].query.get('limit'), '5');
  assert.equal(data.skills[0].ref, `struct:${ID}`);

  const text = await run(['agent', 'skills', 'search', 'capacity'], { json: false });
  assert.match(
    text.stdout,
    new RegExp(`^struct:${ID} {2}Restart the pool — 5xx with pool exhaustion\\n {4}## Step 1`)
  );

  const none = await run(['agent', 'skills', 'search', 'nothing-like-this'], { json: false });
  assert.equal(none.code, 0);
  assert.match(none.stderr, /No skills match/);

  calls = [];
  const blank = await run(['agent', 'skills', 'search', '  ']);
  assert.equal(blank.code, 2);
  assert.deepEqual(calls, []);
});

test('show prints the skill as JSON, a readable view, or only the Markdown', async () => {
  const { code, data } = await run(['agent', 'skills', 'show', ID]);
  assert.equal(code, 0);
  assert.deepEqual(data, skill());

  const text = await run(['agent', 'skills', 'show', ID], { json: false });
  assert.equal(text.code, 0);
  assert.equal(
    text.stdout,
    `Restart the pool\n5xx with pool exhaustion\nid ${ID}, version 3, updated 2026-10-02 09:00 UTC\n\n${BODY}`
  );

  const markdown = await run(['agent', 'skills', 'show', ID, '--markdown'], { json: false });
  assert.equal(markdown.stdout, BODY);
});

test('a missing skill is skill_not_found, from typed and older servers', async () => {
  const typed = await run(['agent', 'skills', 'show', '00000000-0000-0000-0000-000000000000']);
  assert.equal(typed.code, 1);
  assert.equal(typed.data.error.code, 'skill_not_found');
  assert.match(typed.data.error.message, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ agent skills list/);

  struct.state.api = async () => ({ status: 404, body: { detail: 'Runbook not found' } });
  const legacy = await run(['agent', 'skills', 'delete', ID, '--yes']);
  assert.equal(legacy.code, 1);
  assert.equal(legacy.data.error.code, 'skill_not_found');
});

test('a missing skill is reported without repeating the id, which can be a pasted secret', async () => {
  const pasted = 'sk-live-0123456789abcdefSECRET';
  for (const args of [
    ['agent', 'skills', 'show', pasted],
    ['agent', 'skills', 'delete', pasted, '--yes'],
  ]) {
    const asJson = await run(args);
    assert.equal(asJson.code, 1);
    assert.deepEqual(asJson.data.error, {
      code: 'skill_not_found',
      message:
        `That skill was not found. Run \`struct --mode cloud --server ${struct.origin()} agent skills list\` or \`struct --mode cloud --server ${struct.origin()} agent skills search\` to find one.`,
    });
    const text = await run(args, { json: false });
    assert.equal(text.code, 1);
    for (const output of [asJson.stdout, asJson.stderr, text.stdout, text.stderr]) {
      assert.doesNotMatch(output, /sk-live|SECRET/, args.join(' '));
    }
  }
});

test('an id that could change the request path is refused without repeating it', async () => {
  for (const id of ['../members', 'a/b', 'sk-secret value']) {
    calls = [];
    const { code, data } = await run(['agent', 'skills', 'show', id]);
    assert.equal(code, 2, id);
    assert.equal(data.error.code, 'usage_error');
    assert.ok(!data.error.message.includes(id), data.error.message);
    assert.deepEqual(calls, []);
  }
});

test('create sends the title, description and Markdown from a file or stdin', async () => {
  const file = path.join(home, 'skill.md');
  await writeFile(file, BODY);
  const { code, data } = await run([
    'agent',
    'skills',
    'create',
    '--title',
    ' Drain a node ',
    '--description',
    'Node stuck NotReady',
    '--file',
    file,
  ]);
  assert.equal(code, 0);
  assert.deepEqual(writes()[0].body, {
    title: 'Drain a node',
    markdownBody: BODY,
    description: 'Node stuck NotReady',
  });
  assert.equal(data.version, 1);

  const piped = await run(['agent', 'skills', 'create', '--title', 'From stdin', '--file', '-'], {
    stdin: '## Step 1: Look\n',
  });
  assert.equal(piped.code, 0);
  assert.deepEqual(writes()[1].body, { title: 'From stdin', markdownBody: '## Step 1: Look\n' });

  const text = await run(['agent', 'skills', 'create', '--title', 'Again', '--file', file], { json: false });
  assert.match(text.stdout, /^Created skill "Again" \(abcdefab-[^,]+, version 1\)\.$/m);
});

test('create checks its inputs before calling Struct', async () => {
  const empty = path.join(home, 'empty.md');
  await writeFile(empty, '  \n');
  for (const [args, code, message] of [
    [['--file', empty], 'usage_error', /--title is required/],
    [['--title', 'x'], 'usage_error', /--file is required/],
    [['--title', 'x', '--file', empty], 'file_empty', /empty/],
    [['--title', 'x', '--file', path.join(home, 'missing.md')], 'file_unreadable', /ENOENT/],
    [['--title', 'x'.repeat(501), '--file', empty], 'usage_error', /at most 500/],
  ]) {
    const { code: exit, data } = await run(['agent', 'skills', 'create', ...args]);
    assert.equal(exit, 2, args.join(' '));
    assert.equal(data.error.code, code);
    assert.match(data.error.message, message);
  }
  assert.deepEqual(calls, []);
});

test('edit reads the current version and sends only what changes', async () => {
  const file = path.join(home, 'skill.md');
  await writeFile(file, '## Step 1: New\n');
  const { code, data } = await run([
    'agent',
    'skills',
    'edit',
    ID,
    '--title',
    'Renamed',
    '--description',
    'New symptom',
    '--file',
    file,
  ]);
  assert.equal(code, 0);
  assert.deepEqual(
    calls.map((call) => `${call.method} ${call.path}`),
    [`GET /api/skills/${ID}`, `PUT /api/skills/${ID}`]
  );
  assert.deepEqual(writes()[0].body, {
    version: 3,
    title: 'Renamed',
    description: 'New symptom',
    markdownBody: '## Step 1: New\n',
  });
  assert.equal(data.version, 4);
  assert.equal(data.description, 'New symptom');
});

test('edit --clear-description sends an explicit null, which clears it', async () => {
  const { code, data } = await run(['agent', 'skills', 'edit', ID, '--clear-description']);
  assert.equal(code, 0);
  const put = writes()[0];
  assert.ok('description' in put.body);
  assert.deepEqual(put.body, { version: 3, description: null });
  assert.equal(data.description, null);
  assert.equal(skills.get(ID).description, null);
});

test('edit with --expected-version skips the read; a stale version is skill_version_conflict', async () => {
  const { code, data } = await run([
    'agent',
    'skills',
    'edit',
    ID,
    '--title',
    'x',
    '--expected-version',
    '2',
  ]);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'skill_version_conflict');
  assert.match(data.error.message, new RegExp(`struct --mode cloud --server ${struct.origin()} agent skills show ${ID}`));
  assert.deepEqual(
    calls.map((call) => call.method),
    ['PUT']
  );
  assert.equal(skills.get(ID).title, 'Restart the pool');
});

test('edit refuses nothing to change, a blank value, and both description flags', async () => {
  for (const [args, message] of [
    [[], /Nothing to change/],
    [['--description', ' '], /--clear-description/],
    [['--title', ''], /--title needs a value/],
    [
      ['--description', 'x', '--clear-description'],
      /--clear-description cannot be used with --description|--description cannot be used with --clear-description/,
    ],
    [['--title', 'x', '--expected-version', 'abc'], /--expected-version must be a whole number/],
  ]) {
    const { code, data } = await run(['agent', 'skills', 'edit', ID, ...args]);
    assert.equal(code, 2, args.join(' '));
    assert.equal(data.error.code, 'usage_error');
    assert.match(data.error.message, message);
  }
  assert.deepEqual(calls, []);
});

test('create and edit set a scope, edit --global clears it, and leaving them out keeps it', async () => {
  const file = path.join(home, 'skill.md');
  await writeFile(file, BODY);
  const created = await run(['agent', 'skills', 'create', '--title', 'Here', '--file', file, '--scope', CHANNEL]);
  assert.equal(created.code, 0);
  assert.deepEqual(writes()[0].body.scope, SCOPE);
  assert.deepEqual(created.data.scope, SCOPE);

  const shown = await run(['agent', 'skills', 'show', created.data.id], { json: false });
  assert.match(shown.stdout, new RegExp(`, scoped to channel ${CHANNEL}\n`));

  calls = [];
  const kept = await run(['agent', 'skills', 'edit', created.data.id, '--title', 'New']);
  assert.ok(!('scope' in writes()[0].body));
  assert.deepEqual(kept.data.scope, SCOPE);

  calls = [];
  const moved = await run(['agent', 'skills', 'edit', ID, '--scope', CHANNEL]);
  assert.deepEqual(writes()[0].body, { version: 3, scope: SCOPE });
  assert.deepEqual(moved.data.scope, SCOPE);

  calls = [];
  const cleared = await run(['agent', 'skills', 'edit', ID, '--global']);
  assert.ok('scope' in writes()[0].body);
  assert.deepEqual(writes()[0].body, { version: 4, scope: null });
  assert.equal(cleared.data.scope, null);
});

test('a scope that is no channel id, or both scope flags, is refused before calling Struct', async () => {
  const file = path.join(home, 'skill.md');
  await writeFile(file, BODY);
  for (const args of [
    ['create', '--title', 'x', '--file', file, '--scope', 'general'],
    ['edit', ID, '--scope', 'general'],
    ['edit', ID, '--scope', CHANNEL, '--global'],
  ]) {
    const { code, data } = await run(['agent', 'skills', ...args]);
    assert.equal(code, 2, args.join(' '));
    assert.equal(data.error.code, 'usage_error');
  }
  assert.deepEqual(calls, []);
});

test('a refusal over a scoped skill keeps the server code and message', async () => {
  struct.state.api = async () =>
    refused(403, 'configure_required', 'Configure permission is required.');
  const { code, data } = await run(['agent', 'skills', 'delete', ID, '--yes']);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'configure_required');
  assert.equal(data.error.message, 'Configure permission is required.');
});

test('a ref the server cannot read is skill_not_found, without repeating it', async () => {
  struct.state.api = async () =>
    refused(400, 'invalid_skill_ref', 'Use a skill reference returned by skill search.');
  const { code, data } = await run(['agent', 'skills', 'show', 'sk-live-0123456789abcdefSECRET']);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'skill_not_found');
  assert.doesNotMatch(data.error.message, /SECRET/);
});

test('delete needs --yes without a terminal, then deletes; a second delete is skill_not_found', async () => {
  const asked = await run(['agent', 'skills', 'delete', ID]);
  assert.equal(asked.code, 2);
  assert.equal(asked.data.error.code, 'prompt_required');
  assert.match(asked.data.error.message, /--yes/);
  assert.deepEqual(calls, []);

  const { code, data } = await run(['agent', 'skills', 'delete', ID, '--yes']);
  assert.equal(code, 0);
  assert.deepEqual(data, { deleted: true, id: ID });
  assert.equal(writes().at(-1).method, 'DELETE');
  assert.equal(skills.size, 0);

  const again = await run(['agent', 'skills', 'delete', ID, '--yes']);
  assert.equal(again.code, 1);
  assert.equal(again.data.error.code, 'skill_not_found');
});

test('a refused change keeps the server code and message', async () => {
  struct.state.api = async (request) => {
    calls.push(request);
    return {
      status: 422,
      body: {
        detail: [
          {
            loc: ['body', 'title'],
            msg: 'String should have at most 500 characters',
            input: 'secret',
          },
        ],
      },
    };
  };
  const { code, data } = await run(['agent', 'skills', 'delete', ID, '--yes']);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'invalid_request');
  assert.equal(data.error.message, 'title: String should have at most 500 characters');
});
