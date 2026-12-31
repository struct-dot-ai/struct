/** Fix agent repository setup commands (repos, scripts, prompt) against a local API fixture. */
import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import path from 'node:path';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

let struct;
let home;
let calls;
let configs;
let scripts;
let prompts;

const TOKEN = 'at-agent';
const NOW = '2026-10-18T09:00:00Z';

function config(id, owner, name, overrides = {}) {
  return {
    id,
    tenantId: 't-acme',
    name: `${owner}/${name}`,
    githubRepositoryOwner: owner,
    githubRepositoryName: name,
    createdAt: NOW,
    updatedAt: NOW,
    runtimeConfig: null,
    ...overrides,
  };
}

/** A fixture that behaves like Struct's configuration, script and prompt routes. */
function struct_like({ role = 'admin', github = ['acme/api', 'acme/web', 'acme/docs'] } = {}) {
  const admin = role === 'admin';
  const forbidden = { status: 403, body: { detail: 'Forbidden: requires org admin' } };
  const refused = (status, code, message) => ({ status, body: { detail: { code, message } } });
  struct.state.api = async (request) => {
    calls.push(request);
    const { method, path: url, query, body } = request;
    if (method === 'GET' && url === '/api/agent-configurations/list') {
      return { body: { configurations: configs } };
    }
    if (method === 'GET' && url === '/api/settings/github/repositories') {
      return {
        body: {
          repositories: github.map((full) => {
            const [owner, name] = full.split('/');
            return { owner, name, fullName: full };
          }),
          selectedRepositoryOwner: null,
          selectedRepositoryName: null,
        },
      };
    }
    if (method === 'POST' && request.rawPath === '/api/agent-configurations/') {
      if (!admin) return forbidden;
      const full = `${body.githubRepositoryOwner}/${body.githubRepositoryName}`;
      if (!github.includes(full)) {
        return refused(
          400,
          'github_repository_not_accessible',
          'Your GitHub connection cannot reach that repository.'
        );
      }
      if (configs.some((c) => `${c.githubRepositoryOwner}/${c.githubRepositoryName}` === full)) {
        return refused(
          409,
          'repository_already_configured',
          'That repository already has a configuration.'
        );
      }
      const created = config(
        `cfg-${configs.length + 1}`,
        body.githubRepositoryOwner,
        body.githubRepositoryName,
        {
          name: body.name,
          runtimeConfig: body.runtimeConfig ?? null,
        }
      );
      configs.push(created);
      return { status: 201, body: created };
    }
    const update = /^\/api\/agent-configurations\/([^/]+)\/update$/.exec(url);
    if (method === 'PUT' && update) {
      if (!admin) return forbidden;
      const found = configs.find((c) => c.id === update[1]);
      if (body.name) found.name = body.name;
      if (body.runtimeConfig) found.runtimeConfig = body.runtimeConfig;
      return { body: found };
    }
    const remove = /^\/api\/agent-configurations\/([^/]+)\/delete$/.exec(url);
    if (method === 'DELETE' && remove) {
      if (!admin) return forbidden;
      configs = configs.filter((c) => c.id !== remove[1]);
      return { status: 204, body: null };
    }
    if (url === '/api/agents/script') {
      const configId = query.get('configId') ?? body?.configId;
      const type = query.get('scriptType') ?? body?.scriptType;
      const key = `${configId}:${type}`;
      if (method === 'GET') {
        return scripts[key]
          ? { body: scripts[key] }
          : { status: 404, body: { detail: 'Agent script not found for tenant' } };
      }
      if (!admin) return forbidden;
      if (method === 'PUT') {
        scripts[key] = {
          tenantId: 't-acme',
          scriptType: type,
          scriptContent: body.scriptContent,
          exists: true,
          createdAt: NOW,
          updatedAt: NOW,
        };
        return { body: scripts[key] };
      }
      if (!scripts[key])
        return { status: 404, body: { detail: 'Agent script not found for tenant' } };
      delete scripts[key];
      return { body: { message: 'Agent script deleted successfully' } };
    }
    if (url === '/api/agents/prompts') {
      const configId = query.get('configId') ?? body?.configId;
      if (method === 'GET') {
        return prompts[configId]
          ? { body: prompts[configId] }
          : { status: 404, body: { detail: 'Agent prompt not found for tenant' } };
      }
      if (!admin) return forbidden;
      if (method === 'PUT') {
        if (Array.from(body.promptContent).length > 1000) {
          return { status: 400, body: { detail: 'promptContent too long (max 1,000 characters)' } };
        }
        prompts[configId] = {
          tenantId: 't-acme',
          promptType: 'CUSTOM_SYSTEM_PROMPT',
          promptContent: body.promptContent,
          exists: true,
          createdAt: NOW,
          updatedAt: NOW,
        };
        return { body: prompts[configId] };
      }
      if (!prompts[configId])
        return { status: 404, body: { detail: 'Agent prompt not found for tenant' } };
      delete prompts[configId];
      return { body: { message: 'Agent prompt deleted successfully' } };
    }
    return undefined;
  };
}

