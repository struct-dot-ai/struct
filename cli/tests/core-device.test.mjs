/**
 * Self-hosted `struct login --device` against a stand-in Struct server that answers the device
 * login routes as the Rust server does: discovery, a device code, polls until the person approves
 * it, and the CLI session's token, which `logout` ends on the server. The built CLI runs as a real
 * process with an isolated HOME and piped stdio.
 */
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { readFile, stat } from 'node:fs/promises';
import http from 'node:http';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { afterEach, beforeEach, test } from 'node:test';
import { removeHome, tempHome } from './helpers/fixture.mjs';

const cli = fileURLToPath(new URL('../dist/index.js', import.meta.url));
const TOKEN = 'ut-synthetic-cli-session-token';
const DEVICE_CODE = 'synthetic-device-code';

let home;
let server;

beforeEach(async () => {
  home = await tempHome();
});

afterEach(async () => {
  if (server) {
    server.closeAllConnections();
    await new Promise((resolve) => server.close(resolve));
    server = null;
  }
  await removeHome(home);
});

/**
 * A stand-in that records each request. `advertise: false` serves no metadata; `decision` is what
 * the person does: approve after one pending poll, or deny.
 */
async function serve({ advertise = true, decision = 'approve' } = {}) {
  const requests = [];
  let polls = 0;
  server = http.createServer(async (req, res) => {
    let text = '';
    for await (const chunk of req) text += chunk;
    const url = new URL(req.url, 'http://127.0.0.1');
    requests.push({ method: req.method, path: url.pathname, body: text, auth: req.headers.authorization });
    const origin = `http://127.0.0.1:${server.address().port}`;
    const answer = (status, body) => {
      res.writeHead(status, { 'content-type': 'application/json', 'cache-control': 'no-store' });
      res.end(JSON.stringify(body));
    };
    const route = `${req.method} ${url.pathname}`;
    if (route === 'GET /.well-known/oauth-authorization-server' && advertise) {
      return answer(200, {
        issuer: origin,
        token_endpoint: `${origin}/api/oauth/token`,
        device_authorization_endpoint: `${origin}/api/oauth/device/authorize`,
        grant_types_supported: ['urn:ietf:params:oauth:grant-type:device_code'],
      });
    }
    if (route === 'POST /api/oauth/device/authorize') {
      return answer(200, {
        device_code: DEVICE_CODE,
        user_code: 'BCDF-GHJK',
        verification_uri: `${origin}/device`,
        verification_uri_complete: `${origin}/device?user_code=BCDF-GHJK`,
        expires_in: 600,
        interval: 1,
      });
    }
    if (route === 'POST /api/oauth/token') {
      polls += 1;
      if (polls === 1) return answer(400, { error: 'authorization_pending' });
      if (decision === 'deny') return answer(400, { error: 'access_denied' });
      return answer(200, { access_token: TOKEN, token_type: 'Bearer', expires_in: 7776000, scope: 'read write' });
    }
    if (route === 'GET /api/monitors/templates' && req.headers.authorization === `Bearer ${TOKEN}`) {
      return answer(200, []);
    }
    if (route === 'POST /api/auth/sign-out' && req.headers.authorization === `Bearer ${TOKEN}`) {
      return answer(200, { signedOut: true });
    }
    return answer(req.headers.authorization ? 401 : 404, { detail: 'Not Found' });
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return { origin: `http://127.0.0.1:${server.address().port}`, requests };
}

async function run(args) {
  const env = { ...process.env, HOME: home, NO_COLOR: '1', NO_PROXY: '127.0.0.1,localhost' };
  for (const name of ['STRUCT_API_URL', 'STRUCT_TOKEN', 'STRUCT_PROFILE', 'STRUCT_PROMPT_DISABLED']) {
    delete env[name];
  }
  Object.assign(env, { STRUCT_MODE: 'self-hosted', STRUCT_TOKEN_MODE: 'self-hosted' });
  const child = spawn(process.execPath, [cli, '--profile', 'local', ...args], {
    cwd: home,
    env,
    stdio: ['pipe', 'pipe', 'pipe'],
  });
  child.stdin.end();
  let stdout = '';
  let stderr = '';
  child.stdout.on('data', (chunk) => (stdout += chunk));
  child.stderr.on('data', (chunk) => (stderr += chunk));
  const [code] = await once(child, 'close');
  const lines = stdout.split('\n').filter(Boolean);
  let data = null;
  try {
    data = lines.length ? JSON.parse(lines.at(-1)) : null;
  } catch {
    // text output
  }
  return { code, stdout, stderr, lines, data };
}

const keyFile = () => path.join(home, '.struct', 'servers', 'local', 'key.json');

test('login --device shows the link and code, waits for approval and saves the session token', async () => {
  const struct = await serve();
  const login = await run(['login', '--server', struct.origin, '--device', '--json']);
  assert.equal(login.code, 0, login.stderr);
  const waiting = JSON.parse(login.lines[0]);
  assert.equal(waiting.status, 'waiting_for_human', login.lines[0]);
  assert.equal(waiting.method, 'device');
  assert.equal(waiting.userCode, 'BCDF-GHJK');
  assert.equal(waiting.url, `${struct.origin}/device?user_code=BCDF-GHJK`);
  assert.deepEqual(login.data, { server: struct.origin, saved: true, method: 'device' });
  assert.ok(!(login.stdout + login.stderr).includes(TOKEN), 'the token is never printed');
  const start = struct.requests.find((r) => r.path === '/api/oauth/device/authorize');
  const form = new URLSearchParams(start.body);
  assert.equal(form.get('client_id'), 'struct-cli');
  assert.match(form.get('device_name'), /^Struct CLI on /);
  const polls = struct.requests.filter((r) => r.path === '/api/oauth/token');
  assert.equal(polls.length, 2);
  assert.equal(new URLSearchParams(polls[1].body).get('device_code'), DEVICE_CODE);
  const saved = JSON.parse(await readFile(keyFile(), 'utf8'));
  assert.equal(saved.key, TOKEN);
  assert.equal(saved.server, struct.origin);

  const text = await run(['logout']);
  assert.equal(text.code, 0, text.stderr);
  assert.match(text.stdout, /Signed out of http:\/\/127\.0\.0\.1:\d+ and removed the saved login/);
  const signOut = struct.requests.find((r) => r.path === '/api/auth/sign-out');
  assert.equal(signOut.auth, `Bearer ${TOKEN}`);
  await assert.rejects(stat(keyFile()), { code: 'ENOENT' });
});

test('login --device fails clearly when the server does not offer device login', async () => {
  const struct = await serve({ advertise: false });
  const login = await run(['login', '--server', struct.origin, '--device', '--json']);
  assert.equal(login.code, 1, login.stderr);
  assert.equal(login.data.error.code, 'device_login_unsupported');
  assert.match(login.data.error.message, /does not offer device login/);
  assert.deepEqual(
    struct.requests.map((r) => `${r.method} ${r.path}`),
    ['GET /.well-known/oauth-authorization-server']
  );
  await assert.rejects(stat(keyFile()), { code: 'ENOENT' });
});

test('a denied device code saves nothing, and --device takes no key', async () => {
  const struct = await serve({ decision: 'deny' });
  const denied = await run(['login', '--server', struct.origin, '--device', '--json']);
  assert.notEqual(denied.code, 0);
  assert.equal(denied.data.error.code, 'access_denied');
  await assert.rejects(stat(keyFile()), { code: 'ENOENT' });

  const both = await run(['login', '--server', struct.origin, '--device', '--with-token', '--json']);
  assert.equal(both.code, 2);
  assert.equal(both.data.error.code, 'usage_error');
  const timeout = await run(['login', '--server', struct.origin, '--timeout', '5', '--json']);
  assert.equal(timeout.code, 2);
});
