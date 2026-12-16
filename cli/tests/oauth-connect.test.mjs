/**
 * `struct connect github|slack|sentry|linear|jira|asana` and the settings commands that
 * follow it (`struct github`, `struct sentry`, `struct slack channels`), against a local
 * Struct API fixture (built CLI, no terminal, no display, so no browser is opened).
 */
import assert from 'node:assert/strict';
import { afterEach, beforeEach, test } from 'node:test';
import { readFile, writeFile } from 'node:fs/promises';
import { loginApproving, removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

let struct;
let home;
let sessions; // what GET /api/connect-sessions/{id} answers, in order (the last one repeats)
let started; // what POST /api/connect-sessions answers

const SESSION_ID = 'a'.repeat(32);
const LINK = 'http://app.test/connect/session?token=link-token';
const SLACK = { id: 'conn-1', provider: 'slack', account: 'Acme Slack', accountId: 'T1' };

function session(status, extra = {}) {
  return { id: SESSION_ID, provider: 'slack', status, options: [], pollInterval: 0.05, ...extra };
}

beforeEach(async () => {
  struct = await startStruct();
  home = await tempHome();
  struct.state.envTokens = { 'cli-token': 't-acme' };
  started = {
    status: 200,
    body: session('waiting_for_browser', { url: LINK, expiresAt: '2026-10-19T12:10:00Z' }),
  };
  sessions = [session('authorizing'), session('connected', { connection: SLACK })];
  struct.state.api = ({ method, path, query, body, grant }) => {
    if (!grant) return { status: 401, body: { detail: 'Unauthorized' } };
    if (method === 'POST' && path === '/api/connect-sessions') {
      return typeof started === 'function' ? started(body) : started;
    }
    if (method === 'GET' && path === `/api/connect-sessions/${SESSION_ID}`) {
      return { status: 200, body: sessions.length > 1 ? sessions.shift() : sessions[0] };
    }
    if (method === 'GET' && path === '/api/settings/github/repositories') {
      return {
        status: 200,
        body: {
          repositories: [
            { owner: 'acme', name: 'api', fullName: 'acme/api' },
            { owner: 'acme', name: 'web', fullName: 'acme/web' },
          ],
          selectedRepositoryOwner: 'acme',
          selectedRepositoryName: 'web',
        },
      };
    }
    if (method === 'PUT' && path === '/api/settings/github/default-repository') {
      if (body.repository !== 'acme/api') {
        return {
          status: 400,
          body: {
            detail: {
              code: 'repository_not_found',
              message: `${body.repository} is not accessible.`,
            },
          },
        };
      }
      return { status: 200, body: { owner: 'acme', name: 'api', fullName: 'acme/api' } };
    }
    if (method === 'GET' && path === '/api/settings/sentry/organizations') {
      return {
        status: 200,
        body: {
          organizations: [
            { id: '11', slug: 'acme', name: 'Acme' },
            { id: '22', slug: 'beta', name: 'Beta' },
          ],
          defaultOrganizationSlug: 'acme',
        },
      };
    }
    if (method === 'PUT' && path === '/api/settings/sentry/organization') {
      return { status: 200, body: { id: '22', slug: 'beta', name: 'Beta' } };
    }
    if (method === 'GET' && path === '/api/settings/slack/channels') {
      return {
        status: 200,
        body: {
          channels: [
            { id: 'C1', name: 'alerts', isPrivate: false, isJoined: false, isArchived: false },
          ],
          nextCursor: null,
          connected: true,
          synced: true,
          query: Object.fromEntries(query),
        },
      };
    }
    if (method === 'POST' && path === '/api/settings/slack/channels/join') {
      if (body.channel === '#secret') {
        return {
          status: 400,
          body: {
            detail: {
              code: 'private_channel',
              message: '#secret is private. Invite the Struct bot.',
            },
          },
        };
      }
      return {
        status: 200,
        body: { id: 'C1', name: 'alerts', isPrivate: false, isJoined: true, isArchived: false },
      };
    }
    return undefined;
  };
});

afterEach(async () => {
  await struct.close();
  await removeHome(home);
});

const run = (args, env = {}) =>
  runCli(args[0] === 'connect' ? [...args, '--no-browser'] : args,
    { home, server: struct.origin(), env: { STRUCT_TOKEN: 'cli-token', ...env } });
const requests = (path) =>
  struct.state.requests
    .filter((r) => r.path === path)
    .map((r) => ({ ...r, body: r.body ? JSON.parse(r.body) : r.body }));
const last = (output) => JSON.parse(output.lines.at(-1));

test('connect prints the link first, waits, and reports the connection without tokens', async () => {
  const output = await run(['connect', 'slack', '--json']);

  assert.equal(output.code, 0, output.stderr);
  const [waiting, done] = output.lines.map((line) => JSON.parse(line));
  assert.deepEqual(waiting, {
    status: 'waiting_for_human',
    provider: 'slack',
    url: LINK,
    expiresAt: '2026-10-19T12:10:00Z',
    sessionId: SESSION_ID,
  });
  assert.deepEqual(done, { status: 'connected', provider: 'slack', connection: SLACK });
  assert.equal(output.lines.length, 2);
  assert.deepEqual(requests('/api/connect-sessions')[0].body, { provider: 'slack', reauth: false });
  assert.match(output.stderr, /Open this link in a browser to connect Slack/);
  assert.match(output.stderr, /same user this CLI is logged in as/);
});

test('without --json the person reads the link and the result', async () => {
  const output = await run(['connect', 'slack']);

  assert.equal(output.code, 0, output.stderr);
  assert.match(output.stderr, new RegExp(LINK.replace(/[.?]/g, '\\$&')));
  assert.equal(output.stdout.trim(), 'Slack is connected to Struct (Acme Slack).');
});

test('an app that is already connected starts nothing and says how to reconnect', async () => {
  started = {
    status: 200,
    body: {
      id: null,
      provider: 'slack',
      status: 'already_connected',
      connection: SLACK,
      options: [],
    },
  };

  const output = await run(['connect', 'slack', '--json']);

  assert.equal(output.code, 0, output.stderr);
  assert.equal(output.lines.length, 1);
  assert.deepEqual(last(output), {
    status: 'already_connected',
    provider: 'slack',
    connection: SLACK,
  });
  assert.equal(requests(`/api/connect-sessions/${SESSION_ID}`).length, 0);

  const text = await run(['connect', 'slack']);
  assert.match(text.stdout, /already connected to Struct \(Acme Slack\)\. Run with --reauth/);
});

test('--reauth and --site/--org/--workspace are sent to the server', async () => {
  for (const [args, expected] of [
    [
      ['connect', 'jira', '--site', 'acme.atlassian.net', '--reauth'],
      { provider: 'jira', reauth: true, option: 'acme.atlassian.net' },
    ],
    [['connect', 'sentry', '--org', 'acme'], { provider: 'sentry', reauth: false, option: 'acme' }],
    [
      ['connect', 'asana', '--workspace', 'Acme'],
      { provider: 'asana', reauth: false, option: 'Acme' },
    ],
    [['connect', 'github', '--org', 'acme'], { provider: 'github', reauth: false, option: 'acme' }],
  ]) {
    sessions = [session('connected', { connection: SLACK })];
    const output = await run([...args, '--json']);
    assert.equal(output.code, 0, output.stderr);
    assert.deepEqual(requests('/api/connect-sessions').at(-1).body, expected);
  }
});

test('flags that do not fit the app are usage errors before any request', async () => {
  for (const args of [
    ['connect', 'slack', '--org', 'acme'],
    ['connect', 'jira', '--org', 'acme'],
    ['connect', 'linear', '--repo', 'acme/api'],
    ['connect', 'github', '--repo', 'not a repo'],
    ['connect', 'slack', '--timeout', '0'],
  ]) {
    const output = await run([...args, '--json']);
    assert.equal(output.code, 2, `${args.join(' ')}: ${output.stderr}`);
    assert.equal(last(output).error.code, 'usage_error');
  }
  assert.equal(requests('/api/connect-sessions').length, 0);
});

test('API-key connect options and stray words are usage errors on a browser connect', async () => {
  for (const args of [
    ['connect', 'slack', '--agent', 'cursor'],
    ['connect', 'slack', '--name', 'Prod'],
    ['connect', 'github', '--instructions', 'use it'],
    ['connect', 'sentry', '--stdin'],
    ['connect', 'slack', 'unexpected'],
  ]) {
    const output = await run([...args, '--json']);
    assert.equal(output.code, 2, `${args.join(' ')}: ${output.stderr}`);
    assert.equal(last(output).error.code, 'usage_error');
  }
  assert.equal(requests('/api/connect-sessions').length, 0);
});

test('a needed choice is announced once and the command keeps waiting', async () => {
  const options = [
    { id: 'site-a', label: 'Acme', detail: 'acme.atlassian.net' },
    { id: 'site-b', label: 'Beta', detail: null },
  ];
  sessions = [
    session('needs_selection', { provider: 'jira', options }),
    session('needs_selection', { provider: 'jira', options }),
    session('connected', {
      provider: 'jira',
      connection: { ...SLACK, provider: 'jira', account: 'Beta' },
    }),
  ];

  const output = await run(['connect', 'jira', '--json']);

  assert.equal(output.code, 0, output.stderr);
  const lines = output.lines.map((line) => JSON.parse(line));
  assert.equal(lines.length, 3);
  assert.deepEqual(lines[1], {
    status: 'waiting_for_human',
    provider: 'jira',
    step: 'choose',
    sessionId: SESSION_ID,
    options,
  });
  assert.equal(lines[2].status, 'connected');
  assert.match(output.stderr, /pass --site <name>/);
});

test('a failed session keeps the server code and lists the options it could reach', async () => {
  const options = [{ id: '11', label: 'Acme', detail: null }];
  sessions = [
    session('failed', {
      provider: 'sentry',
      options,
      error: {
        code: 'option_not_found',
        message: 'sentry has no option named nope. Nothing was saved.',
      },
    }),
  ];

  const output = await run(['connect', 'sentry', '--org', 'nope', '--json']);

  assert.equal(output.code, 1);
  assert.deepEqual(last(output).error, {
    provider: 'sentry',
    options,
    code: 'option_not_found',
    message: 'sentry has no option named nope. Nothing was saved.\nIt can reach:\n  Acme',
  });
});

test('an expired session and a refused start are errors with stable codes', async () => {
  sessions = [session('expired')];
  let output = await run(['connect', 'slack', '--json']);
  assert.equal(output.code, 1);
  assert.equal(last(output).error.code, 'session_expired');

  started = {
    status: 403,
    body: { detail: { code: 'plan_required', message: "Linear is part of Struct's Pro plan." } },
  };
  output = await run(['connect', 'linear', '--json']);
  assert.equal(output.code, 1);
  assert.deepEqual(last(output).error, {
    code: 'plan_required',
    message: "Linear is part of Struct's Pro plan.",
  });
});

test('waiting stops at --timeout', async () => {
  sessions = [session('authorizing', { pollInterval: 0.3 })];
  started = { status: 200, body: session('waiting_for_browser', { url: LINK, pollInterval: 0.3 }) };

  const output = await run(['connect', 'slack', '--timeout', '1', '--json']);

  assert.equal(output.code, 1);
  assert.equal(last(output).error.code, 'timeout');
});

test('connect needs a login', async () => {
  const output = await runCli(['connect', 'slack', '--json'], { home, server: struct.origin() });
  assert.equal(output.code, 4);
  assert.equal(last(output).error.code, 'auth_required');
});

test('connect github --repo sets the default repository once connected', async () => {
  sessions = [
    session('connected', {
      provider: 'github',
      connection: { ...SLACK, provider: 'github', account: 'acme' },
    }),
  ];

  const output = await run(['connect', 'github', '--repo', 'acme/api', '--json']);

  assert.equal(output.code, 0, output.stderr);
  assert.deepEqual(last(output).repository, { owner: 'acme', name: 'api', fullName: 'acme/api' });
  assert.deepEqual(requests('/api/settings/github/default-repository')[0].body, {
    repository: 'acme/api',
  });
});

// ── settings after connecting ──────────────────────────────────────────────────

test('github repos lists repositories with the default marked', async () => {
  const output = await run(['github', 'repos', '--json']);
  assert.equal(output.code, 0, output.stderr);
  assert.deepEqual(last(output), {
    repositories: [
      { fullName: 'acme/api', owner: 'acme', name: 'api', default: false },
      { fullName: 'acme/web', owner: 'acme', name: 'web', default: true },
    ],
    defaultRepository: 'acme/web',
  });
  const text = await run(['github', 'repos']);
  assert.equal(text.stdout.trimEnd(), '  acme/api\n* acme/web');
});

test('github set-repo is checked by the server and keeps its refusal code', async () => {
  let output = await run(['github', 'set-repo', 'acme/api', '--json']);
  assert.equal(output.code, 0, output.stderr);
  assert.equal(last(output).repository.fullName, 'acme/api');

  output = await run(['github', 'set-repo', 'other/repo', '--json']);
  assert.equal(output.code, 1);
  assert.equal(last(output).error.code, 'repository_not_found');

  output = await run(['github', 'set-repo', 'nope', '--json']);
  assert.equal(output.code, 2);
});

test('sentry orgs and set-org', async () => {
  let output = await run(['sentry', 'orgs', '--json']);
  assert.equal(output.code, 0, output.stderr);
  assert.equal(last(output).defaultOrganization, 'acme');
  assert.deepEqual(
    last(output).organizations.map((org) => [org.slug, org.default]),
    [
      ['acme', true],
      ['beta', false],
    ]
  );

  output = await run(['sentry', 'set-org', 'beta', '--json']);
  assert.equal(output.code, 0, output.stderr);
  assert.deepEqual(last(output), { organization: { id: '22', slug: 'beta', name: 'Beta' } });
  assert.deepEqual(requests('/api/settings/sentry/organization')[0].body, { organization: 'beta' });
});

test('slack channels list passes the query and archived flag; join reports the channel', async () => {
  let output = await run([
    'slack',
    'channels',
    'list',
    '--query',
    'al',
    '--archived',
    '--limit',
    '5',
    '--json',
  ]);
  assert.equal(output.code, 0, output.stderr);
  assert.deepEqual(last(output).query, { q: 'al', limit: '5', includeArchived: 'true' });
  const text = await run(['slack', 'channels', 'list']);
  assert.equal(text.stdout.trim(), '#alerts  C1  (public, bot not joined)');

  output = await run(['slack', 'channels', 'join', '#alerts', '--json']);
  assert.equal(output.code, 0, output.stderr);
  assert.equal(last(output).channel.isJoined, true);

  output = await run(['slack', 'channels', 'join', '#secret', '--json']);
  assert.equal(output.code, 1);
  assert.equal(last(output).error.code, 'private_channel');

  output = await run(['slack', 'channels', 'list', '--limit', '500', '--json']);
  assert.equal(output.code, 2);
});

test('settings commands refuse a stray word instead of dropping it before the write', async () => {
  const before = struct.state.requests.length;
  for (const args of [
    ['github', 'set-repo', 'acme/api', 'extra'],
    ['sentry', 'set-org', 'acme', 'extra'],
    ['slack', 'channels', 'join', '#alerts', 'extra'],
    ['github', 'repos', 'extra'],
    ['slack', 'channels', 'list', 'extra'],
  ]) {
    for (const json of [true, false]) {
      const output = await run(json ? [...args, '--json'] : args);
      assert.equal(output.code, 2, `${args.join(' ')}: ${output.stderr}`);
      if (json) {
        assert.equal(last(output).error.code, 'usage_error');
      } else {
        assert.match(output.stderr, /error: unexpected argument/);
      }
      assert.doesNotMatch(output.stdout + output.stderr, /extra/);
    }
  }
  assert.equal(struct.state.requests.length, before);
});

test('--timeout shorter than the poll interval still waits and polls once before giving up', async () => {
  started = { status: 200, body: session('waiting_for_browser', { url: LINK, pollInterval: 2 }) };
  sessions = [session('connected', { connection: SLACK, pollInterval: 2 })];

  const done = await run(['connect', 'slack', '--timeout', '1', '--json']);
  assert.equal(done.code, 0, done.stderr);
  assert.equal(last(done).status, 'connected');

  sessions = [session('authorizing', { pollInterval: 2 })];
  const startedAt = Date.now();
  const output = await run(['connect', 'slack', '--timeout', '1', '--json']);
  assert.equal(output.code, 1);
  assert.equal(last(output).error.code, 'timeout');
  assert.ok(Date.now() - startedAt < 5000, 'stops at the deadline, not after another interval');
});

test('a result that arrives after --timeout is a timeout, even a final one', async () => {
  // The second poll starts with ~0.35s left; its answer (connected) would arrive ~0.15s after
  // the deadline. The request is bounded by the time left and a late result is not accepted.
  started = { status: 200, body: session('waiting_for_browser', { url: LINK, pollInterval: 0.6 }) };
  let polls = 0;
  const api = struct.state.api;
  struct.state.api = async (request) => {
    if (request.method === 'GET' && request.path === `/api/connect-sessions/${SESSION_ID}`) {
      polls += 1;
      if (polls === 1) return { status: 200, body: session('authorizing', { pollInterval: 0.6 }) };
      await new Promise((resolve) => setTimeout(resolve, 500));
      return { status: 200, body: session('connected', { connection: SLACK }) };
    }
    return api(request);
  };

  const output = await run(['connect', 'slack', '--timeout', '1', '--json']);

  assert.equal(output.code, 1, output.stdout);
  assert.equal(last(output).error.code, 'timeout');
  assert.equal(polls, 2, 'polls at once, then after one interval');
});

test('a login renewal that outlasts --timeout sends no poll after it', async () => {
  // A saved browser login valid for the start and the first poll, then due for renewal; the
  // renewal answers after the deadline. It is awaited (nothing keeps running), and the next
  // poll is never sent.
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
    JSON.stringify({ ...saved, expiresAt: Date.now() + 5 * 60 * 1000 + 1500 }),
    { mode: 0o600 }
  );
  struct.state.refreshDelayMs = 3000;
  started = { status: 200, body: session('waiting_for_browser', { url: LINK, pollInterval: 2.5 }) };
  sessions = [session('authorizing', { pollInterval: 2.5 })];

  const output = await runCli(['connect', 'slack', '--timeout', '3', '--json'], {
    home,
    server: struct.origin(),
  });

  assert.equal(output.code, 1, output.stderr);
  assert.equal(last(output).error.code, 'timeout');
  assert.equal(struct.state.refreshCalls, 1, 'the renewal ran');
  assert.equal(
    requests(`/api/connect-sessions/${SESSION_ID}`).length,
    1,
    'only the first poll was sent'
  );
});