beforeEach(async () => {
  struct = await startStruct();
  struct.state.envTokens = { [TOKEN]: 't-acme' };
  home = await tempHome();
  calls = [];
  configs = [config('cfg-api', 'acme', 'api', { runtimeConfig: { nodeVersion: '20' } })];
  scripts = {};
  prompts = {};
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

test('repos list shows each configuration with its repository and Node.js version', async () => {
  struct_like();
  configs.push(config('cfg-web', 'acme', 'web'));

  const { code, data, lines } = await run(['agent', 'jobs', 'build', 'repos', 'list']);
  assert.equal(code, 0);
  assert.equal(lines.length, 1);
  assert.deepEqual(
    data.configurations.map((c) => [c.id, c.repository, c.nodeVersion]),
    [
      ['cfg-api', 'acme/api', '20'],
      ['cfg-web', 'acme/web', '24'],
    ]
  );

  const text = await run(['agent', 'jobs', 'build', 'repos', 'list'], { json: false });
  assert.match(text.stdout, /acme\/web {2}name: acme\/web {2}Node\.js 24 {2}id: cfg-web/);
});

test('repos available marks configured repositories and filters with --search', async () => {
  struct_like();
  const { code, data } = await run(['agent', 'jobs', 'build', 'repos', 'available', '--search', 'A']);
  assert.equal(code, 0);
  assert.deepEqual(
    data.repositories.map((r) => [r.fullName, r.configured]),
    [
      ['acme/api', true],
      ['acme/web', false],
      ['acme/docs', false],
    ]
  );
  const filtered = await run(['agent', 'jobs', 'build', 'repos', 'available', '--search', 'DOC']);
  assert.deepEqual(
    filtered.data.repositories.map((r) => r.fullName),
    ['acme/docs']
  );
});

test('repos available without a GitHub connection says so', async () => {
  struct_like();
  const handler = struct.state.api;
  struct.state.api = async (request) =>
    request.path === '/api/settings/github/repositories'
      ? { status: 404, body: { detail: 'OAuthApp.GITHUB OAuth connection not found for tenant' } }
      : handler(request);
  const { code, data } = await run(['agent', 'jobs', 'build', 'repos', 'available']);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'github_not_connected');
  assert.match(data.error.message, /Connections/);
});

test('repos add creates a configuration and passes the Node.js version', async () => {
  struct_like();
  const { code, data } = await run([
    'agent',
    'jobs',
    'build',
    'repos',
    'add',
    '--repo',
    'acme/web',
    '--node',
    '22',
  ]);
  assert.equal(code, 0);
  assert.deepEqual(writes().at(-1).body, {
    name: 'acme/web',
    githubRepositoryOwner: 'acme',
    githubRepositoryName: 'web',
    runtimeConfig: { nodeVersion: '22' },
  });
  assert.equal(writes().at(-1).rawPath, '/api/agent-configurations/');
  assert.equal(data.repository, 'acme/web');
  assert.equal(data.nodeVersion, '22');
});

test('repos add relays refusals with their code and a CLI hint', async () => {
  struct_like();
  const unreachable = await run(['agent', 'jobs', 'build', 'repos', 'add', '--repo', 'other/repo']);
  assert.equal(unreachable.code, 1);
  assert.equal(unreachable.data.error.code, 'github_repository_not_accessible');
  assert.match(unreachable.data.error.message, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ agent jobs build repos available/);

  const duplicate = await run(['agent', 'jobs', 'build', 'repos', 'add', '--repo', 'acme/api']);
  assert.equal(duplicate.code, 1);
  assert.equal(duplicate.data.error.code, 'repository_already_configured');
});

test('repos add validates its flags without calling Struct', async () => {
  struct_like();
  for (const args of [
    ['--repo', 'not-a-repo'],
    ['--repo', 'acme/api', '--node', '16'],
    ['--repo', 'acme/a;pi'],
    ['--repo', 'acme/api', '--name', 'x'.repeat(256)],
    [],
  ]) {
    const { code, data } = await run(['agent', 'jobs', 'build', 'repos', 'add', ...args]);
    assert.equal(code, 2);
    assert.equal(data.error.code, 'usage_error');
  }
  assert.deepEqual(calls, []);
});

test('repos set finds the configuration by repository, name or id', async () => {
  struct_like();
  for (const ref of ['ACME/API', 'acme/api', 'cfg-api']) {
    const { code, data } = await run(['agent', 'jobs', 'build', 'repos', 'set', ref, '--node', '24']);
    assert.equal(code, 0);
    assert.equal(data.nodeVersion, '24');
    assert.equal(writes().at(-1).path, '/api/agent-configurations/cfg-api/update');
    assert.deepEqual(writes().at(-1).body, { runtimeConfig: { nodeVersion: '24' } });
  }

  const missing = await run(['agent', 'jobs', 'build', 'repos', 'set', 'acme/nope', '--node', '22']);
  assert.equal(missing.code, 1);
  assert.equal(missing.data.error.code, 'repo_not_configured');

  const nothing = await run(['agent', 'jobs', 'build', 'repos', 'set', 'acme/api']);
  assert.equal(nothing.code, 2);
});

test('two configurations with the same name must be named by repository or id', async () => {
  struct_like();
  configs.push(
    config('cfg-2', 'acme', 'web', { name: 'Same' }),
    config('cfg-3', 'acme', 'docs', { name: 'same' })
  );
  const { code, data } = await run(['agent', 'jobs', 'build', 'repos', 'set', 'same', '--node', '22']);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'ambiguous_repo');
  assert.deepEqual(writes(), []);
});

