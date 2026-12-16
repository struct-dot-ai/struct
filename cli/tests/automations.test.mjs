/** `struct agent automations …` against a local fixture that behaves like Struct's automation routes. */
import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import path from 'node:path';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

let struct;
let home;
let calls;
let agents;
let runs;

const TOKEN = 'at-agent';
const NOW = '2026-10-20T09:00:00Z';
const ID = '3f1c2a4e-5b6d-4e7f-8a9b-0c1d2e3f4a5b';

function agent(overrides = {}) {
  return {
    id: ID,
    enabled: true,
    agentType: 'alert_digest',
    scopes: [],
    deliveryTargets: [{ deliveryType: 'slack', config: { channelId: 'C0OPS' } }],
    cronExpression: '0 9 * * 1',
    timezone: 'Europe/Berlin',
    scheduleDescription: 'Every Monday at 09:00 (Europe/Berlin)',
    nextRunAt: '2026-10-26T08:00:00Z',
    title: 'Weekly alerts',
    instructions: 'Summarize last week',
    createdAt: NOW,
    updatedAt: NOW,
    ...overrides,
  };
}

const refused = (status, code, message) => ({ status, body: { detail: { code, message } } });

/** Like Struct: resolves #names to ids, refuses #secret (private), describes the schedule. */
function struct_like({ deleteFailures = 0 } = {}) {
  let failures = deleteFailures;
  const channelId = (ref) => (ref.startsWith('#') ? `C0${ref.slice(1).toUpperCase()}` : ref);
  const resolve = (body) => {
    for (const t of body.deliveryTargets ?? []) {
      if (t.deliveryType === 'slack' && t.config.channelId === '#secret') {
        return refused(400, 'channel_private', 'That Slack channel is private.');
      }
    }
    if (body.timezone !== undefined && !/^[A-Za-z_]+(\/[A-Za-z_+-]+)*$/.test(body.timezone)) {
      return refused(400, 'invalid_timezone', 'That timezone is not a known IANA timezone.');
    }
    return null;
  };
  struct.state.api = async (request) => {
    calls.push(request);
    const { method, path: url, body, query } = request;
    if (method === 'GET' && request.rawPath === '/api/scheduled-agents/') return { body: agents };
    if (method === 'GET' && url === '/api/scheduled-agents/presets') {
      return {
        body: [
          { id: 'alert_digest', label: 'Alert digest', instructions: 'Digest' },
          { id: 'impact_roundup', label: 'Impact roundup', instructions: 'Roundup' },
        ],
      };
    }
    if (method === 'POST' && request.rawPath === '/api/scheduled-agents/') {
      const refusal = resolve(body);
      if (refusal) return refusal;
      const created = agent({
        id: 'a0000000-0000-4000-8000-000000000001',
        agentType: body.agentType,
        cronExpression: body.cronExpression,
        timezone: body.timezone,
        title: body.title ?? null,
        scopes: (body.scopes ?? []).map((s) => ({
          ...s,
          scopeConfig: { channelId: channelId(s.scopeConfig.channelId) },
        })),
        deliveryTargets: body.deliveryTargets.map((t) =>
          t.deliveryType === 'slack'
            ? { ...t, config: { channelId: channelId(t.config.channelId) } }
            : t
        ),
      });
      agents.push(created);
      return { status: 201, body: created };
    }
    const one = /^\/api\/scheduled-agents\/([^/]+)$/.exec(url);
    const found = one && agents.find((a) => a.id === one[1]);
    const missing = refused(
      404,
      'automation_not_found',
      'No automation with that id in this workspace.'
    );
    if (one && method === 'GET') return found ? { body: found } : missing;
    if (one && method === 'PUT') {
      if (!found) return missing;
      const refusal = resolve(body);
      if (refusal) return refusal;
      Object.assign(found, body);
      if (body.enabled === false) found.nextRunAt = null;
      return { body: found };
    }
    if (one && method === 'DELETE') {
      if (!found) return missing;
      if (failures > 0) {
        failures -= 1;
        return refused(
          503,
          'delete_unavailable',
          'Struct could not delete the automation right now. Try again.'
        );
      }
      agents = agents.filter((a) => a !== found);
      return { body: { deleted: true } };
    }
    const trigger = /^\/api\/scheduled-agents\/([^/]+)\/trigger$/.exec(url);
    if (trigger && method === 'POST') {
      if (trigger[1] === 'b0000000-0000-4000-8000-000000000002') {
        return refused(409, 'run_in_progress', 'A run of this automation is already in progress.');
      }
      return { body: { triggered: true, workflowId: `scheduled-agent-exec-${trigger[1]}` } };
    }
    const history = /^\/api\/scheduled-agents\/([^/]+)\/runs$/.exec(url);
    if (history && method === 'GET') {
      return { body: runs.slice(0, Number(query.get('limit') ?? 10)) };
    }
    return undefined;
  };
}

