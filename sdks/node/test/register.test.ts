import { execFile } from 'node:child_process';
import { once } from 'node:events';
import { copyFile, mkdir, mkdtemp, rm } from 'node:fs/promises';
import { type AddressInfo, createServer } from 'node:net';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { afterAll, beforeAll, describe, expect, it } from 'vitest';

import { correlatedLogs, decodeLogs, decodeMetrics, decodeTraces, itemsOf, OtlpSink } from './helpers/otlp-sink.js';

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

/** Answers the commands the Redis test sends, as a Redis server would. */
const redisServer = () =>
  createServer((socket) => {
    const replies: Record<string, string> = {
      HELLO: '%1\r\n+server\r\n+redis\r\n',
      GET: '+private-reply\r\n',
      INCR: '-ERR private-error\r\n',
    };
    let input = '';
    let queued: string[] | undefined;
    socket.on('data', (chunk) => {
      input += chunk;
      for (;;) {
        // A command is its number of words, then the length and text of each word.
        const lines = input.split('\r\n');
        const size = 1 + 2 * Number(lines[0]!.slice(1));
        if (lines.length <= size) return;
        input = lines.slice(size).join('\r\n');
        const command = lines[2]!.toUpperCase();
        const reply = replies[command] ?? '+OK\r\n';
        if (command === 'EXEC') {
          socket.write(`*${queued!.length}\r\n${queued!.join('')}`);
          queued = undefined;
        } else if (queued) {
          queued.push(reply);
          socket.write('+QUEUED\r\n');
        } else {
          if (command === 'MULTI') queued = [];
          socket.write(reply);
        }
      }
    });
  });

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

it('isolates a throwing startup owner field during ordinary imports', async () => {
  await run([
    '-e',
    `
      globalThis[Symbol.for("@struct-ai/sdk.state/1")] = {
        nodeStart: { get version() { throw Error("unavailable"); } }
      };
      const assert = require("node:assert/strict");
      assert.equal(require("@struct-ai/sdk").struct.initialized, false);
      import("@struct-ai/sdk").then(({struct}) => assert.equal(struct.initialized, false));
    `,
  ]);
});

const start = '@struct-ai/sdk/start';
const localScope = {
  STRUCT_OBSERVATIONS: 'off',
  OTEL_RESOURCE_ATTRIBUTES: 'deployment.environment.name=local',
};

