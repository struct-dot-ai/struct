import assert from 'node:assert/strict';
import { copyFile, readFile, readdir, stat, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { test } from 'node:test';
import { profileFixture as fixture } from './helpers/profiles.mjs';

test('one executable, explicit selection and offline guides for each mode', async (t) => {
  const { run, api } = await fixture(t);
  assert.deepEqual(await run(['--version']), { version: '7.0.0' });
  assert.deepEqual(await run(['profile', 'show']), {
    name: 'default',
    mode: 'cloud',
    origin: 'https://api.struct.ai',
  });
  assert.match(
    (await run(['docs', 'cli/automation'])).markdown,
    /STRUCT_TOKEN_OBSERVABILITY_ORIGIN/
  );
  const cloud = await run(['docs', 'cli/customize']);
  assert.match(cloud.markdown, /struct agent jobs build/);
  assert.match((await run(['help', 'agent', 'jobs', 'build'])).help, /settings/);
  const core = ['--mode', 'self-hosted'];
  assert.match((await run([...core, '--help'])).help, /monitors/);
  assert.equal((await run([...core, 'docs', 'quick-start'])).topic, 'quick-start');
  for (const flags of [[], core]) {
    const guide = await run([...flags, 'observations', 'guide']);
    assert.ok(guide.examples.node_functions);
    const example = await run([...flags, 'observations', 'guide', 'event_on_return']);
    assert.equal(example.topic, 'event_on_return');
  }
  const env = { STRUCT_API_URL: api.origin(), STRUCT_TOKEN: 'fixture-wrong' };
  assert.equal((await run(['monitors', 'list'], { env, code: 2 })).error.code, 'mode_required');
  assert.equal(
    (await run(['--mode=cloud', 'whoami'], { env, code: 4 })).error.code,
    'credential_mismatch'
  );
  for (const server of [
    'https://user@localhost',
    'http://localhost/..',
    'https://localhost?',
    'https://localhost#x',
  ]) {
    assert.equal(
      (await run(['--mode', 'cloud', '--server', server, 'profile', 'show'], { code: 2 })).error
        .code,
      'invalid_server'
    );
  }
  assert.deepEqual(
    await run([
      'profile',
      'add',
      '--profile',
      'lab',
      '--mode',
      'self-hosted',
      '--server',
      'https://LOCALHOST:443/',
    ]),
    { name: 'lab', mode: 'self-hosted', origin: 'https://localhost' }
  );
  const local = { STRUCT_PROFILE: 'lab' };
  assert.match((await run(['docs', 'keys'], { env: local })).markdown, /administrator key/);
  assert.match((await run(['help', 'keys', 'api'], { env: local })).help, /create/);
  for (const args of [
    ['agent', 'jobs', 'build'],
    ['help', 'agent'],
    ['agent', '--help'],
    ['telemetry', 'usage', '--help'],
    ['keys', 'deploy', '--help'],
    ['observations', 'archive-scope', '--help'],
  ]) {
    assert.ok((await run(args, { env: local, code: 2 })).error);
  }
  for (const root of [
    'memory',
    'skills',
    'artifacts',
    'build-agent',
    'automations',
    'automonitors',
    'triage',
  ]) {
    assert.ok((await run([root, '--help'], { code: 2 })).error);
  }
  assert.equal(api.state.requests.length, 0);
});

test('same origin, separate Cloud and self-hosted credentials, dispatch, overrides and logout', async (t) => {
  const { api, obs, root, run } = await fixture(t);
  const origin = api.origin();
  const login = (name, mode) => [
    'login',
    '--profile',
    name,
    '--mode',
    mode,
    '--server',
    origin,
    '--with-token',
  ];
  await run(login('work', 'cloud'), {
    input: 'fixture-cloud',
    env: { STRUCT_OBSERVABILITY_API_URL: obs.origin() },
  });
  await run(login('local', 'self-hosted'), { input: 'fixture-core' });
  const work = ['--profile', 'work'];
  const local = ['--profile', 'local'];
  assert.equal((await run([...work, 'whoami'])).workspace.id, 't-acme');
  assert.deepEqual((await run([...work, 'agent', 'artifacts', 'list'])).artifacts, []);
  await run([...work, 'monitors', 'list']);
  await run([...local, 'monitors', 'list'], {
    env: { STRUCT_OBSERVABILITY_API_URL: obs.origin() },
  });
  assert.deepEqual(
    api.state.requests.map((r) => [r.path, r.authorization]),
    [
      ['/api/me', 'Bearer fixture-cloud'],
      ['/api/monitors/templates', 'Bearer fixture-core'],
      ['/api/me', 'Bearer fixture-cloud'],
      ['/api/artifacts', 'Bearer fixture-cloud'],
      ['/api/monitors/', 'Bearer fixture-core'],
    ]
  );
  assert.deepEqual(
    obs.state.requests.map((r) => [r.path, r.authorization]),
    [['/api/monitors/', 'Bearer fixture-cloud']]
  );
  for (const pair of [work, local]) {
    const meta = join(root, pair[1], 'target.json');
    assert.equal((await stat(meta)).mode & 0o777, 0o600);
    assert.doesNotMatch(await readFile(meta, 'utf8'), /fixture-/);
    await run([...pair, 'logout', '--server', obs.origin()], { code: 2 });
    await run([...pair, 'monitors', 'list'], { code: 4, env: { STRUCT_TOKEN: 'fixture-wrong' } });
  }
  await run([...work, 'whoami'], { code: 2, env: { STRUCT_OBSERVABILITY_API_URL: origin } });
  await run([...local, 'monitors', 'list'], {
    code: 4,
    env: { STRUCT_TOKEN: 'fixture-wrong', STRUCT_TOKEN_MODE: 'cloud', STRUCT_TOKEN_ORIGIN: origin },
  });
  assert.equal(api.state.requests.length, 5);
  assert.equal(obs.state.requests.length, 1);
  await run([...local, 'monitors', 'list'], {
    env: {
      STRUCT_TOKEN: 'fixture-other',
      STRUCT_TOKEN_MODE: 'self-hosted',
      STRUCT_TOKEN_ORIGIN: origin,
    },
  });
  assert.equal(api.state.requests.at(-1).authorization, 'Bearer fixture-other');
  await run([...local, 'logout']);
  await run([...local, 'monitors', 'list'], { code: 4 });
  assert.equal((await run([...work, 'whoami'])).workspace.id, 't-acme');
  await run([...work, 'logout']);
  const signedOut = await run([...work, 'whoami'], { code: 4 });
  assert.match(signedOut.error.message, /struct --profile work login/);
});

test('copied sessions are rejected before use or removal, even within a mode', async (t) => {
  const { api, root, run } = await fixture(t);
  for (const mode of ['cloud', 'self-hosted']) {
    for (const name of ['first', 'second']) {
      await run(
        [
          '--profile',
          mode + name,
          '--mode',
          mode,
          '--server',
          api.origin(),
          'login',
          '--with-token',
        ],
        { input: mode === 'cloud' ? 'fixture-cloud' : 'fixture-core' }
      );
    }
    const first = join(root, mode + 'first');
    const second = join(root, mode + 'second');
    const file =
      mode === 'cloud'
        ? join(
            'profiles',
            (await readdir(join(first, 'profiles'))).find((f) => f.endsWith('.json'))
          )
        : 'key.json';
    await copyFile(join(first, file), join(second, file));
    const before = api.state.requests.length;
    for (const command of [['monitors', 'list'], ['logout']]) {
      const out = await run(['--profile', mode + 'second', ...command], { code: 4 });
      assert.equal(out.error.code, 'credential_mismatch');
    }
    assert.equal(api.state.requests.length, before);
    await stat(join(second, file));
  }
});

test('a custom server requires a mode before resolving commands, help or topics', async (t) => {
  const { api, run } = await fixture(t);
  const server = ['--server', api.origin()];
  for (const command of [
    ['profile', 'show'],
    ['whoami'],
    ['agent', 'jobs', 'build', 'settings', 'show'],
    ['help', 'agent'],
    ['docs', 'cli/auth'],
  ]) {
    const { error } = await run([...server, ...command], { code: 2 });
    assert.equal(error.code, 'mode_required');
    assert.match(error.message, /--mode cloud.*--mode self-hosted/);
  }
  assert.match((await run([...server, '--help'])).help, /--mode cloud.*--mode self-hosted/s);
  assert.deepEqual(await run([...server, '--version']), { version: '7.0.0' });
  assert.equal((await run([...server, '--mode', 'cloud', 'docs', 'cli/auth'])).topic, 'cli/auth');
  assert.equal(api.state.requests.length, 0);
});

test('a missing environment profile suggests an explicit creation command', async (t) => {
  const { api, run } = await fixture(t);
  const env = { STRUCT_PROFILE: 'dev' };
  const flags = ['--mode', 'self-hosted', '--server', api.origin()];
  const { error } = await run([...flags, 'profile', 'add'], { env, code: 2 });
  assert.equal(error.code, 'unknown_profile');
  assert.match(error.message, /struct profile add --profile dev/);
  const added = await run([...flags, 'profile', 'add', '--profile', 'dev'], { env });
  assert.deepEqual(added, { name: 'dev', mode: 'self-hosted', origin: api.origin() });
  assert.deepEqual(await run(['profile', 'show'], { env }), added);
  assert.equal(api.state.requests.length, 0);
});

test('a rejected key points back to the same profile and server for login', async (t) => {
  const { api, obs, run, root } = await fixture(t);
  const lab = ['--profile', 'lab'];
  await run([...lab, '--mode', 'self-hosted', '--server', api.origin(), 'profile', 'add']);
  const oldKey = join(root, '..', 'key.json');
  const oldContents = JSON.stringify({ server: api.origin(), key: 'fixture-wrong' });
  await writeFile(oldKey, oldContents);
  const list = [...lab, 'monitors', 'list'];
  const missing = await run(list, { code: 4 });
  assert.match(missing.error.message, /struct --profile lab login/);
  assert.equal(api.state.requests.length, 0);
  await run([...lab, 'login', '--with-token'], { input: 'fixture-core' });
  const respond = api.state.api;
  api.state.api = (request) =>
    request.path === '/api/monitors/' ? { status: 401, body: {} } : respond(request);
  const { error } = await run(list, { code: 4 });
  assert.equal(error.code, 'auth_required');
  const hint = /`struct ([^`]+)`/.exec(error.message)?.[1];
  assert.equal(hint, '--profile lab login');
  await run([...hint.split(' '), '--with-token'], { input: 'fixture-other' });
  api.state.api = respond;
  await run(list);
  assert.deepEqual(
    api.state.requests.map((r) => [r.path, r.authorization]),
    [
      ['/api/monitors/templates', 'Bearer fixture-core'],
      ['/api/monitors/', 'Bearer fixture-core'],
      ['/api/monitors/templates', 'Bearer fixture-other'],
      ['/api/monitors/', 'Bearer fixture-other'],
    ]
  );
  assert.equal(obs.state.requests.length, 0);
  assert.equal(await readFile(oldKey, 'utf8'), oldContents);
});

test('MCP setup uses mcp install or mcp url exclusively', async (t) => {
  const { api, run } = await fixture(t);
  const cloud = ['--mode', 'cloud', '--server', api.origin()];
  for (const args of [[], ['--agent', 'other_mcp']]) {
    assert.ok((await run([...cloud, 'connect', ...args], { code: 2 })).error);
  }
  assert.equal(api.state.requests.length, 0);
  const { url } = await run([...cloud, 'mcp', 'url']);
  assert.ok(url);
  for (const client of ['claude', 'cursor']) {
    const preview = await run([...cloud, 'mcp', 'install', '--client', client, '--print']);
    assert.equal(preview.url, url);
    assert.equal(preview.installed, false);
  }
  assert.deepEqual(
    api.state.requests.map(({ path, authorization }) => [path, authorization]),
    Array(3).fill(['/.well-known/oauth-protected-resource/mcp', undefined])
  );
});

test('Cloud recovery commands keep the selected profile or explicit custom origin in a fresh shell', async (t) => {
  const { run, api } = await fixture(t);
  const flags = ['--mode', 'cloud', '--server', api.origin()];
  await run(['--profile', 'lab', ...flags, 'profile', 'add']);
  for (const target of [flags, ['--profile', 'lab']]) {
    const { error } = await run([...target, 'whoami'], { code: 4 });
    const hint = /`struct (.+) login`/.exec(error.message);
    assert.ok(hint, error.message);
    assert.deepEqual(hint[1].split(' '), target);
    const selected = await run([...hint[1].split(' '), 'profile', 'show']);
    assert.equal(selected.origin, api.origin());
    assert.equal(selected.mode, 'cloud');
    const approval = await run([...target, 'orgs', 'switch', 'demo'], { code: 4 });
    assert.ok(approval.error.message.includes(`struct ${target.join(' ')} login --org demo`));
  }
});

test('a printed next step, run as printed in a fresh shell, reaches the server it came from', async (t) => {
  const { api, obs, run, address, token } = await fixture(t);
  await run(['--profile', 'lab', ...address, 'login', '--with-token'], { input: 'fixture-core' });
  for (const [flags, selectors, credential, start] of [
    [['--profile', 'lab'], {}, {}, '--profile lab'],
    [[], { STRUCT_PROFILE: 'lab' }, {}, '--profile lab'],
    [address, {}, token, address.join(' ')],
    [[], { STRUCT_MODE: 'self-hosted', STRUCT_API_URL: api.origin() }, token, address.join(' ')],
  ]) {
    const list = [...flags, 'monitors', 'list'];
    const text = await run(list, { env: { ...selectors, ...credential }, text: true });
    const [, command] = /Start from `struct ([^`]+)`/.exec(text);
    assert.equal(command, `${start} monitors templates`);
    api.state.requests.length = 0;
    await run(command.split(' '), { env: credential });
    assert.deepEqual(
      api.state.requests.map((request) => request.path),
      ['/api/monitors/templates']
    );
  }
  assert.equal(obs.state.requests.length, 0);
});

