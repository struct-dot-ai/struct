/** Slack triage commands against a local API fixture (built CLI, no terminal). */
import assert from 'node:assert/strict';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

let struct;
let home;
let calls;

const TOKEN = 'at-agent';

function channel(overrides = {}) {
  return {
    channelId: 'C0SUPPORT',
    name: 'support',
    isPrivate: false,
    configured: true,
    alerts: false,
    autoInvestigate: true,
    includeKeywords: [],
    excludeKeywords: [],
    routingDescription: null,
    sensitivity: null,
    ...overrides,
  };
}

function view(channels = [channel()], overrides = {}) {
  return {
    slackConnected: true,
    autoMonitorsAvailable: true,
    autoMonitorsEnabled: true,
    channels,
    ...overrides,
  };
}

function change(entry, overrides = {}) {
  return { channel: entry, changed: true, botJoined: false, triage: view([entry]), ...overrides };
}

/** Route table for the fixture: `${METHOD} ${path}` → handler(request) → { status, body }. */
function routes(table) {
  struct.state.api = async (request) => {
    calls.push(request);
    const handler = table[`${request.method} ${request.path}`];
    return handler ? handler(request) : undefined;
  };
}

beforeEach(async () => {
  struct = await startStruct();
  struct.state.envTokens = { [TOKEN]: 't-acme' };
  home = await tempHome();
  calls = [];
});

afterEach(async () => {
  await struct.close();
  await removeHome(home);
});

async function run(args, { json = true } = {}) {
  const output = await runCli(json ? [...args, '--json'] : args, {
    home,
    server: struct.origin(),
    env: { STRUCT_TOKEN: TOKEN },
  });
  return { ...output, data: json && output.stdout ? JSON.parse(output.lines.at(-1)) : null };
}

