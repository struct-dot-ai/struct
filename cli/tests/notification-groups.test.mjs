/** `struct notification-groups` against a local API fixture (built CLI, no terminal). */
import assert from 'node:assert/strict';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

let struct;
let home;
let calls;

const TOKEN = 'at-agent';
const ID = '11111111-2222-3333-4444-555555555555';

function group(overrides = {}) {
  return {
    id: ID,
    name: 'On-call',
    description: null,
    destinations: [
      { type: 'slack', config: { channel: 'C0ONCALL1' }, repeatIntervalSeconds: null },
      { type: 'slack', config: { channel: 'C0ONCALL2' }, repeatIntervalSeconds: 3600 },
      {
        type: 'webhook',
        config: {
          url: 'https://hooks.acme.dev/********#0123456789abcdef',
          hmac_secret: '********',
        },
        repeatIntervalSeconds: null,
      },
    ],
    monitorCount: 2,
    createdAt: '2026-10-30T00:00:00Z',
    updatedAt: '2026-10-30T00:00:00Z',
    ...overrides,
  };
}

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
  struct.state.featureFlags = ['observability'];
  home = await tempHome();
  calls = [];
});

afterEach(async () => {
  await struct.close();
  await removeHome(home);
});

async function run(args, { json = true, stdin, env = {} } = {}) {
  const output = await runCli(json ? [...args, '--json'] : args, {
    home,
    server: struct.origin(),
    env: { STRUCT_TOKEN: TOKEN, ...env },
    stdin,
  });
  return { ...output, data: json && output.stdout ? JSON.parse(output.lines.at(-1)) : null };
}

test('Cloud mode sends no Slack bot token: channels post as the connected Slack app', async () => {
  const seen = [];
  routes({
    'POST /api/notification-groups/': ({ body }) => {
      seen.push(body);
      return { status: 201, body: group({ name: body.name }) };
    },
  });
  for (const command of ['create', 'update']) {
    const help = await run(['notification-groups', command, '--help'], { json: false });
    assert.doesNotMatch(help.stdout, /slack-bot-token|STRUCT_CLI_SLACK_BOT_TOKEN|botToken/, command);
  }
  const flagged = await run(
    [
      'notification-groups',
      'create',
      '--name',
      'On-call',
      '--channel',
      'C0ONCALL1',
      '--slack-bot-token-file',
      '-',
    ],
    { stdin: 'xoxb-not-sent' }
  );
  assert.equal(flagged.code, 2);
  // The self-hosted mode's variable means nothing here.
  const created = await run(['notification-groups', 'create', '--name', 'On-call', '--channel', 'C0ONCALL1'], {
    env: { STRUCT_CLI_SLACK_BOT_TOKEN: 'xoxb-not-sent' },
  });
  assert.equal(created.code, 0, created.stderr);
  assert.deepEqual(seen, [
    { name: 'On-call', description: null, destinations: [{ type: 'slack', config: { channel: 'C0ONCALL1' } }] },
  ]);
});

test('list prints a row per group with its destinations', async () => {
  routes({ 'GET /api/notification-groups/': () => ({ body: { groups: [group()] } }) });

  const text = await run(['notification-groups', 'list'], { json: false });
  assert.equal(text.code, 0);
  assert.deepEqual(text.stdout.trim().split('\n'), [
    'ID                                    NAME     MONITORS  DESTINATIONS',
    `${ID}  On-call  2         Slack C0ONCALL1; Slack C0ONCALL2; webhook https://hooks.acme.dev/********#0123456789abcdef`,
  ]);

  const json = await run(['notification-groups', 'list']);
  assert.equal(json.lines.length, 1);
  assert.equal(json.data.groups[0].id, ID);
});

test('get says which destinations get reminders, at most 3', async () => {
  routes({ [`GET /api/notification-groups/${ID}`]: () => ({ body: group() }) });

  const text = await run(['notification-groups', 'get', ID], { json: false });
  assert.equal(text.code, 0);
  const lines = text.stdout.trim().split('\n');
  assert.ok(lines.includes('Destination:  Slack C0ONCALL1, no reminders'), text.stdout);
  assert.ok(
    lines.includes('Destination:  Slack C0ONCALL2, reminds every 3600s (at most 3 times)'),
    text.stdout
  );
});

