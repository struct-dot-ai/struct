/**
 * The observability operations go to the observability API's address, everything else to the
 * configured server.
 */
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { once } from 'node:events';
import { readFileSync } from 'node:fs';
import http from 'node:http';
import { resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { afterEach, beforeEach, test } from 'node:test';
import axios from 'axios';

process.env.NO_PROXY = '127.0.0.1,localhost';
const { OBSERVABILITY_ROUTES, isObservabilityRoute } =
  await import('../dist/api/observability-routes.js');
const { requestOptions, USER_AGENT } = await import('../dist/api/struct-api.js');
const { observabilityBaseUrl } = await import('../dist/config/server.js');
const { API_CONFIG } = await import('../dist/constants.js');
const { toCliError } = await import('../dist/api/errors.js');

const packageJson = JSON.parse(readFileSync(new URL('../package.json', import.meta.url), 'utf8'));

/** A concrete request path for a route template: every parameter becomes `x1`, `x2`, … */
const concrete = (template) => {
  let n = 0;
  return template.replace(/\{[^}]+\}/g, () => `x${++n}`);
};

test('route every projected operation to the correct Cloud origin', () => {
  const contracts =
    process.env.STRUCT_CLI_CONTRACTS ||
    fileURLToPath(new URL('../../contracts/cli/', import.meta.url));
  const operations = (name) => {
    const file = resolve(contracts, name + '.json');
    const { paths } = JSON.parse(readFileSync(file, 'utf8'));
    return Object.entries(paths).flatMap(([path, item]) =>
      Object.keys(item).map((method) => [method.toUpperCase(), path])
    );
  };
  const key = ([method, path]) => `${method} ${path}`;
  const core = new Set(operations('core').map(key));
  const cloud = operations('cloud');
  const dashboardCalls = new Set([
    'GET /dashboards',
    'POST /dashboards',
    'GET /dashboards/{dashboard_id}',
    'PUT /dashboards/{dashboard_id}',
    'DELETE /dashboards/{dashboard_id}',
    'POST /dashboards/{dashboard_id}/restore',
  ]);
  const routes = new Set(OBSERVABILITY_ROUTES.map(key));
  assert.equal(routes.size, 91);
  assert.equal(routes.size, OBSERVABILITY_ROUTES.length);
  if (!process.env.STRUCT_CLI_CONTRACTS) {
    assert.equal(cloud.length, 193);
    assert.equal(cloud.filter((op) => routes.has(key(op))).length, 56);
  }
  for (const [verb, path] of cloud) {
    const operation = key([verb, path]);
    const onMain = /^\/(synthetic-monitors|metric-scrape-endpoints)(\/|$)/.test(path);
    const expected = (core.has(operation) && !onMain) || dashboardCalls.has(operation);
    assert.equal(routes.has(operation), expected, operation);
    assert.equal(isObservabilityRoute(verb, concrete(path)), expected, operation);
  }
});

test('all hosted dashboard and SLO methods use the observability API', () => {
  const expected = [
    ['GET', '/dashboards'],
    ['POST', '/dashboards'],
    ['GET', '/dashboards/{dashboard_id}'],
    ['PUT', '/dashboards/{dashboard_id}'],
    ['DELETE', '/dashboards/{dashboard_id}'],
    ['POST', '/dashboards/{dashboard_id}/restore'],
    ['PUT', '/dashboards/{dashboard_id}/panels/{panel_id}'],
    ['GET', '/dashboards/{dashboard_id}/versions'],
    ['GET', '/dashboards/{dashboard_id}/versions/{version}'],
    ['GET', '/dashboards/{dashboard_id}/diff'],
    ['POST', '/dashboards/{dashboard_id}/versions/{version}/restore'],
    ['PUT', '/dashboards/{dashboard_id}/visibility'],
    ['GET', '/dashboard-home'],
    ['PUT', '/dashboard-home'],
    ['GET', '/dashboard-folders'],
    ['GET', '/slos'],
    ['POST', '/slos'],
    ['POST', '/slos/preview'],
    ['GET', '/slos/panel'],
    ['GET', '/slos/{slo_id}'],
    ['PATCH', '/slos/{slo_id}'],
    ['DELETE', '/slos/{slo_id}'],
  ];
  const keys = new Set(OBSERVABILITY_ROUTES.map(([method, path]) => method + ' ' + path));
  for (const [method, path] of expected) {
    assert.ok(keys.has(method + ' ' + path), method + ' ' + path);
    assert.equal(isObservabilityRoute(method, concrete(path) + '?page=1'), true);
  }
  assert.equal(isObservabilityRoute('PATCH', '/dashboards/d1'), false);
  assert.equal(isObservabilityRoute('POST', '/dashboards//restore'), false);
  assert.equal(isObservabilityRoute('POST', '/slos/other'), false);
  assert.equal(isObservabilityRoute('GET', '/metric-scrape-endpoints'), false);
  assert.equal(isObservabilityRoute('GET', '/synthetic-monitors'), false);
});