test('triage get slack prints the view as one JSON line, and badges for people', async () => {
  routes({
    'GET /api/triage/slack': () => ({
      body: view([
        channel({ includeKeywords: ['error', 'panic'] }),
        channel({
          channelId: 'C0ALERTS1',
          name: 'prod-alerts',
          configured: false,
          alerts: true,
          autoInvestigate: false,
        }),
        channel({ channelId: 'C0TEAM001', name: 'team' }),
      ]),
    }),
  });

  const { code, data, lines } = await run(['agent', 'jobs', 'triage', 'get', 'slack']);
  assert.equal(code, 0);
  assert.equal(lines.length, 1);
  assert.equal(data.channels.length, 3);
  assert.equal(calls[0].grant.workspace, 't-acme');

  const human = await run(['agent', 'jobs', 'triage', 'get', 'slack'], { json: false });
  assert.equal(human.code, 0);
  assert.match(human.stdout, /Slack triage \(Auto Monitors: on\)/);
  assert.match(human.stdout, /#support\s+Ambient: on {3}Alerts: off {2}include: error, panic/);
  assert.match(human.stdout, /#prod-alerts {2}Ambient: off {2}Alerts: on/);
  assert.match(human.stdout, /#team\s+Ambient: on/);
});

test('triage get says when Slack is not connected and rejects unknown sources', async () => {
  routes({ 'GET /api/triage/slack': () => ({ body: view([], { slackConnected: false }) }) });

  const human = await run(['agent', 'jobs', 'triage', 'get', 'slack'], { json: false });
  assert.equal(human.code, 0);
  assert.match(human.stdout, /Slack is not connected/);

  const unknown = await run(['agent', 'jobs', 'triage', 'get', 'teams']);
  assert.equal(unknown.code, 2);
  assert.equal(unknown.data.error.code, 'usage_error');
  assert.equal(calls.length, 1);
});

test('slack add sends the channel as given; --no-investigate is the only way to send false', async () => {
  routes({
    'POST /api/triage/slack/channels': ({ body }) => ({
      body: change(
        channel({
          channelId: 'C0OPS0001',
          name: 'ops',
          autoInvestigate: body.autoInvestigate ?? true,
        }),
        { botJoined: true }
      ),
    }),
  });

  const added = await run(['agent', 'jobs', 'triage', 'slack', 'add', '#ops']);
  assert.equal(added.code, 0, added.stderr);
  assert.deepEqual(calls.at(-1).body, { channel: '#ops' });
  assert.equal(added.data.botJoined, true);
  assert.equal(added.data.channel.channelId, 'C0OPS0001');

  const quiet = await run(['agent', 'jobs', 'triage', 'slack', 'add', 'ops', '--no-investigate'], { json: false });
  assert.equal(quiet.code, 0, quiet.stderr);
  assert.deepEqual(calls.at(-1).body, { channel: 'ops', autoInvestigate: false });
  assert.match(quiet.stdout, /Added #ops to Slack triage \(ambient off\)\./);
  assert.match(quiet.stderr, /Struct's Slack bot joined #ops\./);
});

test('slack set sends only the given settings, with the channel name URL-encoded', async () => {
  routes({
    'PATCH /api/triage/slack/channels/%23support': ({ body }) => ({
      body: change(channel({ autoInvestigate: body.autoInvestigate ?? true, ...body })),
    }),
  });

  const set = await run([
    'agent',
    'jobs',
    'triage',
    'slack',
    'set',
    '#support',
    '--investigate',
    'off',
    '--include',
    ' error, panic ,,',
    '--exclude',
    '',
  ]);
  assert.equal(set.code, 0, set.stderr);
  const call = calls.at(-1);
  assert.equal(call.rawPath, '/api/triage/slack/channels/%23support');
  assert.deepEqual(call.body, {
    autoInvestigate: false,
    includeKeywords: ['error', 'panic'],
    excludeKeywords: [],
  });
  assert.equal(set.data.channel.autoInvestigate, false);

  const nothing = await run(['agent', 'jobs', 'triage', 'slack', 'set', '#support']);
  assert.equal(nothing.code, 2);
  assert.equal(nothing.data.error.code, 'usage_error');

  const bad = await run(['agent', 'jobs', 'triage', 'slack', 'set', '#support', '--investigate', 'maybe']);
  assert.equal(bad.code, 2);
  assert.equal(calls.length, 1);
});

test('slack remove reports whether anything changed (safe to repeat)', async () => {
  let removed = false;
  routes({
    'DELETE /api/triage/slack/channels/C0OPS0001': () => {
      const changed = !removed;
      removed = true;
      return {
        body: change(channel({ channelId: 'C0OPS0001', name: 'ops', configured: false }), {
          changed,
        }),
      };
    },
  });

  const first = await run(['agent', 'jobs', 'triage', 'slack', 'remove', 'C0OPS0001'], { json: false });
  assert.equal(first.code, 0, first.stderr);
  assert.match(first.stdout, /Removed #ops from Slack triage\./);
  const again = await run(['agent', 'jobs', 'triage', 'slack', 'remove', 'C0OPS0001']);
  assert.equal(again.code, 0);
  assert.equal(again.data.changed, false);
});

test('refusals keep stable codes: typed server codes, forbidden and login', async () => {
  routes({
    'PATCH /api/triage/slack/channels/ops': () => ({
      status: 404,
      body: {
        detail: {
          code: 'channel_not_in_triage',
          message: '#ops is not in Slack triage. Add it first.',
        },
      },
    }),
    'POST /api/triage/slack/channels': () => ({
      status: 403,
      body: { detail: 'Forbidden: connections and setup changes are restricted to org admins' },
    }),
  });

  const missing = await run(['agent', 'jobs', 'triage', 'slack', 'set', 'ops', '--investigate', 'on']);
  assert.equal(missing.code, 1);
  assert.deepEqual(missing.data.error, {
    code: 'channel_not_in_triage',
    message: '#ops is not in Slack triage. Add it first.',
  });

  const forbidden = await run(['agent', 'jobs', 'triage', 'slack', 'add', '#ops']);
  assert.equal(forbidden.code, 1);
  assert.equal(forbidden.data.error.code, 'forbidden');
  assert.match(forbidden.data.error.message, /restricted to org admins/);

  const loggedOut = await runCli(['agent', 'jobs', 'triage', 'get', 'slack', '--json'], {
    home,
    server: struct.origin(),
  });
  assert.equal(loggedOut.code, 4);
  assert.equal(JSON.parse(loggedOut.lines.at(-1)).error.code, 'auth_required');
});