test('create sends the JSON file; update sends only the given fields', async () => {
  const bodies = [];
  routes({
    'POST /api/notification-groups/': ({ body }) => {
      bodies.push(['create', body]);
      return { status: 201, body: group({ name: body.name }) };
    },
    [`PATCH /api/notification-groups/${ID}`]: ({ body }) => {
      bodies.push(['update', body]);
      return { body: group(body) };
    },
  });
  const spec = {
    name: 'On-call',
    destinations: [{ type: 'slack', config: { channel: 'C0ONCALL1' } }],
  };

  const created = await run(['notification-groups', 'create', '--file', '-'], {
    json: false,
    stdin: JSON.stringify(spec),
  });
  assert.equal(created.code, 0);
  assert.equal(created.stdout.trim(), `Created notification group "On-call" (${ID}).`);

  const updated = await run(['notification-groups', 'update', ID, '--file', '-'], {
    stdin: '{"name": "Payments on-call"}',
  });
  assert.equal(updated.data.name, 'Payments on-call');
  assert.deepEqual(bodies, [
    ['create', spec],
    ['update', { name: 'Payments on-call' }],
  ]);
});

test('flags search, create and edit groups without a JSON file', async () => {
  const seen = [];
  routes({
    'GET /api/notification-groups/': ({ query }) => {
      seen.push(['list', Object.fromEntries(query)]);
      return { body: { groups: [group()] } };
    },
    [`GET /api/notification-groups/${ID}`]: () => ({ body: group() }),
    'POST /api/notification-groups/': ({ body }) => {
      seen.push(['create', body]);
      return { status: 201, body: group({ name: body.name }) };
    },
    [`PATCH /api/notification-groups/${ID}`]: ({ body }) => {
      seen.push(['update', body]);
      return { body: group(body) };
    },
  });

  assert.equal((await run(['notification-groups', 'list', '--query', ' pay '])).code, 0);
  const created = await run([
    'notification-groups',
    'create',
    '--name',
    'On-call',
    '--channel',
    'C0ONCALL1',
    '--channel',
    'C0ONCALL2',
    '--repeat',
    '1h',
  ]);
  assert.equal(created.code, 0);
  const updated = await run([
    'notification-groups',
    'update',
    ID,
    '--add-channel',
    'C0NEW0001',
    '--remove-channel',
    'C0ONCALL2',
    '--repeat',
    '30m',
  ]);
  assert.equal(updated.code, 0);

  const missing = await run(['notification-groups', 'update', ID, '--remove-channel', 'C0NOTHERE']);
  assert.equal(missing.code, 1);
  assert.equal(missing.data.error.code, 'channel_not_in_group');
  const both = await run(['notification-groups', 'create', '--name', 'x', '--file', '-'], {
    stdin: '{}',
  });
  assert.equal(both.code, 2);
  for (const interval of ['2d', '0m', '0h']) {
    const badRepeat = await run([
      'notification-groups',
      'update',
      ID,
      '--add-channel',
      'C0NEW0001',
      '--repeat',
      interval,
    ]);
    assert.equal(badRepeat.code, 2, interval);
    assert.equal(badRepeat.data.error.code, 'invalid_repeat', interval);
  }
  const repeatAlone = await run(['notification-groups', 'update', ID, '--repeat', '1h']);
  assert.equal(repeatAlone.code, 2);
  assert.equal(repeatAlone.data.error.code, 'usage_error');

  const [slack, , webhook] = group().destinations;
  assert.deepEqual(seen, [
    ['list', { query: 'pay' }],
    [
      'create',
      {
        name: 'On-call',
        description: null,
        destinations: [
          { type: 'slack', config: { channel: 'C0ONCALL1' }, repeatIntervalSeconds: 3600 },
          { type: 'slack', config: { channel: 'C0ONCALL2' }, repeatIntervalSeconds: 3600 },
        ],
      },
    ],
    // The masked webhook goes back as read; the server keeps its saved values. The read's
    // updatedAt goes too, so a change someone made since is never overwritten.
    [
      'update',
      {
        destinations: [
          slack,
          webhook,
          { type: 'slack', config: { channel: 'C0NEW0001' }, repeatIntervalSeconds: 1800 },
        ],
        expectedUpdatedAt: group().updatedAt,
      },
    ],
  ]);
});

