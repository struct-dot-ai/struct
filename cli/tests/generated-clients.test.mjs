// Exercise the built command and the installed executable against HTTP servers.
// Identical wire paths alone cannot distinguish the two generated clients.
import assert from 'node:assert/strict';
import { readFileSync, realpathSync } from 'node:fs';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { cli } from './helpers/fixture.mjs';
import { profileFixture } from './helpers/profiles.mjs';

const entry = pathToFileURL(realpathSync(process.env.STRUCT_TEST_BIN || cli));
const { version } = JSON.parse(readFileSync(new URL('../package.json', entry), 'utf8'));
const contracts =
  process.env.STRUCT_CLI_CONTRACTS ||
  fileURLToPath(new URL('../../contracts/cli/', import.meta.url));

async function server(t, mode) {
  const { run, api, obs } = await profileFixture(t);
  const cloud = mode === 'cloud';
  const target = cloud ? obs : api;
  const profile = ['--profile', 'example'];
  await run([...profile, '--mode', mode, '--server', api.origin(), 'profile', 'add'], {
    env: { STRUCT_OBSERVABILITY_API_URL: obs.origin() },
  });
  const env = {
    STRUCT_TOKEN: cloud ? 'fixture-cloud' : 'fixture-core',
    STRUCT_TOKEN_MODE: mode,
    STRUCT_TOKEN_ORIGIN: api.origin(),
    ...(cloud && { STRUCT_TOKEN_OBSERVABILITY_ORIGIN: obs.origin() }),
  };

  return async (args, { path, query = {}, body, reply }) => {
    const before = target.state.requests.length;
    const requests = [];
    target.state.api = (request) => {
      requests.push(request);
      return { body: typeof reply === 'function' ? reply(request) : reply };
    };
    const output = await run([...profile, ...args], { env, input: JSON.stringify(body) });
    assert.equal((cloud ? api : obs).state.requests.length, 0);
    assert.equal(requests.length, 1);
    const [request] = requests;
    assert.equal(request.method, body === undefined ? 'GET' : 'POST');
    assert.equal(request.rawPath, '/api' + path);
    assert.deepEqual([...request.query].sort(), Object.entries(query).sort());
    assert.deepEqual(request.body, body);
    assert.equal(target.state.requests.length, before + 1);
    const wire = target.state.requests[before];
    assert.equal(wire.userAgent, `struct-cli/${version}`);
    assert.equal(wire.authorization, 'Bearer ' + env.STRUCT_TOKEN);
    assert.equal(wire.body, JSON.stringify(body) ?? '');
    return output;
  };
}

test('Cloud dashboard listing sends credentials only to the observability origin', async (t) => {
  const send = await server(t, 'cloud');
  const reply = { dashboards: [], nextCursor: null };
  const output = await send(['dashboards', 'list'], {
    path: '/dashboards',
    query: { limit: '25' },
    reply,
  });
  assert.deepEqual(output, reply);
});