test('commands inside --json, run as given in a fresh shell, reach the server they came from', async (t) => {
  const { api, obs, run, address, token } = await fixture(t);
  const save = ['--server', api.origin(), 'login', '--with-token'];
  await run(['--profile', 'lab', '--mode', 'self-hosted', ...save], { input: 'fixture-core' });
  await run(['--profile', 'work', '--mode', 'cloud', ...save], { input: 'fixture-cloud' });
  // Written by the server: a complete command and a sentence that names one.
  const command = 'K8S_TOKEN=<token> struct connect kubernetes';
  const sentence = 'Then run `struct connections grant-command <id>`.';
  const connection = {
    provider: 'kubernetes',
    kind: 'kubernetes',
    authMethod: 'token',
    connectSupported: true,
    setupCommands: true,
    cliCommand: command,
  };
  const catalog = [{ provider: 'kubernetes', summary: sentence, connection }];
  const publication = { scopeId: 'scope-1', publicationRevision: 2 };
  const pageId = '11111111-1111-1111-1111-111111111111';
  const verify = '/api/observations/scopes/scope-1/verify';
  const browse = '/api/connections/notion-1/notion/pages';
  const bodies = {
    '/api/observations/drafts/draft-1/publish': publication,
    '/api/observations/scopes/scope-1/publications/2': { publication },
    [verify]: { scope: {}, summary: {}, observations: [] },
    [browse]: { pages: [{ pageId, title: 'Runbooks' }], nextCursor: 'next' },
    '/api/connections/catalog': { providers: catalog },
    '/api/connections/setup': { connectCommand: command, notes: [sentence] },
  };
  api.state.api = ({ path }) => bodies[path] && { body: bodies[path] };

  const publish = ['observations', 'publish', 'draft-1'];
  const { verification: saved } = await run(['--profile', 'lab', ...publish]);
  const { verification: unsaved } = await run([...address, ...publish], { env: token });
  // The text says to run argv as given, with the token and its variables set again.
  const advice = /^Run argv as given: .* STRUCT_TOKEN, set it and its STRUCT_TOKEN_\* variables/;
  for (const { guidance } of [saved, unsaved]) assert.match(guidance, advice);
  const twice = await run([...saved.argv.slice(1), '--profile', 'lab'], { code: 2, text: true });
  assert.match(twice, /Give each selector once/);
  const pages = await run(['--profile', 'work', 'notion', 'pages', 'notion-1']);
  for (const [words, start, path, query, env] of [
    [saved.argv, '--profile lab', verify, { since_seconds: '300' }],
    [unsaved.argv, address.join(' '), verify, { since_seconds: '300' }, token],
    [pages.pages[0].browseCommand.split(' '), '--profile work', browse, { parent_id: pageId }],
    [pages.nextCommand.split(' '), '--profile work', browse, { cursor: 'next' }],
  ]) {
    assert.ok(words.join(' ').startsWith(`struct ${start} `), words.join(' '));
    await run(words.slice(1), { env, text: true });
    const request = api.state.requests.at(-1);
    assert.equal(request.path, path);
    assert.deepEqual({ ...request.query, ...query }, request.query);
  }

  const { providers } = await run(['--profile', 'work', 'connections', 'catalog']);
  const setup = await run(['--profile', 'work', 'connect', 'kubernetes', '--print-commands']);
  const selected = 'K8S_TOKEN=<token> struct --profile work connect kubernetes';
  assert.equal(providers[0].connection.cliCommand, selected);
  assert.equal(setup.connectCommand, selected);
  assert.equal(providers[0].summary, sentence);
  assert.deepEqual(setup.notes, [sentence]);
  assert.equal(obs.state.requests.length, 0);
});