test('iMessage flags add and remove recipients; imessage-recipients lists who can be named', async () => {
  const seen = [];
  const saved = group({
    destinations: [
      { type: 'slack', config: { channel: 'C0ONCALL1' }, repeatIntervalSeconds: null },
      {
        type: 'imessage',
        config: {
          user_id: 'u-alice',
          email: 'alice@acme.dev',
          label: 'Alice Smith',
          investigate: true,
        },
        repeatIntervalSeconds: 3600,
      },
    ],
  });
  routes({
    'GET /api/imessage/recipients': () => ({
      body: {
        enabled: true,
        people: [
          { userId: 'u-alice', email: 'alice@acme.dev', name: 'Alice Smith', connected: true },
          { userId: 'u-bob', email: 'bob@acme.dev', name: null, connected: false },
        ],
        chats: [{ chatId: 'chat-1', name: 'Checkout on-call', members: ['Alice', 'Bob'], active: true }],
      },
    }),
    [`GET /api/notification-groups/${ID}`]: () => ({ body: saved }),
    'POST /api/notification-groups/': ({ body }) => {
      seen.push(['create', body]);
      return { status: 201, body: group({ name: body.name }) };
    },
    [`PATCH /api/notification-groups/${ID}`]: ({ body }) => {
      seen.push(['update', body]);
      return { body: group(body) };
    },
  });

  const listed = await run(['notification-groups', 'imessage-recipients'], { json: false });
  assert.equal(listed.code, 0);
  assert.match(listed.stdout, /u-alice\s+Alice Smith\s+alice@acme\.dev\s+connected/);
  assert.match(listed.stdout, /u-bob\s+bob@acme\.dev\s+not connected/);
  assert.match(listed.stdout, /chat-1\s+Checkout on-call\s+Alice, Bob\s+active/);
  const shown = await run(['notification-groups', 'get', ID], { json: false });
  assert.match(
    shown.stdout,
    /Destination: {2}iMessage Alice Smith \(person, looks into it\), reminds every 3600s \(at most 3 times\)/
  );

  const created = await run([
    'notification-groups',
    'create',
    '--name',
    'Pager',
    '--imessage',
    'Alice@Acme.dev',
    '--imessage',
    'alice@acme.dev', // the same person twice: sent once
    '--imessage-chat',
    'chat-1',
    '--investigate',
    '--repeat',
    '1h',
  ]);
  assert.equal(created.code, 0);
  const updated = await run([
    'notification-groups',
    'update',
    ID,
    '--add-imessage',
    'u-bob',
    '--add-imessage',
    'u-bob', // added twice: sent once
    '--remove-imessage',
    'ALICE@acme.dev',
  ]);
  assert.equal(updated.code, 0);
  const missing = await run(['notification-groups', 'update', ID, '--remove-imessage', 'carol@acme.dev']);
  assert.equal(missing.code, 1);
  assert.equal(missing.data.error.code, 'recipient_not_in_group');
  const lonely = await run([
    'notification-groups',
    'create',
    '--name',
    'x',
    '--channel',
    'C0ONCALL1',
    '--investigate',
  ]);
  assert.equal(lonely.code, 2);

  assert.deepEqual(seen, [
    [
      'create',
      {
        name: 'Pager',
        description: null,
        destinations: [
          {
            type: 'imessage',
            config: { email: 'alice@acme.dev', investigate: true },
            repeatIntervalSeconds: 3600,
          },
          { type: 'imessage', config: { chat_id: 'chat-1', investigate: true }, repeatIntervalSeconds: 3600 },
        ],
      },
    ],
    // Alice goes (named by her email, any case); Bob joins with the default setting and interval.
    [
      'update',
      {
        destinations: [
          saved.destinations[0],
          { type: 'imessage', config: { user_id: 'u-bob', investigate: false } },
        ],
        expectedUpdatedAt: saved.updatedAt,
      },
    ],
  ]);
});

