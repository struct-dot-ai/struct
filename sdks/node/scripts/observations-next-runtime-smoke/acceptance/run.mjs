import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import { closeSync, cpSync, openSync, readFileSync, readdirSync, realpathSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as delay } from 'node:timers/promises';

const [, , mode, directory, logFile] = process.argv;
assert.ok(['build', 'exercise'].includes(mode) && directory && process.version === 'v24.22.3');
const app = resolve(directory);
const next = join(app, 'node_modules/next/dist/bin/next');
const sdk = join(app, 'node_modules/@struct-ai/sdk');
assert.equal(realpathSync(sdk), sdk);
assert.equal(JSON.parse(readFileSync(join(sdk, 'package.json'))).name, '@struct-ai/sdk');
assert.equal(
  JSON.parse(readFileSync(join(app, 'node_modules/next/package.json'))).version,
  '16.4.6'
);
const env = {
  PATH: process.env.PATH,
  HOME: app,
  NODE_ENV: 'production',
  NEXT_TELEMETRY_DISABLED: '1',
};
const marker = 'struct.observations.runtime/1';
const moduleId = 'packed-next-acceptance/lib/jobs.js';
const read = (path) => readFileSync(join(app, path), 'utf8');

function verifyBuild() {
  const nodeRoute = '.next/server/app/api/calculate/route.js';
  const code = read(nodeRoute);
  assert.ok(
    code.includes(marker) && code.includes(moduleId) && code.includes('"calculate"'),
    'product withStruct guard absent from Node route'
  );
  const map = JSON.parse(read(nodeRoute + '.map'));
  assert.ok(
    map.sourcesContent.includes(read('lib/jobs.js')),
    'original business source absent from map'
  );
  const edge = JSON.parse(read('.next/server/middleware-manifest.json')).functions['/api/edge'];
  assert.ok(edge.files.length);
  const edgeCode = edge.files.filter((f) => f.endsWith('.js')).map((f) => read('.next/' + f));
  const browser = readdirSync(join(app, '.next/static'), { recursive: true })
    .filter((f) => f.endsWith('.js'))
    .map((f) => read('.next/static/' + f));
  for (const [files, sentinel] of [
    [edgeCode, 'acceptance-edge-control'],
    [browser, 'acceptance-client-control'],
  ]) {
    assert.ok(
      files.some((f) => f.includes(sentinel)),
      'did not compile the requested exclusion control'
    );
    assert.ok(
      files.every(
        (f) => !f.includes(marker) && !f.includes(moduleId) && !f.includes('@struct-ai/sdk')
      ),
      'Node capture code leaked out of the Node-server bundle'
    );
  }
}