describe.skipIf(!supported)('console opt-in', () => {
  it.each([
    ['--import', register],
    ['--require', start],
    ['--require', register, '--import', start],
  ])('sends one record per method without changing the terminal: %j', async (...preloads) => {
    const script = `
      const { trace } = require('@opentelemetry/api');
      Error.stackTraceLimit = 1;
      let calls = 0;
      const value = {
        [Symbol.for('nodejs.util.inspect.custom')]() { calls++; return "printed"; },
        toJSON() { throw Error('must not serialize'); },
      };
      trace.getTracer('cart').startActiveSpan('checkout', async span => {
        await new Promise(resolve => setImmediate(resolve));
        console.info("request %s", "extra-value");
        console.error(new Error("local error"));
        console.debug(value);
        console.log("x".repeat(1025));
        console.warn("ready", value);
        require('node:assert/strict').equal(calls, 2);
        span.end();
      });
    `;
    const from = sink.to('/v1/logs').length;
    const args = [...preloads, '-e', script];
    const baseline = await run(args, localScope);
    expect(sink.to('/v1/logs')).toHaveLength(from);
    const begin = sink.to('/v1/traces').length;
    const captured = await run(args, { ...localScope, STRUCT_CONSOLE_CAPTURE: 'true' });
    expect(captured).toEqual(baseline);
    const span = spansSince(begin).find(s => s.name === 'checkout')!;
    const sent = sink.to('/v1/logs').slice(from);
    const logs = sent.flatMap(req => itemsOf(correlatedLogs(req.body)));
    expect(logs.map(l => [l.attributes['struct.console.method'], l.level, l.body])).toEqual([
      ['info', 9, 'request %s'], ['error', 17, undefined], ['debug', 5, undefined],
      ['log', 9, '[console message omitted: too long]'], ['warn', 13, 'ready'],
    ]);
    expect(logs.every(l => l.trace === span.traceId && l.span === span.spanId && l.time! > 0)).toBe(true);
    expect(Buffer.concat(sent.map(r => r.body)).toString()).not.toMatch(/extra-value|local error|printed/);
  });

  it.each([
    ['--import', 'false'], ['--require', 'false'], ['--import', 'true'], ['--require', 'true'],
  ])('keeps in-flight diagnostics local on %s with initial capture %s', async (flag, enabled) => {
    const old = await OtlpSink.start({ actions: ['400', '400', '400'] });
    old.delay('/v1/logs', 120);
    old.delay('/v1/traces', 120);
    const first = sink.to('/v1/logs').length;
    try {
      const result = await run([flag, register, '-e', `
        const api = require('@opentelemetry/api');
        const { struct, structLogRecordProcessor } = require('@struct-ai/sdk');
        const { LoggerProvider } = require('@opentelemetry/sdk-logs');
        const failures = Promise.withResolvers();
        let remaining = 3;
        api.diag.setLogger({
          error() {
            console.error("delivery failed");
            if (--remaining === 0) failures.resolve();
          },
          debug(){}, info(){}, verbose(){}, warn(){}
        }, api.DiagLogLevel.ERROR);
        const tracer = api.trace.getTracer("cart");
        const original = require('@opentelemetry/api-logs').logs.getLogger("cart");
        for (let i = 0; i < 100; i++) {
          tracer.startSpan("old trace").end();
          original.emit({ body: "old log" });
        }
        const exportLogs = structLogRecordProcessor({ endpoint: process.env.FILTERED_URL });
        const provider = new LoggerProvider({ processors: [{
          onEmit(log, ctx) {
            log.body = log.body.replace(/cart=[^ ]+/, "cart=hidden");
            exportLogs.onEmit(log, ctx);
          },
          shutdown: () => exportLogs.shutdown(), forceFlush: () => exportLogs.forceFlush(),
        }] });
        struct.init({ ingestKey: process.env.STRUCT_INGEST_KEY, consoleCapture: true,
          loggerProvider: provider, instrumentations: false, observations: false });
        const gauge = api.metrics.getMeter('cart').createObservableGauge('in.cart');
        const report = point => { point.observe(2); console.info("callback cart=123"); };
        gauge.addCallback(report);
        const timer = setTimeout(() => { throw Error('no diagnostics'); }, 5000);
        Promise.all([api.metrics.getMeterProvider().forceFlush(), failures.promise]).then(async () => {
          clearTimeout(timer);
          gauge.removeCallback(report);
          console.log('cart=456');
          await struct.shutdown();
          await provider.shutdown();
        });
      `], { STRUCT_INGEST_URL: old.endpoint, FILTERED_URL: sink.endpoint, STRUCT_CONSOLE_CAPTURE: enabled });
      expect(result.stderr).toBe('delivery failed\n'.repeat(3));
      expect(result.stdout).toBe('callback cart=123\ncart=456\n');
      const bodies = (receiver: OtlpSink, index = 0) => receiver.to('/v1/logs').slice(index)
        .flatMap(r => itemsOf(decodeLogs(r.body)).map(l => l.body));
      expect(bodies(old)).toEqual(Array(100).fill('old log'));
      expect(bodies(sink, first)).toEqual(['callback cart=hidden', 'cart=hidden']);
    } finally {
      await old.close();
    }
  });

  it.each(['hang', '503:8'])('starts the shared drain with full batches still waiting on %s', async response => {
    const receiver = await OtlpSink.start({ then: response });
    try {
      const result = await run(['--require', register, '--import', start, '-e', `
        const { trace, metrics } = require('@opentelemetry/api');
        const { struct } = require('@struct-ai/sdk');
        const tracer = trace.getTracer('shop');
        const privateLog = struct.getLogger('shop');
        for (let i = 0; i < 100; i++) {
          console.info("line");
          privateLog.emit({ body: "manual" });
          tracer.startSpan("work").end();
          struct.agent({name:"order"}, () => i);
        }
        metrics.getMeter('shop').createCounter('items').add(1);
        void metrics.getMeterProvider().forceFlush();
        let idle;
        setTimeout(() => { idle = Date.now(); }, 250);
        process.once('beforeExit', () => process.stderr.write(String(Date.now() - idle)));
      `], { ...localScope, STRUCT_CONSOLE_CAPTURE: 'true', STRUCT_INGEST_URL: receiver.endpoint });
      expect(Number(result.stderr)).toBeLessThan(1200);
      expect(receiver.to('/v1/traces')).toHaveLength(2);
      expect(receiver.to('/v1/logs')).toHaveLength(2);
      expect(receiver.to('/v1/metrics')).toHaveLength(1);
    } finally {
      await receiver.close();
    }
  }, 10000);

  it('keeps app timers, not the collection timeout, alive during an observable callback', async () => {
    const result = await run(['--require', register, '-e', `
      const { metrics } = require('@opentelemetry/api');
      const gauge = metrics.getMeter('shop').createObservableGauge('pending');
      gauge.addCallback(() => {
        setTimeout(() => process.stdout.write("app "), 150);
        return new Promise(() => {});
      });
      void metrics.getMeterProvider().forceFlush();
      process.once('beforeExit', () => process.stdout.write('drain'));
    `]);
    expect(result.stdout).toBe('app drain');
  }, 10000);
});
const poll = '/api/observations/runtime/config';
const hook = 'globalThis[Symbol.for("struct.observations.load-hook/1")]';
const loadSupported =
  (major === 22 && supported) ||
  (major === 24 && (minor > 13 || (minor === 13 && patch >= 1))) ||
  major === 26;

