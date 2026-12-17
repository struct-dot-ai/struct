import { execFile } from 'node:child_process';
import { copyFile, mkdir, mkdtemp, rm } from 'node:fs/promises';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { afterAll, beforeAll, describe, expect, it } from 'vitest';

import { decodeLogs, decodeMetrics, decodeTraces, itemsOf, OtlpSink } from './helpers/otlp-sink.js';

const exec = promisify(execFile);
const packageDir = fileURLToPath(new URL('..', import.meta.url));
const register = '@struct-ai/sdk/register';
const owner = './register-owner.cjs';
const stock = './register-stock.cjs';
const bridgeOff = process.allowedNodeEnvironmentFlags.has('--no-require-module')
  ? '--no-require-module'
  : '--no-experimental-require-module';
const span = `
  const { trace } = require("@opentelemetry/api");
  trace.getTracer("test").startSpan("application-work").end();
`;
const [major, minor, patch] = process.versions.node.split('.').map(Number);
const supported =
  major >= 26 ||
  (major === 25 && minor >= 1) ||
  (major === 24 && (minor > 11 || (minor === 11 && patch >= 1))) ||
  (major === 22 && (minor > 22 || (minor === 22 && patch >= 3)));

let sink: OtlpSink;
let cwd: string;

beforeAll(async () => {
  await exec('npm', ['run', 'build'], { cwd: packageDir, timeout: 120_000 });
  cwd = await mkdtemp(join(packageDir, 'node_modules', '.register-test-'));
  const { stdout } = await exec(
    'npm',
    ['pack', '--offline', '--ignore-scripts', '--json', '--pack-destination', cwd],
    { cwd: packageDir }
  );
  const [{ filename }] = JSON.parse(stdout);
  const sdk = join(cwd, 'node_modules', '@struct-ai', 'sdk');
  await mkdir(sdk, { recursive: true });
  await exec('tar', ['-xzf', join(cwd, filename), '--strip-components=1', '-C', sdk]);
  for (const fixture of [owner, stock]) {
    await copyFile(join(packageDir, 'test/helpers', fixture), join(cwd, fixture));
  }
  sink = await OtlpSink.start();
}, 130_000);
afterAll(async () => {
  await sink?.close();
  if (cwd) await rm(cwd, { recursive: true, force: true });
});

function run(args: string[], env: NodeJS.ProcessEnv = {}) {
  return exec(process.execPath, args, {
    cwd,
    timeout: 8_000,
    env: {
      PATH: process.env.PATH,
      STRUCT_INGEST_KEY: 'synthetic-test-key',
      STRUCT_INGEST_URL: sink.endpoint,
      OTEL_SERVICE_NAME: 'registrar-test',
      ...env,
    },
  });
}

function spansSince(index: number) {
  return sink
    .to('/v1/traces')
    .slice(index)
    .flatMap((request) => itemsOf(decodeTraces(request.body)));
}

it('keeps a configured root import dormant in both dialects', async () => {
  const before = sink.requests.length;
  const setup = `
    const assert = require("node:assert/strict");
    const { context, metrics, propagation, trace, ROOT_CONTEXT } = require("@opentelemetry/api");
    const { logs } = require("@opentelemetry/api-logs");
    const { Module } = require("node:module");
    const http = require("node:http");
    const before = [trace.getTracerProvider(), metrics.getMeterProvider(), logs.getLoggerProvider(), Module._load,
      Module._resolveFilename, Module.prototype.require, http.createServer,
      ...process.listeners("beforeExit")];
  `;
  const check = `
    const span = trace.getTracer("test").startSpan("must-not-record");
    assert.equal(span.isRecording(), false);
    span.end();
    assert.deepEqual(propagation.fields(), []);
    assert.equal(context.with(ROOT_CONTEXT.setValue(Symbol(), true), () => context.active()), ROOT_CONTEXT);
    assert.equal(globalThis[Symbol.for("@struct-ai/sdk.state/1")]?.register, undefined);
    assert.equal(globalThis[Symbol.for("@struct-ai/sdk/register")], undefined);
    assert.deepEqual([trace.getTracerProvider(), metrics.getMeterProvider(), logs.getLoggerProvider(), Module._load,
      Module._resolveFilename, Module.prototype.require, http.createServer,
      ...process.listeners("beforeExit")], before);
    assert.ok(!Object.keys(require.cache).some((path) =>
      /instrumentation-(http|pino|runtime-node)|(?:import|require)-in-the-middle|sdk-metrics/.test(path)));
  `;
  const commonJs = `${setup} require("@struct-ai/sdk"); ${check}`;
  await run(['-e', commonJs]);
  if (supported) await run([bridgeOff, '-e', commonJs]);
  await run([
    '--input-type=module',
    '-e',
    `import { createRequire } from "node:module";
    const require = createRequire(import.meta.url); ${setup} await import("@struct-ai/sdk"); ${check}`,
  ]);
  expect(sink.requests).toHaveLength(before);
});