for (const [mode, kind, firings] of [
  ['cloud', 'cloud', 'listMonitorFirings'],
  ['self-hosted', 'core', 'listAllMonitorFirings'],
]) {
  const { paths, components } = JSON.parse(readFileSync(join(contracts, kind + '.json'), 'utf8'));

  test(
    mode + ' binds describe, global firings and preview to the selected generated client',
    async () => {
      const { configure } = await import(new URL('config/target.js', entry));
      configure(['--mode', mode, '--profile', 'default', '--server', 'http://localhost:8080']);
      // The dispatcher binds its functions at import time, once per CLI process.
      const client = await import(new URL('observability/client.js?mode=' + mode, entry));
      const generated = await import(new URL('generated/' + kind + '.js', entry));
      assert.equal(paths['/monitors/firings'].get.operationId, firings);
      assert.equal(typeof generated[firings], 'function');
      assert.equal(client.listMonitorFirings, generated[firings]);
      assert.equal(client.describeTelemetry, generated.describeTelemetry);
      for (const name of [
        'listDashboards',
        'createDashboard',
        'addSyntheticMonitorSyntheticMonitorsPost',
        'listSyntheticMonitorsSyntheticMonitorsGet',
        'listScrapeEndpointsMetricScrapeEndpointsGet',
        'addScrapeEndpointMetricScrapeEndpointsPost',
      ]) {
        assert.equal(typeof generated[name], 'function', name);
        assert.equal(client[name], generated[name]);
      }
      assert.equal(
        client.previewMonitorMonitorsPreviewPost,
        generated.previewMonitorMonitorsPreviewPost
      );
    }
  );

  test(
    mode + ' telemetry describe keeps signal in the query and leaves defaults to the server',
    async (t) => {
      const send = await server(t, mode);
      const path = '/telemetry/describe';
      const defaults = Object.fromEntries(
        paths[path].get.parameters.map(({ name, schema }) => [name, schema.default])
      );
      const reply = ({ query }) => ({
        signal: query.get('signal'),
        page: Number(query.get('page') ?? defaults.page),
        pageSize: Number(query.get('pageSize') ?? defaults.pageSize),
        lookback: query.get('lookback') ?? defaults.lookback,
        fields: [{ name: 'severity.text' }],
      });
      const args = ['telemetry', 'describe', 'logs'];
      const output = await send(args, { path, query: { signal: 'logs' }, reply });
      assert.deepEqual(output, {
        signal: 'logs',
        page: 1,
        pageSize: 25,
        lookback: '24h',
        fields: [{ name: 'severity.text' }],
      });
      const search = 'rate + error & retry';
      const paged = await send(
        [...args, '--page', '3', '--page-size', '10', '--lookback', '7d', '--search', search],
        {
          path,
          query: { signal: 'logs', page: '3', pageSize: '10', lookback: '7d', search },
          reply,
        }
      );
      assert.deepEqual(paged, { ...output, page: 3, pageSize: 10, lookback: '7d' });
    }
  );

  test(
    mode + ' monitors firings uses the global route with default and explicit pagination',
    async (t) => {
      const send = await server(t, mode);
      const args = ['monitors', 'firings'];
      const path = '/monitors/firings';
      const first = {
        firings: [{ id: 'firing-1', state: 'firing' }],
        hasMore: true,
        limit: 50,
        offset: 0,
      };
      assert.deepEqual(
        await send(args, { path, query: { limit: '50', offset: '0' }, reply: first }),
        first
      );
      const page = { firings: [], hasMore: false, limit: 4, offset: 8 };
      assert.deepEqual(
        await send([...args, '--all', '--limit', '4', '--page', '3'], {
          path,
          query: { limit: '4', offset: '8', open_only: 'false' },
          reply: page,
        }),
        page
      );
    }
  );

  test(
    mode + ' monitors preview sends the JSON document and preserves the declared response',
    async (t) => {
      const send = await server(t, mode);
      const { MonitorPreviewRequest, MonitorPreviewResult } = components.schemas;
      assert.ok(Object.hasOwn(MonitorPreviewRequest.properties, 'name'));
      assert.ok(Object.hasOwn(MonitorPreviewRequest.properties, 'severity'));
      assert.ok(Object.hasOwn(MonitorPreviewResult.properties, 'cardPreview'));
      const body = {
        sourceType: 'template',
        sourceConfig: { template_id: 'llm_error_rate', params: {} },
        threshold: { comparator: 'gt', value: 0.05 },
        groupByKeys: ['service.name'],
        name: 'Error rate',
        severity: 'warning',
      };
      const defaults = MonitorPreviewRequest.properties;
      assert.equal(defaults.forSeconds.default, 0);
      const result = {
        buckets: [],
        query: { sql: '', error: null },
        summary: { wouldHaveFiredCount: 0 },
        cardPreview: {
          heading: 'Warning',
          headline: 'Error rate',
          byline: 'Last week',
          warnings: [],
        },
      };
      const preview = (document) =>
        send(['monitors', 'preview', '--file', '-'], {
          path: '/monitors/preview',
          body: document,
          reply: ({ body }) => ({
            ...result,
            windowSeconds: (body.backtestWindowDays ?? defaults.backtestWindowDays.default) * 86400,
          }),
        });
      assert.deepEqual(await preview(body), { ...result, windowSeconds: 604800 });
      assert.deepEqual(await preview({ ...body, backtestWindowDays: 2, forSeconds: 0 }), {
        ...result,
        windowSeconds: 172800,
      });
    }
  );
}