test('printed commands stay plain on Struct Cloud and never repeat an unusable address', async (t) => {
  const { run } = await fixture(t);
  const next = (start) => `Read a guide: ${start} docs <topic>  (for example: ${start} docs `;
  assert.ok((await run(['docs', 'list'], { text: true })).includes(next('struct')));
  for (const server of [[], ['--server', 'http://person:hunter2@127.0.0.1:9']]) {
    const text = await run(['--mode', 'self-hosted', ...server, 'docs', 'list'], { text: true });
    assert.ok(text.includes(next('struct --mode self-hosted')), text);
    assert.doesNotMatch(text, /hunter2/);
  }
});

test('named Cloud and self-hosted logout leave the default legacy login untouched', async (t) => {
  const { run, api, root } = await fixture(t);
  const file = join(root, '..', 'config.json');
  const contents = JSON.stringify({ serverOrigin: api.origin(), refreshToken: 'old-refresh' });
  for (const mode of ['cloud', 'self-hosted']) {
    const profile = ['--profile', mode];
    await run([...profile, '--mode', mode, '--server', api.origin(), 'profile', 'add']);
    await writeFile(file, contents);
    await run([...profile, 'logout']);
    assert.equal(await readFile(file, 'utf8'), contents);
  }
  assert.equal(api.state.requests.length, 0);
});