test('a channel edit that lost a race is refused, not applied over the other change', async () => {
  routes({
    [`GET /api/notification-groups/${ID}`]: () => ({ body: group() }),
    [`PATCH /api/notification-groups/${ID}`]: () => ({
      status: 409,
      body: { detail: { code: 'group_changed', message: 'This notification group changed.' } },
    }),
  });

  const raced = await run(['notification-groups', 'update', ID, '--add-channel', 'C0NEW0001']);
  assert.equal(raced.code, 1);
  assert.equal(raced.data.error.code, 'group_changed');
  assert.match(raced.data.error.message, /changed since this command read it; nothing was saved/);
});

const DANA = '+14155550100';
const SAM = '+14155550199';

function pagerGroup(overrides = {}) {
  const [slack, , webhook] = group().destinations;
  return group({
    name: 'Pager',
    destinations: [
      slack,
      { type: 'sms', config: { numbers: [DANA] }, repeatIntervalSeconds: 1800 },
      webhook,
    ],
    ...overrides,
  });
}

test('SMS flags build a group; get and list show them', async () => {
  const seen = [];
  routes({
    'GET /api/notification-groups/': () => ({ body: { groups: [pagerGroup()] } }),
    [`GET /api/notification-groups/${ID}`]: () => ({ body: pagerGroup() }),
    'POST /api/notification-groups/': ({ body }) => {
      seen.push(body);
      return { status: 201, body: pagerGroup({ name: body.name }) };
    },
  });

  const created = await run([
    'notification-groups',
    'create',
    '--name',
    'Pager',
    '--channel',
    'C0ONCALL1',
    '--sms',
    DANA,
    '--sms',
    ` ${SAM}`,
    '--sms',
    DANA,
    '--repeat',
    '1h',
  ]);
  assert.equal(created.code, 0);
  assert.equal(
    (await run(['notification-groups', 'create', '--name', 'Text', '--sms', DANA])).code,
    0
  );

  assert.deepEqual(seen, [
    {
      name: 'Pager',
      description: null,
      destinations: [
        { type: 'slack', config: { channel: 'C0ONCALL1' }, repeatIntervalSeconds: 3600 },
        { type: 'sms', config: { numbers: [DANA, SAM] }, repeatIntervalSeconds: 3600 },
      ],
    },
    {
      name: 'Text',
      description: null,
      destinations: [{ type: 'sms', config: { numbers: [DANA] } }],
    },
  ]);

  const shown = await run(['notification-groups', 'get', ID], { json: false });
  assert.equal(shown.code, 0);
  assert.deepEqual(shown.stdout.trim().split('\n'), [
    `Pager (${ID})`,
    'Monitors:     2',
    'Destination:  Slack C0ONCALL1, no reminders',
    `Destination:  SMS ${DANA}, reminds every 1800s (at most 3 times)`,
    'Destination:  webhook https://hooks.acme.dev/********#0123456789abcdef, no reminders',
  ]);
  const listed = await run(['notification-groups', 'list'], { json: false });
  assert.match(listed.stdout, new RegExp(`Slack C0ONCALL1; SMS \\${DANA}; webhook `));
});

test('SMS edits change only what they name, from a read guarded by updatedAt', async () => {
  const current = pagerGroup();
  const patches = [];
  routes({
    [`GET /api/notification-groups/${ID}`]: () => ({ body: current }),
    [`PATCH /api/notification-groups/${ID}`]: ({ body }) => {
      patches.push(body);
      return { body: current };
    },
  });
  const update = (...flags) => run(['notification-groups', 'update', ID, ...flags]);
  const [slack, sms, webhook] = pagerGroup().destinations;
  const expectedUpdatedAt = current.updatedAt;

  assert.equal((await update('--sms', SAM, '--sms', DANA)).code, 0);
  assert.equal((await update('--sms', SAM, '--repeat', '1h')).code, 0);
  assert.equal((await update('--no-sms')).code, 0);
  assert.deepEqual(patches, [
    // --sms replaces the SMS destination (sent last); without --repeat it keeps the read interval.
    {
      destinations: [slack, webhook, { ...sms, config: { numbers: [SAM, DANA] } }],
      expectedUpdatedAt,
    },
    {
      destinations: [
        slack,
        webhook,
        { ...sms, config: { numbers: [SAM] }, repeatIntervalSeconds: 3600 },
      ],
      expectedUpdatedAt,
    },
    { destinations: [slack, webhook], expectedUpdatedAt },
  ]);

  // Refused before any request: --repeat without the numbers it applies to.
  calls.length = 0;
  assert.equal((await update('--no-sms', '--repeat', '1h')).code, 2);
  assert.equal(calls.length, 0);
});

