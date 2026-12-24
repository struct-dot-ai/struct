/** `struct collector install|presets` against a local API fixture (built CLI, no terminal). */
import assert from 'node:assert/strict';
import { mkdtemp, readFile, rm, stat, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, runCli, startStruct, tempHome } from './helpers/fixture.mjs';

let struct;
let home;
let calls;
let scratch;

const TOKEN = 'at-agent';
const SECRET = 'sk-v1.synthetic.kid.nonce.tag';
const VERSION = '0.165.0-1';
const INSTALLER = 'https://struct.ai/install/collector.sh';

function created(body) {
  return {
    id: 'key-1',
    name: body.name,
    description: body.description ?? null,
    prefix: 'sk-v1.nonc',
    tokenType: 'api_key',
    scopes: body.scopes,
    observationReads: 'none',
    tenantId: 't-acme',
    expiresAt: null,
    createdBy: 'user_1',
    createdAt: '2026-11-18T00:00:00Z',
    updatedAt: '2026-11-18T00:00:00Z',
    token: SECRET,
  };
}

function routes(table) {
  struct.state.api = async (request) => {
    calls.push(request);
    const handler = table[`${request.method} ${request.rawPath}`];
    return handler ? handler(request) : undefined;
  };
}

beforeEach(async () => {
  struct = await startStruct();
  struct.state.envTokens = { [TOKEN]: 't-acme' };
  home = await tempHome();
  scratch = await mkdtemp(path.join(os.tmpdir(), 'struct-collector-'));
  calls = [];
  routes({ 'POST /api/api-keys/': ({ body }) => ({ body: created(body) }) });
});

afterEach(async () => {
  await struct.close();
  await removeHome(home);
  await rm(scratch, { recursive: true, force: true });
});

async function run(args, { json = true, env = { STRUCT_TOKEN: TOKEN } } = {}) {
  const output = await runCli(json ? [...args, '--json'] : args, {
    home,
    server: struct.origin(),
    env,
  });
  return { ...output, data: json && output.stdout ? JSON.parse(output.lines.at(-1)) : null };
}

/** Every line that is a command a person runs: none may hold the key. */
function assertNoKeyInCommands(commands) {
  for (const command of commands) assert.doesNotMatch(command, new RegExp(SECRET));
}

test('linux: creates a key and prints the installer command that reads it from the environment', async () => {
  const { code, data } = await run([
    'collector',
    'install',
    '--platform',
    'linux',
    '--presets',
    'hosts,redis',
    '--environment',
    'production',
  ]);
  assert.equal(code, 0);
  assert.equal(calls.length, 1);
  assert.equal(calls[0].rawPath, '/api/api-keys/');
  assert.deepEqual(calls.at(-1).body, {
    name: 'Struct Collector (linux, production)',
    description: `Struct Collector ${VERSION}, linux`,
    scopes: ['telemetry:write'],
  });
  assert.deepEqual(data.key, {
    id: 'key-1',
    name: 'Struct Collector (linux, production)',
    prefix: 'sk-v1.nonc',
  });
  assert.equal(data.token, SECRET);
  assert.equal(data.version, VERSION);
  assert.deepEqual(data.presets, ['hosts', 'redis']);
  assert.deepEqual(data.commands, [
    `curl -fsSL ${INSTALLER} | sudo --preserve-env=STRUCT_INGEST_KEY bash -s -- --presets hosts,redis --environment production`,
  ]);
  assertNoKeyInCommands(data.commands);
});

