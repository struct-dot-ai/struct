/**
 * `struct connect <provider>` against a local Struct API fixture (built CLI, no terminal).
 *
 */
import assert from 'node:assert/strict';
import { readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { afterEach, beforeEach, test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

const SNAPSHOT = JSON.parse(
  readFileSync(
    fileURLToPath(
      new URL('./helpers/catalog.json', import.meta.url)
    ),
    'utf8'
  )
);
const SETUPS = new Map(SNAPSHOT.providers.map((setup) => [setup.provider, setup]));
const PROVIDERS = [
  'datadog',
  'grafana',
  'loki',
  'prometheus',
  'axiom',
  'betterstack',
  'mezmo',
  'sumologic',
  'render',
  'aws',
  'azure',
  'gcloud',
  'kubernetes',
  'postgres',
  'planetscale',
  'bigquery',
  'snowflake',
  'custom_mcp',
];
const SECRET = 'sk-live-0123456789abcdef-SECRET';

let struct;
let home;
let created;
let refusal;

function catalogEntry(setup) {
  return {
    provider: setup.provider,
    // As the server: the permission catalog names Google Cloud gcp.
    permissionProvider: setup.provider === 'gcloud' ? 'gcp' : setup.provider,
    catalogVersion: 'v1',
    requirements: [],
    displayName: setup.provider,
    grants: [],
    connectionIds: [],
    connection: setup,
  };
}

function result(body, isNew = true) {
  return {
    created: isNew,
    message: isNew
      ? `Connected ${body.provider}. Required access verified.`
      : 'Updated the existing connection.',
    connection: {
      id: 'obs-new',
      kind: 'observability',
      provider: body.provider,
      name: body.name ?? body.provider,
      config: {},
      enabled: true,
      credentialId: 'cred-1',
      credentialPresent: true,
      health: { status: 'ok', source: 'test', detail: 'Required access verified.' },
    },
  };
}

beforeEach(async () => {
  struct = await startStruct();
  home = await tempHome();
  created = true;
  refusal = null;
  struct.state.envTokens = { 'cli-token': 't-acme' };
  struct.state.api = ({ method, path, query, body, grant }) => {
    if (!grant) return { status: 401, body: { detail: 'Unauthorized' } };
    if (method === 'GET' && path === '/api/connections/catalog') {
      if (!query.get('provider')) {
        return {
          status: 200,
          body: {
            catalogVersion: 'v1',
            changelog: [],
            providers: [...SETUPS.values()].map(catalogEntry),
          },
        };
      }
      const setup = SETUPS.get(query.get('provider'));
      return setup
        ? {
            status: 200,
            body: { catalogVersion: 'v1', changelog: [], providers: [catalogEntry(setup)] },
          }
        : {
            status: 404,
            // As an older server answered: its message repeated the submitted provider.
            body: {
              detail: {
                code: 'unknown_provider',
                message: `No connection catalog entry for ${query.get('provider')}`,
              },
            },
          };
    }
    if (method === 'POST' && path === '/api/connections/setup') {
      const { provider, fields } = body;
      if (provider === 'snowflake') {
        // Snowflake material as the server makes it: only the public key, inside the SQL.
        const user = (fields.username ?? 'STRUCT_READER').toUpperCase();
        return {
          status: 200,
          body: {
            provider,
            generated: { key_pair_id: 'sfk_0123456789abcdefghij' },
            commands: [
              {
                key: 'create_user',
                title: "Create Struct's service user and role",
                format: 'sql',
                text: `CREATE USER IF NOT EXISTS ${user} TYPE = SERVICE;\nALTER USER ${user} SET RSA_PUBLIC_KEY = 'MIIBIjAN';`,
              },
            ],
            connectCommand: `struct connect snowflake --account ${fields.account_identifier ?? '<account-identifier>'} --user ${user} --key-pair sfk_0123456789abcdefghij`,
            notes: ['Run all statements in Snowsight as an admin. Struct never runs them.'],
          },
        };
      }
      if (provider === 'gcloud') {
        // Google Cloud material as the server makes it (no generated value).
        const project = fields.project_id;
        const account = `struct-agent@${project}.iam.gserviceaccount.com`;
        return {
          status: 200,
          body: {
            provider,
            generated: {},
            commands: [
              {
                key: 'setup',
                title:
                  "Create Struct's service account, enable the APIs, grant its roles and create its key",
                format: 'shell',
                text:
                  `gcloud iam service-accounts create struct-agent --display-name "Struct Agent" --project ${project} &&\n` +
                  `gcloud iam service-accounts keys create struct-agent-key.json --iam-account ${account} --project ${project}`,
              },
            ],
            connectCommand: `struct connect gcp --project ${project} --key-file struct-agent-key.json`,
            notes: ['Struct never runs them.'],
          },
        };
      }
      return {
        status: 200,
        body: {
          provider,
          generated: { external_id: 'struct-0123456789abcdef-0123456789abcdef01234567' },
          commands: [
            {
              key: 'create_role',
              title: 'Create the role (AWS CloudShell)',
              format: 'shell',
              text: 'aws iam create-role …',
            },
          ],
          connectCommand: `struct connect aws --role-arn <role-arn> --region ${fields.region ?? 'us-east-1'} --external-id struct-0123`,
          notes: ['Struct never runs them.'],
        },
      };
    }
    if (method === 'POST' && path === '/api/connections/test') {
      return {
        status: 200,
        body: {
          provider: body.provider,
          kind: 'data',
          ok: true,
          health: 'ok',
          message: 'Connection successful.',
          checkedAt: '2026-10-25T00:00:00Z',
          checks: [],
        },
      };
    }
    if (method === 'POST' && path === '/api/connections') {
      // A list of refusals answers one request each, then the create succeeds.
      const next = Array.isArray(refusal) ? refusal.shift() : refusal;
      if (next) return next;
      return { status: created ? 201 : 200, body: result(body, created) };
    }
    return undefined;
  };
});

afterEach(async () => {
  await struct.close();
  await removeHome(home);
});

const env = (extra = {}) => ({ STRUCT_TOKEN: 'cli-token', ...extra });

async function connect(args, extra = {}, stdin = '') {
  const output = await runCli(['connect', ...args, '--json'], {
    home,
    server: struct.origin(),
    env: env(extra),
    stdin,
  });
  assert.equal(output.lines.length, 1, `one JSON document (stdout: ${output.stdout})`);
  return { ...output, data: JSON.parse(output.stdout) };
}

const creates = () =>
  struct.state.requests.filter((r) => r.method === 'POST' && r.path === '/api/connections');
const lastBody = () => JSON.parse(creates().at(-1).body);

test('every provider in the help is connectable in the server catalog', () => {
  for (const provider of PROVIDERS) {
    const setup = SETUPS.get(provider);
    assert.equal(setup.connectSupported, true, provider);
    assert.match(setup.cliCommand, new RegExp(`struct connect ${provider}( |$)`));
  }
  assert.deepEqual(
    SNAPSHOT.providers
      .filter((setup) => setup.connectSupported)
      .map((s) => s.provider)
      .sort(),
    [...PROVIDERS].sort()
  );
});

for (const provider of PROVIDERS) {
  test(`${provider}: the catalog's command works with only flags and environment variables`, async () => {
    // The catalog's own command: secrets from their variables, other required values as flags.
    const setup = SETUPS.get(provider);
    const words = setup.cliCommand.split(' ');
    const extra = {};
    for (const word of words.slice(0, words.indexOf('struct'))) {
      extra[word.split('=')[0]] = SECRET;
    }
    // A file flag's value is a file holding the secret (Google Cloud's --key-file).
    const keyFile = join(home, 'secret-file.json');
    writeFileSync(keyFile, SECRET);
    const args = words
      .slice(words.indexOf('connect') + 1)
      .map((word, index, all) =>
        word.startsWith('<')
          ? setup.fields.some((field) => field.fileFlag === all[index - 1])
            ? keyFile
            : 'https://value.example'
          : word
      );
    const { code, data, stdout, stderr } = await connect(args, extra);
    assert.equal(code, 0, stderr);
    assert.equal(data.created, true);
    assert.equal(data.connection.provider, provider);
    const body = lastBody();
    assert.equal(body.provider, provider);
    // Every required field of the default branch is sent, by its published (camelCase) name.
    for (const field of setup.fields.filter(
      (f) => f.required && Object.keys(f.showIf).length === 0
    )) {
      const name = field.key.replace(/_([a-z0-9])/g, (_, c) => c.toUpperCase());
      assert.ok(body.fields[name], `${provider} sends ${name}`);
    }
    assert.doesNotMatch(stdout + stderr, new RegExp(SECRET));
  });
}

test('datadog: secrets from the environment, settings as flags, name and instructions', async () => {
  const { code, data } = await connect(
    ['datadog', '--site', 'us5', '--name', 'Prod Datadog', '--instructions', 'Production logs'],
    { DATADOG_API_KEY: SECRET, DATADOG_APP_KEY: 'app-key' }
  );
  assert.equal(code, 0);
  assert.equal(data.connection.name, 'Prod Datadog');
  assert.deepEqual(lastBody(), {
    provider: 'datadog',
    fields: { site: 'us5', apiKey: SECRET, applicationKey: 'app-key' },
    name: 'Prod Datadog',
    instructions: 'Production logs',
  });
});

test('name may come before the provider flags and flags take --flag=value', async () => {
  const { code } = await connect(['datadog', '--name', 'DD', '--site=eu1'], {
    DATADOG_API_KEY: SECRET,
    DATADOG_APP_KEY: 'a',
  });
  assert.equal(code, 0);
  assert.equal(lastBody().name, 'DD');
  assert.equal(lastBody().fields.site, 'eu1');
});

test('a secret given as a flag works with a warning that never repeats it', async () => {
  const { code, stderr } = await connect(['datadog', '--api-key', SECRET], {
    DATADOG_APP_KEY: 'a',
  });
  assert.equal(code, 0);
  assert.match(
    stderr,
    /Warning: --api-key may be saved in your shell history\. Prefer DATADOG_API_KEY/
  );
  assert.doesNotMatch(stderr, new RegExp(SECRET));
  assert.equal(lastBody().fields.apiKey, SECRET);
});

test('secrets from stdin: per field, or --stdin for the only one missing', async () => {
  let output = await connect(
    ['datadog', '--api-key-stdin'],
    { DATADOG_APP_KEY: 'a' },
    `${SECRET}\n`
  );
  assert.equal(output.code, 0, output.stderr);
  assert.equal(lastBody().fields.apiKey, SECRET);

  output = await connect(['render', '--stdin'], {}, SECRET);
  assert.equal(output.code, 0, output.stderr);
  assert.equal(lastBody().fields.apiKey, SECRET);

  // Both Datadog secrets missing: --stdin cannot tell which one it holds.
  output = await connect(['datadog', '--stdin'], {}, SECRET);
  assert.equal(output.code, 2);
  assert.equal(output.data.error.code, 'usage_error');
  assert.match(output.data.error.message, /--api-key-stdin, --application-key-stdin/);
  // One secret per run.
  output = await connect(['datadog', '--api-key-stdin', '--application-key-stdin'], {}, SECRET);
  assert.equal(output.code, 2);
  assert.equal(creates().length, 2);
});

test('without a terminal, a missing value is a usage error naming its flag and variable', async () => {
  const { code, data } = await connect(['datadog'], { DATADOG_API_KEY: SECRET });
  assert.equal(code, 2);
  assert.equal(data.error.code, 'missing_fields');
  assert.match(data.error.message, /DATADOG_APP_KEY \(or --application-key-stdin\)/);
  assert.doesNotMatch(data.error.message, new RegExp(SECRET));
  const grafana = await connect(['grafana'], { GRAFANA_TOKEN: SECRET });
  assert.match(grafana.data.error.message, /--url \(or GRAFANA_URL\)/);
  assert.equal(creates().length, 0);
});

test('loki: the deployment picks the fields; hidden ones are not sent', async () => {
  const { code } = await connect(
    [
      'loki',
      '--deployment',
      'self-hosted-basic',
      '--url',
      'https://loki.example',
      '--username',
      'u',
    ],
    { LOKI_PASSWORD: SECRET, LOKI_TOKEN: 'other-token', LOKI_INSTANCE_ID: '9' }
  );
  assert.equal(code, 0);
  assert.deepEqual(lastBody().fields, {
    deploymentType: 'self_hosted_basic',
    lokiUrl: 'https://loki.example',
    username: 'u',
    password: SECRET,
  });
  await connect(
    ['loki', '--deployment', 'bearer', '--url', 'https://loki.example', '--org-id', 't1'],
    {
      LOKI_TOKEN: SECRET,
    }
  );
  assert.deepEqual(lastBody().fields, {
    deploymentType: 'self_hosted_bearer',
    lokiUrl: 'https://loki.example',
    bearerToken: SECRET,
    orgId: 't1',
  });
});

test('prometheus: --auth header uses the custom header with its default name', async () => {
  const { code } = await connect(
    ['prometheus', '--url', 'https://prom.example', '--auth', 'header'],
    {
      PROMETHEUS_HEADER_VALUE: `Bearer ${SECRET}`,
    }
  );
  assert.equal(code, 0);
  assert.deepEqual(lastBody().fields, {
    authMethod: 'custom_header',
    prometheusUrl: 'https://prom.example',
    authHeaderName: 'Authorization',
    authHeaderValue: `Bearer ${SECRET}`,
  });
});

test('betterstack: SQL host and user as flags, the token and SQL password from the environment', async () => {
  const { code } = await connect(
    ['betterstack', '--sql-host', 'eu-nbg-2-connect.betterstackdata.com', '--sql-user', 'reader'],
    { BETTERSTACK_TOKEN: SECRET, BETTERSTACK_SQL_PASSWORD: 'sql-pw' }
  );
  assert.equal(code, 0);
  assert.deepEqual(lastBody().fields, {
    apiToken: SECRET,
    sqlEndpoint: 'eu-nbg-2-connect.betterstackdata.com',
    sqlUsername: 'reader',
    sqlPassword: 'sql-pw',
  });
});

test('unknown options and stray arguments are usage errors that never repeat them', async () => {
  for (const args of [
    ['datadog', `--${SECRET.toLowerCase()}`, 'x'],
    // The review's repro: an unknown option with no value after it (nothing may name it).
    ['render', `--${SECRET.toLowerCase()}`],
    ['render', `--${SECRET.toLowerCase()}=x`],
    ['render', '--api-key-stdin', `--${SECRET.toLowerCase()}`],
    ['render', '--name', 'n', `--${SECRET.toLowerCase()}`],
    ['datadog', SECRET],
    ['datadog', '--site'],
  ]) {
    const output = await connect(args, {
      DATADOG_API_KEY: 'k',
      DATADOG_APP_KEY: 'a',
      RENDER_API_KEY: 'k',
    });
    assert.equal(output.code, 2, args.join(' '));
    assert.equal(output.data.error.code, 'usage_error');
    assert.doesNotMatch(output.stdout + output.stderr, /sk-live/i);
  }
  assert.equal(creates().length, 0);
});

test('browser connects never repeat an unknown option, its value or a stray argument', async () => {
  for (const args of [
    ['github', `--pasted-secret=${SECRET}`],
    ['github', `--${SECRET.toLowerCase()}`],
    ['slack', '--pasted-secret', SECRET],
    ['sentry', SECRET],
    ['jira', '--site', 'acme', `--x=${SECRET}`],
    // Line breaks inside an argument (a pasted multi-line secret).
    ['github', `--pasted-secret=token\n${SECRET}`],
    ['github', `--x=a\r\n${SECRET}`],
    ['slack', `${SECRET}\nsecond-line`],
    [`--agent=${SECRET}\nx`],
    ['--agent', `cursor\n${SECRET}`],
  ]) {
    const output = await connect(args);
    assert.equal(output.code, 2, args.join(' '));
    assert.equal(output.data.error.code, 'usage_error');
    assert.doesNotMatch(output.stdout + output.stderr, /sk-live|token-value/i);
    const human = await runCli(['connect', ...args], { home, server: struct.origin(), env: env() });
    assert.equal(human.code, 2, args.join(' '));
    assert.doesNotMatch(human.stdout + human.stderr, /sk-live/i);
    assert.match(
      human.stderr,
      /error: (unknown option|unexpected argument|Give the provider first)/i
    );
  }
  assert.ok(!struct.state.requests.some((r) => r.path === '/api/connect-sessions'));
  // Valid flags still work up to the server.
  const valid = await connect(['github', '--repo', 'acme/api', '--no-browser', '--timeout', '1']);
  assert.notEqual(valid.data.error?.code, 'usage_error');
});

test("errors about Struct's own options name the option, never the value typed", async () => {
  const missing = await runCli(['mcp', 'install', '--client', '--json'], {
    home,
    server: struct.origin(),
  });
  assert.equal(missing.code, 2);
  assert.equal(JSON.parse(missing.stdout).error.message, 'missing value for --client.');
  const invalid = await runCli(['mcp', 'install', '--client', `cursor\r\n${SECRET}`], {
    home,
    server: struct.origin(),
  });
  assert.equal(invalid.code, 2);
  assert.match(
    invalid.stderr,
    /error: invalid value for --client \(not repeated[^)]*\)\. Allowed: /
  );
  assert.doesNotMatch(invalid.stdout + invalid.stderr, /sk-live/i);
});

test("the server's refusals keep their stable code", async () => {
  for (const [status, code] of [
    [400, 'credentials_rejected'],
    [400, 'unsafe_provider_url'],
    [403, 'connections_restricted_to_admins'],
    [422, 'invalid_fields'],
    [502, 'provider_unreachable'],
  ]) {
    refusal = { status, body: { detail: { code, message: `Refused: ${code}.` } } };
    const output = await connect(['render'], { RENDER_API_KEY: SECRET });
    assert.equal(output.code, 1);
    assert.deepEqual(output.data.error, { code, message: `Refused: ${code}.` });
  }
});

test('connecting the same account again reports the update', async () => {
  created = false;
  const human = await runCli(['connect', 'render'], {
    home,
    server: struct.origin(),
    env: env({ RENDER_API_KEY: SECRET }),
  });
  assert.equal(human.code, 0);
  assert.match(
    human.stdout,
    /Updated the existing connection\.\nID: obs-new\nName: render\nHealth: ok/
  );
  const data = (await connect(['render'], { RENDER_API_KEY: SECRET })).data;
  assert.equal(data.created, false);
});

test('providers not available from the CLI yet are refused before any save', async () => {
  // github, slack, sentry, linear, jira and asana are `struct connect <app>` browser connects.
  assert.equal((await connect(['nope'])).data.error.code, 'unknown_provider');
  assert.equal(creates().length, 0);
});

test('connect needs a login (exit 4)', async () => {
  const output = await runCli(['connect', 'render', '--json'], {
    home,
    server: struct.origin(),
    env: { RENDER_API_KEY: SECRET },
  });
  assert.equal(output.code, 4);
  assert.equal(JSON.parse(output.stdout).error.code, 'auth_required');
});

test('help names the providers and how secrets are read', async () => {
  const { code, stdout } = await runCli(['connect', '--help'], { home, server: struct.origin() });
  assert.equal(code, 0);
  assert.match(stdout, /Usage: struct connect \[options\] \[command\] \[provider\]/);
  assert.match(
    stdout.replace(/\s+/g, ' '),
    /github, slack, sentry, pagerduty, linear, jira, asana, notion \(browser\)/
  );
  assert.match(
    stdout.replace(/\s+/g, ' '),
    /datadog, grafana, loki, prometheus, axiom, betterstack, mezmo, sumologic, render/
  );
  assert.match(stdout, /struct connections catalog <provider>/);
  assert.doesNotMatch(stdout, /--agent/);
});

test('connect requires a provider and refuses the old MCP flag', async () => {
  for (const args of [[], ['--stdin'], ['--agent', 'cursor'], ['render', '--agent', 'cursor']]) {
    const output = await connect(args);
    assert.equal(output.code, 2, args.join(' '));
  }
});

test('in a terminal, missing values are asked for, secrets with a hidden prompt', async () => {
  const { collectConnectFields } = await import('../dist/commands/connect.js');
  const asked = [];
  const values = await collectConnectFields(
    SETUPS.get('datadog'),
    { values: new Map([['--site', 'eu1']]), switches: new Set() },
    {
      env: { DATADOG_API_KEY: SECRET },
      interactive: true,
      ask: async (field) => {
        asked.push([field.key, field.secret]);
        return 'typed-app-key';
      },
    }
  );
  // Only what is still missing is asked for; the prompt knows the value is a secret (hidden input).
  assert.deepEqual(asked, [['application_key', true]]);
  assert.deepEqual(values, { site: 'eu1', api_key: SECRET, application_key: 'typed-app-key' });
});

test('select aliases count before --stdin picks its secret', async () => {
  // Prometheus `--auth header`: the header value, not the basic-auth password.
  let output = await connect(
    ['prometheus', '--url', 'https://prom.example', '--auth', 'header', '--stdin'],
    {},
    SECRET
  );
  assert.equal(output.code, 0, output.stdout);
  assert.equal(lastBody().fields.authMethod, 'custom_header');
  assert.equal(lastBody().fields.authHeaderValue, SECRET);
  // Loki `--deployment bearer`: the bearer token.
  output = await connect(
    ['loki', '--deployment', 'bearer', '--url', 'https://loki.example', '--stdin'],
    {},
    SECRET
  );
  assert.equal(output.code, 0, output.stdout);
  assert.deepEqual(lastBody().fields, {
    deploymentType: 'self_hosted_bearer',
    lokiUrl: 'https://loki.example',
    bearerToken: SECRET,
  });
  // Loki `--deployment self-hosted-basic`: the password.
  output = await connect(
    [
      'loki',
      '--deployment',
      'self-hosted-basic',
      '--url',
      'https://loki.example',
      '--username',
      'u',
      '--stdin',
    ],
    {},
    SECRET
  );
  assert.equal(output.code, 0, output.stdout);
  assert.equal(lastBody().fields.deploymentType, 'self_hosted_basic');
  assert.equal(lastBody().fields.password, SECRET);
});

test('a pasted secret given as the provider is never repeated', async () => {
  const pasted = 'sk-live-0123456789abcdef';
  const output = await connect([pasted]);
  assert.equal(output.code, 1);
  assert.equal(output.data.error.code, 'unknown_provider');
  assert.doesNotMatch(output.stdout + output.stderr, /sk-live/);
  const human = await runCli(['connect', pasted], { home, server: struct.origin(), env: env() });
  assert.equal(human.code, 1);
  assert.doesNotMatch(human.stdout + human.stderr, /sk-live/);
  assert.equal(creates().length, 0);
  // Never sent either: the server's request log would keep it.
  assert.ok(
    !struct.state.requests.some((r) =>
      (r.path + JSON.stringify(r.query) + r.body).includes('sk-live')
    )
  );
});

test('words after -- are refused before anything is sent, and never repeated', async () => {
  for (const args of [
    ['render', '--', '--api-key', SECRET, '--json'],
    ['render', '--', SECRET],
    ['--', 'render'],
  ]) {
    const output = await runCli(['connect', ...args], {
      home,
      server: struct.origin(),
      env: env({ RENDER_API_KEY: 'k' }),
    });
    assert.equal(output.code, 2, args.join(' '));
    assert.match(output.stderr, /Unexpected argument after `--`/);
    assert.doesNotMatch(output.stdout + output.stderr, new RegExp(SECRET));
  }
  assert.equal(creates().length, 0);
  assert.ok(!struct.state.requests.some((r) => r.path.startsWith('/api/connections')));
});

test('a stdin flag refuses a terminal (it would echo the key) and still reads a pipe', async () => {
  const { readStdin } = await import('../dist/commands/connect.js');
  const { Readable } = await import('node:stream');
  const terminal = Object.assign(Readable.from([]), { isTTY: true });
  await assert.rejects(
    readStdin(terminal),
    (error) => error.code === 'usage_error' && /Pipe the secret/.test(error.message)
  );
  assert.equal(await readStdin(Readable.from([`${SECRET}\n`])), SECRET);
});

test('struct connect --stdin from a real terminal is refused before anything is sent', async (t) => {
  const { spawn } = await import('node:child_process');
  const { once } = await import('node:events');
  const { existsSync } = await import('node:fs');
  const { cli } = await import('./helpers/fixture.mjs');
  if (!existsSync('/usr/bin/script')) {
    t.skip('script(1) is needed for a pseudo-terminal');
    return;
  }
  for (const flag of ['--stdin', '--api-key-stdin']) {
    // script(1) runs the CLI with a pseudo-terminal on stdin and stdout.
    const child = spawn(
      '/usr/bin/script',
      ['-qec', `${process.execPath} ${cli} connect render ${flag}`, '/dev/null'],
      {
        env: {
          ...process.env,
          HOME: home,
          STRUCT_MODE: 'cloud', STRUCT_API_URL: struct.origin(), STRUCT_TOKEN_MODE: 'cloud', STRUCT_TOKEN_ORIGIN: struct.origin(),
          STRUCT_TOKEN: 'cli-token',
          NO_PROXY: '127.0.0.1',
          NO_COLOR: '1',
        },
        stdio: ['pipe', 'pipe', 'pipe'],
      }
    );
    let output = '';
    child.stdout.on('data', (chunk) => (output += chunk));
    child.stderr.on('data', (chunk) => (output += chunk));
    const timer = setTimeout(() => child.kill('SIGKILL'), 15000);
    const [code] = await once(child, 'close');
    clearTimeout(timer);
    assert.equal(code, 2, output);
    assert.match(
      output,
      /Pipe the secret on stdin, or omit the stdin flag to use the hidden prompt/
    );
  }
  assert.equal(creates().length, 0);
});

test('aws --print-commands prints the setup Struct made, with the region, and connects nothing', async () => {
  const { code, data } = await connect(['aws', '--print-commands', '--region', 'eu-west-1']);
  assert.equal(code, 0);
  assert.equal(data.generated.external_id, 'struct-0123456789abcdef-0123456789abcdef01234567');
  const setupCall = struct.state.requests.find((r) => r.path === '/api/connections/setup');
  assert.deepEqual(JSON.parse(setupCall.body), {
    provider: 'aws',
    fields: { region: 'eu-west-1' },
  });
  assert.equal(creates().length, 0);
  const text = await runCli(['connect', 'aws', '--print-commands'], {
    home,
    server: struct.origin(),
    env: env(),
  });
  assert.equal(text.code, 0);
  assert.match(text.stdout, /aws iam create-role/);
  assert.match(text.stdout, /# Then connect:\n# struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ connect aws --role-arn <role-arn>/);
  assert.match(text.stderr, /Struct never runs them/);
  // A provider without setup commands says so; --print-commands takes no secrets.
  const refused = await runCli(['connect', 'datadog', '--print-commands', '--json'], {
    home,
    server: struct.origin(),
    env: env(),
  });
  assert.equal(JSON.parse(refused.stdout).error.code, 'setup_not_supported');
});

test('aws --print-commands takes the region from AWS_REGION, and --region over it', async () => {
  const setupBodies = () =>
    struct.state.requests
      .filter((r) => r.path === '/api/connections/setup')
      .map((r) => JSON.parse(r.body));
  const fromEnv = await connect(['aws', '--print-commands'], { AWS_REGION: 'eu-west-1' });
  assert.equal(fromEnv.code, 0);
  const flagWins = await connect(['aws', '--print-commands', '--region', 'us-west-2'], {
    AWS_REGION: 'eu-west-1',
  });
  assert.equal(flagWins.code, 0);
  // Neither given: no region is sent, and the server uses the catalog default.
  const neither = await connect(['aws', '--print-commands'], { AWS_REGION: undefined });
  assert.equal(neither.code, 0);
  // Secrets and other fields' variables are never sent for setup.
  const others = await connect(['aws', '--print-commands'], {
    AWS_REGION: undefined,
    AWS_ROLE_ARN: 'arn:aws:iam::123456789012:role/R',
    STRUCT_AWS_EXTERNAL_ID: 'struct-0123456789abcdef-0123456789abcdef01234567',
  });
  assert.equal(others.code, 0);
  assert.deepEqual(setupBodies(), [
    { provider: 'aws', fields: { region: 'eu-west-1' } },
    { provider: 'aws', fields: { region: 'us-west-2' } },
    { provider: 'aws', fields: {} },
    { provider: 'aws', fields: {} },
  ]);
  assert.equal(creates().length, 0);
});

test('snowflake --print-commands sends the user, warehouse and account, and prints only the public key', async () => {
  const { code, data } = await connect([
    'snowflake',
    '--print-commands',
    '--user',
    'struct_reader',
    '--warehouse',
    'ANALYTICS',
    '--account',
    'myorg-acct',
  ]);
  assert.equal(code, 0);
  assert.equal(data.generated.key_pair_id, 'sfk_0123456789abcdefghij');
  const setupCall = struct.state.requests.find((r) => r.path === '/api/connections/setup');
  assert.deepEqual(JSON.parse(setupCall.body), {
    provider: 'snowflake',
    fields: { username: 'struct_reader', warehouse: 'ANALYTICS', account_identifier: 'myorg-acct' },
  });
  const text = await runCli(['connect', 'snowflake', '--print-commands'], {
    home,
    server: struct.origin(),
    env: env(),
  });
  assert.equal(text.code, 0);
  assert.match(text.stdout, /SET RSA_PUBLIC_KEY = 'MIIBIjAN'/);
  assert.match(
    text.stdout,
    /# Then connect:\n# struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ connect snowflake --account <account-identifier> --user STRUCT_READER --key-pair sfk_/
  );
  assert.doesNotMatch(text.stdout, /PRIVATE KEY/);
  assert.equal(creates().length, 0);
});

test('snowflake without the key pair names --print-commands and sends nothing', async () => {
  const output = await runCli(['connect', 'snowflake', '--account', 'myorg-acct', '--json'], {
    home,
    server: struct.origin(),
    env: env(),
  });
  assert.equal(output.code, 2);
  const error = JSON.parse(output.stdout).error;
  assert.equal(error.code, 'missing_fields');
  assert.match(error.message, /--key-pair \(or SNOWFLAKE_KEY_PAIR\).*--print-commands/);
  assert.equal(creates().length, 0);
});

test('custom-mcp --auth oauth prints the link, waits for the authorization, then saves with it', async () => {
  let polls = 0;
  const previous = struct.state.api;
  struct.state.api = (request) => {
    if (request.method === 'POST' && request.path === '/api/custom-mcp-providers/oauth/start') {
      return {
        status: 200,
        body: {
          authorizationUrl: 'https://auth.example.com/authorize?state=x',
          oauthSessionId: 'sess-1',
        },
      };
    }
    if (
      request.method === 'GET' &&
      request.path === '/api/custom-mcp-providers/oauth/sessions/sess-1'
    ) {
      polls += 1;
      return { status: 200, body: { status: polls < 2 ? 'pending' : 'complete' } };
    }
    return previous(request);
  };
  const output = await runCli(
    [
      'connect',
      'custom-mcp',
      '--url',
      'https://mcp.example.com/mcp',
      '--auth',
      'oauth',
      '--name',
      'Docs MCP',
      '--json',
    ],
    { home, server: struct.origin(), env: env({ STRUCT_POLL_INTERVAL_MS: '20' }) }
  );
  assert.equal(output.code, 0, output.stderr);
  const [waiting, done] = output.lines.map((line) => JSON.parse(line));
  assert.deepEqual(waiting, {
    status: 'waiting_for_human',
    provider: 'custom_mcp',
    url: 'https://auth.example.com/authorize?state=x',
    sessionId: 'sess-1',
  });
  assert.equal(done.created, true);
  assert.deepEqual(lastBody().fields, {
    url: 'https://mcp.example.com/mcp',
    authType: 'oauth',
    oauthSessionId: 'sess-1',
  });
  assert.equal(polls, 2);
});

test('custom-mcp --auth oauth sends an admin-created client only to the OAuth start, never prints its secret', async () => {
  const secret = ' admin secret+/= ';
  let started;
  const previous = struct.state.api;
  struct.state.api = (request) => {
    if (request.method === 'POST' && request.path === '/api/custom-mcp-providers/oauth/start') {
      started = request.body;
      return {
        status: 200,
        body: { authorizationUrl: 'https://auth.example.com/a', oauthSessionId: 'sess-1' },
      };
    }
    if (request.path === '/api/custom-mcp-providers/oauth/sessions/sess-1') {
      return { status: 200, body: { status: 'complete' } };
    }
    return previous(request);
  };
  const output = await runCli(
    [
      'connect',
      'custom-mcp',
      '--url',
      'https://mcp.example.com/mcp',
      '--auth',
      'oauth',
      '--oauth-client-id',
      'admin-client',
      '--oauth-client-auth-method',
      'client_secret_basic',
      '--name',
      'Docs MCP',
      '--json',
    ],
    {
      home,
      server: struct.origin(),
      env: env({ STRUCT_POLL_INTERVAL_MS: '20', MCP_OAUTH_CLIENT_SECRET: secret }),
    }
  );
  struct.state.api = previous;
  assert.equal(output.code, 0, output.stderr);
  assert.deepEqual(started, {
    url: 'https://mcp.example.com/mcp',
    clientId: 'admin-client',
    clientSecret: secret,
    clientAuthMethod: 'client_secret_basic',
  });
  assert.deepEqual(lastBody().fields, {
    url: 'https://mcp.example.com/mcp',
    authType: 'oauth',
    oauthSessionId: 'sess-1',
  });
  for (const request of struct.state.requests) {
    if (request.path !== '/api/custom-mcp-providers/oauth/start') {
      assert.ok(!JSON.stringify(request.body ?? '').includes('admin secret'), request.path);
    }
  }
  assert.ok(!output.stdout.includes('admin secret') && !output.stderr.includes('admin secret'));
});

test('custom-mcp --auth oauth stops on a declined or expired authorization and saves nothing', async () => {
  for (const [answer, code] of [
    [{ status: 200, body: { status: 'failed' } }, 'oauth_failed'],
    [
      { status: 404, body: { detail: 'OAuth session not found or expired. Authorize again.' } },
      'oauth_session_expired',
    ],
  ]) {
    const previous = struct.state.api;
    struct.state.api = (request) => {
      if (request.path === '/api/custom-mcp-providers/oauth/start') {
        return {
          status: 200,
          body: { authorizationUrl: 'https://auth.example.com/a', oauthSessionId: 's' },
        };
      }
      if (request.path === '/api/custom-mcp-providers/oauth/sessions/s') return answer;
      return previous(request);
    };
    const output = await runCli(
      [
        'connect',
        'custom-mcp',
        '--url',
        'https://mcp.example.com/mcp',
        '--auth',
        'oauth',
        '--json',
      ],
      { home, server: struct.origin(), env: env({ STRUCT_POLL_INTERVAL_MS: '20' }) }
    );
    assert.equal(output.code, 1);
    assert.equal(JSON.parse(output.lines.at(-1)).error.code, code);
    struct.state.api = previous;
  }
  assert.equal(creates().length, 0);
});

function oauthApi(sessionStatus = 'complete') {
  const previous = struct.state.api;
  struct.state.api = (request) => {
    if (request.method === 'POST' && request.path === '/api/custom-mcp-providers/oauth/start') {
      return {
        status: 200,
        body: { authorizationUrl: 'https://auth.example.com/a', oauthSessionId: 'sess-1' },
      };
    }
    if (request.path === '/api/custom-mcp-providers/oauth/sessions/sess-1') {
      return { status: 200, body: { status: sessionStatus } };
    }
    return previous(request);
  };
}

test('custom-mcp --auth oauth --test-only authorizes first, then tests with it and saves nothing', async () => {
  oauthApi();
  const output = await runCli(
    [
      'connect',
      'custom-mcp',
      '--url',
      'https://mcp.example.com/mcp',
      '--auth',
      'oauth',
      '--test-only',
      '--json',
    ],
    { home, server: struct.origin(), env: env({ STRUCT_POLL_INTERVAL_MS: '20' }) }
  );
  assert.equal(output.code, 0, output.stderr);
  const paths = struct.state.requests.map((r) => r.path);
  const start = paths.indexOf('/api/custom-mcp-providers/oauth/start');
  const tested = paths.indexOf('/api/connections/test');
  assert.ok(start >= 0 && tested > start, `authorize before the test: ${paths.join(', ')}`);
  assert.deepEqual(JSON.parse(struct.state.requests[tested].body).fields, {
    url: 'https://mcp.example.com/mcp',
    auth_type: 'oauth',
    oauth_session_id: 'sess-1',
  });
  assert.equal(creates().length, 0);
});

test('custom-mcp --auth oauth --test-only with a name is refused before any authorization starts', async () => {
  oauthApi();
  const output = await runCli(
    [
      'connect',
      'custom-mcp',
      '--url',
      'https://mcp.example.com/mcp',
      '--auth',
      'oauth',
      '--test-only',
      '--name',
      'Docs',
      '--json',
    ],
    { home, server: struct.origin(), env: env({ STRUCT_POLL_INTERVAL_MS: '20' }) }
  );
  assert.equal(output.code, 2);
  assert.equal(JSON.parse(output.lines.at(-1)).error.code, 'usage_error');
  assert.ok(
    !struct.state.requests.some((r) => r.path.startsWith('/api/custom-mcp-providers/oauth'))
  );
});

test('custom-mcp --auth oauth still prints the link and waits when prompts are disabled', async () => {
  oauthApi();
  const output = await runCli(
    ['connect', 'custom-mcp', '--url', 'https://mcp.example.com/mcp', '--auth', 'oauth', '--json'],
    {
      home,
      server: struct.origin(),
      env: env({ STRUCT_POLL_INTERVAL_MS: '20', STRUCT_PROMPT_DISABLED: '1' }),
    }
  );
  assert.equal(output.code, 0, output.stderr);
  const [waiting, done] = output.lines.map((line) => JSON.parse(line));
  assert.equal(waiting.status, 'waiting_for_human');
  assert.equal(waiting.url, 'https://auth.example.com/a');
  assert.equal(done.created, true);
  assert.equal(creates().length, 1);
});

test('waiting for an authorization never outlives its deadline', async () => {
  const { waitForAuthorization } = await import('../dist/commands/custom-mcp-oauth.js');
  // Each poll asks for no more than the time left.
  let clock = 0;
  const asked = [];
  await assert.rejects(
    waitForAuthorization(
      async (timeLeft) => {
        asked.push(timeLeft());
        clock += 400;
        return 'pending';
      },
      { deadline: 1000, pollMs: 0, now: () => clock }
    ),
    (error) => error.code === 'timeout'
  );
  assert.deepEqual(asked, [1000, 600, 200]);
  // A final answer that arrives after the deadline is not accepted.
  clock = 0;
  await assert.rejects(
    waitForAuthorization(
      async () => {
        clock = 1500;
        return 'complete';
      },
      { deadline: 1000, pollMs: 0, now: () => clock }
    ),
    (error) => error.code === 'timeout'
  );
  // The time left is measured when the request is sent: a login renewal before it uses up time.
  clock = 0;
  const sent = [];
  await assert.rejects(
    waitForAuthorization(
      async (timeLeft) => {
        clock += 700; // renewing the login
        const left = timeLeft();
        sent.push(left);
        if (left < 100) throw Object.assign(new Error('late'), { code: 'timeout' });
        return 'pending';
      },
      { deadline: 1000, pollMs: 0, now: () => clock }
    ),
    (error) => error.code === 'timeout'
  );
  // Measured after each renewal: the first is sent with 300 ms left; the second, past the deadline, is not.
  assert.deepEqual(sent, [300, -400]);
  // A 404 that arrives after the deadline (the session expired while the request ran) is the timeout, not
  // an expired session: the deadline is checked before the refusal is read.
  const { ApiError } = await import('../dist/api/errors.js');
  clock = 0;
  await assert.rejects(
    waitForAuthorization(
      async () => {
        clock = 1500;
        throw new ApiError('not_found', 'gone', 404, {});
      },
      { deadline: 1000, pollMs: 0, now: () => clock }
    ),
    (error) => error.code === 'timeout'
  );
});

test('waiting for an authorization retries a brief outage, never reads it as expired', async () => {
  const { waitForAuthorization } = await import('../dist/commands/custom-mcp-oauth.js');
  const { ApiError } = await import('../dist/api/errors.js');
  const unavailable = () =>
    new ApiError('session_store_unavailable', 'Try again in a moment.', 503, {});
  // Two 503s, then the authorization finishes.
  const answers = [unavailable(), unavailable(), 'complete'];
  const result = await waitForAuthorization(
    async () => {
      const next = answers.shift();
      if (next instanceof Error) throw next;
      return next;
    },
    { deadline: Date.now() + 60_000, pollMs: 0 }
  );
  assert.equal(result, 'complete');
  // An outage that doesn't end is reported as itself after a few tries, not as an expired session.
  let calls = 0;
  await assert.rejects(
    waitForAuthorization(
      async () => {
        calls += 1;
        throw unavailable();
      },
      { deadline: Date.now() + 60_000, pollMs: 0 }
    ),
    (error) => error.code === 'session_store_unavailable'
  );
  assert.equal(calls, 6);
  // A 404 is still an expired or unknown session.
  await assert.rejects(
    waitForAuthorization(
      async () => {
        throw new ApiError('not_found', 'gone', 404, {});
      },
      { deadline: Date.now() + 60_000, pollMs: 0 }
    ),
    (error) => error.code === 'oauth_session_expired'
  );
});

test('custom-mcp with a bearer token takes it from MCP_AUTH_VALUE, never repeated', async () => {
  const { code, stdout, stderr } = await connect(
    ['custom-mcp', '--url', 'https://mcp.example.com/mcp', '--auth', 'bearer'],
    { MCP_AUTH_VALUE: SECRET }
  );
  assert.equal(code, 0, stderr);
  assert.deepEqual(lastBody().fields, {
    url: 'https://mcp.example.com/mcp',
    authType: 'bearer',
    authValue: SECRET,
  });
  assert.doesNotMatch(stdout + stderr, new RegExp(SECRET));
});

test('aws without the External ID names --print-commands and sends nothing', async () => {
  const output = await runCli(
    ['connect', 'aws', '--role-arn', 'arn:aws:iam::123456789012:role/R', '--json'],
    { home, server: struct.origin(), env: env() }
  );
  assert.equal(output.code, 2);
  const error = JSON.parse(output.stdout).error;
  assert.equal(error.code, 'missing_fields');
  assert.match(error.message, /--external-id \(or STRUCT_AWS_EXTERNAL_ID\).*--print-commands/);
  assert.equal(creates().length, 0);
});

const propagating = (window) => ({
  status: 409,
  body: {
    detail: {
      code: 'permissions_propagating',
      message: 'AWS refused to let Struct assume the role (AccessDenied).',
      retryAfterSeconds: 0,
      retryWindowSeconds: window,
    },
  },
});

test('aws: a role AWS still refuses is tried again within the server window, then connects', async () => {
  refusal = [propagating(90), propagating(90)];
  const { code, data } = await connect([
    'aws',
    '--role-arn',
    'arn:aws:iam::123456789012:role/R',
    '--external-id',
    'struct-0123',
    '--name',
    'Prod AWS',
  ]);
  assert.equal(code, 0);
  assert.equal(data.created, true);
  assert.equal(creates().length, 3);
  assert.deepEqual(lastBody(), {
    provider: 'aws',
    fields: {
      roleArn: 'arn:aws:iam::123456789012:role/R',
      region: 'us-east-1',
      externalId: 'struct-0123',
    },
    name: 'Prod AWS',
  });
});

test('aws: once the window has passed the refusal is the result', async () => {
  refusal = propagating(0);
  const output = await runCli(
    ['connect', 'aws', '--role-arn', 'arn:aws:iam::123456789012:role/R', '--json'],
    { home, server: struct.origin(), env: env({ STRUCT_AWS_EXTERNAL_ID: 'struct-0123' }) }
  );
  assert.equal(output.code, 1);
  assert.equal(JSON.parse(output.stdout).error.code, 'permissions_propagating');
  assert.equal(creates().length, 1);
});

test('a -- before the subcommand also ends options: nothing is sent', async () => {
  const output = await runCli(['--', 'connect', 'render', '--api-key', SECRET, '--json'], {
    home,
    server: struct.origin(),
    env: env(),
  });
  assert.notEqual(output.code, 0);
  assert.doesNotMatch(output.stdout + output.stderr, new RegExp(SECRET));
  assert.ok(!struct.state.requests.some((r) => r.path.startsWith('/api/connections')));
});

// ── Google Cloud: the key file, setup commands and key rotation ─────────────

const GCP_KEY = JSON.stringify({
  type: 'service_account',
  client_email: 'struct-agent@acme-prod-123.iam.gserviceaccount.com',
  private_key: SECRET,
});

function keyFile(name = 'struct-agent-key.json', text = GCP_KEY) {
  const path = join(home, name);
  writeFileSync(path, text);
  return path;
}

test('gcp: the key comes from --key-file, as its contents, and the project from --project', async () => {
  const path = keyFile();
  const { code, data, stdout, stderr } = await connect([
    'gcp',
    '--project',
    'acme-prod-123',
    '--key-file',
    path,
    '--name',
    'Prod GCP',
  ]);
  assert.equal(code, 0, stderr);
  assert.equal(data.connection.provider, 'gcloud');
  assert.deepEqual(lastBody(), {
    provider: 'gcloud',
    fields: { projectId: 'acme-prod-123', serviceAccountKey: GCP_KEY },
    name: 'Prod GCP',
  });
  assert.doesNotMatch(stdout + stderr, new RegExp(SECRET));
  assert.doesNotMatch(stderr, /shell history/); // a file flag is not a secret on the command line
});

test('gcp: GOOGLE_APPLICATION_CREDENTIALS names the key file, and any other way of giving the key wins', async () => {
  const fromEnv = await connect(['gcp', '--project', 'acme-prod-123'], {
    GOOGLE_APPLICATION_CREDENTIALS: keyFile(),
  });
  assert.equal(fromEnv.code, 0, fromEnv.stderr);
  assert.equal(lastBody().fields.serviceAccountKey, GCP_KEY);
  assert.match(fromEnv.stderr, /GOOGLE_APPLICATION_CREDENTIALS/);
  // Set for other tools, the variable never blocks stdin or GCP_SERVICE_ACCOUNT_KEY.
  const other = keyFile('other.json', '{"type":"service_account","client_email":"x@y"}');
  const piped = await connect(
    ['gcp', '--project', 'acme-prod-123', '--stdin'],
    { GOOGLE_APPLICATION_CREDENTIALS: other },
    GCP_KEY
  );
  assert.equal(piped.code, 0, piped.stderr);
  assert.equal(lastBody().fields.serviceAccountKey, GCP_KEY);
  const contents = await connect(['gcp', '--project', 'acme-prod-123'], {
    GOOGLE_APPLICATION_CREDENTIALS: other,
    GCP_SERVICE_ACCOUNT_KEY: GCP_KEY,
  });
  assert.equal(contents.code, 0);
  assert.equal(lastBody().fields.serviceAccountKey, GCP_KEY);
});

test('gcp: a missing key or an unreadable file is a usage error naming the flags, never the path', async () => {
  const missing = await connect(['gcp', '--project', 'acme-prod-123'], {
    GOOGLE_APPLICATION_CREDENTIALS: undefined,
    GCP_SERVICE_ACCOUNT_KEY: undefined,
  });
  assert.equal(missing.code, 2);
  assert.equal(missing.data.error.code, 'missing_fields');
  assert.match(missing.data.error.message, /--key-file \(or GOOGLE_APPLICATION_CREDENTIALS/);
  const hidden = join(home, 'no-such-dir-SECRET', 'key.json');
  const unreadable = await connect(['gcp', '--project', 'acme-prod-123', '--key-file', hidden]);
  assert.equal(unreadable.code, 2);
  assert.equal(unreadable.data.error.code, 'file_unreadable');
  assert.doesNotMatch(unreadable.stdout, /no-such-dir/);
  const both = await connect([
    'gcp',
    '--project',
    'acme-prod-123',
    '--key-file',
    keyFile(),
    '--service-account-key',
    'x',
  ]);
  assert.equal(both.code, 2);
  assert.equal(creates().length, 0);
});

test('gcp: a key the server refuses as not a key file is shown with its code, never the key', async () => {
  refusal = {
    status: 400,
    body: {
      detail: {
        code: 'invalid_service_account_key',
        message: 'service_account_key must be a Google Cloud service account key file (JSON ...).',
      },
    },
  };
  const { code, data, stdout } = await connect(['gcp', '--project', 'acme-prod-123'], {
    GCP_SERVICE_ACCOUNT_KEY: `not json ${SECRET}`,
  });
  assert.equal(code, 1);
  assert.equal(data.error.code, 'invalid_service_account_key');
  assert.doesNotMatch(stdout, new RegExp(SECRET));
});

test('gcp: roles Google Cloud has not applied yet are tried again within the server window', async () => {
  refusal = [
    {
      status: 409,
      body: {
        detail: {
          code: 'permissions_propagating',
          message: 'Google Cloud refused to let it read Cloud Logging in this project.',
          retryAfterSeconds: 0,
          retryWindowSeconds: 90,
        },
      },
    },
  ];
  const { code } = await connect(['gcp', '--project', 'acme-prod-123', '--key-file', keyFile()]);
  assert.equal(code, 0);
  assert.equal(creates().length, 2);
});

test('gcp --print-commands sends only the project, from --project or GOOGLE_CLOUD_PROJECT', async () => {
  const bodies = () =>
    struct.state.requests
      .filter((r) => r.path === '/api/connections/setup')
      .map((r) => JSON.parse(r.body));
  const printed = await connect(['gcp', '--print-commands', '--project', 'acme-prod-123']);
  assert.equal(printed.code, 0);
  assert.match(
    printed.data.commands[0].text,
    /gcloud iam service-accounts create struct-agent .*--project acme-prod-123/
  );
  assert.equal(
    printed.data.connectCommand,
    `struct --mode cloud --server ${struct.origin()} connect gcp --project acme-prod-123 --key-file struct-agent-key.json`
  );
  const text = await runCli(['connect', 'gcp', '--print-commands', '--project', 'acme-prod-123'], {
    home,
    server: struct.origin(),
    env: env(),
  });
  assert.equal(text.code, 0, text.stderr);
  assert.match(text.stdout, /^# Create Struct's service account/m);
  assert.match(
    text.stdout,
    /keys create struct-agent-key\.json --iam-account struct-agent@acme-prod-123/
  );
  assert.match(
    text.stdout,
    /^# Then connect:\n# struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ connect gcp --project acme-prod-123 --key-file struct-agent-key\.json$/m
  );
  assert.doesNotMatch(text.stdout, /aws|external_id/i);
  const fromEnv = await connect(['gcp', '--print-commands'], {
    GOOGLE_CLOUD_PROJECT: 'acme-staging',
    GCP_SERVICE_ACCOUNT_KEY: SECRET,
  });
  assert.equal(fromEnv.code, 0);
  assert.equal(fromEnv.data.connectCommand.includes('--project acme-staging'), true);
  assert.deepEqual(bodies(), [
    { provider: 'gcloud', fields: { project_id: 'acme-prod-123' } },
    { provider: 'gcloud', fields: { project_id: 'acme-prod-123' } },
    { provider: 'gcloud', fields: { project_id: 'acme-staging' } },
  ]);
  const withKey = await connect(['gcp', '--print-commands', '--key-file', keyFile()]);
  assert.equal(withKey.code, 2);
  assert.equal(creates().length, 0);
});

test('connections rotate reads the new key file, retries a propagating refusal and sends only the key', async () => {
  const previous = struct.state.api;
  let refusals = 1;
  struct.state.api = (request) => {
    if (request.method === 'GET' && request.path === '/api/connections/gcp-1') {
      return {
        status: 200,
        body: {
          id: 'gcp-1',
          kind: 'observability',
          provider: 'gcloud',
          name: 'Prod GCP',
          config: {},
        },
      };
    }
    if (request.method === 'POST' && request.path === '/api/connections/gcp-1/rotate') {
      if (refusals-- > 0) {
        return {
          status: 409,
          body: {
            detail: {
              code: 'permissions_propagating',
              message: 'Google Cloud refused.',
              retryAfterSeconds: 0,
              retryWindowSeconds: 90,
            },
          },
        };
      }
      return {
        status: 200,
        body: {
          message: 'Replaced the service account key of Prod GCP. Required access verified.',
          connection: {
            id: 'gcp-1',
            kind: 'observability',
            provider: 'gcloud',
            name: 'Prod GCP',
            health: { status: 'ok' },
          },
        },
      };
    }
    return previous(request);
  };
  const output = await runCli(
    ['connections', 'rotate', 'gcp-1', '--key-file', keyFile('new.json'), '--json'],
    { home, server: struct.origin(), env: env() }
  );
  assert.equal(output.code, 0, output.stderr);
  assert.equal(JSON.parse(output.stdout).connection.id, 'gcp-1');
  const rotations = struct.state.requests.filter((r) => r.path === '/api/connections/gcp-1/rotate');
  assert.equal(rotations.length, 2);
  assert.deepEqual(JSON.parse(rotations.at(-1).body), {
    fields: { service_account_key: GCP_KEY },
  });
  assert.doesNotMatch(output.stdout + output.stderr, new RegExp(SECRET));
  // No key: a usage error naming where it comes from; an unknown option is never echoed.
  const none = await runCli(['connections', 'rotate', 'gcp-1', '--json'], {
    home,
    server: struct.origin(),
    env: env({ GOOGLE_APPLICATION_CREDENTIALS: undefined, GCP_SERVICE_ACCOUNT_KEY: undefined }),
  });
  assert.equal(none.code, 2);
  assert.match(JSON.parse(none.stdout).error.message, /--key-file/);
  const stray = await runCli(
    ['connections', 'rotate', 'gcp-1', `--${SECRET.toLowerCase()}`, '--json'],
    {
      home,
      server: struct.origin(),
      env: env(),
    }
  );
  assert.equal(stray.code, 2);
  assert.doesNotMatch(stray.stdout, /sk-live/);
  assert.equal(rotations.length, 2);
});

test('a key given in the id position is never repeated in the error', async () => {
  for (const command of [
    ['connections', 'rotate', GCP_KEY, '--json'],
    ['connections', 'show', GCP_KEY, '--json'],
  ]) {
    const output = await runCli(command, { home, server: struct.origin(), env: env() });
    assert.equal(output.code, 2);
    assert.equal(JSON.parse(output.stdout).error.code, 'usage_error');
    assert.doesNotMatch(output.stdout + output.stderr, new RegExp(SECRET));
    assert.doesNotMatch(output.stdout + output.stderr, /private_key|client_email/);
  }
  assert.equal(
    struct.state.requests.filter((r) => r.path.startsWith('/api/connections/')).length,
    0
  );
});

test('gcp: a key file over 1 MB is refused without reading it all or sending anything', async () => {
  const big = keyFile('big.json', 'x'.repeat(2 * 1024 * 1024));
  const { code, data } = await connect(['gcp', '--project', 'acme-prod-123', '--key-file', big]);
  assert.equal(code, 2);
  assert.equal(data.error.code, 'file_too_large');
  assert.equal(creates().length, 0);
});

test('connections rotate collects only what the catalog says a rotation takes', async () => {
  const previous = struct.state.api;
  struct.state.api = (request) => {
    if (request.method === 'GET' && request.path === '/api/connections/dd-1') {
      return {
        status: 200,
        body: { id: 'dd-1', kind: 'observability', provider: 'datadog', name: 'DD', config: {} },
      };
    }
    return previous(request);
  };
  const output = await runCli(['connections', 'rotate', 'dd-1', '--json'], {
    home,
    server: struct.origin(),
    env: env({ DATADOG_API_KEY: SECRET }),
  });
  assert.equal(output.code, 1);
  assert.equal(JSON.parse(output.stdout).error.code, 'rotate_not_supported');
  assert.ok(!struct.state.requests.some((r) => r.path.endsWith('/rotate')));
});

test('gcp: an explicitly given empty key is missing, never replaced by GOOGLE_APPLICATION_CREDENTIALS', async () => {
  const ambient = {
    GOOGLE_APPLICATION_CREDENTIALS: keyFile('ambient.json'),
    GCP_SERVICE_ACCOUNT_KEY: undefined,
  };
  const empty = keyFile('empty.json', '');
  for (const [args, stdin] of [
    [['--key-file', empty], ''],
    [['--service-account-key-stdin'], ''],
  ]) {
    const output = await connect(['gcp', '--project', 'acme-prod-123', ...args], ambient, stdin);
    assert.equal(output.code, 2, output.stdout);
    assert.equal(output.data.error.code, 'missing_fields');
    assert.doesNotMatch(output.stderr, /GOOGLE_APPLICATION_CREDENTIALS\./);
  }
  assert.equal(creates().length, 0);

  const previous = struct.state.api;
  struct.state.api = (request) =>
    request.method === 'GET' && request.path === '/api/connections/gcp-1'
      ? {
          status: 200,
          body: {
            id: 'gcp-1',
            kind: 'observability',
            provider: 'gcloud',
            name: 'Prod GCP',
            config: {},
          },
        }
      : previous(request);
  try {
    for (const [args, stdin] of [
      [['--key-file', empty], ''],
      [['--service-account-key-stdin'], ''],
    ]) {
      const output = await runCli(['connections', 'rotate', 'gcp-1', ...args, '--json'], {
        home,
        server: struct.origin(),
        env: env(ambient),
        stdin,
      });
      assert.equal(output.code, 2, output.stdout);
      assert.equal(JSON.parse(output.stdout).error.code, 'missing_fields');
    }
    assert.equal(
      struct.state.requests.filter((r) => r.path === '/api/connections/gcp-1/rotate').length,
      0
    );
  } finally {
    struct.state.api = previous;
  }
});

test(
  'the key-file reader consumes at most SECRET_FILE_LIMIT + 1 bytes, even from an endless file',
  { timeout: 10_000, skip: process.platform === 'win32' },
  async () => {
    const { readAtMost, readSecretFile, SECRET_FILE_LIMIT } =
      await import('../dist/commands/connect.js');
    // /dev/zero never ends: a whole-file read would never return.
    const bytes = await readAtMost('/dev/zero', SECRET_FILE_LIMIT);
    assert.equal(bytes.length, SECRET_FILE_LIMIT + 1);
    await assert.rejects(readSecretFile('/dev/zero', '--key-file'), (error) => {
      assert.equal(error.code, 'file_too_large');
      return true;
    });
  }
);

test('connections rotate names its own usage for a stray argument', async () => {
  const previous = struct.state.api;
  struct.state.api = (request) =>
    request.method === 'GET' && request.path === '/api/connections/gcp-1'
      ? {
          status: 200,
          body: {
            id: 'gcp-1',
            kind: 'observability',
            provider: 'gcloud',
            name: 'Prod GCP',
            config: {},
          },
        }
      : previous(request);
  try {
    const output = await runCli(['connections', 'rotate', 'gcp-1', 'extra', '--json'], {
      home,
      server: struct.origin(),
      env: env({ GCP_SERVICE_ACCOUNT_KEY: GCP_KEY }),
    });
    assert.equal(output.code, 2);
    assert.equal(
      JSON.parse(output.stdout).error.message,
      `Unexpected argument after the connection id. Give values as --flag value; run \`struct --mode cloud --server ${struct.origin()} connections rotate --help\`.`
    );
    assert.equal(
      struct.state.requests.filter((r) => r.path === '/api/connections/gcp-1/rotate').length,
      0
    );
    // connect keeps its own wording.
    const connect = await runCli(['connect', 'gcp', 'extra', '--json'], {
      home,
      server: struct.origin(),
      env: env(),
    });
    assert.match(
      JSON.parse(connect.stdout).error.message,
      /after the provider.*struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ connect --help/
    );
  } finally {
    struct.state.api = previous;
  }
});

const DIRECTORY = 'aaaaaaaa-0000-4000-8000-000000000001';
const APP = 'bbbbbbbb-0000-4000-8000-000000000002';
const SUBSCRIPTION = 'cccccccc-0000-4000-8000-000000000003';
const WORKSPACE = 'dddddddd-0000-4000-8000-000000000004';

test('azure --print-commands sends the client ID, subscription, region and resource group, never a secret', async () => {
  const setupBodies = () =>
    struct.state.requests
      .filter((r) => r.path === '/api/connections/setup')
      .map((r) => JSON.parse(r.body));
  const { code } = await connect(
    [
      'azure',
      '--print-commands',
      '--client-id',
      APP,
      '--resource-group',
      'rg-alerts',
      '--region',
      'westeurope',
    ],
    { AZURE_SUBSCRIPTION_ID: SUBSCRIPTION, AZURE_CLIENT_SECRET: SECRET, AZURE_TENANT_ID: DIRECTORY }
  );
  assert.equal(code, 0);
  assert.deepEqual(setupBodies(), [
    {
      provider: 'azure',
      fields: {
        client_id: APP,
        resource_group: 'rg-alerts',
        region: 'westeurope',
        subscription_id: SUBSCRIPTION,
      },
    },
  ]);
  // The connection's other values are not setup values; a secret flag is refused before anything is sent.
  for (const extra of [
    ['--tenant-id', DIRECTORY],
    ['--workspace-id', WORKSPACE],
    ['--client-secret-stdin'],
  ]) {
    const output = await runCli(['connect', 'azure', '--print-commands', ...extra, '--json'], {
      home,
      server: struct.origin(),
      env: env(),
    });
    assert.equal(output.code, 2, extra.join(' '));
  }
  assert.equal(setupBodies().length, 1);
  assert.equal(creates().length, 0);
  // --resource-group belongs to the setup only.
  const connectWithGroup = await runCli(
    ['connect', 'azure', '--resource-group', 'rg-alerts', '--json'],
    { home, server: struct.origin(), env: env() }
  );
  assert.equal(connectWithGroup.code, 2);
  assert.equal(creates().length, 0);
});

test('azure: the client secret from the environment, IDs as flags, a 403 tried again within the window', async () => {
  refusal = [propagating(300)];
  const { code, data, stdout, stderr } = await connect(
    [
      'azure',
      '--tenant-id',
      DIRECTORY,
      '--client-id',
      APP,
      '--subscription-id',
      SUBSCRIPTION,
      '--region',
      'westeurope',
      '--workspace-id',
      WORKSPACE,
      '--name',
      'Prod Azure',
      '--instructions',
      'Production logs',
    ],
    { AZURE_CLIENT_SECRET: SECRET }
  );
  assert.equal(code, 0, stderr);
  assert.equal(data.created, true);
  assert.equal(creates().length, 2);
  assert.deepEqual(lastBody(), {
    provider: 'azure',
    fields: {
      azureTenantId: DIRECTORY,
      clientId: APP,
      clientSecret: SECRET,
      subscriptionId: SUBSCRIPTION,
      region: 'westeurope',
      workspaceId: WORKSPACE,
    },
    name: 'Prod Azure',
    instructions: 'Production logs',
  });
  assert.doesNotMatch(stdout + stderr, new RegExp(SECRET));
});

test('azure without the client secret names its variable and sends nothing', async () => {
  const output = await runCli(
    [
      'connect',
      'azure',
      '--tenant-id',
      DIRECTORY,
      '--client-id',
      APP,
      '--subscription-id',
      SUBSCRIPTION,
      '--workspace-id',
      WORKSPACE,
      '--json',
    ],
    { home, server: struct.origin(), env: env() }
  );
  assert.equal(output.code, 2);
  const error = JSON.parse(output.stdout).error;
  assert.equal(error.code, 'missing_fields');
  assert.match(error.message, /AZURE_CLIENT_SECRET \(or --client-secret-stdin\)/);
  assert.equal(creates().length, 0);
});

// ── Kubernetes ──────────────────────────────────────────────────────────────

const CA = '-----BEGIN CERTIFICATE-----\nMIIBsyntheticTestCa\n-----END CERTIFICATE-----\n';
const KUBECONFIG = `apiVersion: v1
current-context: prod
contexts: [{name: prod, context: {cluster: prod, user: prod}}]
clusters: [{name: prod, cluster: {server: "https://kube.example.com"}}]
users: [{name: prod, user: {token: "${SECRET}"}}]
`;

test('kubernetes --print-commands sends only the namespace and connects nothing', async () => {
  const { code } = await connect(['kubernetes', '--print-commands', '--namespace', 'struct'], {
    K8S_TOKEN: SECRET,
  });
  assert.equal(code, 0);
  const setupCall = struct.state.requests.find((r) => r.path === '/api/connections/setup');
  assert.deepEqual(JSON.parse(setupCall.body), {
    provider: 'kubernetes',
    fields: { default_namespace: 'struct' },
  });
  assert.equal(creates().length, 0);
  const refused = await runCli(
    ['connect', 'kubernetes', '--print-commands', '--kubeconfig', 'x', '--json'],
    { home, server: struct.origin(), env: env() }
  );
  assert.equal(refused.code, 2);
  assert.match(JSON.parse(refused.stdout).error.message, /--print-commands takes only --namespace/);
});

test('kubernetes: the token from K8S_TOKEN, the CA certificate from its file', async () => {
  const caFile = join(home, 'ca.pem');
  writeFileSync(caFile, CA);
  const { code, stderr } = await connect(
    [
      'kubernetes',
      '--api-server',
      'https://kube.example.com:6443',
      '--ca-cert-file',
      caFile,
      '--namespace',
      'payments',
      '--name',
      'Prod cluster',
    ],
    { K8S_TOKEN: SECRET }
  );
  assert.equal(code, 0, stderr);
  assert.deepEqual(lastBody(), {
    provider: 'kubernetes',
    fields: {
      deploymentType: 'service_account',
      apiServerUrl: 'https://kube.example.com:6443',
      bearerToken: SECRET,
      caCertPem: CA,
      defaultNamespace: 'payments',
    },
    name: 'Prod cluster',
  });
  assert.doesNotMatch(stderr, /Warning/);
});

test('kubernetes: --kubeconfig picks the kubeconfig method and sends its contents, not its path', async () => {
  const file = join(home, 'kubeconfig');
  writeFileSync(file, KUBECONFIG);
  const { code, stdout, stderr } = await connect(
    ['kubernetes', '--kubeconfig', file, '--context', 'prod'],
    { K8S_TOKEN: 'unused-token' }
  );
  assert.equal(code, 0, stderr);
  assert.deepEqual(lastBody().fields, {
    deploymentType: 'kubeconfig',
    kubeconfigYaml: KUBECONFIG,
    kubeconfigContext: 'prod',
    defaultNamespace: 'default',
  });
  assert.doesNotMatch(stdout + stderr, new RegExp(SECRET));
});

test('kubernetes: --kubeconfig-yaml-stdin picks the kubeconfig method too', async () => {
  const { code, stderr } = await connect(
    ['kubernetes', '--kubeconfig-yaml-stdin', '--context', 'prod'],
    {},
    KUBECONFIG
  );
  assert.equal(code, 0, stderr);
  assert.equal(lastBody().fields.deploymentType, 'kubeconfig');
  assert.equal(lastBody().fields.kubeconfigYaml, KUBECONFIG.replace(/\r?\n$/, ''));
});

test('kubernetes: options of two authentication methods are refused, not one dropped', async () => {
  const file = join(home, 'kubeconfig');
  writeFileSync(file, KUBECONFIG);
  const before = creates().length;
  const { code, data } = await connect(
    ['kubernetes', '--kubeconfig', file, '--api-server', 'https://staging.example.com'],
    { K8S_TOKEN: SECRET }
  );
  assert.equal(code, 2);
  assert.match(data.error.message, /different authentication methods/);
  assert.match(data.error.message, /--deployment-type/);
  assert.equal(creates().length, before);
});

test('kubernetes: an unreadable file or two sources for one value are usage errors; nothing is sent', async () => {
  const missing = await runCli(
    ['connect', 'kubernetes', '--kubeconfig', `/nowhere/${SECRET}`, '--json'],
    { home, server: struct.origin(), env: env() }
  );
  assert.equal(missing.code, 2);
  assert.match(
    JSON.parse(missing.stdout).error.message,
    /Could not read the file named by --kubeconfig/
  );
  assert.doesNotMatch(missing.stdout + missing.stderr, new RegExp(SECRET));
  const caFile = join(home, 'ca.pem');
  writeFileSync(caFile, CA);
  const twice = await runCli(
    [
      'connect',
      'kubernetes',
      '--api-server',
      'https://k',
      '--ca-cert',
      CA,
      '--ca-cert-file',
      caFile,
      '--json',
    ],
    { home, server: struct.origin(), env: env({ K8S_TOKEN: SECRET }) }
  );
  assert.equal(twice.code, 2);
  assert.match(
    JSON.parse(twice.stdout).error.message,
    /Give --ca-cert or --ca-cert-file, not both/
  );
  const noToken = await runCli(
    ['connect', 'kubernetes', '--api-server', 'https://kube.example.com', '--json'],
    { home, server: struct.origin(), env: env() }
  );
  assert.equal(noToken.code, 2);
  assert.match(JSON.parse(noToken.stdout).error.message, /K8S_TOKEN \(or --bearer-token-stdin\)/);
  assert.equal(creates().length, 0);
});

test('kubernetes: the token can be piped on stdin', async () => {
  const { code } = await connect(
    ['kubernetes', '--api-server', 'https://kube.example.com', '--stdin'],
    {},
    `${SECRET}\n`
  );
  assert.equal(code, 0);
  assert.equal(lastBody().fields.bearerToken, SECRET);
});

// ── databases ────────────────────────────────────────────────────────────────

test('postgres: host fields as flags and the password from PGPASSWORD', async () => {
  const { code, stderr } = await connect(
    [
      'postgres',
      '--host',
      'db.example.com',
      '--database',
      'app',
      '--user',
      'reader',
      '--sslmode',
      'verify-full',
    ],
    { PGPASSWORD: SECRET }
  );
  assert.equal(code, 0, stderr);
  const { fields } = lastBody();
  assert.deepEqual(
    { ...fields, password: fields.password === SECRET },
    {
      connectionMethod: 'fields',
      host: 'db.example.com',
      port: '5432',
      database: 'app',
      username: 'reader',
      password: true,
      sslmode: 'verify-full',
      sshVia: 'none',
    }
  );
});

test('postgres: --connection-string-env reads the string from the named variable', async () => {
  const uri = `postgresql://reader:${SECRET}@db.example.com/app`;
  const { code, stdout, stderr } = await connect(
    ['postgres', '--connection-string-env', 'PG_URL'],
    { PG_URL: uri, PGPASSWORD: 'ignored' }
  );
  assert.equal(code, 0, stderr);
  const { fields } = lastBody();
  assert.equal(fields.connectionMethod, 'connection_string');
  assert.equal(fields.connectionString, uri);
  assert.equal(fields.password, undefined);
  assert.doesNotMatch(stdout + stderr, new RegExp(SECRET));
});

test('postgres: an unset or malformed variable name is refused without repeating it', async () => {
  // `constructor` and `__proto__` are names process.env answers without them being set.
  for (const name of ['NOT_SET', 'postgresql://x:y@h/db', 'constructor', '__proto__', 'toString']) {
    const output = await runCli(
      ['connect', 'postgres', '--connection-string-env', name, '--json'],
      {
        home,
        server: struct.origin(),
        env: env(),
      }
    );
    assert.equal(output.code, 2, output.stdout);
    assert.doesNotMatch(output.stdout + output.stderr, /NOT_SET|postgresql:\/\/x/);
  }
  assert.equal(creates().length, 0);
});

test('an SSH host key Struct must check first exits 3 with its fingerprint', async () => {
  const fingerprint = `SHA256:${'A'.repeat(43)}`;
  refusal = {
    status: 409,
    body: {
      detail: {
        code: 'ssh_host_key_needed',
        message: `Check the SSH bastion's host key. Fingerprint: ${fingerprint}`,
        sshHostKeyFingerprint: fingerprint,
      },
    },
  };
  const output = await runCli(
    [
      'connect',
      'postgres',
      '--host',
      'db.internal',
      '--database',
      'app',
      '--user',
      'reader',
      '--ssh-host',
      'bastion.example.com',
      '--ssh-user',
      'jump',
      '--json',
    ],
    { home, server: struct.origin(), env: env({ PGPASSWORD: SECRET, SSH_PASSWORD: SECRET }) }
  );
  assert.equal(output.code, 3);
  const { error } = JSON.parse(output.stdout);
  assert.equal(error.code, 'ssh_host_key_needed');
  assert.equal(error.sshHostKeyFingerprint, fingerprint);
  const { fields } = lastBody();
  assert.equal(fields.sshVia, 'direct');
  assert.equal(fields.sshPassword, SECRET);
});

test('planetscale: --ssh-host picks the Postgres engine and a direct tunnel', async () => {
  const { code, stderr } = await connect(
    [
      'planetscale',
      '--host',
      'aws.connect.psdb.cloud',
      '--database',
      'app',
      '--user',
      'reader',
      '--ssh-host',
      'bastion.example.com',
      '--ssh-user',
      'jump',
      '--trust-host-key',
      `SHA256:${'B'.repeat(43)}`,
    ],
    { PLANETSCALE_PASSWORD: SECRET, SSH_PASSWORD: 'ssh-secret' }
  );
  assert.equal(code, 0, stderr);
  const { fields } = lastBody();
  assert.equal(fields.engine, 'postgres');
  assert.equal(fields.sshVia, 'direct');
  assert.equal(fields.sshHostKeyFingerprint, `SHA256:${'B'.repeat(43)}`);
});

test('--test-only checks the values with nothing saved', async () => {
  const keyFile = join(home, 'sa.json');
  writeFileSync(keyFile, '{"type": "service_account"}');
  const { code, data, stderr } = await connect([
    'bigquery',
    '--project',
    'my-project-123',
    '--key-file',
    keyFile,
    '--test-only',
  ]);
  assert.equal(code, 0, stderr);
  assert.equal(data.ok, true);
  assert.equal(creates().length, 0);
  const test = struct.state.requests.find((r) => r.path === '/api/connections/test');
  assert.deepEqual(JSON.parse(test.body), {
    provider: 'bigquery',
    fields: { project_id: 'my-project-123', credentials_json: '{"type": "service_account"}' },
  });
});
