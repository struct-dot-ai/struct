import * as nodeModule from 'node:module';
import { context, metrics, propagation, ProxyTracerProvider, trace } from '@opentelemetry/api';
import { logs } from '@opentelemetry/api-logs';
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks';
import {
  CompositePropagator,
  getBooleanFromEnv,
  getStringListFromEnv,
  W3CBaggagePropagator,
  W3CTraceContextPropagator,
} from '@opentelemetry/core';
import { registerInstrumentations, type Instrumentation } from '@opentelemetry/instrumentation';
import { HttpInstrumentation } from '@opentelemetry/instrumentation-http';
import { PgInstrumentation } from '@opentelemetry/instrumentation-pg';
import { PinoInstrumentation } from '@opentelemetry/instrumentation-pino';
import { RedisInstrumentation } from '@opentelemetry/instrumentation-redis';
import { RuntimeNodeInstrumentation } from '@opentelemetry/instrumentation-runtime-node';
import { UndiciInstrumentation } from '@opentelemetry/instrumentation-undici';
import { defaultResource, detectResources, envDetector } from '@opentelemetry/resources';
import { LoggerProvider } from '@opentelemetry/sdk-logs';
import type { ReadableSpan } from '@opentelemetry/sdk-trace-base';
import { NodeTracerProvider } from '@opentelemetry/sdk-trace-node';

import { captureConsole, guardBatch, guardReader } from './console-logs.js';
import { DEFAULT_ENDPOINT, defaultInternalLogger, safe } from './core.js';
import { closeExportAttempts } from './export-attempts.js';
import {
  BATCH_SETTINGS,
  buildLogExporter,
  buildMetricExporter,
  buildSpanExporter,
  EXPORT_CONNECTIONS,
  EXPORT_QUEUE,
  sendAllAtShutdown,
  type ExportConnections,
  type ExportQueue,
} from './exporters.js';
import { getGlobalState, peekNodeStart } from './global-state.js';
import { limitLastSend, stopBegan } from './last-send.js';
import {
  BatchLogRecordProcessor,
  BatchSpanProcessor,
  createAllowListAttributesProcessor,
  MeterProvider,
  PeriodicExportingMetricReader,
} from './preload-batches.js';
import { registerImportHook, supportsSyncHooks } from './register-hooks.js';
import { insideDdTraceNoop } from './untraced.js';

const DRAIN_TIMEOUT_MS = 2_000;
const PG_SCOPE = '@opentelemetry/instrumentation-pg';
const REDIS_SCOPE = '@opentelemetry/instrumentation-redis';
const DATABASE_METADATA = [
  'db.system',
  'db.system.name',
  'db.name',
  'db.namespace',
  'db.redis.database_index',
  'db.response.status_code',
  'error.type',
  'net.peer.name',
  'net.peer.port',
  'server.address',
  'server.port',
];
const logger = {
  info: (message: string) => defaultInternalLogger.info(message),
  warn: (message: string) => defaultInternalLogger.warn(message),
  debug: (message: string) => defaultInternalLogger.debug(message),
};

type Registration = { active: boolean; esmHook: boolean };

function enableEsmHook(registration: Registration): void {
  if (registration.esmHook || !registerImportHook) return;
  registerImportHook({
    include: ['http', 'https', 'pg', 'pino', 'redis', '@redis/client', '@node-redis/client'],
  });
  registration.esmHook = true;
}

class StartupSpanProcessor extends BatchSpanProcessor {
  override onEnd(span: ReadableSpan): void {
    safe(() => this.processSpan(span), 'Node startup span end', logger);
  }