test("--sms keeps each number's own interval; a new number among differing intervals needs --repeat", async () => {
  const [slack, , webhook] = group().destinations;
  const OTHER = '+14155550123';
  const current = pagerGroup({
    destinations: [
      slack,
      { type: 'sms', config: { numbers: [DANA] }, repeatIntervalSeconds: 1800 },
      { type: 'sms', config: { numbers: [SAM] }, repeatIntervalSeconds: 3600 },
      webhook,
    ],
  });
  const patches = [];
  routes({
    [`GET /api/notification-groups/${ID}`]: () => ({ body: current }),
    [`PATCH /api/notification-groups/${ID}`]: ({ body }) => {
      patches.push(body);
      return { body: current };
    },
  });
  const update = (...flags) => run(['notification-groups', 'update', ID, ...flags]);

  // Both numbers stay at their own intervals: Sam's reminders don't double.
  assert.equal((await update('--sms', DANA, '--sms', SAM)).code, 0);
  assert.deepEqual(patches.at(-1).destinations, [
    slack,
    webhook,
    { type: 'sms', config: { numbers: [DANA] }, repeatIntervalSeconds: 1800 },
    { type: 'sms', config: { numbers: [SAM] }, repeatIntervalSeconds: 3600 },
  ]);
  // A new number can't take "the" interval when there are two: refused after the read, no PATCH.
  calls.length = 0;
  const refused = await update('--sms', DANA, '--sms', OTHER);
  assert.equal(refused.code, 2);
  assert.equal(refused.data.error.code, 'repeat_required');
  assert.deepEqual(
    calls.map((call) => call.method),
    ['GET']
  );
  // With --repeat every listed number gets it.
  assert.equal((await update('--sms', DANA, '--sms', OTHER, '--repeat', '2h')).code, 0);
  assert.deepEqual(patches.at(-1).destinations.at(-1), {
    type: 'sms',
    config: { numbers: [DANA, OTHER] },
    repeatIntervalSeconds: 7200,
  });
});

test("a group save that lists an unverified number prints Struct's refusal", async () => {
  const refusal = {
    code: 'sms_number_not_verified',
    message: '+14155550142 is not a verified number in this workspace.',
  };
  routes({
    'POST /api/notification-groups/': () => ({ status: 400, body: { detail: refusal } }),
  });
  const args = ['notification-groups', 'create', '--name', 'Pager', '--sms', '+14155550142'];

  const json = await run(args);
  assert.equal(json.code, 1);
  assert.deepEqual(json.data.error, refusal);
  const text = await run(args, { json: false });
  assert.equal(text.code, 1);
  assert.match(text.stderr, /\+14155550142 is not a verified number in this workspace\./);
});

test('delete asks first; a group in use keeps the server refusal', async () => {
  routes({
    [`DELETE /api/notification-groups/${ID}`]: () => ({
      status: 409,
      body: { detail: 'Notification group is still used by 1 monitor: checkout-latency.' },
    }),
  });

  const unasked = await run(['notification-groups', 'delete', ID]);
  assert.equal(unasked.code, 2);
  assert.equal(unasked.data.error.code, 'prompt_required');
  assert.equal(calls.length, 0);

  const refused = await run(['notification-groups', 'delete', ID, '--yes']);
  assert.equal(refused.code, 1);
  assert.match(refused.data.error.message, /checkout-latency/);
});

test('a bad id or body is refused before any request', async () => {
  routes({});

  const badId = await run(['notification-groups', 'get', '../x']);
  assert.equal(badId.data.error.code, 'invalid_id');
  const noFile = await run(['notification-groups', 'create']);
  assert.equal(noFile.data.error.code, 'usage_error');
  assert.match(noFile.data.error.message, /with the group as JSON/);
  assert.equal(calls.length, 0);
});