if (mode === 'build') {
  cpSync(new URL('./fixture/', import.meta.url), app, { recursive: true });
  const build = spawnSync(process.execPath, [next, 'build', '--webpack'], {
    cwd: app,
    env,
    stdio: 'inherit',
    timeout: 90_000,
  });
  assert.ok(!build.error && build.status === 0, 'production Next build failed');
  verifyBuild();
  console.log('PASS packed webpack Node route, original source map, client and Edge exclusions');
} else {
  verifyBuild();
  const lines = createInterface({ input: process.stdin, terminal: false })[Symbol.asyncIterator]();
  const receive = async () => {
    const line = await lines.next();
    assert.ok(!line.done, 'test publisher closed before completing a phase');
    return JSON.parse(line.value);
  };
  const write = (value) => console.log(JSON.stringify(value));
  const cfg = await receive();
  for (const value of [cfg.apiUrl, cfg.endpoint])
    assert.match(value, /^http:\/\/127\.0\.0\.1:\d+$/);
  assert.ok(cfg.apiUrl !== cfg.endpoint && /^sk-/.test(cfg.key));
  assert.ok(logFile);
  const log = openSync(logFile, 'wx', 0o600);
  const child = spawn(
    process.execPath,
    ['--import', join(app, 'host.mjs'), next, 'start', '--hostname', '127.0.0.1', '--port', '0'],
    {
      cwd: app,
      env: { ...env, STRUCT_NEXT_ACCEPTANCE: JSON.stringify(cfg) },
      stdio: ['ignore', log, log, 'ipc'],
    }
  );
  closeSync(log);
  const exited = once(child, 'exit');
  const messages = [];
  child.on('message', (m) => messages.push(m));
  let id = 0,
    url;
  async function until(check, label, limit = 8_000) {
    const cutoff = Date.now() + limit;
    do {
      assert.equal(child.exitCode, null, 'owned Next process exited before ' + label);
      assert.equal(child.signalCode, null, 'owned Next process terminated before ' + label);
      assert.ok(!messages.some((m) => m.event === 'fault'), 'Next app lifecycle assertion failed');
      const value = await check();
      if (value) return value;
      await delay(25);
    } while (Date.now() < cutoff);
    throw Error('deadline: ' + label);
  }
  async function command(op, fields = {}) {
    const tag = ++id;
    child.send({ op, id: tag, ...fields });
    return await until(() => messages.find((m) => m.event === 'reply' && m.id === tag), op);
  }
  async function cut(phase) {
    write({ op: 'publish', phase });
    const step = await receive();
    assert.equal(step.phase, phase);
    assert.equal(step.ok, true);
    return step.result;
  }
  async function invoke(input, wanted = { doubled: input * 2 }) {
    const started = Date.now();
    const path = '/api/calculate?input=' + input;
    const reply = await fetch(url + path, { signal: AbortSignal.timeout(16_000) });
    assert.equal(reply.status, 200);
    assert.match(reply.headers.get('content-type'), /^application\/json\b/);
    assert.equal(await reply.text(), JSON.stringify(wanted));
    const date = Date.parse(reply.headers.get('date'));
    assert.ok(
      Math.floor(started / 1000) <= date / 1000 && date / 1000 <= Math.floor(Date.now() / 1000),
      'HTTP Date outside request'
    );
  }
  const slots = async (expected, result) =>
    until(
      async () => {
        const reply = await command('state');
        assert.ok(reply.state.owner);
        return reply.state.slots.length === 1 &&
          Boolean(reply.state.slots[0]) === expected &&
          (result === undefined ||
            (reply.state.result?.revision === result.revision &&
              reply.state.result?.artifactId === result.artifactId))
          ? reply
          : null;
      },
      expected ? 'guards bind' : 'guards dormant'
    );
  try {
    ({ url } = await until(() => messages.find((m) => m.event === 'ready'), 'SDK.ready'));
    assert.match(url, /^http:\/\/127\.0\.0\.1:\d+$/);
    await invoke(19);
    await slots(false);
    await slots(true, await cut('initial'));
    await invoke(21);
    await command('flush');
    const heldEdit = invoke(23);
    heldEdit.catch(() => {});
    await until(
      () => messages.find((m) => m.event === 'held' && m.input === 23),
      'old call reached await'
    );
    await slots(true, await cut('edit'));
    await command('release', { input: 23 });
    await heldEdit;
    await invoke(27);
    await invoke(29, { original: true });
    await command('flush');
    const heldStop = invoke(31);
    heldStop.catch(() => {});
    await until(
      () => messages.find((m) => m.event === 'held' && m.input === 31),
      'new call reached await'
    );
    await slots(false, await cut('stop'));
    await command('release', { input: 31 });
    await heldStop;
    await invoke(33);
    const shut = await command('shutdown');
    assert.ok(
      shut.acks.length > 0 &&
        shut.acks.every(
          (a) =>
            a.target &&
            a.authorized &&
            a.status === 202 &&
            a.encoding === 'gzip' &&
            a.type === 'application/octet-stream' &&
            Number.isSafeInteger(a.wireBytes) &&
            a.wireBytes > 0
        )
    );
    assert.ok(
      messages.every((m) => m.pid === child.pid),
      'publisher crossed producer processes'
    );
    assert.ok(child.kill('SIGTERM'));
    assert.deepEqual(await exited, [143, null]);
    await assert.rejects(
      fetch(url + '/api/calculate?input=35', { signal: AbortSignal.timeout(500) }),
      (e) => e.cause?.code === 'ECONNREFUSED'
    );
    write({ op: 'complete', pid: child.pid, wireBytes: shut.acks.map((a) => a.wireBytes) });
  } finally {
    if (child.exitCode === null && child.signalCode === null) {
      child.kill('SIGTERM');
      const settled = await Promise.race([
        exited.then(() => true),
        delay(3_000, false, { ref: false }),
      ]);
      if (!settled) {
        child.kill('SIGKILL');
        await exited;
      }
    }
    await lines.return();
  }
}