test('retrying an unsaved Cloud login in a fresh shell preserves both origins', async (t) => {
  const { api, obs, run } = await fixture(t);
  api.state.deviceEnabled = false;
  const selector = ['--profile', 'split', '--mode', 'cloud', '--server', api.origin()];
  const { error } = await run([...selector, 'login', '--device'], {
    code: 1,
    env: { STRUCT_OBSERVABILITY_API_URL: obs.origin() },
  });
  assert.equal(error.code, 'device_login_unsupported');
  const [, command] = error.message.split('`');
  const [override, binary, ...args] = command.split(' ');
  assert.equal(override, `STRUCT_OBSERVABILITY_API_URL=${obs.origin()}`);
  assert.equal(binary, 'struct');
  assert.deepEqual(args, [...selector, 'login']);
  await run([...args, '--with-token'], {
    env: { STRUCT_OBSERVABILITY_API_URL: override.split('=')[1] },
    input: 'fixture-cloud',
  });
  assert.deepEqual(await run(['--profile', 'split', 'profile', 'show']), {
    name: 'split',
    mode: 'cloud',
    origin: api.origin(),
    observability: obs.origin(),
  });
});

test('snapshot pages use the selected profile and its observability server', async (t) => {
  const { api, obs, run } = await fixture(t);
  const path = '/api/observations/scopes/scope-1/observations';
  for (const [mode, token, target] of [
    ['cloud', 'fixture-cloud', obs],
    ['self-hosted', 'fixture-core', api],
  ]) {
    const env = { STRUCT_OBSERVABILITY_API_URL: obs.origin() };
    const profile = ['--profile', mode];
    await run([...profile, '--mode', mode, '--server', api.origin(), 'login', '--with-token'], {
      input: token, env,
    });
    const command = [...profile, 'observations', 'status', 'scope-1', '--snapshot'];
    const content = { source: '{}', runtime: null, languageVersion: '1', contentDigest: 'digest' };
    target.state.api = (request) => {
      if (request.path !== path || request.method !== 'GET') return;
      const last = request.query.has('cursor');
      const row = {
        observationId: last ? 'b' : 'a', enabled: true, baselineRevision: 2, description: '',
        memberships: [{ definitionId: 'one', owner: { kind: 'baseline' } }],
        versions: [{ definitionId: 'one', content }],
      };
      return { body: {
        scopeId: 'scope-1', revision: 3, observations: [row], nextCursor: last ? null : 'next+',
      } };
    };
    const result = await run(command, { env });
    assert.deepEqual(result.observations.map((row) => row.observationId), ['a', 'b']);
    assert.deepEqual(result.definitions, [{ definitionId: 'one', ...content }]);
    const requests = target.state.requests.filter((r) => r.path === path);
    assert.deepEqual(requests.map((r) => r.authorization), [`Bearer ${token}`, `Bearer ${token}`]);
    assert.deepEqual(requests.map((r) => r.query.cursor), [undefined, 'next+']);
    const check = [...profile, 'observations', 'check', '--root', '.'];
    const live = await run([...check, '--scope', 'scope-1'], { env });
    assert.equal(live.counts.unsupported, 2);
    assert.deepEqual(live.observations.map((row) => row.activationExpectation), [
      'current_code', 'current_code',
    ]);
    const replay = [...check, '--file', '-'];
    assert.deepEqual(await run(replay, { input: JSON.stringify(result) }), live);
    result.observations[0].description = null;
    const invalid = await run(replay, { input: JSON.stringify(result), code: 2 });
    assert.equal(invalid.error.code, 'invalid_check_input');
    assert.equal(target.state.requests.filter((r) => r.path === path).length, 4);
    delete content.runtime;
    const failed = await run(command, { env, code: 1 });
    assert.equal(failed.error.code, 'incomplete_snapshot');
    assert.deepEqual(Object.keys(failed), ['error']);
  }
});