test('two configurations for the same repository in different case must be named by id', async () => {
  struct_like();
  configs.push(config('cfg-old', 'Acme', 'Api'));
  const { code, data } = await run(['agent', 'jobs', 'build', 'repos', 'set', 'acme/api', '--node', '22']);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'ambiguous_repo');
  assert.deepEqual(writes(), []);

  const byId = await run(['agent', 'jobs', 'build', 'repos', 'set', 'cfg-old', '--node', '22']);
  assert.equal(byId.code, 0);
  assert.equal(writes().at(-1).path, '/api/agent-configurations/cfg-old/update');
});

test('the --name limit counts characters, so 200 emoji fit', async () => {
  struct_like();
  const name = '\u{1F680}'.repeat(200);
  const { code, data } = await run(['agent', 'jobs', 'build', 'repos', 'set', 'acme/api', '--name', name]);
  assert.equal(code, 0);
  assert.deepEqual(writes().at(-1).body, { name });
  assert.equal(data.name, name);
});

test('repos set refuses a name over 255 characters without calling Struct', async () => {
  struct_like();
  const { code, data } = await run([
    'agent',
    'jobs',
    'build',
    'repos',
    'set',
    'acme/api',
    '--name',
    'x'.repeat(256),
  ]);
  assert.equal(code, 2);
  assert.equal(data.error.code, 'usage_error');
  assert.match(data.error.message, /max 255/);
  assert.deepEqual(calls, []);
});

test('repos remove needs --yes without a terminal, then deletes', async () => {
  struct_like();
  const asked = await run(['agent', 'jobs', 'build', 'repos', 'remove', 'acme/api']);
  assert.equal(asked.code, 2);
  assert.equal(asked.data.error.code, 'prompt_required');
  assert.match(asked.data.error.message, /--yes/);
  assert.deepEqual(writes(), []);

  const { code, data } = await run(['agent', 'jobs', 'build', 'repos', 'remove', 'acme/api', '--yes']);
  assert.equal(code, 0);
  assert.deepEqual(data, { deleted: true, id: 'cfg-api', repository: 'acme/api' });
  assert.equal(writes().at(-1).path, '/api/agent-configurations/cfg-api/delete');
  assert.deepEqual(configs, []);
});

test('changes as a member report the server refusal as forbidden', async () => {
  struct_like({ role: 'member' });
  for (const args of [
    ['repos', 'add', '--repo', 'acme/web'],
    ['repos', 'set', 'acme/api', '--node', '22'],
    ['repos', 'remove', 'acme/api', '--yes'],
    ['scripts', 'set', 'acme/api', '--pre', '--file', '-'],
    ['prompt', 'delete', 'acme/api', '--yes'],
  ]) {
    const { code, data } = await run(['agent', 'jobs', 'build', ...args], { stdin: 'echo hi' });
    assert.equal(code, 1, args.join(' '));
    assert.deepEqual(data.error, { code: 'forbidden', message: 'Forbidden: requires org admin' });
  }
  // Members can still read.
  const list = await run(['agent', 'jobs', 'build', 'repos', 'list']);
  assert.equal(list.code, 0);
});

