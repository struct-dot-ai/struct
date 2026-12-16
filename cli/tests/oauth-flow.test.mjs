/** OAuth helpers against a local server: discovered endpoints, MCP resource validation, device polling deadlines. */
import assert from 'node:assert/strict';
import { once } from 'node:events';
import http from 'node:http';
import { afterEach, beforeEach, test } from 'node:test';

process.env.NO_PROXY = '127.0.0.1,localhost';
const { API_CONFIG, TIMEOUTS } = await import('../dist/constants.js');
const { discoverDeviceAuthorizationEndpoint, isValidMcpResource, pollDeviceToken, refreshTokens } =
  await import('../dist/auth/oauth-flow.js');
const { PLAIN_ARGUMENT } = await import('../dist/cli/runtime.js');

let server;
let handle;
let requests;

beforeEach(async () => {
  requests = [];
  handle = (req, res) => {
    res.writeHead(404);
    res.end();
  };
  server = http.createServer((req, res) => {
    requests.push(req.url);
    handle(req, res);
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  API_CONFIG.BASE_URL = origin();
});

afterEach(async () => {
  server.closeAllConnections();
  await new Promise((resolve) => server.close(resolve));
});

function origin() {
  return `http://127.0.0.1:${server.address().port}`;
}

function json(body, status = 200) {
  return (req, res) => {
    res.writeHead(status, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify(body));
  };
}

test('an advertised device endpoint path starting with // stays on the configured server', async () => {
  for (const [advertised, expected] of [
    ['https://public.example//attacker.example/device', '//attacker.example/device'],
    ['//attacker.example/device', '/device'],
    ['https://public.example/api/oauth/device/authorize?x=1#y', '/api/oauth/device/authorize'],
  ]) {
    handle = json({ device_authorization_endpoint: advertised });
    const endpoint = new URL(await discoverDeviceAuthorizationEndpoint());
    assert.equal(endpoint.origin, origin(), advertised);
    assert.equal(endpoint.pathname, expected, advertised);
  }
});

test('MCP resources: https, or http on loopback, with a plain host, used exactly as advertised', () => {
  for (const ok of [
    'https://public.example/mcp',
    'https://api.struct.ai:8443/mcp',
    'https://api.struct.ai:443/mcp',
    'https://API.Struct.ai/mcp',
    'HTTPS://public.example/mcp',
    'https://[2001:db8::1]/mcp',
    'https://[2001:DB8:0:0::1]:8443/mcp',
    'https://203.0.113.7/mcp',
    'http://127.0.0.1:5001/mcp',
    'http://localhost:5001/mcp',
    'http://LOCALHOST:80/mcp',
    'http://[::1]:5001/mcp',
    'http://[0:0:0:0:0:0:0:1]/mcp',
  ]) {
    assert.equal(isValidMcpResource(ok), true, ok);
    assert.match(ok, PLAIN_ARGUMENT, ok);
  }
  for (const bad of [
    'https://a&calc&b.example/mcp',
    'https://a%26calc.example/mcp',
    'https://a|b.example/mcp',
    'https://a^b.example/mcp',
    'http://public.example/mcp',
    'http://[2001:db8::1]/mcp',
    'https://[fe80::1%25eth0]/mcp',
    'https://public.example:99999/mcp',
    'https://1.2.3.4.5/mcp',
    'https://user@public.example/mcp',
    'https://public.example/mcp?x=1',
    'https://public.example/mcp?',
    'https://public.example/mcp#',
    'https://public.example/mcp/',
    'https://public.example/./mcp',
    'https://public.example/MCP',
    'javascript:x',
  ]) {
    assert.equal(isValidMcpResource(bad), false, bad);
  }
});

const deviceGrant = (overrides) => ({
  waiting: { method: 'device', url: 'https://x', expiresAt: '' },
  deviceCode: 'dc',
  interval: 5,
  expiresAtMs: Date.now() + 300,
  ...overrides,
});

test('device polling stops at the deadline instead of sleeping a whole interval past it', async () => {
  handle = json({ error: 'authorization_pending' }, 400);
  const started = Date.now();
  await assert.rejects(pollDeviceToken(deviceGrant()), { code: 'login_timeout' });
  const elapsed = Date.now() - started;
  assert.ok(elapsed >= 250 && elapsed < 2000, `stopped after ${elapsed} ms`);
  assert.deepEqual(requests, [], 'never polls before the server interval has passed');
});

test('a device poll that hangs is cut off at the deadline', async () => {
  handle = () => {}; // never answers
  const started = Date.now();
  await assert.rejects(
    pollDeviceToken(deviceGrant({ interval: 0.05, expiresAtMs: Date.now() + 500 })),
    { code: 'login_timeout' }
  );
  const elapsed = Date.now() - started;
  assert.ok(elapsed < 2000, `stopped after ${elapsed} ms`);
  assert.equal(requests.length, 1);
});

test('device polling keeps the server interval between polls', async () => {
  let polls = 0;
  const times = [];
  handle = (req, res) => {
    times.push(Date.now());
    polls += 1;
    json(
      polls < 3 ? { error: 'authorization_pending' } : { access_token: 'at' },
      polls < 3 ? 400 : 200
    )(req, res);
  };
  const tokens = await pollDeviceToken(
    deviceGrant({ interval: 0.1, expiresAtMs: Date.now() + 5000 })
  );
  assert.equal(tokens.access_token, 'at');
  assert.equal(times.length, 3);
  for (let i = 1; i < times.length; i += 1) {
    assert.ok(times[i] - times[i - 1] >= 95, `polls ${times[i] - times[i - 1]} ms apart`);
  }
});

test('device polling backs off after a poll that times out (RFC 8628 section 3.5)', async () => {
  handle = () => {}; // never answers, so each poll hits the request timeout
  const requestTimeout = TIMEOUTS.DEFAULT_REQUEST_MS;
  TIMEOUTS.DEFAULT_REQUEST_MS = 100;
  try {
    const started = Date.now();
    await assert.rejects(
      pollDeviceToken(deviceGrant({ interval: 0.05, expiresAtMs: Date.now() + 1500 })),
      { code: 'login_timeout' }
    );
    // Without backoff it would poll about every 150 ms (10 times); with it, the
    // next interval (5 s more) runs past the deadline, so it stops there.
    assert.equal(requests.length, 1);
    assert.ok(Date.now() - started < 3000);
  } finally {
    TIMEOUTS.DEFAULT_REQUEST_MS = requestTimeout;
  }
});

test('a token request whose deadline has passed is never sent (no 1 ms minimum)', async () => {
  for (const timeout of [0, -5000]) {
    await assert.rejects(refreshTokens('rt-consumed', timeout), /deadline passed/);
  }
  assert.deepEqual(requests, []);
});