test('create accepts Slack #channel names and test reports per-destination outcomes', async () => {
  routes({
    'POST /api/notification-groups/': ({ body }) => {
      assert.equal(body.destinations[0].config.channel, '#alerts');
      return { status: 201, body: group({ destinations: [{ type: 'slack', config: { channel: 'C0ALERTS1' } }] }) };
    },
    [`POST /api/notification-groups/${ID}/test`]: () => ({
      body: {
        groupId: ID,
        groupName: 'On-call',
        ok: false,
        results: [
          { type: 'slack', target: 'C0ALERTS1', ok: true, error: null, errorCode: null },
          { type: 'webhook', target: 'hooks.acme.dev', ok: false, error: 'HTTP 500', errorCode: 'http_500' },
        ],
      },
    }),
  });

  const created = await run(['notification-groups', 'create', '--name', 'On-call', '--channel', '#alerts']);
  assert.equal(created.code, 0, created.stderr);
  assert.equal(created.data.destinations[0].config.channel, 'C0ALERTS1');

  const testedJson = await run(['notification-groups', 'test', ID]);
  assert.equal(testedJson.code, 0, testedJson.stderr);
  assert.equal(testedJson.data.ok, false);
  assert.equal(testedJson.data.results.length, 2);

  const testedText = await run(['notification-groups', 'test', ID], { json: false });
  assert.equal(testedText.code, 0, testedText.stderr);
  assert.match(testedText.stdout, /1\/2 destination\(s\) delivered/);
  assert.match(testedText.stdout, /hooks\.acme\.dev/);
  assert.equal(calls.filter((c) => c.method === 'POST' && c.path.endsWith('/test')).length, 2);
});

test('usage lists the live monitor IDs and names returned by the group', async () => {
  const monitors = [{ id: 'rule-1', name: 'Checkout alert' }];
  routes({ [`GET /api/notification-groups/${ID}/monitors`]: () => ({ body: { monitors } }) });
  assert.deepEqual((await run(['notification-groups', 'usage', ID])).data, { monitors });
});

test('PagerDuty service flags create/update groups and pagerduty-services lists connected services', async () => {
  routes({
    'GET /api/notification-groups/pagerduty-services': () => ({
      body: {
        connected: true,
        region: 'us',
        services: [{ id: 'PSVC1', name: 'Payments API', htmlUrl: 'https://acme.pagerduty.com/services/PSVC1' }],
      },
    }),
    'POST /api/notification-groups/': ({ body }) => {
      assert.deepEqual(body.destinations, [{ type: 'pagerduty', config: { serviceId: 'PSVC1' } }]);
      return {
        status: 201,
        body: group({
          destinations: [{ type: 'pagerduty', config: { service_id: 'PSVC1', service_name: 'Payments API', region: 'us' } }],
        }),
      };
    },
    [`GET /api/notification-groups/${ID}`]: () => ({
      body: group({
        destinations: [{ type: 'pagerduty', config: { service_id: 'PSVC1', service_name: 'Payments API', region: 'us' } }],
      }),
    }),
    [`PATCH /api/notification-groups/${ID}`]: ({ body }) => {
      assert.deepEqual(body.destinations, [{ type: 'pagerduty', config: { serviceId: 'PSVC2' } }]);
      return {
        body: group({
          destinations: [{ type: 'pagerduty', config: { service_id: 'PSVC2', service_name: 'Checkout API', region: 'us' } }],
        }),
      };
    },
  });

  const listed = await run(['notification-groups', 'pagerduty-services']);
  assert.equal(listed.code, 0, listed.stderr);
  assert.equal(listed.data.connected, true);
  assert.equal(listed.data.services[0].id, 'PSVC1');

  const created = await run(['notification-groups', 'create', '--name', 'On-call', '--pagerduty-service', 'PSVC1']);
  assert.equal(created.code, 0, created.stderr);

  const shown = await run(['notification-groups', 'get', ID], { json: false });
  assert.equal(shown.code, 0, shown.stderr);
  assert.match(shown.stdout, /PagerDuty Payments API/);

  const updated = await run([
    'notification-groups',
    'update',
    ID,
    '--add-pagerduty-service',
    'PSVC2',
    '--remove-pagerduty-service',
    'PSVC1',
  ]);
  assert.equal(updated.code, 0, updated.stderr);
});