test('scripts show, set and delete round-trip, and an unset script is not an error', async () => {
  struct_like();
  const unset = await run(['agent', 'jobs', 'build', 'scripts', 'show', 'acme/api', '--pre']);
  assert.equal(unset.code, 0);
  assert.deepEqual(unset.data, {
    configId: 'cfg-api',
    repository: 'acme/api',
    set: false,
    scriptType: 'PRE_EXECUTION',
  });
  const unsetText = await run(['agent', 'jobs', 'build', 'scripts', 'show', 'acme/api', '--pre'], {
    json: false,
  });
  assert.equal(unsetText.stdout, '');
  assert.match(unsetText.stderr, /No pre-execution script is set for acme\/api/);

  const file = path.join(home, 'setup.sh');
  await writeFile(file, 'pnpm install\n');
  const saved = await run(['agent', 'jobs', 'build', 'scripts', 'set', 'acme/api', '--pre', '--file', file]);
  assert.equal(saved.code, 0);
  assert.deepEqual(writes().at(-1).body, {
    scriptType: 'PRE_EXECUTION',
    scriptContent: 'pnpm install\n',
    configId: 'cfg-api',
  });

  const fromStdin = await run(
    ['agent', 'jobs', 'build', 'scripts', 'set', 'cfg-api', '--post', '--file', '-'],
    {
      stdin: 'pnpm test\n',
    }
  );
  assert.equal(fromStdin.code, 0);
  assert.equal(writes().at(-1).body.scriptType, 'POST_EXECUTION');

  const shown = await run(['agent', 'jobs', 'build', 'scripts', 'show', 'acme/api', '--pre'], { json: false });
  assert.equal(shown.stdout, 'pnpm install\n');

  const deleted = await run(['agent', 'jobs', 'build', 'scripts', 'delete', 'acme/api', '--post', '--yes']);
  assert.equal(deleted.code, 0);
  assert.deepEqual(deleted.data, {
    deleted: true,
    configId: 'cfg-api',
    scriptType: 'POST_EXECUTION',
  });

  const again = await run(['agent', 'jobs', 'build', 'scripts', 'delete', 'acme/api', '--post', '--yes']);
  assert.equal(again.code, 1);
  assert.equal(again.data.error.code, 'script_not_set');
});

test('scripts need exactly one of --pre and --post, and a readable file', async () => {
  struct_like();
  const neither = await run(['agent', 'jobs', 'build', 'scripts', 'show', 'acme/api']);
  assert.equal(neither.code, 2);
  const both = await run(['agent', 'jobs', 'build', 'scripts', 'show', 'acme/api', '--pre', '--post']);
  assert.equal(both.code, 2);
  const unreadable = await run([
    'agent',
    'jobs',
    'build',
    'scripts',
    'set',
    'acme/api',
    '--pre',
    '--file',
    path.join(home, 'missing.sh'),
  ]);
  assert.equal(unreadable.code, 2);
  assert.equal(unreadable.data.error.code, 'file_unreadable');
  assert.deepEqual(calls, []);
});

test('prompt show, set and delete; the server limits its length', async () => {
  struct_like();
  const unset = await run(['agent', 'jobs', 'build', 'prompt', 'show', 'acme/api']);
  assert.equal(unset.code, 0);
  assert.equal(unset.data.set, false);

  const saved = await run(['agent', 'jobs', 'build', 'prompt', 'set', 'acme/api', '--file', '-'], {
    stdin: 'Prefer small diffs.',
  });
  assert.equal(saved.code, 0);
  assert.deepEqual(writes().at(-1).body, {
    promptType: 'CUSTOM_SYSTEM_PROMPT',
    promptContent: 'Prefer small diffs.',
    configId: 'cfg-api',
  });

  const shown = await run(['agent', 'jobs', 'build', 'prompt', 'show', 'acme/api']);
  assert.equal(shown.data.set, true);
  assert.equal(shown.data.promptContent, 'Prefer small diffs.');

  const tooLong = await run(['agent', 'jobs', 'build', 'prompt', 'set', 'acme/api', '--file', '-'], {
    stdin: 'x'.repeat(1001),
  });
  assert.equal(tooLong.code, 1);
  assert.equal(tooLong.data.error.code, 'invalid_request');
  assert.match(tooLong.data.error.message, /1,000 characters/);

  const deleted = await run(['agent', 'jobs', 'build', 'prompt', 'delete', 'acme/api', '--yes']);
  assert.equal(deleted.code, 0);
  const again = await run(['agent', 'jobs', 'build', 'prompt', 'delete', 'acme/api', '--yes']);
  assert.equal(again.code, 1);
  assert.equal(again.data.error.code, 'prompt_not_set');
});