  private processSpan(span: ReadableSpan): void {
    const scope = span.instrumentationScope.name;
    if (scope !== PG_SCOPE && scope !== REDIS_SCOPE) {
      super.onEnd(span);
      return;
    }
    const attributes: ReadableSpan['attributes'] = {};
    for (const key of DATABASE_METADATA) {
      const value = span.attributes[key];
      if (value !== undefined) attributes[key] = value;
    }
    const spanContext = span.spanContext();
    super.onEnd({
      name: scope === PG_SCOPE && span.name.startsWith('pg.query') ? 'pg.query' : span.name,
      kind: span.kind,
      spanContext: () => spanContext,
      parentSpanContext: span.parentSpanContext,
      startTime: span.startTime,
      endTime: span.endTime,
      duration: span.duration,
      ended: span.ended,
      resource: span.resource,
      instrumentationScope: span.instrumentationScope,
      attributes,
      status: { code: span.status.code },
      events: [],
      links: span.links,
      droppedAttributesCount: span.droppedAttributesCount,
      droppedEventsCount: span.droppedEventsCount,
      droppedLinksCount: span.droppedLinksCount,
    });
  }
}

function start(): void {
  const state = getGlobalState();
  const previous = state.register;
  if (previous) {
    if (previous.active) enableEsmHook(previous);
    return;
  }
  const registration: Registration = { active: false, esmHook: false };
  Object.defineProperty(state, 'register', { value: registration });
  if (getBooleanFromEnv('OTEL_SDK_DISABLED')) return;

  const ingestKey = process.env.STRUCT_INGEST_KEY?.trim();
  if (!ingestKey) {
    logger.warn('Node startup is off: set STRUCT_INGEST_KEY.');
    return;
  }
  const endpoint = (process.env.STRUCT_INGEST_URL ?? DEFAULT_ENDPOINT).replace(/\/+$/, '');
  if (!URL.canParse(endpoint) || !/^https?:$/.test(new URL(endpoint).protocol)) {
    logger.warn('Node startup is off: set STRUCT_INGEST_URL to an HTTP(S) URL.');
    return;
  }
  if (!('registerHooks' in nodeModule) || !supportsSyncHooks()) {
    logger.warn(
      'Node startup is off: use Node 22.22.3+, 24.11.1+, or 26+ on a supported release line.'
    );
    return;
  }
  const names = getStringListFromEnv('OTEL_PROPAGATORS') ?? ['tracecontext', 'baggage'];
  if (names.some((name) => name !== 'tracecontext' && name !== 'baggage' && name !== 'none')) {
    logger.warn(
      'Node startup is off: use app-owned OpenTelemetry for propagators other than tracecontext and baggage.'
    );
    return;
  }
  const propagator = new CompositePropagator({
    propagators: names.includes('none')
      ? []
      : [
          ...(names.includes('tracecontext') ? [new W3CTraceContextPropagator()] : []),
          ...(names.includes('baggage') ? [new W3CBaggagePropagator()] : []),
        ],
  });

  const conflict = (name: string) =>
    logger.warn(
      `Node startup is off: another setup already owns OpenTelemetry (${name}). Remove the @struct-ai/sdk/start or @struct-ai/sdk/register preload and add Struct to the existing setup instead.`
    );
  const current = trace.getTracerProvider();
  if (
    !(current instanceof ProxyTracerProvider) ||
    current.getDelegate() !== new ProxyTracerProvider().getDelegate()
  ) {
    conflict('tracer');
    return;
  }

  const target = { endpoint, ingestKey, preload: true };
  const spanExporter = buildSpanExporter(target, logger);
  const logExporter = buildLogExporter(target, logger);
  const metricExporter = buildMetricExporter(target, logger);
  const exporters: Array<{
    [EXPORT_CONNECTIONS]?: ExportConnections;
    [EXPORT_QUEUE]?: ExportQueue;
  }> = [spanExporter, logExporter, metricExporter] as Array<{
    [EXPORT_CONNECTIONS]?: ExportConnections;
    [EXPORT_QUEUE]?: ExportQueue;
  }>;
  const resource = defaultResource().merge(detectResources({ detectors: [envDetector] }));
  const tracerProvider = new NodeTracerProvider({
    resource,
    spanProcessors: [
      guardBatch(sendAllAtShutdown(new StartupSpanProcessor(spanExporter, BATCH_SETTINGS), spanExporter)),
    ],
  });
  const StartupReader = guardReader(PeriodicExportingMetricReader);
  const meterProvider = new MeterProvider({
    resource,
    readers: [new StartupReader({ exporter: metricExporter })],
    views: [
      {
        meterName: PG_SCOPE,
        instrumentName: 'db.client.operation.duration',
        attributesProcessors: [createAllowListAttributesProcessor(DATABASE_METADATA)],
      },
    ],
  });
  const loggerProvider = new LoggerProvider({
    resource,
    processors: [
      guardBatch(sendAllAtShutdown(new BatchLogRecordProcessor({ exporter: logExporter, ...BATCH_SETTINGS }), logExporter)),
    ],
  });
  const close = () => {
    const closeOne = (exporter: (typeof exporters)[number], stop: typeof closeExportAttempts) => {
      safe(
        () => {
          stop(exporter);
          exporter[EXPORT_QUEUE]?.failWaiting();
          exporter[EXPORT_CONNECTIONS]?.close();
        },
        'Node startup exporter close',
        logger
      );
    };
    for (const exporter of exporters) closeOne(exporter, closeExportAttempts);
    // The SDK may come from the other module format. Only its transport
    // class recognizes its exporters and can cancel their retry timers.
    const owner = peekNodeStart();
    if (owner) {
      safe(() => {
        for (const exporter of owner.exporters) closeOne(exporter, owner.closeExportAttempts);
      }, 'SDK startup exporter close', logger);
    }
  };
  const shutdown = () =>
    Promise.allSettled(
      [tracerProvider, meterProvider, loggerProvider].map((provider) =>
        Promise.resolve().then(() => provider.shutdown())
      )
    );
  const undo: Array<() => void> = [];
  const install = (name: string, accepted: boolean, disable: () => void) => {
    if (accepted) undo.push(disable);
    else conflict(name);
    return accepted;
  };
  let instrumentations: Instrumentation[] = [];
  let releaseConsole: (() => void) | undefined;
  try {
    if (
      !install(
        'context',
        context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable()),
        () => context.disable()
      ) ||
      !install('propagator', propagation.setGlobalPropagator(propagator), () =>
        propagation.disable()
      ) ||
      !install('meter', metrics.setGlobalMeterProvider(meterProvider), () => metrics.disable()) ||
      !install('logger', logs.setGlobalLoggerProvider(loggerProvider) === loggerProvider, () =>
        logs.disable()
      ) ||
      !install('tracer', trace.setGlobalTracerProvider(tracerProvider), () => trace.disable())
    )
      return;

    const disabled = { enabled: false };
    instrumentations = [
      new HttpInstrumentation({
        ...disabled,
        ignoreOutgoingRequestHook: () => insideDdTraceNoop(),
      }),
      new PgInstrumentation(disabled),
      new RedisInstrumentation({ ...disabled, dbStatementSerializer: (command) => command }),
      new PinoInstrumentation(disabled),
      new RuntimeNodeInstrumentation(disabled),
      new UndiciInstrumentation({ ignoreRequestHook: () => insideDdTraceNoop() }),
    ];
    registerInstrumentations({ instrumentations, tracerProvider, meterProvider, loggerProvider });
    enableEsmHook(registration);
    if (process.env.STRUCT_CONSOLE_CAPTURE === 'true') releaseConsole = captureConsole(loggerProvider, false);
    process.once('beforeExit', () => {
      releaseConsole?.();
      const cancelLimit = limitLastSend(close, DRAIN_TIMEOUT_MS, true, stopBegan());
      // Only the explicit combined entry owns an SDK. Drain it alongside
      // conventional telemetry, including the last compact capture. Both
      // pipelines share this timer and the same hard transport cutoff.
      const sdk = peekNodeStart();
      const pending: Promise<unknown>[] = [shutdown()];
      if (sdk) pending.push(Promise.resolve().then(() => sdk.shutdown(DRAIN_TIMEOUT_MS)));
      void Promise.allSettled(pending).then(() => {
        cancelLimit();
        close();
      });
    });
    registration.active = true;
  } finally {
    if (!registration.active) {
      releaseConsole?.();
      for (const instrumentation of instrumentations) {
        safe(() => instrumentation.disable(), 'Node startup instrumentation cleanup', logger);
      }
      for (const disable of undo.reverse()) disable();
      close();
      void shutdown();
    }
  }
}

safe(start, 'Node startup (remove the @struct-ai/sdk/start or @struct-ai/sdk/register preload to disable it)', logger);