beforeEach(async () => {
  struct = await startStruct();
  struct.state.envTokens = { [TOKEN]: 't-acme' };
  home = await tempHome();
  calls = [];
  agents = [agent()];
  runs = [
    {
      id: 'r1',
      scheduledAgentId: ID,
      status: 'success',
      output: { slackPermalink: 'https://slack.com/archives/C0OPS/p1', noResult: false },
      errorMessage: null,
      creditsBilled: 3,
      startedAt: '2026-10-19T07:00:00Z',
      completedAt: '2026-10-19T07:02:05Z',
      createdAt: '2026-10-19T07:00:00Z',
    },
    {
      id: 'r2',
      scheduledAgentId: ID,
      status: 'delivery_unavailable',
      output: { unavailableChannelIds: ['C0OPS'], noResult: false },
      errorMessage: 'Skipped: Struct cannot post in the Slack delivery channel.',
      creditsBilled: 0,
      startedAt: '2026-10-12T07:00:00Z',
      completedAt: '2026-10-12T07:00:01Z',
      createdAt: '2026-10-12T07:00:00Z',
    },
  ];
});

afterEach(async () => {
  await struct.close();
  await removeHome(home);
});

async function run(args, { json = true, env = {} } = {}) {
  const output = await runCli(json ? [...args, '--json'] : args, {
    home,
    server: struct.origin(),
    env: { STRUCT_TOKEN: TOKEN, TZ: 'America/New_York', ...env },
  });
  return { ...output, data: json && output.stdout ? JSON.parse(output.lines.at(-1)) : null };
}

const writes = () => calls.filter((call) => call.method !== 'GET');

test('list and show print what the server says, including its next run time', async () => {
  struct_like();
  const listed = await run(['agent', 'automations', 'list']);
  assert.equal(listed.code, 0);
  assert.equal(listed.lines.length, 1);
  assert.equal(listed.data.automations[0].nextRunAt, '2026-10-26T08:00:00Z');

  const text = await run(['agent', 'automations', 'list'], { json: false });
  assert.match(text.stdout, /Weekly alerts {2}\| Every Monday at 09:00 \(Europe\/Berlin\)/);
  assert.match(text.stdout, /next: 2026-10-26T08:00:00Z {2}\| deliver: slack:C0OPS/);

  const shown = await run(['agent', 'automations', 'show', ID], { json: false });
  assert.equal(shown.code, 0);
  assert.match(shown.stdout, /timezone: {2}Europe\/Berlin/);
  assert.match(shown.stdout, /next run: {2}2026-10-26T08:00:00Z/);
  assert.match(shown.stdout, /Summarize last week/);
});

test('show prints the task a legacy row runs: instructions, else customPrompt, else taskPrompt', async () => {
  agents = [agent({ instructions: null, customPrompt: '', taskPrompt: 'Legacy overnight task' })];
  struct_like();
  const shown = await run(['agent', 'automations', 'show', ID], { json: false });
  assert.equal(shown.code, 0);
  assert.match(
    shown.stdout,
    /instructions:\n {2}Legacy overnight task|instructions:\n.*Legacy overnight task/
  );

  agents = [
    agent({ instructions: '', customPrompt: 'Focus on checkout', taskPrompt: 'Older task' }),
  ];
  struct_like();
  const preferred = await run(['agent', 'automations', 'show', ID], { json: false });
  assert.match(preferred.stdout, /Focus on checkout/);
  assert.doesNotMatch(preferred.stdout, /Older task/);
});