test('a session store outage (503) is retried, not read as a missing session', async () => {
  let polls = 0;
  const api = struct.state.api;
  struct.state.api = (request) => {
    if (request.method === 'GET' && request.path === `/api/connect-sessions/${SESSION_ID}`) {
      polls += 1;
      if (polls === 1) {
        return {
          status: 503,
          body: {
            detail: { code: 'session_store_unavailable', message: 'Try again in a moment.' },
          },
        };
      }
      return { status: 200, body: session('connected', { connection: SLACK }) };
    }
    return api(request);
  };

  const output = await run(['connect', 'slack', '--json']);

  assert.equal(output.code, 0, output.stderr);
  assert.equal(last(output).status, 'connected');
  assert.equal(polls, 2);
});

test('a choice cancelled in the browser ends the command', async () => {
  sessions = [
    session('needs_selection', { provider: 'jira', options: [{ id: 'a', label: 'Acme' }] }),
    session('cancelled', { provider: 'jira' }),
  ];

  const output = await run(['connect', 'jira', '--json']);

  assert.equal(output.code, 1);
  assert.equal(last(output).error.code, 'cancelled');
  assert.match(last(output).error.message, /Run the command again/);
});

test('shared option checks', async () => {
  const { isRepository, parseTimeoutSeconds } = await import('../dist/cli/validation.js');
  assert.equal(parseTimeoutSeconds(undefined, 600), 600000);
  assert.equal(parseTimeoutSeconds('5', 600), 5000);
  for (const bad of ['0', '3601', '1.5', 'x']) assert.equal(parseTimeoutSeconds(bad, 600), null);
  assert.equal(isRepository('acme/api'), true);
  for (const bad of ['acme', 'a/b/c', 'acme/ api']) assert.equal(isRepository(bad), false);
});