test('self-hosted dashboard, check and scrape commands use only the selected origin', async (t) => {
  const send = await server(t, 'self-hosted');
  const cases = [
    ['dashboards', '/dashboards', { dashboards: [], nextCursor: null }, { limit: '25' }],
    ['synthetic-monitors', '/synthetic-monitors', { monitors: [] }],
    ['scrape-endpoints', '/metric-scrape-endpoints', { endpoints: [] }],
  ];
  for (const [group, path, reply, query] of cases) {
    assert.deepEqual(await send([group, 'list'], { path, query, reply }), reply);
  }
});

test('self-hosted monitoring examples keep the selected profile without signing in', async (t) => {
  const { run, api, obs, address } = await profileFixture(t);
  const profile = ['--profile', 'lab'];
  await run([...profile, ...address, 'profile', 'add']);
  for (const args of [['dashboards', 'create'], ['synthetic-monitors'], ['scrape-endpoints']]) {
    const help = await run([...profile, ...args, '--help'], { text: true });
    assert.ok(help.includes(`struct --profile lab ${args[0]} `), help);
    assert.doesNotMatch(help, /workspace|configure permission|struct connections/);
  }
  assert.equal(api.state.requests.length + obs.state.requests.length, 0);
});

test('a self-hosted check refuses a Cloud token and never forwards headers on a redirect', async (t) => {
  const { run, api, obs, token, address } = await profileFixture(t);
  const args = [
    ...address, 'synthetic-monitors', 'test', '--url', 'https://example.com', '--headers-stdin',
  ];
  const input = JSON.stringify({ 'X-Check': 'fixture-other' });
  const env = { ...token, STRUCT_OBSERVABILITY_API_URL: obs.origin() };
  await run(args, { input, env: { ...env, STRUCT_TOKEN_MODE: 'cloud' }, code: 4 });
  assert.equal(api.state.requests.length, 0);
  api.state.api = () => ({ status: 307, headers: { Location: obs.origin() + '/next' }, body: {} });
  await run(args, { env, input, code: 1 });
  assert.equal(api.state.requests.length, 1);
  const [request] = api.state.requests;
  assert.equal(request.path, '/api/synthetic-monitors/test');
  assert.equal(request.authorization, 'Bearer fixture-core');
  assert.deepEqual(JSON.parse(request.body).headers, JSON.parse(input));
  assert.equal(obs.state.requests.length, 0);
});

test('self-hosted enable explains a saved check and failed alert without retrying', async (t) => {
  const { run, api, address, token } = await profileFixture(t);
  const args = [...address, 'synthetic-monitors', 'enable', 'sm-1'];
  const check = { id: 'sm-1', name: 'Checkout', enabled: false, alertMonitorId: 'rule-1' };
  const alert = { id: 'rule-1', enabled: false };
  let available = false;
  api.state.api = ({ method, path, body }) => {
    if (method !== 'PATCH' || path !== '/api/synthetic-monitors/sm-1') return;
    check.enabled = body.enabled;
    if (!available) {
      const detail = { code: 'monitor_check_unavailable', message: 'Nothing was changed.' };
      return { status: 503, body: { detail } };
    }
    alert.enabled = check.enabled;
    return { body: check };
  };
  assert.deepEqual([check.enabled, alert.enabled], [false, false]);
  const { error } = await run(args, { env: token, code: 1 });
  assert.equal(error.code, 'monitor_check_unavailable');
  assert.match(error.message, /synthetic monitor is enabled.*could not save its alert.*same command again/);
  assert.doesNotMatch(error.message, /nothing was changed/i);
  assert.equal(api.state.requests.length, 1);
  assert.deepEqual([check.enabled, alert.enabled], [true, false]);

  available = true;
  const retried = await run(args, { env: token });
  assert.equal(api.state.requests.length, 2);
  assert.deepEqual([retried.enabled, alert.enabled], [true, true]);
});

