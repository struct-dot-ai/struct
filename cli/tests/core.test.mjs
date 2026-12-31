/**
 * The self-hosted mode against a stand-in Struct server that serves only
 * the observability routes, with the response shapes today's API sends minus anything about
 * workspaces. The built CLI runs as a real process with an isolated HOME and piped stdio.
 */
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdir, readdir, readFile, rm, stat, writeFile } from 'node:fs/promises';
import http from 'node:http';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, tempHome } from './helpers/fixture.mjs';

const cli = fileURLToPath(new URL('../dist/index.js', import.meta.url));
const KEY = 'sk-open-0123456789abcdef0123456789abcdef';
const MONITOR_ID = '11111111-2222-3333-4444-555555555555';
const GROUP_ID = '22222222-3333-4444-5555-666666666666';
const NOW = '2026-12-01T10:00:00Z';

/** Where every route self-hosted mode may call lives; nothing else is ever requested. */
const OBSERVABILITY_PATHS =
  /^\/api\/(telemetry\/(services|query|describe|guide)|monitors(\/.*)?|notification-groups(\/.*)?|ingest-keys(\/.*)?|api-keys(\/.*)?|observations\/.+)$/;

const CONDITION = {
  version: 'struct-condition/1',
  kind: 'monitor',
  queries: [
    {
      name: 'A',
      signal: 'traces',
      filter: "service.name = 'checkout-api'",
      aggregation: 'p95(duration)',
    },
  ],
  window: '5m',
  cadence: '1m',
  detect: { kind: 'threshold', on: 'A', op: '>', value: 1000 },
};

function monitor(overrides = {}) {
  return {
    id: MONITOR_ID,
    name: 'Checkout p95 latency',
    description: null,
    severity: 'warning',
    sourceType: 'condition',
    sourceConfig: { condition: CONDITION, preset: null },
    evaluationWindowSeconds: 300,
    cadenceSeconds: 60,
    threshold: null,
    forSeconds: 0,
    enabled: true,
    silencedUntil: null,
    currentState: 'inactive',
    nextEvalAt: NOW,
    labels: {},
    groupByKeys: [],
    deliveryConfigs: [],
    notificationGroupIds: [],
    noDataBehavior: 'ignore',
    noDataThresholdSeconds: 900,
    health: { state: 'healthy', failedChecksInARow: 0 },
    createdAt: NOW,
    updatedAt: NOW,
    ...overrides,
  };
}

function key(overrides = {}) {
  return {
    id: 'key-1',
    name: 'production SDK',
    description: null,
    prefix: 'pk-01234',
    tokenType: 'ingest_key',
    expiresAt: null,
    createdBy: 'administrator',
    createdAt: NOW,
    updatedAt: NOW,
    ...overrides,
  };
}

const page = (data) => ({
  data,
  pagination: {
    page: 0,
    limit: 20,
    total_items: data.length,
    total_pages: 1,
    has_next: false,
    has_previous: false,
  },
});

const scope = {
  id: 'scope-1',
  serviceName: 'checkout',
  environment: 'production',
  headRevision: 2,
  baselineRevision: 2,
  readyRevision: 2,
};
const compiler = {
  languageVersion: 'sil/1',
  normalizationVersion: 'sil-normalized/1',
  artifactFormat: 'sil-artifact/1',
};
const draft = {
  id: 'draft-1',
  scopeId: scope.id,
  serviceName: scope.serviceName,
  environment: scope.environment,
  target: { kind: 'baseline' },
  expectedTargetRevision: 1,
  operations: [{ kind: 'addObservation', observationId: 'checkout.refund' }],
  definitions: [{ definitionId: 'def-1' }],
  validation: { compiler, validatedAgainstRevision: 1, findings: [] },
};
const receipt = {
  id: 'pub-1',
  draftId: 'draft-1',
  scopeId: scope.id,
  publicationRevision: 2,
  targetRevision: 2,
  publicationStatus: 'published',
};

/**
 * The observability routes of a Struct server, with one installation's state. Each is
 * `[method, path pattern, handler(request, match) → [status, body, headers?]]`.
 */
/** What a hidden value shows as on the open-source server's reads. */
const MASK = '********';