test('check selects a Python fallback only after a definite mismatch in both modes', async (t) => {
  const { run, root } = await fixture(t);
  const dir = join(root, '..', '..');
  await writeFile(join(dir, 'cart.py'), 'def total(units): return units * 3\nraise Exception()\n');
  const definition = (definitionId, symbol, parameter) => ({
    definitionId, contentDigest: definitionId, runtime: 'python', languageVersion: '0.1.0',
    source: JSON.stringify({
      target: { module: 'cart', symbol },
      at: { event: 'return' },
      capture: { units: { read: `args['${parameter}']`, type: 'int' } },
      emit: { event: { name: 'checkout.total', attributes: { units: { field: 'units' } } } },
    }),
  });
  const input = JSON.stringify({
    scopeId: 'scope-1', revision: 1, skipped: [],
    definitions: [
      definition('missing', 'other', 'units'),
      definition('renamed', 'total', 'quantity'),
      definition('match', 'total', 'units'),
    ],
    observations: ['missing', 'renamed'].map((id) => ({
      observationId: id, baselineRevision: 1, description: '', definitionIds: [id, 'match'],
    })),
  });
  for (const mode of ['cloud', 'self-hosted']) {
    const args = ['--mode', mode, 'observations', 'check', '--root', '.', '--file', '-'];
    const { observations: [blocked, fallback] } = await run(args, { input });
    assert.deepEqual(blocked.candidates.map((c) => c.status), ['unknown', 'compatible']);
    assert.equal(blocked.status, 'unknown');
    assert.equal(blocked.selectedDefinitionId, undefined);
    assert.deepEqual(fallback.candidates.map((c) => c.status), ['incompatible', 'compatible']);
    assert.equal(fallback.status, 'compatible');
    assert.equal(fallback.selectedDefinitionId, 'match');
  }
});