describe.skipIf(!loadSupported)('combined Node startup', () => {
  it.each([
    ['--require', start],
    ['--import', start],
    ['--require', start, '--import', start],
  ])(
    'prepares targets and polls the same scope as conventional telemetry with %j',
    async (...args) => {
      const before = sink.to('/v1/traces').length;
      const polls = sink.to(poll).length;
      const app = run(
        [
          ...args,
          '-e',
          `
        require('node:assert/strict').equal(${hook}?.installed, true);
        ${span}
        process.stdin.resume();
      `,
        ],
        {
          STRUCT_API_URL: sink.endpoint,
          STRUCT_INGEST_KEY: 'sk-v1.synthetic.test',
          STRUCT_OBSERVATIONS_POLL_INTERVAL_MS: '500',
          OTEL_RESOURCE_ATTRIBUTES:
            'service.name=overridden,deployment.environment.name=development',
        }
      );
      // Keep the app alive through the jittered first poll. No fixed sleep.
      try {
        await Promise.race([app, sink.waitFor(poll, polls + 1, 6000)]);
      } finally {
        app.child.stdin?.end();
        await app;
      }
      expect(spansSince(before).map((s) => s.name)).toEqual(['application-work']);
      const requests = sink.to(poll).slice(polls);
      expect(requests.length).toBeGreaterThan(0);
      for (const request of requests) {
        const query = new URL(request.path, sink.endpoint).searchParams;
        expect(query.get('service')).toBe('registrar-test');
        expect(query.get('environment')).toBe('development');
      }
    }
  );

  it.each(['module', 'commonjs'])(
    'shares one preload SDK and stops polling on application shutdown in %s',
    async (format) => {
      const before = sink.to('/v1/traces').length;
      const polls = sink.to(poll).length;
      const app = run(
        [
          '--require',
          start,
          '--import',
          start,
          '--input-type=' + format,
          '-e',
          `
          (async () => {
            const assert = await import('node:assert/strict');
            const esm = await import('@struct-ai/sdk');
            const cjs = (await import('node:module')).createRequire(process.cwd() + '/app.cjs')('@struct-ai/sdk');
            const sdk = ${format === 'module' ? 'esm' : 'cjs'};
            assert.ok(esm.struct === cjs.struct);
            assert.ok(sdk.struct.initialized);
            assert.ok(!(new sdk.StructSDK()).initialized);
            await sdk.struct.agent({name:'manual'}, () => 42);
            await new Promise(resolve => process.stdin.once('end', resolve).resume());
            await sdk.struct.shutdown();
            setTimeout(() => {}, 650);
          })().catch(err => {console.error(err); process.exitCode = 1;});
        `,
        ],
        {
          STRUCT_API_URL: sink.endpoint,
          STRUCT_INGEST_KEY: 'sk-v1.synthetic.test',
          STRUCT_OBSERVATIONS_POLL_INTERVAL_MS: '500',
          OTEL_RESOURCE_ATTRIBUTES: 'deployment.environment.name=test',
        }
      );
      try {
        await Promise.race([app, sink.waitFor(poll, polls + 1, 6000)]);
      } finally {
        app.child.stdin?.end();
        await app;
      }
      expect(sink.to(poll).length).toBe(polls + 1);
      expect(spansSince(before).map((s) => s.name)).toEqual(['invoke_agent manual']);
    }
  );

  it.each([
    { response: 'ok', args: ['--require', start] },
    { response: 'trickle', args: ['--require', start] },
    { response: '503:8', args: ['--require', register, '--import', start] },
  ])(
    'drains preload-owned spans at natural exit with $response ingest',
    async ({ response, args }) => {
      sink.setThen(response);
      const before = sink.to('/v1/traces').length;
      const started = performance.now();
      try {
        await run(
          [
            ...args,
            '-e',
            `
        require('@struct-ai/sdk').struct.agent({name:'last'}, () => 42);
        ${span}
      `,
          ],
          {
            STRUCT_API_URL: sink.endpoint,
            OTEL_RESOURCE_ATTRIBUTES: 'deployment.environment.name=test',
          }
        );
        expect(
          spansSince(before)
            .map((s) => s.name)
            .sort()
        ).toEqual(['application-work', 'invoke_agent last']);
        expect(performance.now() - started).toBeLessThan(5000);
      } finally {
        sink.setThen('ok');
        sink.finishTrickles();
      }
    }
  );

  it.each(['--require', '--import'])('lets an idle app drain while a health retry waits with %s', async (flag) => {
    const receiver = await OtlpSink.start({ then: '503:45' });
    const app = run([flag, start, '-e', `
      let idle;
      process.stdin.once('end', () => { idle = Date.now(); }).resume();
      process.once('beforeExit', () => process.stdout.write(String(Date.now() - idle)));
    `], { ...localScope, STRUCT_OBSERVATIONS: 'on', STRUCT_API_URL: receiver.endpoint,
      STRUCT_INGEST_URL: receiver.endpoint, STRUCT_INGEST_KEY: 'sk-v1.synthetic.test' });
    try {
      const [post] = await receiver.waitFor('/v1/logs');
      expect(itemsOf(decodeLogs(post!.body))[0]?.eventName).toBe('struct.observations.health');
      app.child.stdin?.end();
      const ended = performance.now();
      expect(Number((await app).stdout)).toBeLessThan(1200);
      expect(performance.now() - ended).toBeLessThan(4000);
      expect(receiver.to('/v1/logs')).toHaveLength(1);
    } finally {
      await receiver.close();
    }
  });

  it.each([
    { key: 'sk-v1.synthetic.test', message: 'STRUCT_API_URL' },
    { key: 'pk-unsigned-test', message: 'observations:read' },
  ])('warns about missing $message without printing configuration', async ({ key, message }) => {
    const before = sink.to('/v1/traces').length;
    const polls = sink.to(poll).length;
    const result = await run(['--import', start, '-e', span], {
      STRUCT_INGEST_KEY: key,
      OTEL_RESOURCE_ATTRIBUTES: 'deployment.environment.name=test',
    });
    expect(result.stderr).toContain(message);
    expect(result.stderr).not.toContain(key);
    expect(result.stderr).not.toContain(sink.endpoint);
    expect(sink.to(poll)).toHaveLength(polls);
    expect(spansSince(before).map((s) => s.name)).toEqual(['application-work']);
  });

  it('respects a deliberate Observation opt-out', async () => {
    const before = sink.to('/v1/traces').length;
    const result = await run(
      [
        '--import',
        start,
        '-e',
        `require('node:assert/strict').equal(${hook}?.reason, 'disabled'); ${span}`,
      ],
      {
        STRUCT_OBSERVATIONS: 'off',
        STRUCT_INGEST_KEY: 'pk-unsigned-test',
        OTEL_RESOURCE_ATTRIBUTES: 'deployment.environment.name=test',
      }
    );
    expect(result.stderr).not.toContain('Observation polling is off');
    expect(spansSince(before).map((s) => s.name)).toEqual(['application-work']);
  });

  it.each([{ TEST_OWNER: 'trace' }, { OTEL_SDK_DISABLED: 'true' }])(
    'does not start the SDK when registration is refused or disabled (%j)',
    async (env) => {
      const before = sink.requests.length;
      await run(
        [
          ...('TEST_OWNER' in env ? ['--require', owner] : []),
          '--import',
          start,
          '-e',
          `require('node:assert/strict').equal(${hook}, undefined);`,
        ],
        {
          ...env,
          STRUCT_API_URL: sink.endpoint,
          OTEL_RESOURCE_ATTRIBUTES: 'deployment.environment.name=dev',
        }
      );
      expect(sink.requests).toHaveLength(before);
    }
  );

  it.each(['OTEL_SERVICE_NAME', 'OTEL_RESOURCE_ATTRIBUTES'])(
    'keeps conventional telemetry and warns rather than guessing scope without %s',
    async (key) => {
      const before = sink.to('/v1/traces').length;
      const result = await run(
        [
          '--import',
          start,
          '-e',
          `require('node:assert/strict').equal(${hook}, undefined); ${span}`,
        ],
        {
          STRUCT_API_URL: sink.endpoint,
          OTEL_RESOURCE_ATTRIBUTES: 'deployment.environment.name=dev',
          [key]: '',
        }
      );
      expect(result.stderr).toContain('deployment.environment.name');
      expect(spansSince(before).map((s) => s.name)).toEqual(['application-work']);
    }
  );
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

  it.each([
    { client: 'redis-v5', format: 'commonjs', flag: '--require' },
    { client: 'redis-v5', format: 'module', flag: '--import' },
    { client: 'redis-v6', format: 'commonjs', flag: '--require' },
    { client: 'redis-v6', format: 'module', flag: '--import' },
  ])(
    'records $client commands without their arguments in a $format app',
    async ({ client, format, flag }) => {
      const redis = redisServer().listen(0, '127.0.0.1');
      await once(redis, 'listening');
      const { port } = redis.address() as AddressInfo;
      const before = sink.to('/v1/traces').length;
      const load =
        format === 'module'
          ? `import { createClient } from "${client}";`
          : `const { createClient } = require("${client}");`;
      try {
        const { stderr } = await run([
          flag,
          register,
          '--input-type=' + format,
          '-e',
          `
          ${load}
          (async () => {
            const client = createClient({ url: "redis://127.0.0.1:${port}" });
            await client.connect();
            await client.set("private-key", "private-value");
            await client.multi().set("private-key", "private-value").get("private-key").exec();
            await client.incr("private-key").catch(() => {});
            await client.close();
          })();
        `,
        ]);
        expect(stderr).toBe('');
      } finally {
        redis.close();
      }
      const recorded = (name: string, statusCode = 0) =>
        expect.objectContaining({
          name,
          statusCode,
          attributes: {
            'db.system.name': 'redis',
            'server.address': '127.0.0.1',
            'server.port': port,
          },
        });
      expect(spansSince(before)).toEqual([
        recorded('redis-connect'),
        recorded('redis-SET'),
        recorded('redis-SET'),
        recorded('redis-GET'),
        recorded('redis-INCR', 2),
      ]);
      const sent = sink.to('/v1/traces').slice(before);
      expect(sent.map(({ body }) => body.toString('latin1')).join()).not.toContain('private-');
    }
  );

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

  it('traces http from the first send on if a CommonJS module loaded it before the preload', async () => {
    const before = sink.to('/v1/traces').length;
    await run([
      '--input-type=module',
      '-e',
      `
      const http = process.getBuiltinModule("node:http");
      await import(${JSON.stringify(register)});
      const { trace } = await import("@opentelemetry/api");
      trace.getTracer("test").startSpan("first").end();
      await trace.getTracerProvider().getDelegate().forceFlush();
      const server = http.createServer((_req, res) => res.end()).listen(0, "127.0.0.1", () => {
        http.get(server.address(), (res) => res.resume().on("end", () => server.close()));
      });
    `,
    ]);
    expect(spansSince(before).map((s) => s.name).sort()).toEqual(['GET', 'GET', 'first']);
  });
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
