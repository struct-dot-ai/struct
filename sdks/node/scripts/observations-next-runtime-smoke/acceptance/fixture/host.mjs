import assert from 'node:assert/strict';
import { subscribe, unsubscribe } from 'node:diagnostics_channel';
import { context, trace } from '@opentelemetry/api';
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks';
import { OTLPTraceExporter } from '@opentelemetry/exporter-trace-otlp-proto';
import { resourceFromAttributes } from '@opentelemetry/resources';
import { AlwaysOnSampler, BatchSpanProcessor } from '@opentelemetry/sdk-trace-base';
import { NodeTracerProvider } from '@opentelemetry/sdk-trace-node';

const { apiUrl, endpoint, key, serviceName, environment, otel } = JSON.parse(
  process.env.STRUCT_NEXT_ACCEPTANCE
);
assert.ok(otel === undefined || otel === 'app');
const registry = Symbol.for('struct.observations.runtime/1');
const provider = new NodeTracerProvider({
  resource: resourceFromAttributes({
    'service.name': serviceName,
    'deployment.environment.name': environment,
  }),
  sampler: new AlwaysOnSampler(),
  spanProcessors: [
    new BatchSpanProcessor(
      new OTLPTraceExporter({
        url: endpoint + '/v1/traces',
        headers: { 'x-struct-ingest-key': key },
      })
    ),
  ],
});
provider.register({ contextManager: new AsyncLocalStorageContextManager().enable() });
const hostProvider = trace.getTracerProvider();
const providerUnchanged = () => {
  assert.equal(trace.getTracerProvider(), hostProvider);
  assert.equal(hostProvider.getDelegate(), provider);
};
const send = (data) => process.send({ ...data, pid: process.pid });
const protocol = 'http.client.response.finish';
const calls = new Map();
const acks = [];
let sdk;
function delivery({ request, response }) {
  if (request.path !== '/v1/observations/batches') return;
  acks.push({
    status: response.statusCode,
    target:
      request.host === new URL(endpoint).hostname &&
      String(request.getHeader('host')) === new URL(endpoint).host,
    authorized: request.getHeader('x-struct-ingest-key') === key,
    encoding: request.getHeader('content-encoding'),
    type: request.getHeader('content-type'),
    wireBytes: Number(request.getHeader('content-length')),
  });
}
subscribe(protocol, delivery);

function state() {
  const owner = globalThis[registry]?.owner;
  const job = (owner?.modules ?? []).filter(
    (module) => module.id === 'packed-next-acceptance/lib/jobs.js'
  );
  const result = owner?.lastPackage ? JSON.parse(owner.lastPackage.descriptor).result : undefined;
  return { owner: !!owner, result, slots: job.flatMap((module) => module.slots) };
}
globalThis[Symbol.for('struct.test.packed-next')] = Object.freeze({
  async start(struct) {
    assert.equal(sdk, undefined);
    sdk = struct;
    sdk.init({
      serviceName,
      serviceVersion: '0.0.0',
      environment,
      apiUrl,
      endpoint,
      ingestKey: key,
      ...(otel === 'app' ? { tracerProvider: provider } : {}),
    });
    await sdk.ready;
    assert.ok(sdk.initialized);
    // Struct's spans carry the app's resource only with otel 'app'; Struct's private resource names
    // the environment as deployment.environment. The probe span is never ended, so it exports nowhere.
    const probe = sdk.getTracer('acceptance').startSpan('acceptance.provider-probe');
    const attributes = probe.resource.attributes;
    assert.equal(attributes['deployment.environment'], otel === 'app' ? undefined : environment);
    assert.equal(attributes['deployment.environment.name'], otel === 'app' ? environment : undefined);
    providerUnchanged();
    send({ event: 'ready', url: process.env.__NEXT_PRIVATE_ORIGIN });
  },
  active() {
    providerUnchanged();
    const span = trace.getSpan(context.active());
    assert.ok(span?.isRecording() && span.spanContext().traceFlags === 1);
    return span;
  },
  verifyAmbient(input, span) {
    assert.equal(this.active(), span);
    span.setAttribute('test.acceptance.input', input);
  },
  hold(input) {
    assert.ok(!calls.has(input));
    assert.equal(globalThis[registry].owner.openTokens().length, 1);
    const gate = Promise.withResolvers();
    calls.set(input, gate.resolve);
    send({ event: 'held', input });
    return gate.promise;
  },
});

process.on('message', async ({ id, op, input }) => {
  try {
    providerUnchanged();
    const before = state();
    if (op === 'release') {
      assert.ok(calls.has(input));
      calls.get(input)();
      calls.delete(input);
    } else if (op === 'flush') {
      await sdk.flush(5000);
    } else if (op === 'shutdown') {
      assert.equal(calls.size, 0);
      const records = [...(globalThis[registry]?.owner?.modules ?? [])];
      await sdk.shutdown(5000);
      await provider.shutdown();
      assert.ok(
        records.length && records.every((record) => record.slots.every((slot) => slot === 0))
      );
      assert.ok(!state().owner);
      unsubscribe(protocol, delivery);
    } else assert.equal(op, 'state');
    providerUnchanged();
    send({ event: 'reply', id, before, state: state(), acks });
  } catch {
    send({ event: 'fault', id, op });
  }
});