test('runs pass --limit and show status, duration and the Slack link', async () => {
  struct_like();
  const { code, data } = await run(['agent', 'automations', 'runs', ID, '--limit', '1']);
  assert.equal(code, 0);
  assert.equal(calls.at(-1).query.get('limit'), '1');
  assert.deepEqual(
    data.runs.map((r) => r.id),
    ['r1']
  );

  const text = await run(['agent', 'automations', 'runs', ID], { json: false });
  assert.match(text.stdout, /success {15}2m 5s {2}https:\/\/slack\.com\/archives\/C0OPS\/p1/);
  assert.match(text.stdout, /delivery_unavailable {2}1s {2}Skipped/);

  const bad = await run(['agent', 'automations', 'runs', ID, '--limit', '0']);
  assert.equal(bad.code, 2);
});

test('presets lists the server presets', async () => {
  struct_like();
  const text = await run(['agent', 'automations', 'presets'], { json: false });
  assert.equal(text.code, 0);
  assert.match(text.stdout, /^alert_digest {2}Alert digest$/m);
});

test('create sends the cron, the machine timezone, typed channels and email', async () => {
  struct_like();
  const task = path.join(home, 'task.md');
  await writeFile(task, 'Post the overnight incidents.\n');
  const { code, data } = await run([
    'agent',
    'automations',
    'create',
    '--title',
    'Overnight',
    '--instructions-file',
    task,
    '--source',
    'slack:#incidents',
    '--deliver-slack',
    '#ops',
    '--deliver-email',
    'oncall@acme.com, lead@acme.com',
    '--email-subject',
    'Overnight digest',
    '--weekly',
    'fri@17:30',
  ]);
  assert.equal(code, 0, JSON.stringify(data));
  assert.deepEqual(writes().at(-1).body, {
    agentType: 'custom',
    cronExpression: '30 17 * * 5',
    timezone: 'America/New_York',
    deliveryTargets: [
      { deliveryType: 'slack', config: { channelId: '#ops' } },
      {
        deliveryType: 'email',
        config: { to: ['oncall@acme.com', 'lead@acme.com'], subject: 'Overnight digest' },
      },
    ],
    scopes: [{ sourceType: 'slack', scopeConfig: { channelId: '#incidents' } }],
    instructions: 'Post the overnight incidents.\n',
    title: 'Overnight',
  });
  // The server resolved the names; the CLI shows its answer.
  assert.equal(data.deliveryTargets[0].config.channelId, 'C0OPS');
  assert.equal(data.nextRunAt, '2026-10-26T08:00:00Z');
});

test('create from a preset with --daily and an explicit --tz', async () => {
  struct_like();
  const { code } = await run([
    'agent',
    'automations',
    'create',
    '--preset',
    'alert_digest',
    '--deliver-slack',
    'C0OPS',
    '--daily',
    '9:05',
    '--tz',
    'Asia/Kolkata',
  ]);
  assert.equal(code, 0);
  const body = writes().at(-1).body;
  assert.equal(body.agentType, 'alert_digest');
  assert.equal(body.cronExpression, '5 9 * * *');
  assert.equal(body.timezone, 'Asia/Kolkata');
  assert.equal('instructions' in body, false);
  assert.deepEqual(body.scopes, []);
});

