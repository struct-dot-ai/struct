/** Auto Monitors and deploy-signal commands against a local API fixture (built CLI, no terminal). */
import assert from 'node:assert/strict';
import { afterEach, beforeEach, test } from 'node:test';
import { loginApproving, removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

let struct;
let home;
let calls;

const TOKEN = 'at-agent';

function settings(overrides = {}) {
  return {
    enabled: false,
    githubEnvironment: 'production',
    triggerSource: 'github',
    providersConnected: { datadog: true, aws: true, sentry: false },
    providers: { aws: { enabled: false } },
    monitoredChannels: [{ channelId: 'C0ALERTS1', name: 'prod-alerts', isPrivate: false }],
    monitoredChannelsOwned: true,
    routingDefaultChannelId: 'C0ALERTS1',
    routingDescriptions: { C0ALERTS1: 'Payments' },
    ...overrides,
  };
}

function signal(overrides = {}) {
  return {
    source: 'github_workflow',
    environment: 'production',
    workflow: { path: '.github/workflows/deploy.yml', name: 'Deploy', id: 2 },
    webhook: {
      repository: 'acme/api',
      hookId: 42,
      events: ['workflow_run'],
      provisionStatus: 'created',
      canAutoCreate: true,
      credentialsExist: true,
    },
    githubConnected: true,
    ready: true,
    detail: null,
    ...overrides,
  };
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

test('providers enable/disable and settings set <provider> send only that provider and field', async () => {
  const bodies = [];
  routes({
    'PATCH /api/managed-monitors/settings/providers': ({ body }) => {
      bodies.push(body);
      return { body: settings({ providers: { aws: { enabled: false, ...body.aws } } }) };
    },
  });
  const disabled = await run(['agent', 'jobs', 'monitoring', 'providers', 'disable', 'aws']);
  assert.equal(disabled.code, 0);
  assert.equal(disabled.data.enabled, false);
  const enabled = await run(['agent', 'jobs', 'monitoring', 'providers', 'enable', 'aws'], { json: false });
  assert.match(enabled.stdout, /aws runs automatically\./);
  const groups = await run(['agent', 'jobs', 'monitoring', 'settings', 'set', 'aws', '--log-groups', 'g1, g2,'], {
    json: false,
  });
  assert.equal(groups.code, 0);
  assert.match(groups.stdout, /AWS baselines read from: g1, g2\./);
  // Clearing says what changed, without claiming AWS is not ready (a Prometheus workspace can still serve).
  const cleared = await run(['agent', 'jobs', 'monitoring', 'settings', 'set', 'aws', '--log-groups', ''], {
    json: false,
  });
  assert.equal(cleared.code, 0);
  assert.match(cleared.stdout, /^AWS log groups cleared\.$/m);
  assert.doesNotMatch(cleared.stdout, /not ready/);
  assert.deepEqual(bodies, [
    { aws: { enabled: false } },
    { aws: { enabled: true } },
    { aws: { logGroupNames: ['g1', 'g2'] } },
    { aws: { logGroupNames: [] } },
  ]);
  // Usage errors, before anything is sent.
  for (const args of [
    ['agent', 'jobs', 'monitoring', 'providers', 'disable', 'nope'],
    ['agent', 'jobs', 'monitoring', 'settings', 'set', 'aws'],
    ['agent', 'jobs', 'monitoring', 'settings', 'set', 'azure', '--log-groups', 'g1'],
    ['agent', 'jobs', 'monitoring', 'settings', 'set', '--log-groups', 'g1'],
    ['agent', 'jobs', 'monitoring', 'settings', 'set', 'aws', '--environment', 'prod', '--log-groups', 'g'],
  ]) {
    const refused = await run(args);
    assert.equal(refused.code, 2, args.join(' '));
  }
  assert.equal(bodies.length, 4);
});

test('settings set gcp --log-filter saves only the Cloud Logging filter; gcloud is accepted for gcp', async () => {
  const bodies = [];
  routes({
    'PATCH /api/managed-monitors/settings/providers': ({ body }) => {
      bodies.push(body);
      return { body: settings({ providers: { gcp: { ...body.gcp } } }) };
    },
  });
  const filter = 'resource.type="cloud_run_revision" AND resource.labels.service_name="api"';
  const saved = await run(
    ['agent', 'jobs', 'monitoring', 'settings', 'set', 'gcp', '--log-filter', filter],
    {
      json: false,
    }
  );
  assert.equal(saved.code, 0, saved.stderr);
  assert.match(
    saved.stdout,
    /telemetry overview now reads only logs matching: resource\.type="cloud_run_revision"/
  );
  assert.match(saved.stdout, /probes and charts do not apply it yet/);
  const cleared = await run(['agent', 'jobs', 'monitoring', 'settings', 'set', 'gcloud', '--log-filter', ' ']);
  assert.equal(cleared.code, 0);
  const optedOut = await run(['agent', 'jobs', 'monitoring', 'providers', 'disable', 'gcloud']);
  assert.equal(optedOut.code, 0);
  assert.equal(optedOut.data.provider, 'gcp');
  assert.deepEqual(bodies, [
    { gcp: { logFilterScope: filter } },
    { gcp: { logFilterScope: null } },
    { gcp: { enabled: false } },
  ]);
  for (const args of [
    ['agent', 'jobs', 'monitoring', 'settings', 'set', 'gcp'],
    ['agent', 'jobs', 'monitoring', 'settings', 'set', 'aws', '--log-filter', 'x'],
    ['agent', 'jobs', 'monitoring', 'settings', 'set', '--log-filter', 'x'],
  ]) {
    const refused = await run(args);
    assert.equal(refused.code, 2, args.join(' '));
  }
  assert.equal(bodies.length, 3);
});

test('check waits for a slow provider check (the connection-test timeout) and sends it once', async () => {
  process.env.NO_PROXY = '127.0.0.1,localhost';
  const { API_CONFIG, TIMEOUTS } = await import('../dist/constants.js');
  const { automonitorsCheckCommand } = await import('../dist/commands/automonitors.js');
  let checks = 0;
  routes({
    'POST /api/managed-monitors/providers/grafana/check': async () => {
      checks += 1;
      await new Promise((resolve) => setTimeout(resolve, 400));
      return {
        body: {
          provider: 'grafana',
          ok: true,
          summary: 'ready',
          checks: [],
          checkedAt: '2026-10-20T12:00:00Z',
        },
      };
    },
  });
  const saved = {
    url: API_CONFIG.BASE_URL,
    token: process.env.STRUCT_TOKEN,
    request: TIMEOUTS.DEFAULT_REQUEST_MS,
    test: TIMEOUTS.CONNECTION_TEST_MS,
  };
  const log = console.log;
  API_CONFIG.BASE_URL = struct.origin();
  process.env.STRUCT_TOKEN = TOKEN;
  // The ordinary request timeout is shorter than the check; the connection-test timeout is not.
  TIMEOUTS.DEFAULT_REQUEST_MS = 100;
  TIMEOUTS.CONNECTION_TEST_MS = 3000;
  console.log = () => {};
  try {
    await automonitorsCheckCommand('grafana');
    assert.equal(checks, 1);
    // Past the connection-test timeout it fails once; the whole check is never repeated.
    TIMEOUTS.CONNECTION_TEST_MS = 100;
    await assert.rejects(automonitorsCheckCommand('grafana'));
    assert.equal(checks, 2);
  } finally {
    console.log = log;
    API_CONFIG.BASE_URL = saved.url;
    if (saved.token === undefined) delete process.env.STRUCT_TOKEN;
    else process.env.STRUCT_TOKEN = saved.token;
    TIMEOUTS.DEFAULT_REQUEST_MS = saved.request;
    TIMEOUTS.CONNECTION_TEST_MS = saved.test;
  }
});

test('check <provider> prints the live access check with its grant command', async () => {
  routes({
    'POST /api/managed-monitors/providers/aws/check': () => ({
      body: {
        providerKey: 'aws',
        ok: false,
        summary: 'missing permissions: cloudwatch:PutMetricAlarm',
        checks: [
          { key: 'connection', label: 'Connection', ok: true, detail: '' },
          { key: 'monitor_write', label: 'Manage monitoring', ok: false, detail: '' },
        ],
        grantInstructions: 'aws iam put-role-policy …',
        checkedAt: '2026-10-20T12:00:00Z',
      },
    }),
  });
  const human = await run(['agent', 'jobs', 'monitoring', 'check', 'aws'], { json: false });
  assert.equal(human.code, 0);
  assert.match(human.stdout, /NOT READY: aws\. missing permissions/);
  assert.match(human.stdout, /Manage monitoring: FAILED/);
  assert.match(human.stdout, /aws iam put-role-policy/);
  const { data } = await run(['agent', 'jobs', 'monitoring', 'check', 'aws']);
  assert.equal(data.ok, false);
});

test('settings get prints the settings as one JSON line, and a summary for people', async () => {
  routes({ 'GET /api/managed-monitors/settings': () => ({ body: settings() }) });

  const { code, data, lines } = await run(['agent', 'jobs', 'monitoring', 'settings', 'get']);
  assert.equal(code, 0);
  assert.equal(lines.length, 1);
  assert.equal(data.triggerSource, 'github');
  assert.equal(calls[0].grant.workspace, 't-acme');

  const human = await run(['agent', 'jobs', 'monitoring', 'settings', 'get'], { json: false });
  assert.equal(human.code, 0);
  assert.match(human.stdout, /Auto Monitors: off/);
  assert.match(human.stdout, /Deploys: GitHub deployments \(environment production\)/);
  assert.match(human.stdout, /Alert channels: #prod-alerts \(default\)/);
  assert.match(human.stdout, /Providers: datadog, aws \(opted out\)/);
});

test('settings set saves the environment, then adds the alert channel as the default', async () => {
  routes({
    'PUT /api/managed-monitors/settings': ({ body }) => ({
      body: settings({ githubEnvironment: body.githubEnvironment }),
    }),
    'POST /api/managed-monitors/channels': ({ body }) => ({
      body: {
        channel: { channelId: 'C0OPS0001', name: 'ops', isPrivate: false },
        changed: true,
        botJoined: true,
        isDefault: body.makeDefault,
        settings: settings({ githubEnvironment: 'staging', routingDefaultChannelId: 'C0OPS0001' }),
      },
    }),
  });

  const { code, data, stderr } = await run([
    'agent',
    'jobs',
    'monitoring',
    'settings',
    'set',
    '--alert-channel',
    '#ops',
    '--environment',
    'staging',
  ]);

  assert.equal(code, 0, stderr);
  assert.deepEqual(
    calls.map((c) => [c.method, c.path, c.body]),
    [
      ['PUT', '/api/managed-monitors/settings', { githubEnvironment: 'staging' }],
      ['POST', '/api/managed-monitors/channels', { channel: '#ops', makeDefault: true }],
    ]
  );
  assert.deepEqual(data.alertChannel, { channelId: 'C0OPS0001', name: 'ops', isPrivate: false });
  assert.equal(data.botJoined, true);
  assert.equal(data.settings.githubEnvironment, 'staging');

  const nothing = await run(['agent', 'jobs', 'monitoring', 'settings', 'set']);
  assert.equal(nothing.code, 2);
  assert.equal(nothing.data.error.code, 'usage_error');
});

test('settings set reports the saved environment when the channel step is refused', async () => {
  routes({
    'PUT /api/managed-monitors/settings': ({ body }) => ({
      body: settings({ githubEnvironment: body.githubEnvironment }),
    }),
    'POST /api/managed-monitors/channels': () => ({
      status: 400,
      body: { detail: { code: 'channel_private', message: '#secret is private.' } },
    }),
  });

  const { code, data } = await run([
    'agent',
    'jobs',
    'monitoring',
    'settings',
    'set',
    '--environment',
    'staging',
    '--alert-channel',
    '#secret',
  ]);
  assert.equal(code, 1);
  assert.deepEqual(data.error, {
    code: 'channel_private',
    message:
      'The environment was saved as staging, but the alert-channel change could not be confirmed: #secret is private.',
  });
  assert.equal(calls.length, 2);

  // With only the channel requested there is nothing partial to report.
  const alone = await run(['agent', 'jobs', 'monitoring', 'settings', 'set', '--alert-channel', '#secret']);
  assert.deepEqual(alone.data.error, { code: 'channel_private', message: '#secret is private.' });
});

test("a partial success keeps the refusal's structured fields", async () => {
  routes({
    'PUT /api/managed-monitors/settings': ({ body }) => ({
      body: settings({ githubEnvironment: body.githubEnvironment }),
    }),
    'POST /api/managed-monitors/channels': () => ({
      status: 403,
      body: {
        code: 'account_not_activated',
        message: 'Not activated',
        bookingUrl: 'https://cal.example/struct-setup',
      },
    }),
  });

  const { code, data } = await run([
    'agent',
    'jobs',
    'monitoring',
    'settings',
    'set',
    '--environment',
    'staging',
    '--alert-channel',
    '#ops',
  ]);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'account_not_activated');
  assert.match(data.error.message, /^The environment was saved as staging/);
  assert.equal(data.error.bookingUrl, 'https://cal.example/struct-setup');
});

/** Saved logins for Acme and DemoCo with Acme selected (no STRUCT_TOKEN). */
async function savedLogins() {
  const opts = { home, server: struct.origin() };
  for (const workspace of ['t-demo', 't-acme']) {
    struct.state.approve = workspace;
    const name = struct.state.workspaces[workspace].name;
    const output = await loginApproving(['--no-browser', '--org', name], opts);
    assert.equal(output.code, 0, output.stderr);
  }
  return {
    run: async (args) => {
      const output = await runCli([...args, '--json'], opts);
      return { ...output, data: output.stdout ? JSON.parse(output.lines.at(-1)) : null };
    },
    switchTo: async (name) => {
      const output = await runCli(['orgs', 'switch', name, '--json'], opts);
      assert.equal(output.code, 0, output.stderr);
    },
  };
}

test('a workspace switch mid-command never sends later writes to the other workspace', async () => {
  const cli = await savedLogins();
  let switched = false;
  const switchOnce = async () => {
    if (!switched) {
      switched = true;
      await cli.switchTo('DemoCo'); // another terminal, while this command is running
    }
  };
  routes({
    'GET /api/managed-monitors/settings': async () => {
      await switchOnce();
      return { body: settings({ enabled: true }) };
    },
    'PUT /api/managed-monitors/settings': async ({ body }) => {
      await switchOnce();
      return { body: settings(body) };
    },
    'POST /api/managed-monitors/channels': () => ({
      body: {
        channel: { channelId: 'C0OPS0001', name: 'ops' },
        changed: true,
        isDefault: true,
        settings: settings(),
      },
    }),
  });

  const set = await cli.run([
    'agent',
    'jobs',
    'monitoring',
    'settings',
    'set',
    '--environment',
    'staging',
    '--alert-channel',
    '#ops',
  ]);
  assert.equal(set.code, 0, set.stderr);
  assert.deepEqual(
    calls.map((c) => [c.method, c.path, c.grant?.workspace]),
    [
      ['PUT', '/api/managed-monitors/settings', 't-acme'],
      ['POST', '/api/managed-monitors/channels', 't-acme'],
    ]
  );

  await cli.switchTo('Acme');
  switched = false;
  calls = [];
  const disabled = await cli.run(['agent', 'jobs', 'monitoring', 'disable', '--yes']);
  assert.equal(disabled.code, 0, disabled.stderr);
  assert.deepEqual(
    calls.map((c) => [c.method, c.grant?.workspace]),
    [
      ['GET', 't-acme'],
      ['PUT', 't-acme'],
    ]
  );
});

test('enable reports warnings in the result and on stderr for people', async () => {
  const enabled = {
    settings: settings({
      enabled: true,
      coverageOnboardingError: 'Coverage backfill did not start.',
    }),
    warnings: ['No Slack channel receives Auto Monitors alerts yet.'],
  };
  routes({ 'POST /api/managed-monitors/enable': () => ({ body: enabled }) });

  const { code, data } = await run(['agent', 'jobs', 'monitoring', 'enable']);
  assert.equal(code, 0);
  assert.equal(data.settings.enabled, true);
  assert.deepEqual(data.warnings, [
    'No Slack channel receives Auto Monitors alerts yet.',
    'Coverage backfill did not start.',
  ]);

  const human = await run(['agent', 'jobs', 'monitoring', 'enable'], { json: false });
  assert.equal(human.stdout.trim(), 'Auto Monitors is on.');
  assert.match(human.stderr, /Warning: No Slack channel/);
});

test('disable needs --yes without a terminal, and is a no-op when already off', async () => {
  let current = settings({ enabled: true });
  routes({
    'GET /api/managed-monitors/settings': () => ({ body: current }),
    'PUT /api/managed-monitors/settings': ({ body }) => {
      current = { ...current, ...body };
      return { body: current };
    },
  });

  const refused = await run(['agent', 'jobs', 'monitoring', 'disable']);
  assert.equal(refused.code, 2);
  assert.equal(refused.data.error.code, 'confirmation_required');
  assert.equal(calls.filter((c) => c.method === 'PUT').length, 0);

  const confirmed = await run(['agent', 'jobs', 'monitoring', 'disable', '--yes']);
  assert.equal(confirmed.code, 0);
  assert.equal(confirmed.data.settings.enabled, false);
  assert.deepEqual(
    calls.filter((c) => c.method === 'PUT').map((c) => c.body),
    [{ enabled: false }]
  );

  const again = await run(['agent', 'jobs', 'monitoring', 'disable']);
  assert.equal(again.code, 0);
  assert.equal(calls.filter((c) => c.method === 'PUT').length, 1);
});

test('channels add, list and remove use the typed channel operations', async () => {
  routes({
    'GET /api/managed-monitors/routing': () => ({
      body: {
        monitoredChannelsOwned: true,
        defaultChannelId: 'C0ALERTS1',
        destinations: [
          {
            channelId: 'C0ALERTS1',
            name: 'prod-alerts',
            isPrivate: false,
            description: 'Payments',
            sensitivity: 2,
          },
        ],
      },
    }),
    'POST /api/managed-monitors/channels': ({ body }) =>
      body.channel === 'G0SECRET1'
        ? {
            status: 400,
            body: {
              detail: {
                code: 'channel_private',
                message: 'G0SECRET1 is private. Invite the Struct bot.',
              },
            },
          }
        : {
            body: {
              channel: { channelId: 'C0OPS0001', name: 'ops' },
              changed: true,
              isDefault: true,
              settings: settings(),
            },
          },
    'DELETE /api/managed-monitors/channels/%23prod-alerts': () => ({
      body: {
        channel: { channelId: 'C0ALERTS1', name: 'prod-alerts' },
        changed: true,
        isDefault: false,
        settings: settings({ monitoredChannels: [] }),
      },
    }),
  });

  const added = await run([
    'agent',
    'jobs',
    'triage',
    'channels',
    'add',
    'C0OPS0001',
    '--default',
    '--description',
    'Ops alerts',
  ]);
  assert.equal(added.code, 0);
  assert.deepEqual(calls.at(-1).body, {
    channel: 'C0OPS0001',
    makeDefault: true,
    description: 'Ops alerts',
  });

  const refused = await run(['agent', 'jobs', 'triage', 'channels', 'add', 'G0SECRET1']);
  assert.equal(refused.code, 1);
  assert.deepEqual(refused.data.error, {
    code: 'channel_private',
    message: 'G0SECRET1 is private. Invite the Struct bot.',
  });

  const listed = await run(['agent', 'jobs', 'triage', 'channels', 'list']);
  assert.deepEqual(listed.data, {
    channels: [
      {
        channelId: 'C0ALERTS1',
        name: 'prod-alerts',
        isPrivate: false,
        isDefault: true,
        description: 'Payments',
        sensitivity: 2,
      },
    ],
    chosen: true,
  });

  const removed = await run(['agent', 'jobs', 'triage', 'channels', 'remove', '#prod-alerts'], {
    json: false,
  });
  assert.equal(removed.code, 0, removed.stderr);
  assert.equal(removed.stdout.trim(), '#prod-alerts no longer receives Auto Monitors alerts.');
});

test('deploys list reads recorded deployments without an Auto Monitors feature lookup', async () => {
  const deployment = {
    id: 'deploy-1',
    repository: 'acme/checkout',
    status: 'success',
    environment: 'staging\n\x1b[31mworker',
    sha: '7654321',
    previousSha: '1234567',
    deployedAt: '2026-11-16T01:00:00Z',
  };
  routes({
    'GET /api/deployments/': () => ({
      body: { deployments: [deployment], hasMore: false, limit: 25, offset: 25 },
    }),
  });
  const response = await run([
    'deploys',
    'list',
    '--repo',
    'acme/checkout',
    '--env',
    'staging',
    '--status',
    'success',
    '--since',
    '2026-11-16',
    '--page',
    '2',
  ]);
  assert.equal(response.code, 0, response.stderr);
  assert.deepEqual(response.data.deployments, [deployment]);
  assert.equal(calls.length, 1);
  assert.equal(calls[0].query.get('repository'), 'acme/checkout');
  assert.equal(calls[0].query.get('environment'), 'staging');
  assert.equal(calls[0].query.get('status'), 'success');
  assert.equal(calls[0].query.get('since'), '2026-11-16T00:00:00.000Z');
  assert.equal(calls[0].query.get('offset'), '25');

  const terminal = await run(['deploys', 'list'], { json: false });
  assert.equal(terminal.code, 0, terminal.stderr);
  assert.equal(terminal.stdout.trim().split('\n').length, 1);
  assert.ok(!terminal.stdout.includes('\x1b'));
});

test('deploys list maps a validation refusal to invalid_request', async () => {
  routes({
    'GET /api/deployments/': () => ({
      status: 422,
      body: { detail: 'since must be at or before until' },
    }),
  });
  const response = await run(['deploys', 'list', '--since', '1h', '--until', '2h']);
  assert.equal(response.code, 1);
  assert.equal(response.data.error.code, 'invalid_request');
  assert.equal(response.data.error.message, 'since must be at or before until');
  assert.equal(calls.length, 1);
});

test('deploys setup maps github, workflow and webhook onto one typed operation', async () => {
  routes({
    'PUT /api/managed-monitors/deploy-signal': ({ body }) => ({
      body:
        body.source === 'custom'
          ? signal({
              source: 'custom',
              workflow: null,
              webhook: null,
              detail: 'Report each deploy with POST /api/deployments and a deploy key.',
            })
          : signal({ source: body.source }),
    }),
  });

  const workflow = await run([
    'deploys',
    'setup',
    'workflow',
    '--workflow',
    '.github/workflows/deploy.yml',
    '--environment',
    'prod',
  ]);
  assert.equal(workflow.code, 0);
  assert.deepEqual(calls.at(-1).body, {
    source: 'github_workflow',
    environment: 'prod',
    workflowPath: '.github/workflows/deploy.yml',
  });
  assert.equal(workflow.data.webhook.provisionStatus, 'created');
  assert.ok(!JSON.stringify(workflow.data).includes('payloadUrl'));

  await run(['deploys', 'setup', 'github']);
  assert.deepEqual(calls.at(-1).body, { source: 'github' });

  const webhook = await run(['deploys', 'setup', 'webhook'], { json: false });
  assert.deepEqual(calls.at(-1).body, { source: 'custom' });
  assert.match(webhook.stdout, /Deploys: deployments API \(webhook\)/);
  assert.match(webhook.stderr, /POST \/api\/deployments/);

  const unknown = await run(['deploys', 'setup', 'gitlab']);
  assert.equal(unknown.code, 2);
});

test('deploys show says what is missing when the webhook needs an org admin', async () => {
  routes({
    'GET /api/managed-monitors/deploy-signal': () => ({
      body: signal({
        ready: false,
        webhook: {
          ...signal().webhook,
          provisionStatus: 'needs_permission',
          credentialsExist: false,
        },
        detail: 'An org admin can finish it by hand in the Struct web app.',
      }),
    }),
  });

  const human = await run(['deploys', 'show'], { json: false });
  assert.equal(human.code, 0);
  assert.match(human.stdout, /Webhook: needs permission on acme\/api/);
  assert.match(human.stdout, /Ready: no/);
  assert.match(human.stderr, /org admin/);
});

test('deploys show says what is wrong with a webhook that exists but does not deliver', async () => {
  const cases = [
    ['inactive', 'not_created', /Webhook: present but inactive on acme\/api/],
    [
      'missing_events',
      'needs_permission',
      /Webhook: present but missing workflow_run events on acme\/api/,
    ],
    ['old_url', 'not_created', /Webhook: present but uses an old URL on acme\/api/],
    ['unverified_secret', 'not_created', /Webhook: present but its signing secret is unverified/],
  ];
  for (const [hookIssue, provisionStatus, line] of cases) {
    routes({
      'GET /api/managed-monitors/deploy-signal': () => ({
        body: signal({
          ready: false,
          webhook: { ...signal().webhook, provisionStatus, hookIssue },
          detail: 'The repository webhook is inactive, so deploys do not reach Struct.',
        }),
      }),
    });

    const human = await run(['deploys', 'show'], { json: false });
    assert.equal(human.code, 0);
    assert.match(human.stdout, line);
    assert.doesNotMatch(human.stdout, /not created/);
  }

  // No hook on GitHub at all keeps the plain status.
  routes({
    'GET /api/managed-monitors/deploy-signal': () => ({
      body: signal({
        ready: false,
        webhook: {
          ...signal().webhook,
          hookId: null,
          provisionStatus: 'not_created',
          hookIssue: null,
        },
      }),
    }),
  });
  const missing = await run(['deploys', 'show'], { json: false });
  assert.match(missing.stdout, /Webhook: not created on acme\/api/);
});

test('workflow and environment lists read the existing typed endpoints', async () => {
  routes({
    'GET /api/settings/github/deployment-workflows': () => ({
      body: {
        workflows: [
          { path: '.github/workflows/ci.yml', name: 'CI' },
          { path: '.github/workflows/deploy.yml', name: 'Deploy', id: 2 },
        ],
        recommendedWorkflowPath: '.github/workflows/deploy.yml',
        selectedWorkflowPath: '.github/workflows/ci.yml',
        repository: 'acme/api',
      },
    }),
    'GET /api/managed-monitors/environments': ({ query }) => ({
      body: { environments: [{ name: `production-${query.get('q')}-${query.get('limit')}` }] },
    }),
  });

  const workflows = await run(['deploys', 'workflows', 'list'], { json: false });
  assert.match(workflows.stdout, /\.github\/workflows\/deploy\.yml {2}Deploy {2}\(recommended\)/);
  assert.match(workflows.stdout, /\.github\/workflows\/ci\.yml {2}CI {2}\(selected\)/);

  const environments = await run([
    'deploys',
    'environments',
    'list',
    '--query',
    'eu',
    '--limit',
    '5',
  ]);
  assert.deepEqual(environments.data.environments, [{ name: 'production-eu-5' }]);

  const badLimit = await run(['deploys', 'environments', 'list', '--limit', '99']);
  assert.equal(badLimit.code, 2);
});

test('environments list keeps to --limit when a search answers more', async () => {
  // A non-blank query uses the server's 50-result cap whatever the limit asked for.
  routes({
    'GET /api/managed-monitors/environments': () => ({
      body: {
        environments: [{ name: 'prod' }, { name: 'prod-eu' }, { name: 'prod-us' }],
      },
    }),
  });

  const json = await run(['deploys', 'environments', 'list', '--query', 'prod', '--limit', '1']);
  assert.equal(json.code, 0);
  assert.deepEqual(json.data.environments, [{ name: 'prod' }]);

  const text = await run(['deploys', 'environments', 'list', '--query', 'prod', '--limit', '2'], {
    json: false,
  });
  assert.equal(text.code, 0);
  assert.deepEqual(text.stdout.trim().split('\n'), ['prod', 'prod-eu']);
});

test('workflows list says GitHub is unavailable instead of listing nothing', async () => {
  routes({
    'GET /api/settings/github/deployment-workflows': () => ({
      status: 502,
      body: {
        detail: {
          code: 'github_unavailable',
          message:
            'Struct could not read the GitHub Actions workflows in acme/api. Try again shortly.',
        },
      },
    }),
  });

  const { code, data } = await run(['deploys', 'workflows', 'list']);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'github_unavailable');
  assert.match(data.error.message, /could not read/);
});

test('workflows list without GitHub says to connect it, like deploys setup', async () => {
  const refusal = {
    status: 400,
    body: {
      detail: {
        code: 'github_not_connected',
        message: 'Connect the Struct GitHub App under Connections first.',
      },
    },
  };
  routes({ 'GET /api/settings/github/deployment-workflows': () => refusal });

  const { code, data } = await run(['deploys', 'workflows', 'list']);
  assert.equal(code, 1);
  assert.deepEqual(data.error, {
    code: 'github_not_connected',
    message: 'Connect the Struct GitHub App under Connections first.',
  });

  const human = await run(['deploys', 'workflows', 'list'], { json: false });
  assert.equal(human.code, 1);
  assert.match(human.stderr, /Connect the Struct GitHub App under Connections first\./);
  assert.doesNotMatch(human.stderr, /OAuth/);
});

test('removing a channel says its routing guidance was kept', async () => {
  routes({
    'DELETE /api/managed-monitors/channels/C0ALERTS1': () => ({
      body: {
        channel: { channelId: 'C0ALERTS1', name: 'prod-alerts', isPrivate: false },
        changed: true,
        isDefault: false,
        guidanceKept: true,
        settings: settings({ monitoredChannels: [] }),
      },
    }),
  });

  const json = await run(['agent', 'jobs', 'triage', 'channels', 'remove', 'C0ALERTS1']);
  assert.equal(json.code, 0);
  assert.equal(json.data.guidanceKept, true);
  assert.equal(json.data.settings.routingDescriptions.C0ALERTS1, 'Payments');

  const human = await run(['agent', 'jobs', 'triage', 'channels', 'remove', 'C0ALERTS1'], { json: false });
  assert.equal(human.code, 0);
  assert.deepEqual(human.stdout.trim().split('\n'), [
    '#prod-alerts no longer receives Auto Monitors alerts.',
    'Its routing guidance was kept: Overwatch still reads it.',
  ]);
});

test('removing a channel that is not an alert channel succeeds with a note', async () => {
  routes({
    'DELETE /api/managed-monitors/channels/%23ops': () => ({
      body: {
        channel: { channelId: 'C0OPS0001', name: 'ops', isPrivate: false },
        changed: false,
        isDefault: false,
        settings: settings(),
      },
    }),
  });

  const json = await run(['agent', 'jobs', 'triage', 'channels', 'remove', '#ops']);
  assert.equal(json.code, 0);
  assert.equal(json.data.changed, false);

  const human = await run(['agent', 'jobs', 'triage', 'channels', 'remove', '#ops'], { json: false });
  assert.equal(human.code, 0);
  assert.equal(human.stdout.trim(), '#ops was not an alert channel.');
});

test('refusals keep stable codes: feature off, not found, forbidden', async () => {
  routes({
    'GET /api/managed-monitors/settings': () => ({ status: 404, body: { detail: 'Not found' } }),
    'POST /api/managed-monitors/enable': () => ({
      status: 403,
      body: { detail: 'Forbidden: connections and setup changes are restricted to org admins' },
    }),
  });

  const off = await run(['agent', 'jobs', 'monitoring', 'settings', 'get']);
  assert.equal(off.code, 1);
  assert.equal(off.data.error.code, 'feature_not_enabled');

  struct.state.featureFlags = ['managed_monitors'];
  const missing = await run(['agent', 'jobs', 'monitoring', 'settings', 'get']);
  assert.equal(missing.data.error.code, 'not_found');

  const forbidden = await run(['agent', 'jobs', 'monitoring', 'enable']);
  assert.equal(forbidden.code, 1);
  assert.deepEqual(forbidden.data.error, {
    code: 'forbidden',
    message: 'Forbidden: connections and setup changes are restricted to org admins',
  });

  const signedOut = await runCli(['agent', 'jobs', 'monitoring', 'settings', 'get', '--json'], {
    home,
    server: struct.origin(),
  });
  assert.equal(signedOut.code, 4);
});

test('azure: saved settings print on one line each, JSON keeps them as saved', async () => {
  const group =
    '/subscriptions/cccccccc-0000-4000-8000-000000000003/resourceGroups/rg-alerts/providers/microsoft.insights/actionGroups/Prod\u2028Alerts';
  routes({
    'PATCH /api/managed-monitors/settings/providers': () => ({
      body: settings({
        providers: { azure: { resourceGroup: 'rg\u001b[2Kalerts', actionGroupId: group } },
      }),
    }),
  });
  const human = await run(
    ['agent', 'jobs', 'monitoring', 'settings', 'set', 'azure', '--resource-group', 'rg-alerts'],
    {
      json: false,
    }
  );
  assert.equal(human.code, 0);
  assert.match(human.stdout, /Resource group: rg \[2Kalerts\n/);
  assert.match(human.stdout, /actionGroups\/Prod Alerts\n/);
  assert.ok(!human.stdout.includes('\u001b') && !human.stdout.includes('\u2028'));
  const json = await run([
    'agent',
    'jobs',
    'monitoring',
    'settings',
    'set',
    'azure',
    '--resource-group',
    'rg-alerts',
  ]);
  assert.equal(json.data.settings.providers.azure.actionGroupId, group);
});

test('azure: opt out, resource group, action group and Application Insights, each sent alone', async () => {
  const group =
    '/subscriptions/cccccccc-0000-4000-8000-000000000003/resourceGroups/rg-alerts/providers/microsoft.insights/actionGroups/alerts';
  const bodies = [];
  let saved = {};
  routes({
    'PATCH /api/managed-monitors/settings/providers': ({ body }) => {
      bodies.push(body);
      saved = { ...saved, ...body.azure };
      return { body: settings({ providers: { azure: saved } }) };
    },
    'POST /api/managed-monitors/providers/azure/check': () => ({
      body: {
        providerKey: 'azure',
        ok: false,
        summary: 'Alert routing is not set up.',
        checks: [{ label: 'Alert routing', ok: false }],
        grantInstructions: 'az role assignment create --assignee … --role "Monitoring Contributor"',
      },
    }),
  });
  assert.equal((await run(['agent', 'jobs', 'monitoring', 'providers', 'disable', 'azure'])).code, 0);
  const set = await run(
    [
      'agent',
      'jobs',
      'monitoring',
      'settings',
      'set',
      'azure',
      '--resource-group',
      'rg-alerts',
      '--action-group-id',
      group,
    ],
    { json: false }
  );
  assert.equal(set.code, 0);
  assert.match(set.stdout, /Resource group: rg-alerts/);
  assert.match(set.stdout, /Action group: \/subscriptions\//);
  const cleared = await run([
    'agent',
    'jobs',
    'monitoring',
    'settings',
    'set',
    'azure',
    '--app-insights-resource-id',
    '',
  ]);
  assert.equal(cleared.code, 0);
  assert.deepEqual(bodies, [
    { azure: { enabled: false } },
    { azure: { resourceGroup: 'rg-alerts', actionGroupId: group } },
    { azure: { appInsightsResourceId: '' } },
  ]);
  const check = await run(['agent', 'jobs', 'monitoring', 'check', 'azure'], { json: false });
  assert.match(check.stdout, /NOT READY: azure\. Alert routing is not set up\./);
  assert.match(check.stdout, /Monitoring Contributor/);
  for (const args of [
    ['agent', 'jobs', 'monitoring', 'settings', 'set', 'azure'],
    ['agent', 'jobs', 'monitoring', 'settings', 'set', 'aws', '--resource-group', 'rg'],
    ['agent', 'jobs', 'monitoring', 'settings', 'set', '--action-group-id', group],
  ]) {
    assert.equal((await run(args)).code, 2, args.join(' '));
  }
  assert.equal(bodies.length, 3);
});

test('channel search shows guidance even when alerts are off', async () => {
  routes({
    'GET /api/managed-monitors/routing': () => ({
      body: {
        eligible: {
          channels: [
            {
              id: 'C0OPS0001',
              name: 'ops',
              alerts: false,
              description: 'Infrastructure',
              sensitivity: 2,
            },
          ],
          nextCursor: 'more',
        },
      },
    }),
  });
  const searched = await run(['agent', 'jobs', 'triage', 'channels', 'search', 'ops'], { json: false });
  assert.equal(searched.code, 0, searched.stderr);
  assert.match(searched.stdout, /#ops +C0OPS0001 +alerts off +sensitivity 2\s+Infrastructure/);
  assert.match(searched.stdout, /Next cursor: more/);
});

test('channel edits, default clearing, preview and monitor reroute use the narrow operations', async () => {
  const saved = [];
  routes({
    'PATCH /api/managed-monitors/channels/C0ALERTS1': ({ body }) => {
      saved.push(body);
      return { body: { channel: { channelId: 'C0ALERTS1', name: 'on-call' } } };
    },
    'PUT /api/managed-monitors/settings': ({ body }) => {
      saved.push(body);
      return { body: settings({ routingDefaultChannelId: null }) };
    },
    'GET /api/managed-monitors/channels/C0ALERTS1/sensitivity-replay': () => ({
      body: {
        level: 3,
        scopedEpisodes: 2,
        notifiedEpisodes: 1,
        alerts: [{ id: 'a', wouldNotify: true }],
      },
    }),
    'PUT /api/managed-monitors/monitors/m1/routing': ({ body }) => {
      saved.push(body);
      return { body: { name: 'Checkout', id: 'm1' } };
    },
  });
  for (const command of [
    ['channels', 'edit', 'C0ALERTS1', '--description', 'Checkouts', '--sensitivity', '3'],
    ['channels', 'clear-default'],
    ['monitors', 'route', 'm1', '--channel', 'C0ALERTS1'],
  ]) {
    const result = await run(['agent', 'jobs', 'triage', ...command]);
    assert.equal(result.code, 0, result.stderr);
  }
  assert.deepEqual(saved, [
    { routingDescription: 'Checkouts', sensitivity: 3 },
    { routingDefaultChannelId: '' },
    { slackChannelId: 'C0ALERTS1' },
  ]);
  const replay = await run(['agent', 'jobs', 'triage', 'channels', 'replay', 'C0ALERTS1', '--level', '3']);
  assert.equal(replay.data.notifiedEpisodes, 1);
  assert.deepEqual(replay.data.alerts, [{ id: 'a', wouldNotify: true }]);
});