test('sign-in, /me, MCP and the later operations stay on the API server', () => {
  for (const [method, path] of [
    ['GET', '/me'],
    ['POST', '/oauth/token'],
    ['GET', '/tenant/me'],
    ['GET', '/explore/saved-queries/q1'],
    ['PATCH', '/explore/saved-queries'],
    ['DELETE', '/explore/saved-queries/q1/extra'],
    ['GET', '/telemetry/usage'],
    ['GET', '/notification-groups/phone-numbers'],
    ['GET', '/notification-groups/pagerduty-services'],
    ['PUT', '/observations/scopes/s1/archive'],
    ['POST', '/mcp'],
    ['GET', 'https://api.struct.ai/api/monitors/'],
  ]) {
    assert.equal(isObservabilityRoute(method, path), false, `${method} ${path}`);
  }
  assert.equal(isObservabilityRoute('get', '/monitors/?limit=5'), true);
  assert.equal(isObservabilityRoute(undefined, '/telemetry/services'), true);
  assert.equal(isObservabilityRoute('GET', '/observations/scopes/s1/observations/a/b'), true);
  assert.equal(isObservabilityRoute('GET', '/monitors//firings'), false);
  for (const path of [
    '/notification-groups/phone-numbers',
    '/notification-groups/pagerduty-services',
  ]) {
    assert.equal(isObservabilityRoute('PATCH', path), true, `PATCH ${path}`);
    assert.equal(isObservabilityRoute('DELETE', path), true, `DELETE ${path}`);
  }
});

const saved = { ...API_CONFIG };
afterEach(() => Object.assign(API_CONFIG, saved));

test('the observability address: its own setting, else obs-api.struct.ai for Struct’s API, else the server', () => {
  API_CONFIG.OBSERVABILITY_BASE_URL = undefined;
  API_CONFIG.BASE_URL = 'https://api.struct.ai';
  assert.equal(observabilityBaseUrl().href, 'https://obs-api.struct.ai/');
  API_CONFIG.BASE_URL = 'https://api.struct.ai/';
  assert.equal(observabilityBaseUrl().href, 'https://obs-api.struct.ai/');
  API_CONFIG.BASE_URL = 'https://cloud.example.com';
  assert.equal(observabilityBaseUrl().href, 'https://cloud.example.com/');
  API_CONFIG.BASE_URL = 'http://127.0.0.1:5001';
  assert.equal(observabilityBaseUrl().href, 'http://127.0.0.1:5001/');
  API_CONFIG.OBSERVABILITY_BASE_URL = ' https://obs.example.test ';
  assert.equal(observabilityBaseUrl().href, 'https://obs.example.test/');
  API_CONFIG.OBSERVABILITY_BASE_URL = 'https://user:secret@obs.example.test';
  assert.throws(
    () => observabilityBaseUrl(),
    (error) => error.exitCode === 2 && /STRUCT_OBSERVABILITY_API_URL is invalid/.test(error.message)
  );
});

let api;
let obs;
let seen;

