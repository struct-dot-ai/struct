const assert = require('node:assert/strict');
const { ROOT_CONTEXT, context, metrics, propagation, trace } = require('@opentelemetry/api');
const { logs } = require('@opentelemetry/api-logs');
const { AsyncLocalStorageContextManager } = require('@opentelemetry/context-async-hooks');
const { W3CTraceContextPropagator } = require('@opentelemetry/core');
const { NodeTracerProvider } = require('@opentelemetry/sdk-trace-node');

const contextOwner = new AsyncLocalStorageContextManager().enable();
const tracerOwner = new NodeTracerProvider();
const meterOwner = {
  getMeter() {
    throw new Error('The preload must not use the host meter');
  },
};
const loggerOwner = {
  getLogger() {
    throw new Error('The preload must not use the host logger');
  },
};
const defaultTracer = trace.getTracerProvider().getDelegate();
const defaultMeter = metrics.getMeterProvider();
const defaultLogger = logs.getLoggerProvider();
const signal = process.env.TEST_OWNER;

switch (signal) {
  case 'trace':
    assert.ok(trace.setGlobalTracerProvider(tracerOwner));
    break;
  case 'metrics':
    assert.ok(metrics.setGlobalMeterProvider(meterOwner));
    break;
  case 'logs':
    assert.equal(logs.setGlobalLoggerProvider(loggerOwner), loggerOwner);
    break;
  case 'context':
    assert.ok(context.setGlobalContextManager(contextOwner));
    break;
  case 'propagation':
    assert.ok(propagation.setGlobalPropagator(new W3CTraceContextPropagator()));
    break;
}

exports.check = () => {
  assert.equal(
    trace.getTracerProvider().getDelegate(),
    signal === 'trace' ? tracerOwner : defaultTracer
  );
  assert.equal(metrics.getMeterProvider(), signal === 'metrics' ? meterOwner : defaultMeter);
  assert.equal(logs.getLoggerProvider(), signal === 'logs' ? loggerOwner : defaultLogger);
  const ctx = ROOT_CONTEXT.setValue(Symbol(), true);
  assert.equal(
    context.with(ctx, () => context.active()),
    signal === 'context' ? ctx : ROOT_CONTEXT
  );
  assert.deepEqual(
    propagation.fields(),
    signal === 'propagation' ? ['traceparent', 'tracestate'] : []
  );
};