test('create refuses missing or conflicting flags before calling Struct', async () => {
  struct_like();
  const cases = [
    ['--preset', 'alert_digest', '--deliver-slack', '#ops'],
    [
      '--preset',
      'alert_digest',
      '--deliver-slack',
      '#ops',
      '--cron',
      '0 9 * * *',
      '--daily',
      '09:00',
    ],
    ['--preset', 'alert_digest', '--deliver-slack', '#ops', '--weekly', 'someday@09:00'],
    ['--preset', 'alert_digest', '--deliver-slack', '#ops', '--daily', '25:00'],
    ['--deliver-slack', '#ops', '--daily', '09:00'],
    ['--preset', 'alert_digest', '--daily', '09:00'],
    [
      '--preset',
      'alert_digest',
      '--daily',
      '09:00',
      '--deliver-slack',
      '#ops',
      '--source',
      'jira:OPS',
    ],
    [
      '--preset',
      'alert_digest',
      '--daily',
      '09:00',
      '--deliver-slack',
      '#ops',
      '--source',
      'slack:#a',
      '--all-sources',
    ],
  ];
  for (const flags of cases) {
    const { code, data } = await run(['agent', 'automations', 'create', ...flags]);
    assert.equal(code, 2, flags.join(' '));
    assert.ok(data.error.code, flags.join(' '));
  }
  assert.deepEqual(writes(), []);
});