async function listen(name) {
  const server = http.createServer((req, res) => {
    seen.push({
      server: name,
      method: req.method,
      url: req.url,
      authorization: req.headers.authorization,
      userAgent: req.headers['user-agent'],
    });
    res.setHeader('Content-Type', 'application/json');
    res.end('{}');
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return server;
}

beforeEach(async () => {
  seen = [];
  api = await listen('api');
  obs = await listen('obs');
});

afterEach(async () => {
  for (const server of [api, obs]) {
    server.closeAllConnections();
    await new Promise((resolve) => server.close(resolve));
  }
});

test('each call reaches its server with the login and the CLI’s version', async () => {
  API_CONFIG.BASE_URL = `http://127.0.0.1:${api.address().port}`;
  API_CONFIG.OBSERVABILITY_BASE_URL = `http://127.0.0.1:${obs.address().port}`;
  const options = () => requestOptions('at_fixture');
  await axios.get('/me', options());
  await axios.get('/monitors/', { ...options(), params: { limit: 5 } });
  await axios.post('/telemetry/query', { queries: [] }, options());
  await axios.get('/dashboards', options());
  await axios.post('/dashboards/d1/restore', {}, options());
  await axios.get('/explore/saved-queries?signal=logs', options());
  await axios.post('/explore/saved-queries', {}, options());
  await axios.patch('/explore/saved-queries/q1', {}, options());
  await axios.delete('/explore/saved-queries/q1', options());
  await axios.post('/slos/preview', {}, options());
  await axios.get('/slos/panel', options());
  await axios.get('/telemetry/usage', options());
  await axios.get('/notification-groups/phone-numbers', options());
  await axios.delete('/api-keys/k1', options());
  await axios.get('/observations/scopes', options());
  assert.equal(USER_AGENT, `struct-cli/${packageJson.version}`);
  assert.deepEqual(
    seen.map(({ server, method, url }) => `${server} ${method} ${url}`),
    [
      'api GET /api/me',
      'obs GET /api/monitors/?limit=5',
      'obs POST /api/telemetry/query',
      'obs GET /api/dashboards',
      'obs POST /api/dashboards/d1/restore',
      'obs GET /api/explore/saved-queries?signal=logs',
      'obs POST /api/explore/saved-queries',
      'obs PATCH /api/explore/saved-queries/q1',
      'obs DELETE /api/explore/saved-queries/q1',
      'obs POST /api/slos/preview',
      'obs GET /api/slos/panel',
      'api GET /api/telemetry/usage',
      'api GET /api/notification-groups/phone-numbers',
      'obs DELETE /api/api-keys/k1',
      'obs GET /api/observations/scopes',
    ]
  );
  for (const request of seen) {
    assert.equal(request.authorization, 'Bearer at_fixture');
    assert.equal(request.userAgent, USER_AGENT);
  }
});

test('an unreachable observability API is named in the error', async () => {
  API_CONFIG.BASE_URL = `http://127.0.0.1:${api.address().port}`;
  API_CONFIG.OBSERVABILITY_BASE_URL = 'http://127.0.0.1:1';
  const error = await axios.get('/monitors/', requestOptions()).catch((caught) => caught);
  const mapped = toCliError(error);
  assert.equal(mapped.code, 'network_error');
  assert.equal(mapped.message, 'Could not reach Struct at http://127.0.0.1:1.');
});

test('a set observability address is announced on stderr, and an invalid one names its commands', () => {
  const run = (value) =>
    spawnSync(
      process.execPath,
      [new URL('../dist/index.js', import.meta.url).pathname, 'docs', '--json'],
      {
        env: {
          ...process.env,
          HOME: '/nonexistent-struct-home',
          STRUCT_OBSERVABILITY_API_URL: value,
        },
        encoding: 'utf8',
      }
    );
  const custom = run('https://obs.example.test/');
  assert.equal(custom.status, 0, custom.stderr);
  assert.match(
    custom.stderr,
    /^Struct is using a custom observability API: https:\/\/obs\.example\.test$/m
  );
  const invalid = run('https://');
  assert.equal(invalid.status, 0, invalid.stderr);
  assert.match(
    invalid.stderr,
    /^STRUCT_OBSERVABILITY_API_URL is invalid\. Observability commands require a valid observability API URL\.$/m
  );
});