function observabilityRoutes() {
  const groups = new Map();
  // Slack destinations as the open-source server keeps them: each needs its bot token, which no
  // read returns, and a masked token sent back keeps the stored token of the same channel.
  const slackTokens = new Map();
  const saveDestinations = (destinations = []) => {
    for (const [index, entry] of destinations.entries()) {
      if (entry.type !== 'slack') continue;
      const token = entry.config?.botToken ?? entry.config?.bot_token;
      if (token === MASK && !slackTokens.has(entry.config.channel)) {
        return [
          [
            400,
            {
              detail: {
                code: 'slack_token_required',
                message: "A Slack destination's bot token is hidden. Enter the token again.",
              },
            },
          ],
        ];
      }
      if (typeof token !== 'string' || !token.trim()) {
        return [
          [
            422,
            {
              detail: [
                {
                  type: 'value_error',
                  loc: ['body', 'destinations', index],
                  msg: 'Value error, config: botToken: Field required',
                },
              ],
            },
          ],
        ];
      }
    }
    const saved = destinations.map((entry) => {
      if (entry.type !== 'slack') return entry;
      const token = entry.config.botToken ?? entry.config.bot_token;
      if (token !== MASK) slackTokens.set(entry.config.channel, token);
      return { ...entry, config: { channel: entry.config.channel, bot_token: MASK } };
    });
    return [null, saved];
  };
  const group = (body) => ({
    id: GROUP_ID,
    name: body.name,
    description: body.description ?? null,
    destinations: body.destinations ?? [],
    monitorCount: 0,
    createdAt: NOW,
    updatedAt: NOW,
  });
  return [
    // Telemetry
    [
      'GET',
      /^\/api\/telemetry\/services$/,
      () => [
        200,
        {
          truncated: false,
          services: [
            {
              serviceName: 'checkout-api',
              traces: { lastSeenAt: NOW, count: 300 },
              logs: { lastSeenAt: NOW, count: 40 },
              metrics: null,
            },
          ],
        },
      ],
    ],
    [
      'POST',
      /^\/api\/telemetry\/query$/,
      () => [
        200,
        {
          ok: true,
          errors: [],
          result: { rows: [{ group: '', values: { A: 7 } }], ordered: false },
        },
      ],
    ],
    [
      'GET',
      /^\/api\/telemetry\/describe$/,
      () => [200, { signal: 'traces', fields: [{ name: 'service.name' }] }],
    ],
    [
      'GET',
      /^\/api\/telemetry\/guide$/,
      () => [
        200,
        {
          version: 'struct-condition/1',
          guide: 'Query documents name queries.',
          examples: { top_n: 'top routes' },
        },
      ],
    ],
    // Monitors
    [
      'GET',
      /^\/api\/monitors\/templates$/,
      () => [
        200,
        {
          templates: [
            {
              id: 'error_rate',
              displayName: 'Error rate',
              description: 'Share of spans with an error. Fires above the threshold.',
              category: 'reliability',
              paramSchema: {},
              recommendedNoDataBehavior: 'ignore',
              recommendedThreshold: { comparator: 'gt', value: 0.05 },
              recommendedCadenceSeconds: 60,
              recommendedEvaluationWindowSeconds: 300,
              recommendedScopeMode: 'service',
            },
          ],
        },
      ],
    ],
    [
      'GET',
      /^\/api\/monitors\/firings$/,
      () => [
        200,
        {
          firings: [
            {
              id: 'f-1',
              monitorId: MONITOR_ID,
              monitorName: 'Checkout p95 latency',
              state: 'firing',
              startedAt: NOW,
              endedAt: null,
            },
          ],
          hasMore: false,
          limit: 50,
          offset: 0,
        },
      ],
    ],
    ['GET', /^\/api\/monitors\/$/, () => [200, { monitors: [monitor()] }]],
    ['POST', /^\/api\/monitors\/$/, ({ body }) => [201, monitor(body)]],
    ['GET', /^\/api\/monitors\/([^/]+)$/, () => [200, monitor()]],
    ['DELETE', /^\/api\/monitors\/([^/]+)$/, () => [200, { deleted: true }]],
    [
      'POST',
      /^\/api\/monitors\/([^/]+)\/silence$/,
      ({ body }, match) => [
        200,
        {
          id: 's-1',
          monitorId: match[1],
          silencedUntil: body.silencedUntil,
          reason: body.reason ?? null,
          createdAt: NOW,
        },
      ],
    ],
    // Notification groups: Slack channels and webhooks
    ['GET', /^\/api\/notification-groups\/$/, () => [200, { groups: [...groups.values()] }]],
    [
      'POST',
      /^\/api\/notification-groups\/$/,
      ({ body }) => {
        const [refusal, destinations] = saveDestinations(body.destinations);
        if (refusal) return refusal;
        groups.set(GROUP_ID, group({ ...body, destinations }));
        return [201, groups.get(GROUP_ID)];
      },
    ],
    [
      'GET',
      /^\/api\/notification-groups\/([^/]+)$/,
      (_request, match) =>
        groups.has(match[1]) ? [200, groups.get(match[1])] : [404, { detail: 'Group not found' }],
    ],
    [
      'PATCH',
      /^\/api\/notification-groups\/([^/]+)$/,
      ({ body }, match) => {
        const current = groups.get(match[1]);
        if (body.expectedUpdatedAt && body.expectedUpdatedAt !== current.updatedAt) {
          return [409, { detail: { code: 'group_changed', message: 'The group changed.' } }];
        }
        const change = { ...body };
        delete change.expectedUpdatedAt;
        if (change.destinations) {
          const [refusal, destinations] = saveDestinations(change.destinations);
          if (refusal) return refusal;
          change.destinations = destinations;
        }
        groups.set(match[1], { ...current, ...change, updatedAt: '2026-12-01T10:05:00Z' });
        return [200, groups.get(match[1])];
      },
    ],
    [
      'POST',
      /^\/api\/notification-groups\/([^/]+)\/test$/,
      (_request, match) => [
        200,
        {
          groupId: match[1],
          groupName: groups.get(match[1])?.name ?? 'On-call',
          ok: true,
          results: [{ type: 'slack', target: 'C0ONCALL1', ok: true, error: null, errorCode: null }],
        },
      ],
    ],
    [
      'GET',
      /^\/api\/notification-groups\/([^/]+)\/monitors$/,
      () => [200, { monitors: [{ id: MONITOR_ID, name: 'Checkout p95 latency' }] }],
    ],
    [
      'DELETE',
      /^\/api\/notification-groups\/([^/]+)$/,
      (_request, match) => {
        groups.delete(match[1]);
        return [200, { deleted: true }];
      },
    ],
    // Keys
    ['GET', /^\/api\/ingest-keys\/$/, () => [200, page([key({ observationReads: 'every_pair' })])]],
    [
      'POST',
      /^\/api\/ingest-keys\/$/,
      ({ body }) => [
        201,
        { ...key({ name: body.name, observationReads: 'every_pair' }), token: 'pk-new-secret' },
      ],
    ],
    [
      'POST',
      /^\/api\/ingest-keys\/([^/]+)\/observation-grants$/,
      ({ body }) => [201, { ...body, id: 'grant-1', createdAt: NOW }],
    ],
    ['GET', /^\/api\/api-keys\/$/, () => [200, page([])]],
    [
      'POST',
      /^\/api\/api-keys\/$/,
      ({ body }) => [
        201,
        {
          ...key({ id: 'key-2', name: body.name, prefix: 'sk-01234', tokenType: 'api_key' }),
          scopes: body.scopes ?? [],
          token: 'sk-new-secret',
        },
      ],
    ],
    ['DELETE', /^\/api\/api-keys\/([^/]+)$/, () => [200, { revoked: true }]],
    // Observations
    [
      'POST',
      /^\/api\/observations\/validate$/,
      () => [200, { valid: true, observationCount: 1, diagnostics: [], compiler }],
    ],
    ['POST', /^\/api\/observations\/drafts$/, () => [201, draft]],
    [
      'GET',
      /^\/api\/observations\/drafts\/draft-1\/diff$/,
      () => [
        200,
        {
          draftId: 'draft-1',
          comparedToRevision: 1,
          baselineRevision: 1,
          expectedTargetRevision: 1,
          summary: { added: 1, changed: 0, removed: 0 },
          changes: [],
          nextCursor: null,
        },
      ],
    ],
    ['POST', /^\/api\/observations\/drafts\/draft-1\/publish$/, () => [200, receipt]],
    ['GET', /^\/api\/observations\/scopes$/, () => [200, { scopes: [scope] }]],
    ['GET', /^\/api\/observations\/history$/, () => [200, { entries: [], nextCursor: null }]],
    [
      'GET',
      /^\/api\/observations\/scopes\/scope-1\/verify$/,
      () => [
        200,
        {
          scope,
          since: NOW,
          artifactReady: true,
          summary: {
            total: 1,
            delivering: 1,
            unhealthy: 0,
            noDataYet: 0,
            artifactPending: 0,
            stopped: 0,
          },
          processHealthIssues: [],
          observations: [
            {
              observationId: 'checkout.refund',
              enabled: true,
              status: 'delivering',
              traceCount: 0,
              logCount: 12,
              metricsSeen: [],
              metricsTruncated: false,
              lastSeenAt: NOW,
              healthIssues: [],
            },
          ],
          healthTruncated: false,
          truncated: false,
        },
      ],
    ],
  ];
}