test("Struct's typed refusals keep their code and fixed message", async () => {
  struct_like();
  const { code, data } = await run([
    'agent',
    'automations',
    'create',
    '--preset',
    'alert_digest',
    '--deliver-slack',
    '#secret',
    '--daily',
    '09:00',
  ]);
  assert.equal(code, 1);
  assert.deepEqual(data.error, {
    code: 'channel_private',
    message: 'That Slack channel is private.',
  });

  struct.state.api = async () =>
    refused(403, 'plan_required', 'Your Struct plan does not include this feature.');
  const plan = await run(['agent', 'automations', 'list']);
  assert.equal(plan.code, 1);
  assert.equal(plan.data.error.code, 'plan_required');
  assert.match(plan.data.error.message, /not on your workspace's plan/);
});

test('an explicit blank --tz goes to Struct (which refuses it) on create and edit', async () => {
  struct_like();
  for (const tz of ['', '   ']) {
    const created = await run([
      'agent',
      'automations',
      'create',
      '--preset',
      'alert_digest',
      '--deliver-slack',
      '#ops',
      '--daily',
      '09:00',
      '--tz',
      tz,
    ]);
    assert.equal(created.code, 1);
    assert.equal(created.data.error.code, 'invalid_timezone');
    // Not the machine timezone (America/New_York in these tests).
    assert.equal(writes().at(-1).body.timezone, '');

    const edited = await run(['agent', 'automations', 'edit', ID, '--tz', tz]);
    assert.equal(edited.code, 1);
    assert.equal(edited.data.error.code, 'invalid_timezone');
    assert.deepEqual(writes().at(-1).body, { timezone: '' });
  }
  assert.equal(agents.length, 1);
  assert.equal(agents[0].timezone, 'Europe/Berlin');
});

test('edit changes only the named delivery kind and sends --tz only when given', async () => {
  agents = [
    agent({
      deliveryTargets: [
        { deliveryType: 'slack', config: { channelId: 'C0OPS' } },
        { deliveryType: 'email', config: { to: ['old@acme.com'], subject: 'Old' } },
      ],
    }),
  ];
  struct_like();
  const emailOnly = await run(['agent', 'automations', 'edit', ID, '--deliver-email', 'new@acme.com']);
  assert.equal(emailOnly.code, 0);
  assert.deepEqual(writes().at(-1).body, {
    deliveryTargets: [
      { deliveryType: 'slack', config: { channelId: 'C0OPS' } },
      { deliveryType: 'email', config: { to: ['new@acme.com'], subject: 'Old' } },
    ],
  });

  await run(['agent', 'automations', 'edit', ID, '--no-deliver-slack', '--email-subject', 'Fresh']);
  assert.deepEqual(writes().at(-1).body, {
    deliveryTargets: [
      { deliveryType: 'email', config: { to: ['new@acme.com'], subject: 'Fresh' } },
    ],
  });

  await run(['agent', 'automations', 'edit', ID, '--daily', '07:00', '--title', '', '--all-sources']);
  assert.deepEqual(writes().at(-1).body, { title: null, cronExpression: '0 7 * * *', scopes: [] });

  await run(['agent', 'automations', 'edit', ID, '--tz', 'America/Chicago']);
  assert.deepEqual(writes().at(-1).body, { timezone: 'America/Chicago' });

  const nothing = await run(['agent', 'automations', 'edit', ID]);
  assert.equal(nothing.code, 2);
});

test('enable, disable and run', async () => {
  struct_like();
  const off = await run(['agent', 'automations', 'disable', ID]);
  assert.equal(off.code, 0);
  assert.deepEqual(writes().at(-1).body, { enabled: false });
  assert.equal(off.data.nextRunAt, null);

  const on = await run(['agent', 'automations', 'enable', ID]);
  assert.deepEqual(writes().at(-1).body, { enabled: true });
  assert.equal(on.code, 0);

  const started = await run(['agent', 'automations', 'run', ID]);
  assert.equal(started.code, 0);
  assert.deepEqual(started.data, {
    id: ID,
    triggered: true,
    workflowId: `scheduled-agent-exec-${ID}`,
  });

  const busy = await run(['agent', 'automations', 'run', 'b0000000-0000-4000-8000-000000000002']);
  assert.equal(busy.code, 1);
  assert.equal(busy.data.error.code, 'run_in_progress');
});

test('delete needs --yes without a terminal and retries a 503', async () => {
  struct_like({ deleteFailures: 1 });
  const asked = await run(['agent', 'automations', 'delete', ID]);
  assert.equal(asked.code, 2);
  assert.equal(asked.data.error.code, 'prompt_required');
  assert.match(asked.data.error.message, /Its past runs stop showing in Struct\./);
  assert.doesNotMatch(asked.data.error.message, /run history/);
  assert.deepEqual(writes(), []);

  const deleted = await run(['agent', 'automations', 'delete', ID, '--yes']);
  assert.equal(deleted.code, 0);
  assert.deepEqual(deleted.data, { deleted: true, id: ID });
  assert.equal(writes().filter((c) => c.method === 'DELETE').length, 2);

  const gone = await run(['agent', 'automations', 'show', ID]);
  assert.equal(gone.code, 1);
  assert.equal(gone.data.error.code, 'automation_not_found');
});

test('an id that is not an automation id never reaches a URL', async () => {
  struct_like();
  const { code, data } = await run(['agent', 'automations', 'show', '../members']);
  assert.equal(code, 2);
  assert.equal(data.error.code, 'invalid_id');
  assert.deepEqual(calls, []);
});

const TWO_OF_EACH = [
  { deliveryType: 'slack', config: { channelId: 'C0OPS' } },
  { deliveryType: 'email', config: { to: ['a@acme.com'], subject: 'Daily' } },
  { deliveryType: 'slack', config: { channelId: 'C0SRE' } },
  { deliveryType: 'email', config: { to: ['b@acme.com', 'c@acme.com'], subject: null } },
];

test('edit keeps every target of the kinds it does not change (2 Slack + 2 email, made through the API)', async () => {
  agents = [agent({ deliveryTargets: TWO_OF_EACH })];
  struct_like();
  const put = async (...flags) => {
    agents[0].deliveryTargets = TWO_OF_EACH;
    const { code, data } = await run(['agent', 'automations', 'edit', ID, ...flags]);
    assert.equal(code, 0, JSON.stringify(data));
    return writes().at(-1).body.deliveryTargets;
  };

  // --email-subject applies to every email target; both Slack targets stay.
  assert.deepEqual(await put('--email-subject', 'Weekly'), [
    { deliveryType: 'slack', config: { channelId: 'C0OPS' } },
    { deliveryType: 'email', config: { to: ['a@acme.com'], subject: 'Weekly' } },
    { deliveryType: 'slack', config: { channelId: 'C0SRE' } },
    { deliveryType: 'email', config: { to: ['b@acme.com', 'c@acme.com'], subject: 'Weekly' } },
  ]);
  // --email-subject "" clears it on every email target.
  assert.deepEqual(
    (await put('--email-subject', '')).filter((t) => t.deliveryType === 'email'),
    [
      { deliveryType: 'email', config: { to: ['a@acme.com'] } },
      { deliveryType: 'email', config: { to: ['b@acme.com', 'c@acme.com'] } },
    ]
  );
  // --deliver-slack (repeatable, or a comma list) replaces all Slack targets; email stays.
  assert.deepEqual(await put('--deliver-slack', '#ops', '--deliver-slack', '#web, #api'), [
    { deliveryType: 'email', config: { to: ['a@acme.com'], subject: 'Daily' } },
    { deliveryType: 'email', config: { to: ['b@acme.com', 'c@acme.com'], subject: null } },
    { deliveryType: 'slack', config: { channelId: '#ops' } },
    { deliveryType: 'slack', config: { channelId: '#web' } },
    { deliveryType: 'slack', config: { channelId: '#api' } },
  ]);
  // --no-deliver-email removes every email target.
  assert.deepEqual(await put('--no-deliver-email'), [
    { deliveryType: 'slack', config: { channelId: 'C0OPS' } },
    { deliveryType: 'slack', config: { channelId: 'C0SRE' } },
  ]);
  // --deliver-email replaces the email targets with one, keeping the first subject.
  assert.deepEqual(await put('--deliver-email', 'x@acme.com'), [
    { deliveryType: 'slack', config: { channelId: 'C0OPS' } },
    { deliveryType: 'slack', config: { channelId: 'C0SRE' } },
    { deliveryType: 'email', config: { to: ['x@acme.com'], subject: 'Daily' } },
  ]);
});

test('create takes several Slack channels', async () => {
  struct_like();
  const { code } = await run([
    'agent',
    'automations',
    'create',
    '--preset',
    'alert_digest',
    '--deliver-slack',
    '#ops,#sre',
    '--daily',
    '09:00',
  ]);
  assert.equal(code, 0);
  assert.deepEqual(writes().at(-1).body.deliveryTargets, [
    { deliveryType: 'slack', config: { channelId: '#ops' } },
    { deliveryType: 'slack', config: { channelId: '#sre' } },
  ]);
});

test('--weekly and --daily refuse typos instead of guessing', async () => {
  struct_like();
  for (const [flag, value] of [
    ['--weekly', 'mon@09:00@17:00'],
    ['--weekly', 'monsoon@09:00'],
    ['--weekly', 'mon 09:00'],
    ['--weekly', 'mon@9'],
    ['--daily', '09:00x'],
    ['--daily', '9'],
    ['--daily', '09:60'],
    ['--daily', '24:00'],
    ['--daily', '09:00@17:00'],
  ]) {
    const { code, data } = await run([
      'agent',
      'automations',
      'create',
      '--preset',
      'alert_digest',
      '--deliver-slack',
      '#ops',
      flag,
      value,
    ]);
    assert.equal(code, 2, `${flag} ${value}`);
    assert.equal(data.error.code, 'usage_error');
  }
  assert.deepEqual(writes(), []);
  const ok = await run([
    'agent',
    'automations',
    'create',
    '--preset',
    'alert_digest',
    '--deliver-slack',
    '#ops',
    '--weekly',
    'Wednesday@7:05',
  ]);
  assert.equal(ok.code, 0);
  assert.equal(writes().at(-1).body.cronExpression, '5 7 * * 3');
});

test('text output never passes control characters from stored values to the terminal', async () => {
  const esc = '\u001b[2J\u001b[1;1H';
  agents = [
    agent({
      title: `Weekly${esc}`,
      scopes: [{ sourceType: 'jira', scopeConfig: { projectKey: `OPS${esc}` } }],
      deliveryTargets: [
        { deliveryType: 'email', config: { to: [`a@acme.com${esc}`], subject: `Hi${esc}` } },
      ],
      scheduleDescription: `Every day${esc}`,
      instructions: `Line one${esc}\nLine two`,
    }),
  ];
  runs = [
    { ...runs[0], errorMessage: `boom${esc}`, output: { slackPermalink: `https://x${esc}` } },
  ];
  struct_like();
  for (const args of [
    ['agent', 'automations', 'list'],
    ['agent', 'automations', 'show', ID],
    ['agent', 'automations', 'runs', ID],
  ]) {
    const text = await run(args, { json: false });
    assert.equal(text.code, 0);
    assert.equal(text.stdout.includes('\u001b'), false, args.join(' '));
  }
  const shown = await run(['agent', 'automations', 'show', ID], { json: false });
  assert.match(shown.stdout, /Line one {9}\[2J {2}\[1;1H\nLine two|Line one.*\nLine two/);
  // JSON keeps the stored values as they are.
  const json = await run(['agent', 'automations', 'show', ID]);
  assert.equal(json.data.title, `Weekly${esc}`);
});

test('delete waits past the default timeout for the drain refusal, and never resends a timed-out delete', async () => {
  process.env.NO_PROXY = '127.0.0.1,localhost';
  const { API_CONFIG, TIMEOUTS } = await import('../dist/constants.js');
  const { automationsDeleteCommand } = await import('../dist/commands/automations.js');
  // The server may wait 30 s for a run to drain before it answers; the CLI allows 90 s.
  assert.equal(TIMEOUTS.AUTOMATION_DELETE_MS, 90_000);
  assert.equal(TIMEOUTS.DEFAULT_REQUEST_MS, 30_000);

  // A run that never drains: each delete answers 503 delete_unavailable after the drain wait.
  let deletes = 0;
  struct.state.api = async (request) => {
    calls.push(request);
    if (request.method === 'DELETE' && request.path === `/api/scheduled-agents/${ID}`) {
      deletes += 1;
      await new Promise((resolve) => setTimeout(resolve, 300));
      return refused(
        503,
        'delete_unavailable',
        'Struct could not delete the automation right now. Try again.'
      );
    }
    return undefined;
  };

  const saved = {
    url: API_CONFIG.BASE_URL,
    token: process.env.STRUCT_TOKEN,
    request: TIMEOUTS.DEFAULT_REQUEST_MS,
    del: TIMEOUTS.AUTOMATION_DELETE_MS,
  };
  const log = console.log;
  const error = console.error;
  API_CONFIG.BASE_URL = struct.origin();
  process.env.STRUCT_TOKEN = TOKEN;
  // Scaled down: the drain wait (300 ms) outlasts the default timeout but not the delete's.
  TIMEOUTS.DEFAULT_REQUEST_MS = 100;
  TIMEOUTS.AUTOMATION_DELETE_MS = 3000;
  console.log = () => {};
  console.error = () => {};
  try {
    await assert.rejects(automationsDeleteCommand(ID, { yes: true }), (err) => {
      assert.equal(err.code, 'delete_unavailable');
      assert.match(err.message, /could not delete the automation right now/);
      return true;
    });
    assert.equal(deletes, 3); // the first try and the two retries of the server's 503

    // A delete that outlasts its own timeout is ambiguous: reported once, not resent.
    deletes = 0;
    TIMEOUTS.AUTOMATION_DELETE_MS = 100;
    await assert.rejects(automationsDeleteCommand(ID, { yes: true }), (err) => {
      assert.equal(err.code, 'network_error');
      assert.match(err.message, /Could not reach Struct/);
      return true;
    });
    assert.equal(deletes, 1);
  } finally {
    console.log = log;
    console.error = error;
    API_CONFIG.BASE_URL = saved.url;
    if (saved.token === undefined) delete process.env.STRUCT_TOKEN;
    else process.env.STRUCT_TOKEN = saved.token;
    TIMEOUTS.DEFAULT_REQUEST_MS = saved.request;
    TIMEOUTS.AUTOMATION_DELETE_MS = saved.del;
  }
});

test('delete help does not promise that the run history is deleted', async () => {
  const help = await run(['agent', 'automations', 'delete', '--help'], { json: false });
  assert.equal(help.code, 0);
  assert.match(help.stdout, /Delete an automation; its past runs stop showing in Struct/);
  assert.doesNotMatch(help.stdout, /run history/);
});