test('self-hosted changes report a save only for a confirmed alert refusal', async (t) => {
  const { run, api, address, token } = await profileFixture(t);
  const update = ['update', 'sm-1', '--interval', '5m'];
  const disable = ['disable', 'sm-1'];
  const enable = ['enable', 'sm-1'];
  for (const [args, status, code, saved] of [
    [update, 400, 'monitor_check_failed', /saved the synthetic monitor settings/],
    [disable, 409, 'monitor_changed_during_check', /synthetic monitor is disabled/],
    [enable, 409, 'synthetic_monitor_changed'],
    [disable, 400, 'unsafe_synthetic_monitor_url'],
    [update, 503, 'upstream_unavailable'],
    [update, 503],
    [enable, 503],
    [disable, 403, 'monitor_check_unavailable'],
  ]) {
    const detail = code ? { code, message: 'Refused.' } : 'Refused.';
    api.state.api = () => ({ status, body: { detail } });
    const before = api.state.requests.length;
    const { error } = await run([...address, 'synthetic-monitors', ...args], { env: token, code: 1 });
    assert.equal(api.state.requests.length, before + 1);
    assert.equal(error.code, code ?? 'server_error');
    if (saved) assert.match(error.message, saved);
    else assert.equal(error.message, 'Refused.');
  }
});

test('self-hosted scrape add tests and saves with one key and never prints the sign-in', async (t) => {
  const { run, api, obs, address, token } = await profileFixture(t);
  const path = '/api/metric-scrape-endpoints';
  const url = 'https://example.com/metrics';
  const preset = { key: 'generic', label: 'Prometheus', parameters: [] };
  const endpoint = { id: 'ep-1', name: 'jobs', url, enabled: true };
  const check = { ok: true, name: endpoint.name, samples: 1, metricCount: 1 };
  api.state.api = (request) => {
    if (request.path === path + '/presets') return { body: { presets: [preset] } };
    if (request.path === path + '/test') return { body: check };
    if (request.path === path) return { body: endpoint };
  };
  const output = await run(
    [...address, 'scrape-endpoints', 'add', '--name', 'jobs', '--url', url,
      '--auth', 'bearer', '--secret-stdin'],
    { env: { ...token, STRUCT_OBSERVABILITY_API_URL: obs.origin() }, input: 'fixture-other' }
  );
  assert.deepEqual(output, { endpoint, test: check });
  assert.deepEqual(
    api.state.requests.map(({ method, path, authorization }) => [method, path, authorization]),
    [
      ['GET', path + '/presets', 'Bearer fixture-core'],
      ['POST', path + '/test', 'Bearer fixture-core'],
      ['POST', path, 'Bearer fixture-core'],
    ]
  );
  const [, tested, saved] = api.state.requests;
  assert.equal(tested.body, saved.body);
  assert.deepEqual(JSON.parse(saved.body).auth, { type: 'bearer', token: 'fixture-other' });
  assert.equal(obs.state.requests.length, 0);
});

test('self-hosted dashboard delete requires confirmation after reading the current version', async (t) => {
  const { run, api, obs, address, token } = await profileFixture(t);
  const id = '4b7bccfe-abb2-432d-9ac7-51b732f7a71c';
  const path = '/api/dashboards/' + id;
  const dashboard = { id, title: 'Checkout', latestVersion: 3 };
  api.state.api = ({ method }) => ({ body: method === 'GET' ? { dashboard } : dashboard });
  const args = [...address, 'dashboards', 'delete', id];
  const env = { ...token, STRUCT_OBSERVABILITY_API_URL: obs.origin() };
  await run(args, { env, code: 2 });
  assert.equal(api.state.requests.length, 1);
  assert.deepEqual(await run([...args, '--yes'], { env }), dashboard);
  assert.deepEqual(
    api.state.requests.map(({ method, path, authorization }) => [method, path, authorization]),
    [
      ['GET', path, 'Bearer fixture-core'],
      ['GET', path, 'Bearer fixture-core'],
      ['DELETE', path, 'Bearer fixture-core'],
    ]
  );
  assert.deepEqual(api.state.requests[2].query, { expectedVersion: '3' });
  assert.equal(obs.state.requests.length, 0);
});