test('without --json the key is the only stdout line, and the commands go to stderr without it', async () => {
  const text = await run(['collector', 'install', '--platform', 'linux'], { json: false });
  assert.equal(text.code, 0);
  assert.equal(text.stdout, `${SECRET}\n`);
  assert.doesNotMatch(text.stderr, new RegExp(SECRET));
  assert.match(text.stderr, /will not show it again/);
  assert.match(text.stderr, /export STRUCT_INGEST_KEY=\$\(struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ collector install/);
  assert.ok(
    text.stderr.includes(
      `curl -fsSL ${INSTALLER} | sudo --preserve-env=STRUCT_INGEST_KEY bash -s -- --presets hosts`
    )
  );
  assert.match(text.stderr, /telemetry-only API key/);
  assert.match(text.stderr, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ keys api revoke key-1/);
});

test('kubernetes: the chart gets the key on standard input, and service presets go to the cluster collector', async () => {
  const { code, data } = await run([
    'collector',
    'install',
    '--platform',
    'kubernetes',
    '--presets',
    'postgres,kubernetes-node',
    '--environment',
    'production',
    '--cluster-name',
    'prod-1',
  ]);
  assert.equal(code, 0);
  assert.deepEqual(data.presets, ['postgres']);
  assert.deepEqual(data.commands, [
    'helm repo add struct https://struct-dot-ai.github.io/struct-otel-collector',
    'helm repo update struct',
    `printf '%s' "$STRUCT_INGEST_KEY" | helm install struct-otel-collector struct/struct-otel-collector --version ${VERSION} ` +
      '--namespace struct --create-namespace --set-file ingest.key=/dev/stdin --set environment=production --set clusterName=prod-1 ' +
      "--set 'cluster.presets={kubernetes-cluster,postgres}'",
  ]);
  assertNoKeyInCommands(data.commands);
});

test('docker: the key travels in the environment, and each preset gets what it needs from the host', async () => {
  const { code, data } = await run([
    'collector',
    'install',
    '--platform',
    'docker',
    '--presets',
    'hosts,docker,otlp',
  ]);
  assert.equal(code, 0);
  const [command] = data.commands;
  assert.equal(data.commands.length, 1);
  assert.ok(
    command.startsWith(
      'docker run -d --name struct-otel-collector --restart unless-stopped -e STRUCT_INGEST_KEY '
    )
  );
  assert.ok(command.includes('-v /:/hostfs:ro -e STRUCT_HOSTS_ROOT_PATH=/hostfs'));
  assert.ok(
    command.includes(
      '-v /var/run/docker.sock:/var/run/docker.sock:ro --group-add "$(stat -c %g /var/run/docker.sock)"'
    )
  );
  // The OTLP receiver is published on this machine's loopback only.
  assert.ok(command.includes('-p 127.0.0.1:4317:4317 -p 127.0.0.1:4318:4318'));
  assert.doesNotMatch(command, / -p 431[78]:/);
  assert.ok(
    command.includes(
      `docker.io/structai/struct-otel-collector:${VERSION} --config=/etc/struct-otel-collector/config.yaml`
    )
  );
  for (const name of ['hosts', 'docker', 'otlp'])
    assert.ok(command.includes(`--config=/etc/struct-otel-collector/presets/${name}.yaml`));
  assertNoKeyInCommands(data.commands);
});

test('--key-file writes the key to a new owner-only file and the commands read that file', async () => {
  const file = path.join(scratch, 'collector-key');
  const { code, data } = await run([
    'collector',
    'install',
    '--platform',
    'linux',
    '--key-file',
    file,
  ]);
  assert.equal(code, 0);
  assert.equal(data.token, undefined);
  assert.equal(data.keyFile, file);
  assert.equal(await readFile(file, 'utf8'), `${SECRET}\n`);
  assert.equal((await stat(file)).mode & 0o777, 0o600);
  assert.deepEqual(data.commands, [
    `curl -fsSL ${INSTALLER} | sudo bash -s -- --presets hosts --ingest-key-file ${file}`,
  ]);

  const k8s = path.join(scratch, 'k8s-key');
  const helm = await run(['collector', 'install', '--platform', 'kubernetes', '--key-file', k8s]);
  assert.ok(helm.data.commands[2].includes(`--set-file ingest.key=${k8s}`));
  assert.doesNotMatch(helm.data.commands[2], /printf/);
  const docker = path.join(scratch, 'docker-key');
  const run2 = await run(['collector', 'install', '--platform', 'docker', '--key-file', docker]);
  assert.ok(run2.data.commands[0].startsWith(`STRUCT_INGEST_KEY="$(cat ${docker})" docker run`));
  for (const output of [data, helm.data, run2.data]) assertNoKeyInCommands(output.commands);

  // Without --json the commands are on stdout, and the key is in no output at all.
  const quiet = await run(
    ['collector', 'install', '--platform', 'linux', '--key-file', path.join(scratch, 'quiet')],
    { json: false }
  );
  assert.equal(quiet.code, 0);
  assert.doesNotMatch(quiet.stdout + quiet.stderr, new RegExp(SECRET));
  assert.match(quiet.stderr, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ keys api revoke key-1/);
  assert.match(quiet.stdout, /--ingest-key-file /);
});

test('an existing --key-file is never replaced, and no key is created for it', async () => {
  const file = path.join(scratch, 'taken');
  await writeFile(file, 'pk-someone-elses\n');
  const { code, data } = await run([
    'collector',
    'install',
    '--platform',
    'linux',
    '--key-file',
    file,
  ]);
  assert.equal(code, 1);
  assert.equal(data.error.code, 'key_file_exists');
  assert.equal(await readFile(file, 'utf8'), 'pk-someone-elses\n');
  assert.equal(calls.filter((call) => call.method === 'POST').length, 0);
});

test('--no-key prints the commands only, and needs no login', async () => {
  const { code, data } = await run(['collector', 'install', '--platform', 'linux', '--no-key'], {
    env: {},
  });
  assert.equal(code, 0);
  assert.equal(data.key, null);
  assert.equal(data.token, undefined);
  const existing = await run(['collector', 'install', '--platform', 'linux', '--no-key'], {
    json: false,
    env: { STRUCT_INGEST_KEY: SECRET },
  });
  assert.match(existing.stderr, /STRUCT_INGEST_KEY.*telemetry:write.*existing ingest key/);
  assert.ok(!(existing.stdout + existing.stderr).includes(SECRET));
  assert.equal(calls.length, 0);
  const both = await run([
    'collector',
    'install',
    '--platform',
    'linux',
    '--no-key',
    '--key-file',
    path.join(scratch, 'x'),
  ]);
  assert.equal(both.code, 2);
});

test('an unknown preset, a preset for another platform, or a bad name is refused before anything is created', async () => {
  for (const [args, message] of [
    [
      ['--platform', 'linux', '--presets', 'hosts,postgress'],
      /Unknown preset "postgress". Presets: .*postgres/,
    ],
    [
      ['--platform', 'kubernetes', '--presets', 'hosts'],
      /hosts preset does not run with --platform kubernetes/,
    ],
    [['--platform', 'kubernetes', '--presets', 'otlp'], /does not expose the OTLP receiver/],
    [['--platform', 'linux', '--presets', 'kubernetes-node'], /for the Helm chart/],
    [['--platform', 'linux', '--presets', ','], /at least one preset/],
    [['--platform', 'linux', '--environment', 'prod;rm -rf /'], /--environment must be/],
    [['--platform', 'docker', '--environment', 'a,b=c'], /--environment must be/],
    [
      ['--platform', 'linux', '--cluster-name', 'c1'],
      /--cluster-name is for --platform kubernetes/,
    ],
    [[], /--platform is required/],
  ]) {
    const { code, data } = await run(['collector', 'install', ...args]);
    assert.equal(code, 2, args.join(' '));
    assert.match(data.error.message, message);
  }
  const wrong = await run(['collector', 'install', '--platform', 'windows']);
  assert.equal(wrong.code, 2);
  assert.equal(calls.length, 0);
});

test('a refused key creation is reported as key management is, and prints no commands', async () => {
  routes({
    'POST /api/api-keys/': () => ({
      status: 403,
      body: {
        detail: {
          code: 'admin_login_required',
          message: 'Managing keys needs a login with the admin permission.',
        },
      },
    }),
  });
  const { code, data } = await run(['collector', 'install', '--platform', 'linux']);
  assert.equal(code, 4);
  assert.equal(data.error.code, 'admin_login_required');
  assert.match(data.error.message, /struct --mode cloud --server http:\/\/127\.0\.0\.1:\d+ login --admin/);
  routes({ 'POST /api/api-keys/': () => ({ status: 500, body: { detail: 'boom' } }) });
  const failed = await run(['collector', 'install', '--platform', 'linux'], { json: false });
  assert.equal(failed.code, 1);
  assert.doesNotMatch(failed.stdout + failed.stderr, /curl -fsSL/);
  assert.deepEqual(
    calls.map((call) => call.rawPath),
    ['/api/api-keys/', '/api/api-keys/']
  );
});

test('presets lists every preset and where it runs; the release is pinned once', async () => {
  const { code, data } = await run(['collector', 'presets']);
  assert.equal(code, 0);
  assert.match(data.version, /^\d+\.\d+\.\d+-[1-9]\d*$/);
  assert.equal(data.version, VERSION);
  assert.deepEqual(data.presets.map((preset) => preset.name).sort(), [
    'clickhouse',
    'docker',
    'hosts',
    'kafka',
    'kubernetes-cluster',
    'kubernetes-node',
    'mongodb',
    'mysql',
    'nginx',
    'otlp',
    'postgres',
    'prometheus',
    'redis',
    'redpanda',
    'temporal',
  ]);
  assert.ok(data.presets.every((preset) => preset.description && preset.platforms.length));
});