describe.skipIf(!supported)('plain Node startup', () => {
  it.each([
    { key: 'STRUCT_INGEST_KEY', value: '' },
    { key: 'STRUCT_INGEST_URL', value: 'synthetic-invalid-endpoint' },
  ])('skips startup and warns if $key is invalid', async ({ key, value }) => {
    const before = sink.requests.length;
    const result = await run(['--require', register, '-e', span], { [key]: value });
    expect(result.stderr).toContain(`set ${key}`);
    expect(result.stderr).not.toContain('synthetic-invalid-endpoint');
    expect(sink.requests).toHaveLength(before);
  });

  it.each([
    ['--import', register],
    ['--require', register],
    ['--require', register, '--import', register],
  ])('drains exactly one span with the preload arguments %j', async (...args) => {
    const before = sink.to('/v1/traces').length;
    const result = await run([...args, '-e', span], {
      OTEL_EXPORTER_OTLP_ENDPOINT: 'http://127.0.0.1:1',
      OTEL_EXPORTER_OTLP_HEADERS: 'x-other-vendor=ignored',
    });
    expect(result.stderr).toBe('');
    expect(spansSince(before).map((s) => s.name)).toEqual(['application-work']);
    const [request] = sink.to('/v1/traces').slice(before);
    expect(request?.headers['x-struct-ingest-key']).toBe('synthetic-test-key');
    expect(request?.headers['x-other-vendor']).toBeUndefined();
  });

  it.each(['trace', 'metrics', 'logs', 'context', 'propagation'])(
    'refuses a registered %s owner and leaves it installed',
    async (signal) => {
      const before = sink.requests.length;
      const result = await run(
        [
          '--require',
          owner,
          '--import',
          register,
          '-e',
          `
        require(${JSON.stringify(owner)}).check();
      `,
        ],
        { TEST_OWNER: signal }
      );
      expect(result.stderr).toMatch(/already owns OpenTelemetry/);
      expect(sink.requests).toHaveLength(before);
    }
  );

  it('uses the OpenTelemetry sampler and honors OTEL_SDK_DISABLED', async () => {
    const beforeTraces = sink.to('/v1/traces').length;
    await run(['--import', register, '-e', span], { OTEL_TRACES_SAMPLER: 'always_off' });
    expect(spansSince(beforeTraces)).toHaveLength(0);
    const before = sink.requests.length;
    await run(['--require', register, '-e', span], { OTEL_SDK_DISABLED: 'true' });
    expect(sink.requests).toHaveLength(before);
  });

  it.each([
    { label: 'Struct', preloads: [register] },
    { label: 'stock OpenTelemetry', preloads: [stock] },
    { label: 'stock OpenTelemetry and a refused Struct preload', preloads: [stock, register] },
  ])(
    'exports exactly one set of CommonJS signals with the ES module bridge off: $label',
    async ({ preloads }) => {
      const traceId = '17a00000000000000000000000000001';
      const parentSpanId = '9800000000000001';
      const app = `
      const assert = require("node:assert/strict");
      assert.equal(process.features.require_module, false);
      const { createServer } = require("node:http");
      const { context, metrics, ROOT_CONTEXT } = require("@opentelemetry/api");
      const { logs } = require("@opentelemetry/api-logs");
      const { suppressTracing } = require("@opentelemetry/core");
      const meter = metrics.getMeter("app");
      const counter = meter.createCounter("startup.requests");
      const histogram = meter.createHistogram("startup.size");
      const active = meter.createUpDownCounter("startup.active");
      const logger = logs.getLogger("app");
      const server = createServer((req, res) => {
        counter.add(1);
        histogram.record(31);
        active.add(-2);
        logger.emit({ body: "request received" });
        res.writeHead(201).end(req.url);
      });
      server.listen(0, "127.0.0.1", async () => {
        const res = await context.with(suppressTracing(ROOT_CONTEXT), () =>
          fetch("http://127.0.0.1:" + server.address().port + "/startup", {
            headers: { traceparent: "00-${traceId}-${parentSpanId}-01" },
          }));
        assert.equal(res.status, 201);
        assert.equal(await res.text(), "/startup");
        server.close();
      });
    `;
      const hasStock = preloads.includes(stock);
      const before = sink.requests.length;
      const { stderr } = await run(
        [bridgeOff, ...preloads.flatMap((entry) => ['--require', entry]), '-e', app],
        {
          OTEL_EXPORTER_OTLP_ENDPOINT: sink.endpoint,
          OTEL_EXPORTER_OTLP_PROTOCOL: 'http/protobuf',
          OTEL_EXPORTER_OTLP_HEADERS: 'x-test-owner=stock',
          OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE: 'delta',
        }
      );
      const requests = sink.requests.slice(before);
      expect(requests.map(({ path }) => path).sort()).toEqual([
        '/v1/logs',
        '/v1/metrics',
        '/v1/traces',
      ]);
      for (const { headers } of requests) {
        expect(headers['x-struct-ingest-key']).toBe(hasStock ? undefined : 'synthetic-test-key');
        expect(headers['x-test-owner']).toBe(hasStock ? 'stock' : undefined);
      }
      const signals = Object.fromEntries(requests.map(({ path, body }) => [path, body]));
      expect(itemsOf(decodeTraces(signals['/v1/traces']))).toEqual([
        expect.objectContaining({ traceId, parentSpanId }),
      ]);
      expect(itemsOf(decodeLogs(signals['/v1/logs'])).map(({ body }) => body)).toEqual([
        'request received',
      ]);
      expect(
        itemsOf(decodeMetrics(signals['/v1/metrics']))
          .filter(({ name }) => name.startsWith('startup.'))
          .sort((a, b) => a.name.localeCompare(b.name))
      ).toEqual([
        { name: 'startup.active', kind: 'sum', temporality: 2, values: [-2] },
        { name: 'startup.requests', kind: 'sum', temporality: 1, values: [1] },
        { name: 'startup.size', kind: 'histogram', temporality: 1, values: [1] },
      ]);
      if (preloads.length === 2) expect(stderr).toMatch(/already owns OpenTelemetry \(tracer\)/);
      else expect(stderr).toBe('');
    }
  );

  it.each([
    {
      label: 'CommonJS',
      args: ['--require', register],
      binding: 'const { createServer } = require("node:http");',
    },
    {
      label: 'ESM with both startup flags',
      args: ['--require', register, '--import', register, '--input-type=module'],
      binding: 'import { createServer } from "node:http";',
    },
    {
      label: 'ESM with both startup flags and the CommonJS bridge off',
      args: [bridgeOff, '--require', register, '--import', register, '--input-type=module'],
      binding: 'const { createServer } = await import("node:http");',
    },
  ])('propagates built-in fetch into an HTTP listener with $label', async ({ args, binding }) => {
    const before = sink.to('/v1/traces').length;
    await run([
      ...args,
      '-e',
      `
      ${binding}
      const server = createServer((_req, res) => res.end("ok"));
      server.listen(0, "127.0.0.1", async () => {
        const result = await fetch("http://127.0.0.1:" + server.address().port);
        if (await result.text() !== "ok") throw new Error("HTTP result changed");
        server.close();
      });
    `,
    ]);
    const spans = spansSince(before);
    expect(spans).toHaveLength(2);
    const client = spans.find((s) => !s.parentSpanId);
    const server = spans.find((s) => s.parentSpanId);
    expect(server?.parentSpanId).toBe(client?.spanId);
    expect(server?.traceId).toBe(client?.traceId);
  });

  it.each(['trickle', '503:8'])(
    'bounds the drain when an OTLP receiver answers with %s',
    async (response) => {
      sink.setThen(response);
      const before = sink.to('/v1/traces').length;
      const started = performance.now();
      try {
        await run(['--require', register, '-e', span]);
        expect(spansSince(before)).toHaveLength(1);
        expect(performance.now() - started).toBeLessThan(5_000);
      } finally {
        sink.setThen('ok');
        sink.finishTrickles();
      }
    }
  );
});

it.skipIf(supported)(
  'keeps startup working on an older Node without the supported sync loader',
  async () => {
    const before = sink.requests.length;
    const result = await run(['--require', register, '-e', span]);
    expect(result.stderr).toMatch(/use Node 22.22.3/);
    expect(sink.requests).toHaveLength(before);
  }
);