test('check loads the packaged Node adapter offline in both modes, and a scope needs a server', async (t) => {
  const { run, root } = await fixture(t);
  const dir = join(root, '..', '..');
  await writeFile(join(dir, 'package.json'), '{"name":"checkout","type":"module"}');
  await writeFile(join(dir, 'cart.js'), 'export function total(units) { return units * 3; }');
  const input = JSON.stringify({
    version: '0.1.0',
    runtime: 'node',
    observations: [{
      id: 'checkout.total',
      description: 'Sample order',
      versions: [{ definition: {
        target: { module: 'checkout/cart.js', symbol: 'total' },
        at: { event: 'return' },
        capture: { units: { read: "args['units']", type: 'int' } },
        emit: { event: { name: 'checkout.total', attributes: { units: { field: 'units' } } } },
      } }],
    }],
  });
  const args = ['observations', 'check', '--root', '.'];
  for (const mode of ['cloud', 'self-hosted']) {
    const { help } = await run(['--mode', mode, 'observations', 'check', '--help']);
    assert.match(help, /ignores STRUCT_OBSERVATIONS_INCLUDE and STRUCT_OBSERVATIONS_EXCLUDE/);
    const local = ['--mode', mode, ...args, '--file', '-'];
    const report = await run(local, { input });
    assert.equal(report.advisory, true);
    assert.equal(report.observations[0].status, 'compatible');
    for (const env of [
      { STRUCT_OBSERVATIONS_INCLUDE: 'other.js' },
      { STRUCT_OBSERVATIONS_EXCLUDE: 'cart.js' },
    ]) {
      assert.deepEqual(await run(local, { input, env }), report);
    }
  }
  const remote = await run(['--mode', 'self-hosted', ...args, '--scope', 's'], { code: 2 });
  assert.equal(remote.error.code, 'server_required');
});