/**
 * A stand-in Struct server with only `routes`. Like the real one, a path it does not serve is
 * 404 before any key check, and a route it serves refuses a request without `key` with 401.
 */
async function standIn({ key = KEY, routes = observabilityRoutes() } = {}) {
  const requests = [];
  let accepted = key;
  const server = http.createServer(async (req, res) => {
    const url = new URL(req.url, 'http://stand-in');
    let text = '';
    for await (const chunk of req) text += chunk;
    const request = {
      method: req.method,
      path: url.pathname,
      query: url.searchParams,
      body: text ? JSON.parse(text) : undefined,
      authorization: req.headers.authorization,
    };
    requests.push(request);
    const send = (status, body, headers = {}) => {
      res.writeHead(status, { 'Content-Type': 'application/json', ...headers });
      res.end(JSON.stringify(body));
    };
    const route = routes.find(
      ([method, pattern]) => method === req.method && pattern.test(url.pathname)
    );
    if (!route) return send(404, { detail: 'Not Found' });
    if (req.headers.authorization !== `Bearer ${accepted}`) {
      return send(401, { detail: 'Invalid API key' });
    }
    const [status, body, headers] = route[2](request, url.pathname.match(route[1]));
    return send(status, body, headers);
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return {
    origin: `http://127.0.0.1:${server.address().port}`,
    requests,
    /** Accept another key from now on, as after the old one is revoked. */
    accept: (value) => {
      accepted = value;
    },
    close: async () => {
      server.closeAllConnections();
      await new Promise((resolve) => server.close(resolve));
    },
  };
}

let home;
const servers = [];

beforeEach(async () => {
  home = await tempHome();
});

afterEach(async () => {
  await Promise.all(servers.splice(0).map((server) => server.close()));
  await removeHome(home);
});

async function serve(options) {
  const server = await standIn(options);
  servers.push(server);
  return server;
}

/**
 * Run the self-hosted command tree as a process: no terminal, an isolated HOME and only `env` set; with
 * `umask`, under that umask.
 */
async function run(args, { env = {}, stdin = '', umask } = {}) {
  const childEnv = { ...process.env, HOME: home, NO_COLOR: '1', NO_PROXY: '127.0.0.1,localhost' };
  for (const name of [
    'STRUCT_API_URL',
    'STRUCT_TOKEN',
    'STRUCT_PROMPT_DISABLED',
    'STRUCT_CLI_SLACK_BOT_TOKEN',
  ]) {
    delete childEnv[name];
  }
  Object.assign(childEnv, env, {
    STRUCT_MODE: 'self-hosted',
    STRUCT_TOKEN_MODE: 'self-hosted',
    STRUCT_TOKEN_ORIGIN: env.STRUCT_API_URL,
  });
  delete childEnv.STRUCT_PROFILE;
  if (
    args[0] === 'login' ||
    (!env.STRUCT_API_URL &&
      (await stat(path.join(home, '.struct', 'servers', 'local', 'target.json')).catch(() => null)))
  ) {
    args = ['--profile', 'local', ...args];
  }
  const [command, ...commandArgs] = umask
    ? ['/bin/sh', '-c', `umask ${umask} && exec "$0" "$@"`, process.execPath, cli, ...args]
    : [process.execPath, cli, ...args];
  const child = spawn(command, commandArgs, {
    cwd: home,
    env: childEnv,
    stdio: ['pipe', 'pipe', 'pipe'],
  });
  child.stdin.end(stdin);
  let stdout = '';
  let stderr = '';
  child.stdout.on('data', (chunk) => (stdout += chunk));
  child.stderr.on('data', (chunk) => (stderr += chunk));
  const timer = setTimeout(() => child.kill('SIGKILL'), 20000);
  const [code, signal] = await once(child, 'close');
  clearTimeout(timer);
  assert.equal(signal, null, `the CLI must exit on its own (stderr: ${stderr})`);
  const lines = stdout.split('\n').filter(Boolean);
  let data = null;
  try {
    data = lines.length ? JSON.parse(lines.at(-1)) : null;
  } catch {
    // text output
  }
  return { code, stdout, stderr, lines, data };
}

/** Commander's command names from a help page. */
function commandsIn(help) {
  const lines = help.split('\n');
  const start = lines.findIndex((line) => line.trim() === 'Commands:');
  const names = [];
  for (const line of lines.slice(start + 1)) {
    if (!line.trim()) break;
    const match = /^ {2}(\S+)/.exec(line);
    if (match && match[1] !== 'help') names.push(match[1]);
  }
  return names;
}

test('the self-hosted command tree has only the observability commands, with no organisations', async () => {
  const groups = {
    '': [
      'profile',
      'login',
      'logout',
      'docs',
      'doctor',
      'telemetry',
      'monitors',
      'dashboards',
      'synthetic-monitors',
      'scrape-endpoints',
      'notification-groups',
      'keys',
      'setup',
      'members',
      'observations',
    ],
    setup: ['admin'],
    members: ['list', 'invite', 'invites', 'set-role', 'remove', 'reset-password'],
    telemetry: ['services', 'query', 'describe', 'guide', 'span', 'log'],
    monitors: [
      'list',
      'get',
      'templates',
      'preview',
      'create',
      'update',
      'delete',
      'silence',
      'unsilence',
      'firings',
      'resolve',
      'chart',
    ],
    dashboards: ['list', 'get', 'create', 'update', 'delete', 'restore'],
    'synthetic-monitors': [
      'list', 'get', 'clear-notify', 'test', 'add', 'update', 'enable', 'disable', 'run', 'remove',
    ],
    'scrape-endpoints': ['presets', 'list', 'test', 'add', 'enable', 'disable', 'remove'],
    'notification-groups': ['list', 'usage', 'get', 'create', 'update', 'test', 'delete'],
    keys: ['list', 'ingest', 'api'],
    observations: [
      'guide',
      'validate',
      'check',
      'draft',
      'diff',
      'publish',
      'preview',
      'preview-status',
      'previews',
      'preview-stop',
      'scopes',
      'status',
      'history',
      'show',
      'verify',
      'stop',
    ],
  };
  for (const [group, expected] of Object.entries(groups)) {
    const help = await run([...(group ? [group] : []), '--help']);
    assert.equal(help.code, 0, help.stderr);
    assert.deepEqual(commandsIn(help.stdout), expected, group || 'struct');
  }
  const login = await run(['login', '--help']);
  assert.match(login.stdout, /--server <url>/);
  assert.match(login.stdout, /--with-token/);
  assert.match(login.stdout, /--device/);
  assert.doesNotMatch(login.stdout, /--org|--admin|--no-browser/);

  // The hosted service's commands and options are not there: each is a usage error.
  for (const args of [
    ['whoami'],
    ['orgs', 'list'],
    ['init'],
    ['feedback'],
    ['telemetry', 'usage'],
    ['keys', 'deploy', 'list'],
    ['notification-groups', 'imessage-recipients'],
    ['notification-groups', 'create', '--name', 'x', '--sms', '+14155550100'],
    ['keys', 'api', 'create', '--name', 'x', '--agent-key'],
    ['keys', 'api', 'create', '--name', 'x', '--preset', 'deployment'],
    ['login', '--org', 'acme'],
    ['login', '--admin'],
    ['connections', 'metric-polling', 'status'],
    ['collector', 'presets'],
  ]) {
    const refused = await run([...args, '--json']);
    assert.equal(refused.code, 2, args.join(' '));
    assert.equal(refused.data.error.code, 'usage_error', args.join(' '));
  }

  const version = await run(['--version']);
  assert.equal(version.stdout.trim(), '7.0.1');
});

test('self-hosted key presets use only supported scopes and the unified list uses one API page', async () => {
  const struct = await serve();
  const env = { STRUCT_API_URL: struct.origin, STRUCT_TOKEN: KEY };
  const list = await run(['keys', 'list', '--json'], { env });
  assert.equal(list.code, 0, list.stderr);
  assert.equal(struct.requests.length, 1);
  assert.equal(struct.requests[0].path, '/api/api-keys/');
  assert.equal(struct.requests[0].query.get('include_ingest'), 'true');
  for (const [preset, scopes] of [
    ['read-only', ['telemetry:read', 'monitors:read']],
    ['automation', ['telemetry:read', 'monitors:read', 'monitors:write', 'observations:publish']],
    ['sdk', ['telemetry:write', 'observations:read']],
  ]) {
    const args = ['keys', 'api', 'create', '--name', 'k', '--preset', preset, '--json'];
    if (preset === 'sdk') args.push('--all-services');
    const result = await run(args, { env });
    assert.equal(result.code, 0, result.stderr);
    assert.deepEqual(struct.requests.at(-1).body, {
      name: 'k',
      scopes,
      ...(preset === 'sdk' ? { observationReads: 'every_pair' } : {}),
    });
  }
});

test('login saves a key only once the server accepts it, and every command then uses it', async () => {
  const struct = await serve();
  const login = await run(['login', '--server', struct.origin, '--with-token', '--json'], {
    stdin: `${KEY}\n`,
  });
  assert.equal(login.code, 0, login.stderr);
  assert.deepEqual(login.data, { server: struct.origin, saved: true });
  assert.deepEqual(
    struct.requests.map(({ method, path }) => `${method} ${path}`),
    ['GET /api/monitors/templates']
  );
  const file = path.join(home, '.struct', 'servers', 'local', 'key.json');
  assert.equal((await stat(file)).mode & 0o777, 0o600);
  const saved = JSON.parse(await readFile(file, 'utf8'));
  assert.equal(saved.server, struct.origin);
  assert.equal(saved.key, KEY);
  assert.ok(!login.stdout.includes(KEY) && !login.stderr.includes(KEY), 'the key is never printed');

  const monitorFile = path.join(home, 'monitor.json');
  await writeFile(
    monitorFile,
    JSON.stringify({
      name: 'Checkout p95 latency',
      severity: 'warning',
      sourceType: 'condition',
      sourceConfig: { condition: CONDITION, preset: null },
      deliveryConfigs: [],
    })
  );
  const silFile = path.join(home, 'obs.sil.json');
  await writeFile(silFile, '{"version":"sil/1","observations":[]}');
  await writeFile(path.join(home, 'slack-bot-token'), 'xoxb-flow-token\n', { mode: 0o600 });
  const draftFile = path.join(home, 'draft.json');
  await writeFile(
    draftFile,
    JSON.stringify({
      serviceName: 'checkout',
      environment: 'production',
      target: { kind: 'baseline' },
      expectedTargetRevision: 1,
      operations: [{ kind: 'addObservation', observationId: 'checkout.refund' }],
    })
  );
  const document = JSON.stringify({
    kind: 'query',
    range: { last: '1h' },
    result: 'table',
    queries: [{ name: 'spans', signal: 'traces', aggregation: 'count()' }],
  });

  const tour = [
    [
      ['telemetry', 'services'],
      (data) => assert.equal(data.services[0].serviceName, 'checkout-api'),
    ],
    [
      ['telemetry', 'query', '--document', document],
      (data) => assert.equal(data.result.rows.length, 1),
    ],
    [
      ['telemetry', 'describe', 'traces', '--search', 'route'],
      (data) => assert.equal(data.signal, 'traces'),
    ],
    [['telemetry', 'guide'], (data) => assert.equal(data.guide, 'Query documents name queries.')],
    [['monitors', 'templates'], (data) => assert.equal(data.templates[0].id, 'error_rate')],
    [['monitors', 'list'], (data) => assert.equal(data.monitors[0].id, MONITOR_ID)],
    [
      ['monitors', 'create', '--file', monitorFile],
      (data) => assert.equal(data.name, 'Checkout p95 latency'),
    ],
    [['monitors', 'get', MONITOR_ID], (data) => assert.equal(data.id, MONITOR_ID)],
    [
      ['monitors', 'silence', MONITOR_ID, '--for', '1h', '--reason', 'deploy'],
      (data) => assert.equal(data.reason, 'deploy'),
    ],
    [['monitors', 'firings'], (data) => assert.equal(data.firings[0].state, 'firing')],
    [
      ['monitors', 'delete', MONITOR_ID, '--yes'],
      (data) => assert.deepEqual(data, { deleted: true, id: MONITOR_ID }),
    ],
    [
      [
        'notification-groups',
        'create',
        '--name',
        'On-call',
        '--channel',
        'C0ONCALL1',
        '--slack-bot-token-file',
        'slack-bot-token',
        '--repeat',
        '1h',
      ],
      (data) =>
        assert.deepEqual(data.destinations, [
          {
            type: 'slack',
            config: { channel: 'C0ONCALL1', bot_token: MASK },
            repeatIntervalSeconds: 3600,
          },
        ]),
    ],
    [
      [
        'notification-groups',
        'update',
        GROUP_ID,
        '--add-channel',
        'C0ALERTS1',
        '--slack-bot-token-file',
        'slack-bot-token',
      ],
      (data) => assert.equal(data.destinations.length, 2),
    ],
    [['notification-groups', 'list'], (data) => assert.equal(data.groups[0].name, 'On-call')],
    [
      ['notification-groups', 'usage', GROUP_ID],
      (data) => assert.equal(data.monitors[0].id, MONITOR_ID),
    ],
    [['notification-groups', 'test', GROUP_ID], (data) => assert.equal(data.ok, true)],
    [
      ['notification-groups', 'delete', GROUP_ID, '--yes'],
      (data) => assert.equal(data.deleted, true),
    ],
    [['keys', 'ingest', 'list'], (data) => assert.equal(data.type, 'ingest')],
    [
      ['keys', 'api', 'create', '--name', 'ci', '--scope', 'telemetry:read'],
      (data) =>
        assert.deepEqual(
          [data.type, data.scopes, data.token],
          ['api', ['telemetry:read'], 'sk-new-secret']
        ),
    ],
    [
      ['keys', 'api', 'revoke', 'key-2'],
      (data) => assert.deepEqual(data, { type: 'api', id: 'key-2', revoked: true }),
    ],
    [
      ['keys', 'ingest', 'grant', 'key-1', 'checkout:production'],
      (data) => assert.equal(data.grant.serviceName, 'checkout'),
    ],
    [['observations', 'validate', '--file', silFile], (data) => assert.equal(data.valid, true)],
    [['observations', 'draft', '--file', draftFile], (data) => assert.equal(data.id, 'draft-1')],
    [['observations', 'diff', 'draft-1'], (data) => assert.equal(data.summary.added, 1)],
    [['observations', 'publish', 'draft-1'], (data) => assert.equal(data.publicationRevision, 2)],
    [['observations', 'scopes'], (data) => assert.equal(data.scopes[0].id, 'scope-1')],
    [['observations', 'history'], (data) => assert.deepEqual(data.entries, [])],
    [['observations', 'verify', 'scope-1'], (data) => assert.equal(data.summary.delivering, 1)],
  ];
  for (const [args, check] of tour) {
    const output = await run([...args, '--json']);
    assert.equal(output.code, 0, `${args.join(' ')}: ${output.stderr}`);
    assert.equal(output.lines.length, 1, args.join(' '));
    check(output.data);
  }

  // Text output: an ingest key's create prints only the key.
  const created = await run(['keys', 'ingest', 'create', '--name', 'sdk']);
  assert.equal(created.code, 0, created.stderr);
  assert.equal(created.stdout, 'pk-new-secret\n');
  assert.doesNotMatch(created.stderr, /workspace/i);

  // Offline commands need no server and send nothing.
  const before = struct.requests.length;
  for (const args of [
    ['docs', 'list'],
    ['docs', 'sil'],
    ['observations', 'guide'],
  ]) {
    const offline = await run([...args, '--json'], {
      env: { STRUCT_API_URL: 'http://127.0.0.1:9' },
    });
    assert.equal(offline.code, 0, `${args.join(' ')}: ${offline.stderr}`);
  }
  assert.equal(struct.requests.length, before);

  // Every request carried the saved key and went to an observability route.
  for (const request of struct.requests) {
    assert.equal(request.authorization, `Bearer ${KEY}`, `${request.method} ${request.path}`);
    assert.match(request.path, OBSERVABILITY_PATHS, `${request.method} ${request.path}`);
  }
  const group = struct.requests.find(
    ({ method, path: route }) => method === 'PATCH' && route.startsWith('/api/notification-groups/')
  );
  assert.equal(
    group.body.expectedUpdatedAt,
    NOW,
    'a flag edit is refused if the group changed since it was read'
  );
  // The added channel carries the token from the file; the kept one goes back masked as read.
  assert.deepEqual(
    group.body.destinations.map((entry) => entry.config),
    [
      { channel: 'C0ONCALL1', bot_token: MASK },
      { channel: 'C0ALERTS1', botToken: 'xoxb-flow-token' },
    ]
  );

  const logout = await run(['logout', '--json']);
  assert.equal(logout.code, 0, logout.stderr);
  assert.deepEqual(logout.data, { removed: true, server: struct.origin });
  await assert.rejects(stat(file), { code: 'ENOENT' });
  const signedOut = await run(['monitors', 'list', '--json']);
  assert.equal(signedOut.code, 4);
  assert.equal(signedOut.data.error.code, 'auth_required');
});

test('a wrong key fails with a clear message and is never saved', async () => {
  const struct = await serve();
  const login = await run(['login', '--server', struct.origin, '--with-token', '--json'], {
    stdin: 'sk-wrong',
  });
  assert.equal(login.code, 4);
  assert.deepEqual(login.data.error, {
    code: 'auth_required',
    message: `Struct at ${struct.origin} rejected the key. Nothing was saved.`,
  });
  await assert.rejects(stat(path.join(home, '.struct', 'servers', 'local', 'key.json')), {
    code: 'ENOENT',
  });

  const token = await run(['monitors', 'list', '--json'], {
    env: { STRUCT_API_URL: struct.origin, STRUCT_TOKEN: 'sk-wrong' },
  });
  assert.equal(token.code, 4);
  assert.equal(token.data.error.code, 'auth_required');
  assert.match(token.data.error.message, /rejected STRUCT_TOKEN\. Set it to a valid key/);

  // A saved key the server stops accepting, as after it is revoked.
  const saved = await run(['login', '--server', struct.origin, '--with-token'], { stdin: KEY });
  assert.equal(saved.code, 0, saved.stderr);
  struct.accept('sk-another');
  const stale = await run(['monitors', 'list']);
  assert.equal(stale.code, 4);
  assert.equal(
    stale.stderr.trim(),
    `Error: Struct at ${struct.origin} rejected the saved key. Run \`struct --profile local login\` to save a valid one.`
  );
});

test('an unreachable server fails with a clear message and nothing is saved', async () => {
  const gone = await standIn();
  const origin = gone.origin;
  await gone.close();
  const login = await run(['login', '--server', origin, '--with-token', '--json'], { stdin: KEY });
  assert.equal(login.code, 1);
  assert.deepEqual(login.data.error, {
    code: 'network_error',
    message: `Could not reach Struct at ${origin}. Nothing was saved.`,
  });
  await assert.rejects(stat(path.join(home, '.struct', 'servers', 'local', 'key.json')), {
    code: 'ENOENT',
  });

  const list = await run(['monitors', 'list'], {
    env: { STRUCT_API_URL: origin, STRUCT_TOKEN: KEY },
  });
  assert.equal(list.code, 1);
  assert.equal(list.stderr.trim(), `Error: Could not reach Struct at ${origin}.`);
});

test('a command the server does not have fails cleanly with a stable code', async () => {
  // A server without notification groups, and with Observation routes registered but not built.
  // The first route that matches answers, so the unbuilt one goes first.
  const notBuilt = () => [
    501,
    { detail: { code: 'not_built_yet', message: 'This route is not built yet.' } },
  ];
  const struct = await serve({
    routes: [
      ['GET', /^\/api\/observations\/scopes$/, notBuilt],
      ...observabilityRoutes().filter(
        ([, pattern]) => !pattern.source.includes('notification-groups')
      ),
    ],
  });
  const env = { STRUCT_API_URL: struct.origin, STRUCT_TOKEN: KEY };
  const missing = await run(['notification-groups', 'list', '--json'], { env });
  assert.equal(missing.code, 1);
  assert.deepEqual(missing.data.error, { code: 'not_found', message: 'Not Found' });
  const text = await run(['notification-groups', 'list'], { env });
  assert.equal(text.code, 1);
  assert.equal(text.stderr.trim(), 'Error: Not Found');
  assert.equal(text.stdout, '');

  const unbuilt = await run(['observations', 'scopes', '--json'], { env });
  assert.equal(unbuilt.code, 1);
  assert.equal(unbuilt.data.error.code, 'not_built_yet');
  assert.match(unbuilt.data.error.message, /This route is not built yet\./);
});

test('STRUCT_TOKEN wins over the saved key; the saved key goes only to its own server', async () => {
  const first = await serve();
  const second = await serve({ key: 'sk-second' });
  assert.equal(
    (await run(['login', '--server', first.origin, '--with-token'], { stdin: KEY })).code,
    0
  );

  const withToken = await run(['monitors', 'list', '--json'], {
    env: { STRUCT_API_URL: second.origin, STRUCT_TOKEN: 'sk-second' },
  });
  assert.equal(withToken.code, 0, withToken.stderr);
  assert.deepEqual(
    second.requests.map(({ authorization }) => authorization),
    ['Bearer sk-second']
  );

  const elsewhere = await run(['monitors', 'list', '--json'], {
    env: { STRUCT_API_URL: second.origin },
  });
  assert.equal(elsewhere.code, 4);
  assert.equal(elsewhere.data.error.code, 'auth_required');
  assert.equal(second.requests.length, 1, 'the saved key is not sent to the second server');
  assert.ok(first.requests.every(({ authorization }) => authorization === `Bearer ${KEY}`));
});

test('login needs a server, a key from stdin or a terminal, and never repeats the input', async () => {
  const noServer = await run(['login', '--with-token', '--json'], { stdin: KEY });
  assert.equal(noServer.code, 2);
  assert.equal(noServer.data.error.code, 'server_required');

  const struct = await serve();
  const noTerminal = await run(['login', '--server', struct.origin, '--json']);
  assert.equal(noTerminal.code, 2);
  assert.equal(noTerminal.data.error.code, 'prompt_required');

  const badServer = await run(
    ['login', '--server', 'ftp://struct.example.com', '--with-token', '--json'],
    {
      stdin: KEY,
    }
  );
  assert.equal(badServer.code, 2);
  assert.equal(badServer.data.error.code, 'invalid_server');

  const notStruct = await serve({ routes: [] });
  const elsewhere = await run(['login', '--server', notStruct.origin, '--with-token', '--json'], {
    stdin: KEY,
  });
  assert.equal(elsewhere.code, 1);
  assert.equal(elsewhere.data.error.code, 'not_struct_server');
  await assert.rejects(stat(path.join(home, '.struct', 'servers', 'local', 'key.json')), {
    code: 'ENOENT',
  });

  const pasted = 'sk-part one-secret-words';
  const twoWords = await run(['login', '--server', struct.origin, '--with-token', '--json'], {
    stdin: pasted,
  });
  assert.equal(twoWords.code, 2);
  assert.equal(twoWords.data.error.code, 'invalid_key');
  assert.ok(!twoWords.stdout.includes('secret') && !twoWords.stderr.includes('secret'));
  assert.equal(struct.requests.length, 0, 'nothing is sent for a refused login');
});

test('a key that may not read monitors is saved, and works for what it may do', async () => {
  const struct = await serve({
    routes: [
      [
        'GET',
        /^\/api\/monitors\/templates$/,
        () => [
          403,
          { detail: { code: 'missing_scope', message: 'This key may not read monitors.' } },
        ],
      ],
      ...observabilityRoutes(),
    ],
  });
  const login = await run(['login', '--server', struct.origin, '--with-token'], { stdin: KEY });
  assert.equal(login.code, 0, login.stderr);
  assert.equal(login.stdout, `Saved the key for ${struct.origin}.\n`);
  assert.match(login.stderr, /may not read monitors/);
  const services = await run(['telemetry', 'services', '--json']);
  assert.equal(services.code, 0, services.stderr);
  assert.equal(services.data.services[0].serviceName, 'checkout-api');
});

test('a redirect is never followed, so a key never reaches another server', async () => {
  const elsewhere = await serve();
  const file = path.join(home, '.struct', 'servers', 'local', 'key.json');
  for (const status of [302, 307]) {
    const redirect = (request) => [status, {}, { Location: `${elsewhere.origin}${request.path}` }];
    const struct = await serve({
      routes: [
        ['GET', /^\/api\/monitors\/templates$/, redirect],
        ['GET', /^\/api\/monitors\/$/, redirect],
      ],
    });
    const login = await run(['login', '--server', struct.origin, '--with-token', '--json'], {
      stdin: KEY,
    });
    assert.equal(login.code, 1, `${status}: ${login.stderr}`);
    assert.deepEqual(login.data.error, {
      code: 'http_error',
      message: `Struct answered HTTP ${status}. Nothing was saved.`,
    });
    await assert.rejects(stat(file), { code: 'ENOENT' });

    const withToken = await run(['monitors', 'list', '--json'], {
      env: { STRUCT_API_URL: struct.origin, STRUCT_TOKEN: KEY },
    });
    assert.equal(withToken.code, 1);
    assert.equal(withToken.data.error.code, 'http_error');

    await mkdir(path.dirname(file), { recursive: true, mode: 0o700 });
    const added = await run(['profile', 'add', '--profile', 'local', '--server', struct.origin]);
    assert.equal(added.code, 0, added.stderr);
    await writeFile(
      file,
      JSON.stringify({
        name: 'local',
        mode: 'self-hosted',
        server: struct.origin,
        key: KEY,
        savedAt: NOW,
      }),
      {
        mode: 0o600,
      }
    );
    const withSaved = await run(['monitors', 'list', '--json']);
    assert.equal(withSaved.code, 1);
    assert.equal(withSaved.data.error.code, 'http_error');
    await rm(file);
    await rm(path.join(path.dirname(file), 'target.json'));
    for (const output of [login, withToken, withSaved]) {
      assert.ok(!output.stdout.includes(KEY) && !output.stderr.includes(KEY));
    }
  }
  assert.equal(elsewhere.requests.length, 0, 'the other server received nothing');
});

test('login saves a key its owner can read under any umask, and the next command uses it', async () => {
  const struct = await serve();
  await mkdir(path.join(home, '.struct'), { mode: 0o700 });
  const login = await run(['login', '--server', struct.origin, '--with-token'], {
    stdin: KEY,
    umask: '0400',
  });
  assert.equal(login.code, 0, login.stderr);
  assert.equal(
    (await stat(path.join(home, '.struct', 'servers', 'local', 'key.json'))).mode & 0o777,
    0o600
  );
  const list = await run(['monitors', 'list', '--json'], { umask: '0400' });
  assert.equal(list.code, 0, list.stderr);
  assert.equal(list.data.monitors[0].id, MONITOR_ID);
});

test('a key that cannot be saved says so and leaves no file behind', async () => {
  const struct = await serve();
  // key.json is a directory with something in it, so the new file cannot be renamed over it.
  const blocked = path.join(home, '.struct', 'servers', 'local', 'key.json');
  await mkdir(path.join(blocked, 'in-the-way'), { recursive: true });
  const login = await run(['login', '--server', struct.origin, '--with-token', '--json'], {
    stdin: KEY,
  });
  assert.equal(login.code, 1);
  assert.equal(login.data.error.code, 'saved_key_unreadable');
  assert.ok(!login.stdout.includes(KEY) && !login.stderr.includes(KEY));
  assert.deepEqual((await readdir(path.dirname(blocked))).sort(), ['key.json', 'target.json']);
  assert.ok((await stat(blocked)).isDirectory());
});

/** The bodies the stand-in got for groups, in order: `[method, destinations]`. */
function groupWrites(struct) {
  return struct.requests
    .filter(
      ({ method, path: route }) => method !== 'GET' && route.startsWith('/api/notification-groups/')
    )
    .map(({ method, body }) => [method, body?.destinations?.map((entry) => entry.config)]);
}

test("the Slack channels flags add take the bot token from a file, stdin or the CLI's environment", async () => {
  const struct = await serve();
  const env = { STRUCT_API_URL: struct.origin, STRUCT_TOKEN: KEY };
  const tokenFile = path.join(home, 'slack-bot-token');
  await writeFile(tokenFile, 'xoxb-file-token\n', { mode: 0o600 });
  const create = (...flags) => [
    'notification-groups',
    'create',
    '--name',
    'On-call',
    ...flags,
    '--json',
  ];

  const outputs = [
    await run(
      create(
        '--channel',
        'C0ONCALL1',
        '--channel',
        'C0ONCALL2',
        '--slack-bot-token-file',
        tokenFile
      ),
      { env }
    ),
    await run(create('--channel', 'C0ONCALL1', '--slack-bot-token-file', '-'), {
      env,
      stdin: 'xoxb-stdin-token\n',
    }),
    await run(create('--channel', 'C0ONCALL1'), {
      env: { ...env, STRUCT_CLI_SLACK_BOT_TOKEN: 'xoxb-env-token' },
    }),
    // The file wins over the environment.
    await run(create('--channel', 'C0ONCALL1', '--slack-bot-token-file', tokenFile), {
      env: { ...env, STRUCT_CLI_SLACK_BOT_TOKEN: 'xoxb-env-token' },
    }),
  ];
  for (const output of outputs) {
    assert.equal(output.code, 0, output.stderr);
    assert.equal(output.data.destinations[0].config.bot_token, MASK);
    assert.doesNotMatch(output.stdout + output.stderr, /xoxb-/, 'the token is never printed');
  }
  assert.deepEqual(groupWrites(struct), [
    [
      'POST',
      [
        { channel: 'C0ONCALL1', botToken: 'xoxb-file-token' },
        { channel: 'C0ONCALL2', botToken: 'xoxb-file-token' },
      ],
    ],
    ['POST', [{ channel: 'C0ONCALL1', botToken: 'xoxb-stdin-token' }]],
    ['POST', [{ channel: 'C0ONCALL1', botToken: 'xoxb-env-token' }]],
    ['POST', [{ channel: 'C0ONCALL1', botToken: 'xoxb-file-token' }]],
  ]);
});

test('update gives only the channels it adds the token, and keeps the stored tokens of the rest', async () => {
  const struct = await serve();
  const env = { STRUCT_API_URL: struct.origin, STRUCT_TOKEN: KEY };
  const tokenFile = path.join(home, 'slack-bot-token');
  await writeFile(tokenFile, 'xoxb-first\n', { mode: 0o600 });
  const created = await run(
    [
      'notification-groups',
      'create',
      '--name',
      'On-call',
      '--channel',
      'C0ONCALL1',
      '--slack-bot-token-file',
      tokenFile,
      '--json',
    ],
    { env }
  );
  assert.equal(created.code, 0, created.stderr);
  const update = (...flags) =>
    run(['notification-groups', 'update', GROUP_ID, ...flags, '--json'], { env });

  await writeFile(tokenFile, 'xoxb-second\n', { mode: 0o600 });
  const added = await update('--add-channel', 'C0ALERTS1', '--slack-bot-token-file', tokenFile);
  assert.equal(added.code, 0, added.stderr);
  // Removing one needs no token: the one kept goes back masked, and the server keeps its own.
  const removed = await update('--remove-channel', 'C0ONCALL1');
  assert.equal(removed.code, 0, removed.stderr);
  assert.deepEqual(removed.data.destinations, [
    { type: 'slack', config: { channel: 'C0ALERTS1', bot_token: MASK } },
  ]);
  // A channel the group has already keeps its stored token; nothing else is sent for it.
  const again = await update('--add-channel', 'C0ALERTS1', '--name', 'Paging');
  assert.equal(again.code, 0, again.stderr);
  const renamed = await update('--name', 'On-call');
  assert.equal(renamed.code, 0, renamed.stderr);

  assert.deepEqual(groupWrites(struct), [
    ['POST', [{ channel: 'C0ONCALL1', botToken: 'xoxb-first' }]],
    [
      'PATCH',
      [
        { channel: 'C0ONCALL1', bot_token: MASK },
        { channel: 'C0ALERTS1', botToken: 'xoxb-second' },
      ],
    ],
    ['PATCH', [{ channel: 'C0ALERTS1', bot_token: MASK }]],
    ['PATCH', [{ channel: 'C0ALERTS1', bot_token: MASK }]],
    ['PATCH', undefined],
  ]);
});

test('a channel without a token gets a refusal that names the option; misuse is a usage error', async () => {
  const struct = await serve();
  const env = { STRUCT_API_URL: struct.origin, STRUCT_TOKEN: KEY };
  const option = /--slack-bot-token-file <path> \(- for stdin\), or set STRUCT_CLI_SLACK_BOT_TOKEN/;

  const create = await run(
    ['notification-groups', 'create', '--name', 'On-call', '--channel', 'C0ONCALL1', '--json'],
    { env }
  );
  assert.equal(create.code, 1);
  assert.equal(create.data.error.code, 'slack_token_required');
  assert.match(create.data.error.message, option);
  const text = await run(
    ['notification-groups', 'create', '--name', 'On-call', '--channel', 'C0ONCALL1'],
    { env }
  );
  assert.equal(text.code, 1);
  assert.match(text.stderr, option);

  const tokenFile = path.join(home, 'slack-bot-token');
  await writeFile(tokenFile, 'xoxb-first\n', { mode: 0o600 });
  const created = await run(
    [
      'notification-groups',
      'create',
      '--name',
      'On-call',
      '--channel',
      'C0ONCALL1',
      '--slack-bot-token-file',
      tokenFile,
      '--json',
    ],
    { env }
  );
  assert.equal(created.code, 0, created.stderr);
  const added = await run(
    ['notification-groups', 'update', GROUP_ID, '--add-channel', 'C0ALERTS1', '--json'],
    { env }
  );
  assert.equal(added.code, 1);
  assert.equal(added.data.error.code, 'slack_token_required');
  assert.match(added.data.error.message, option);
  const requests = struct.requests.length;

  // Refused before any request, reads included: on update too, for a channel the group lacks
  // and for one it has (the input is read before the group is).
  const empty = path.join(home, 'empty-token');
  await writeFile(empty, '\n', { mode: 0o600 });
  const twoLines = path.join(home, 'two-lines');
  await writeFile(twoLines, 'xoxb-one\nxoxb-two\n', { mode: 0o600 });
  const groupFile = path.join(home, 'group.json');
  await writeFile(groupFile, '{"name": "x", "destinations": []}');
  for (const [args, code] of [
    [
      ['create', '--name', 'x', '--channel', 'C0ONCALL1', '--slack-bot-token-file', empty],
      'slack_token_invalid',
    ],
    [
      ['create', '--name', 'x', '--channel', 'C0ONCALL1', '--slack-bot-token-file', twoLines],
      'slack_token_invalid',
    ],
    [
      [
        'create',
        '--name',
        'x',
        '--channel',
        'C0ONCALL1',
        '--slack-bot-token-file',
        path.join(home, 'absent'),
      ],
      'file_unreadable',
    ],
    [['create', '--file', groupFile, '--slack-bot-token-file', tokenFile], 'usage_error'],
    [['update', GROUP_ID, '--name', 'x', '--slack-bot-token-file', tokenFile], 'usage_error'],
    [
      ['update', GROUP_ID, '--remove-channel', 'C0ONCALL1', '--slack-bot-token-file', tokenFile],
      'usage_error',
    ],
    ...[empty, twoLines, path.join(home, 'absent')].flatMap((file) =>
      ['C0NEWONE01', 'C0ONCALL1'].map((channel) => [
        ['update', GROUP_ID, '--add-channel', channel, '--slack-bot-token-file', file],
        file.endsWith('absent') ? 'file_unreadable' : 'slack_token_invalid',
      ])
    ),
  ]) {
    const refused = await run(['notification-groups', ...args, '--json'], { env });
    assert.equal(refused.code, 2, `${args.join(' ')}: ${refused.stderr}`);
    assert.equal(refused.data.error.code, code, args.join(' '));
    assert.doesNotMatch(refused.stdout + refused.stderr, /xoxb-/, 'no token in a refusal');
  }
  assert.equal(struct.requests.length, requests);
  // The stored tokens are as they were.
  const kept = await run(['notification-groups', 'get', GROUP_ID, '--json'], { env });
  assert.deepEqual(
    kept.data.destinations.map((entry) => entry.config),
    [{ channel: 'C0ONCALL1', bot_token: MASK }]
  );
});
