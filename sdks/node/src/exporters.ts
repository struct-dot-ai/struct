/**
 * Struct's OTLP/HTTP protobuf exporters, for `struct.init()` and the three factories.
 *
 * Each is built from `@opentelemetry/otlp-exporter-base`'s own HTTP export delegate with every
 * setting given: URL, headers, a 10 s budget per export, no compression and a keep-alive agent
 * with no TLS files. OpenTelemetry's exporter classes (`OTLPTraceExporter` and the rest) merge
 * `OTEL_EXPORTER_OTLP_HEADERS` and the per-signal `_HEADERS` into whatever headers they are
 * given, and read the timeout, compression and TLS files from `OTEL_EXPORTER_OTLP_*` too, so a
 * host's vendor credentials would ride along to Struct. Building the delegate directly never
 * reads those variables. `limitExportAttempts` then caps each attempt at 3 s and sends
 * it where the app's dd-trace doesn't trace it (`untraced`).
 *
 * This module imports nothing from `core.ts`, so `core.ts` can use it without an import cycle.
 */
import type { Agent } from "node:http";
import { Socket } from "node:net";

import { context, type Attributes, type Link, type SpanContext } from "@opentelemetry/api";
import type { OTLPMetricExporterBase } from "@opentelemetry/exporter-metrics-otlp-http";
import { OTLPExporterBase } from "@opentelemetry/otlp-exporter-base";
import type { IExporterMetricsHelper, ISerializer } from "@opentelemetry/otlp-transformer";
import { ExportResultCode, globalErrorHandler, suppressTracing } from "@opentelemetry/core";
import type { Resource } from "@opentelemetry/resources";
import type { ReadableLogRecord } from "@opentelemetry/sdk-logs";
import type { InstrumentType as MetricInstrumentType, ResourceMetrics } from "@opentelemetry/sdk-metrics";
import type { ReadableSpan } from "@opentelemetry/sdk-trace-base";

import { closeExportAttempts, limitExportAttempts } from "./export-attempts.js";
import otel from "./otel-bindings.cjs";
import { ProtobufLogsSerializer, ProtobufTraceSerializer } from "./otlp-serializers.js";
import { routeTo } from "./network-route.js";

const { createOtlpHttpExportDelegate } = otel.nodeHttp;

/**
 * The exporter self-metrics arguments `createOtlpHttpExportDelegate` takes from 0.221 on; 0.220
 * ignores them. With no meter provider they go to a no-op meter, so Struct's exporters never add
 * `otel.sdk.exporter.*` metrics to the app's providers.
 */
const SPAN_ITEMS: IExporterMetricsHelper<ReadableSpan[]> = { name: "span", countItems: (spans) => spans.length };
const LOG_ITEMS: IExporterMetricsHelper<ReadableLogRecord[]> = { name: "log", countItems: (logs) => logs.length };
const METRIC_ITEMS: IExporterMetricsHelper<ResourceMetrics> = {
  name: "metric_data_point",
  countItems: (metrics) =>
    metrics.scopeMetrics.reduce(
      (total, scope) => scope.metrics.reduce((sum, metric) => sum + metric.dataPoints.length, total),
      0
    ),
};

/** The ingest URL (no trailing slash) and key an exporter sends to. */
export interface StructTarget {
  endpoint: string;
  ingestKey: string;
  preload?: boolean;
}

export type StructSignal = "traces" | "logs" | "metrics";

/** One export's budget, retries included (each attempt is capped at 3 s). */
export const EXPORT_TIMEOUT_MS = 10_000;

/**
 * The batch processors' queue, batch size and delay, shared by `struct.init()` and the factories
 * for spans and log records. Each caller adds its own export timeout, if any.
 */
export const BATCH_SETTINGS = {
  maxQueueSize: 10_000,
  maxExportBatchSize: 100,
  scheduledDelayMillis: 1_000,
} as const;

/** Where the exporters report that the attempt cap could not be put in place. */
export interface DebugLogger {
  debug(msg: string, ...args: unknown[]): void;
}

/**
 * The export delegate's configuration, every field given so nothing falls back to `OTEL_*`.
 * The URL is parsed here, so a malformed endpoint throws while the exporter is built, as
 * OpenTelemetry's exporter classes do: `init()` then stays disabled and a corrected `init()`
 * can still succeed.
 */
function httpConfiguration(target: StructTarget, signal: StructSignal, connections: ExportConnections) {
  const destination = new URL(`${target.endpoint}/v1/${signal}`);
  const agentFor = routeTo(destination);
  return {
    url: destination.href,
    headers: async () => ({
      "Content-Type": "application/x-protobuf",
      "x-struct-ingest-key": target.ingestKey,
    }),
    agentFactory: (protocol: string) => connections.create(async () => {
      const agent = await agentFor(protocol);
      if (target.preload) backgroundAgent(agent);
      return agent;
    }),
    compression: "none" as const,
    timeoutMillis: EXPORT_TIMEOUT_MS,
    concurrencyLimit: 30,
  };
}

/** The property holding an exporter's `ExportConnections`. */
export const EXPORT_CONNECTIONS = Symbol.for("struct.exportConnections");

let agentSetupGate: Promise<void> | undefined;

function background(socket: unknown): void {
  try {
    if (socket instanceof Socket) socket.unref();
  } catch {}
}

export function backgroundAgent(agent: Agent): void {
  const { createConnection, reuseSocket } = agent;
  agent.createConnection = function (...args) {
    const done = args[1];
    if (typeof done === "function") {
      args[1] = function (this: unknown, ...result) {
        if (result[0] == null) background(result[1]);
        return done.apply(this, result);
      };
    }
    const connection = createConnection.apply(this, args);
    background(connection);
    return connection;
  };
  agent.reuseSocket = function (socket, request) {
    reuseSocket.call(this, socket, request);
    background(socket);
  };
}

/**
 * Tests only: every exporter's HTTP transport waits for `gate` before it creates its agent (its
 * first send), as a slow module load would; no argument clears it.
 */
export function holdAgentSetupForTests(gate?: Promise<void>): void {
  agentSetupGate = gate;
}

/** What `ExportConnections` needs of a Node HTTP agent (`createConnection` is Node's own hook). */
interface ExportAgent {
  destroy(): void;
  createConnection?: (...args: never[]) => unknown;
}

/**
 * The keep-alive agent an exporter's HTTP transport created (Struct's own, never the app's).
 * `close()` destroys it, ending every socket it holds, so an ingest response that never ends
 * can't keep the process alive once the component has shut down, and makes it refuse every later
 * request: Node lets a destroyed agent open new sockets, and the transport may still be setting
 * up when shutdown ends. An agent created after the close is refused the same way.
 */
export class ExportConnections {
  private readonly _agents = new Set<ExportAgent>();
  private _closed = false;
  private _creating: Promise<ExportAgent> | undefined;

  /** Agents created so far (for tests). */
  get agents(): number {
    return this._agents.size;
  }

  /**
   * The exporter's one agent: the transport caches it only once set up, so simultaneous first
   * exports share this creation instead of making one agent each. A failed creation is retried
   * by the next call. Waits for a test's setup gate, if any.
   */
  create<A extends ExportAgent>(create: () => A | Promise<A>): Promise<A> {
    if (this._creating === undefined) {
      const creating = (async () => {
        const gate = agentSetupGate;
        if (gate) await gate.catch(() => undefined);
        return this.track(await create());
      })();
      this._creating = creating;
      creating.catch(() => {
        if (this._creating === creating) this._creating = undefined;
      });
    }
    return this._creating as Promise<A>;
  }

  track<A extends ExportAgent>(agent: A): A {
    if (this._closed) refuse(agent);
    else this._agents.add(agent);
    return agent;
  }

  close(): void {
    this._closed = true;
    for (const agent of this._agents) refuse(agent);
    this._agents.clear();
  }
}

/**
 * Destroys `agent` and fails every request it is later given: each gets an unconnected socket
 * that errors at once, so the request reports a failure and no connection opens.
 */
function refuse(agent: ExportAgent): void {
  try {
    agent.createConnection = () => {
      const socket = new Socket();
      process.nextTick(() => socket.destroy(new Error("Struct's exporter is shut down")));
      return socket;
    };
  } catch {
    /* destroy() below still ends what is open */
  }
  agent.destroy();
}

/** Builds a delegate configuration with its own connections, attached to the exporter it makes. */
function withConnections<E extends object>(build: (connections: ExportConnections) => E): E {
  const connections = new ExportConnections();
  const exporter = build(connections);
  Object.defineProperty(exporter, EXPORT_CONNECTIONS, { value: connections });
  return exporter;
}

/** Each export attempt waits at most 3 s inside the export's budget. */
function capAttempts<T extends object>(exporter: T, logger: DebugLogger, target: StructTarget): T {
  if (!limitExportAttempts(exporter, (message) => logger.debug(message), target.preload)) {
    logger.debug(
      "Export attempts keep OpenTelemetry's timing: the exporter's HTTP transport was not found"
    );
  }
  return exporter;
}

/**
 * Most exports one span or log exporter sends at once; more wait their turn, in order. A batch
 * processor's flush hands every queued batch to the exporter at once (up to 100 for a full
 * queue), and OpenTelemetry's export delegate fails, without retry, every export past its
 * `concurrencyLimit` (30): those batches were lost against a healthy ingest.
 */
export const MAX_CONCURRENT_EXPORTS = 10;

/**
 * Most batches waiting for an export slot: a full processor queue's worth (10,000 items in
 * batches of 100). A batch past it fails at once.
 */
export const MAX_WAITING_EXPORTS = 100;

/**
 * How large the final send (`ExportQueue.drain()`) makes a request of several batches: up to 100 KiB
 * at first, and twice that after each quick answer. The most is half of what ingest accepts, and also
 * nginx's default limit, for a proxy on the way.
 */
const FIRST_FINAL_REQUEST_BYTES = 100 * 1024;
const MAX_FINAL_REQUEST_BYTES = 1024 * 1024;

/**
 * The final sends of all exporters share the connection to Struct, so together they start requests
 * only while less than `limit` is on the way. Each quick answer raises it by the size of its request.
 * So it doubles with every round trip until a slow upload has a second or two of work, which should
 * still finish before the requests' 3 s timeout. An answer is quick when it takes at most half a
 * second longer than the quickest one so far. So a Struct that takes long for every answer still
 * gets more at once.
 */
const FIRST_BYTES_ON_THE_WAY = 128 * 1024;
const QUICK_ANSWER_MS = 500;
const onTheWay = { bytes: 0, limit: FIRST_BYTES_ON_THE_WAY, quickestMs: Infinity };

/**
 * The batch processors' timeout for one batch's export, `init()`'s and the factories' alike
 * (OpenTelemetry's default). A batch still waiting for an export slot this long fails, so the
 * queue releases what the batch processor has already given up on.
 */
export const BATCH_EXPORT_TIMEOUT_MS = 30_000;

let batchExportTimeoutMs = BATCH_EXPORT_TIMEOUT_MS;
let maxWaitingExports = MAX_WAITING_EXPORTS;

/** Tests only: shorten the batch export timeout (and the queue's wait); no argument restores it. */
export function setBatchExportTimeoutForTests(ms: number = BATCH_EXPORT_TIMEOUT_MS): void {
  batchExportTimeoutMs = ms;
}

/** Tests only: lower the waiting-batch limit; no argument restores it. */
export function setMaxWaitingExportsForTests(limit: number = MAX_WAITING_EXPORTS): void {
  maxWaitingExports = limit;
}

/** Tests only: forgets earlier final sends; the next may have `limit` bytes on the way at first. */
export function resetOnTheWayForTests(limit: number = FIRST_BYTES_ON_THE_WAY): void {
  Object.assign(onTheWay, { bytes: 0, limit, quickestMs: Infinity });
}

/** The batch export timeout to give a batch processor built now. */
export function currentBatchExportTimeoutMs(): number {
  return batchExportTimeoutMs;
}

type ExportCallback = (result: { code: number; error?: Error }) => void;

/** What a span or log exporter is sending and holding (`EXPORT_QUEUE` on the exporter). */
export interface ExportQueue {
  /** Exports on the wire. */
  readonly active: number;
  /** Batches waiting for a slot. */
  readonly waiting: number;
  /** Flushes attached to exports still unsettled, counted once per export (for tests). */
  readonly flushWaiters: number;
  /** The exports running or waiting now. */
  pending(): readonly PendingExport[];
  /**
   * Resolves when each of `exports` has run its callback, or after the batch export timeout,
   * leaving nothing attached to them then.
   */
  waitFor(exports: readonly PendingExport[]): Promise<void>;
  /**
   * Starts the final send, at shutdown. From now on the batch processor is told that a batch was
   * sent as soon as it hands the batch over, and right away for those already running or waiting:
   * OpenTelemetry's log processor hands over one batch and waits to be told before the next.
   * Batches then collect until the processor shuts the exporter down. That sends them, several
   * to a request (`onTheWay`), and waits for every answer. A batch that fails is reported to
   * OpenTelemetry's error handler.
   */
  drain(): void;
  /** Fails every waiting batch now (at shutdown). */
  failWaiting(): void;
}

/** One export running or waiting, as `ExportQueue.pending()` lists it. */
export type PendingExport = object;

/** The property holding an exporter's `ExportQueue`. */
export const EXPORT_QUEUE = Symbol.for("struct.exportQueue");

/** `processor`, with a shutdown that sends everything it still holds at once (`ExportQueue.drain()`). */
export function sendAllAtShutdown<T extends { shutdown(): Promise<void> }>(processor: T, exporter: object): T {
  const shutdown = processor.shutdown.bind(processor);
  processor.shutdown = () => {
    (exporter as { [EXPORT_QUEUE]?: ExportQueue })[EXPORT_QUEUE]?.drain();
    return shutdown();
  };
  return processor;
}

const failed = (message: string): { code: number; error: Error } => ({
  code: ExportResultCode.FAILED,
  error: new Error(message),
});

/**
 * Admits at most `MAX_CONCURRENT_EXPORTS` exports at once and queues the rest, so the delegate's
 * limit is never reached. The queue holds at most `MAX_WAITING_EXPORTS` batches, each for at most
 * the batch export timeout: an export that never finishes can't make it grow without bound, and
 * an expired batch's items are released. `forceFlush()` waits, for at most that timeout, for the
 * exports running or waiting when it was called and for no later one (so steady traffic can't
 * hold it open); a flush that times out leaves nothing attached to those exports, so repeated
 * flushes against exports that never finish retain nothing. `encode` returns a batch's request
 * body, which the exporter's own `export` takes in place of the batch.
 */
export function limitConcurrentExports(
  exporter: {
    export(items: never, resultCallback: ExportCallback): void;
    forceFlush(): Promise<void>;
    shutdown(): Promise<void>;
  },
  encode: (items: never) => Uint8Array | undefined
): void {
  const send = exporter.export.bind(exporter);
  const close = exporter.shutdown.bind(exporter);
  let active = 0;
  /** The final send has started. */
  let draining = false;
  /** From `drain()` to `shutdown()`, batches only collect, so they can share requests. */
  let collecting = false;
  type Waiting = {
    items: never;
    body?: Uint8Array;
    /** Ends its wait for a slot, and returns how to report its result. */
    take: () => ExportCallback;
    fail: (message: string) => void;
  };
  const waiting: Waiting[] = [];
  /** A flush waiting for some exports: woken when the last of them has run its callback. */
  type FlushWaiter = { remaining: number; wake: () => void };
  /** An export running or waiting: the flushes waiting for it, and who hears its result. */
  type Unsettled = { waiters: Set<FlushWaiter>; report: ExportCallback };
  const unsettled = new Set<Unsettled>();
  /** Tells the batch processor a batch was sent, before there is an answer (`drain()`). */
  const reportSent = (entry: Unsettled) => {
    const { report } = entry;
    entry.report = ({ error }) => {
      if (error) globalErrorHandler(error);
    };
    report({ code: ExportResultCode.SUCCESS });
  };
  const track = (resultCallback: ExportCallback): ExportCallback => {
    const entry: Unsettled = { waiters: new Set(), report: resultCallback };
    unsettled.add(entry);
    if (draining) reportSent(entry);
    return (result) => {
      unsettled.delete(entry);
      for (const waiter of entry.waiters) {
        waiter.remaining -= 1;
        if (waiter.remaining === 0) waiter.wake();
      }
      entry.waiters.clear();
      entry.report(result);
    };
  };
  const start = (items: never, resultCallback: ExportCallback, size = 0, limit = FIRST_FINAL_REQUEST_BYTES) => {
    active += 1;
    onTheWay.bytes += size;
    const startedAt = Date.now();
    let done = false;
    const finish: ExportCallback = (result) => {
      if (done) return;
      done = true;
      active -= 1;
      onTheWay.bytes -= size;
      let quick = false;
      if (draining) {
        const tookMs = Date.now() - startedAt;
        onTheWay.quickestMs = Math.min(onTheWay.quickestMs, tookMs);
        quick = tookMs < onTheWay.quickestMs + QUICK_ANSWER_MS;
        if (quick) onTheWay.limit += size;
      }
      startWaiting(quick ? Math.min(limit * 2, MAX_FINAL_REQUEST_BYTES) : limit);
      resultCallback(result);
    };
    try {
      send(items, finish);
    } catch (err) {
      finish({ code: ExportResultCode.FAILED, error: err instanceof Error ? err : new Error(String(err)) });
    }
  };
  const bodyOf = (entry: Waiting): Uint8Array | undefined => {
    try {
      return (entry.body ??= encode(entry.items));
    } catch {
      return undefined;
    }
  };
  /** Starts the batch that has waited longest, in the final send with as many of the next as `limit` allows. */
  const startNext = (limit: number) => {
    const first = waiting.shift()!;
    const reports = [first.take()];
    const body = draining ? bodyOf(first) : undefined;
    if (body === undefined) {
      start(first.items, reports[0]!);
      return;
    }
    // OTLP request bodies written one after the other are one request with all their records.
    const bodies = [body];
    let size = body.length;
    const most = Math.min(limit, Math.max(onTheWay.limit - onTheWay.bytes, FIRST_FINAL_REQUEST_BYTES));
    while (waiting.length > 0) {
      const next = bodyOf(waiting[0]!);
      if (next === undefined || size + next.length > most) break;
      bodies.push(next);
      size += next.length;
      reports.push(waiting.shift()!.take());
    }
    const packed = Buffer.concat(bodies, size) as never;
    start(packed, (result) => reports.forEach((report) => report(result)), size, limit);
  };
  /** Starts what may start now: one request of up to `limit`, then new ones that start small. */
  const startWaiting = (limit = FIRST_FINAL_REQUEST_BYTES) => {
    while (
      waiting.length > 0 &&
      active < MAX_CONCURRENT_EXPORTS &&
      (!draining || active === 0 || onTheWay.bytes < onTheWay.limit)
    ) {
      startNext(limit);
      limit = FIRST_FINAL_REQUEST_BYTES;
    }
  };
  exporter.export = (items, callback) => {
    if (!collecting && active < MAX_CONCURRENT_EXPORTS) {
      start(items, track(callback));
      return;
    }
    if (!draining && waiting.length >= maxWaitingExports) {
      callback(failed("Struct's export queue is full"));
      return;
    }
    const resultCallback = track(callback);
    const entry: Waiting = {
      items,
      take: () => {
        clearTimeout(timer);
        return resultCallback;
      },
      fail: (message) => {
        const at = waiting.indexOf(entry);
        if (at < 0) return;
        waiting.splice(at, 1);
        entry.take()(failed(message));
      },
    };
    const timer = setTimeout(() => entry.fail("Struct's export waited too long for a slot"), batchExportTimeoutMs);
    timer.unref?.();
    waiting.push(entry);
  };
  const waitFor = (exports: readonly PendingExport[]): Promise<void> => {
    const live = (exports as Unsettled[]).filter((entry) => unsettled.has(entry));
    if (live.length === 0) return Promise.resolve();
    const snapshot = live;
    return new Promise<void>((resolve) => {
      let timer: ReturnType<typeof setTimeout> | undefined;
      const waiter: FlushWaiter = {
        remaining: snapshot.length,
        wake: () => {
          clearTimeout(timer);
          resolve();
        },
      };
      for (const { waiters } of snapshot) waiters.add(waiter);
      timer = setTimeout(() => {
        for (const { waiters } of snapshot) waiters.delete(waiter);
        resolve();
      }, batchExportTimeoutMs);
      timer.unref?.();
    });
  };
  // Every send goes through `exporter.export` above, so these are all the exporter's exports; the
  // delegate's own flush isn't called, as it would also wait for exports started later.
  exporter.forceFlush = () => (draining ? Promise.resolve() : waitFor([...unsettled]));
  exporter.shutdown = () => {
    collecting = false;
    // As the batch processor exports: the app's instrumentation records no spans of these requests.
    context.with(suppressTracing(context.active()), () => startWaiting());
    return waitFor([...unsettled]).then(close);
  };
  const queue: ExportQueue = {
    get active() {
      return active;
    },
    pending: () => [...unsettled],
    waitFor,
    get flushWaiters() {
      let count = 0;
      for (const { waiters } of unsettled) count += waiters.size;
      return count;
    },
    drain() {
      if (draining) return;
      draining = collecting = true;
      for (const entry of [...unsettled]) reportSent(entry);
    },
    get waiting() {
      return waiting.length;
    },
    failWaiting() {
      for (const entry of [...waiting]) entry.fail("Struct's exporter is shut down");
    },
  };
  Object.defineProperty(exporter, EXPORT_QUEUE, { value: queue });
}

/**
 * Makes `exporter.export` refuse every batch once the returned function runs, and stops every
 * later attempt beneath the exporter's retries (`closeExportAttempts`), so work a timed-out
 * shutdown left behind never sends after the app's shutdown has finished; batches still waiting
 * for an export slot (`limitConcurrentExports`) fail at once, and the exporter's own connections
 * are destroyed (`ExportConnections`). The exporter is Struct's own object.
 */
export function closeableExports(exporter: {
  export(items: never, resultCallback: (result: { code: number; error?: Error }) => void): void;
}): () => void {
  const send = exporter.export.bind(exporter);
  let closed = false;
  exporter.export = (items, resultCallback) => {
    if (closed) {
      resultCallback(failed("Struct's exporter is shut down"));
      return;
    }
    send(items, resultCallback);
  };
  return () => {
    closed = true;
    const own = exporter as { [EXPORT_QUEUE]?: ExportQueue; [EXPORT_CONNECTIONS]?: ExportConnections };
    own[EXPORT_QUEUE]?.failWaiting();
    closeExportAttempts(exporter);
    // A response that never ends would otherwise hold a socket, and the process, open.
    own[EXPORT_CONNECTIONS]?.close();
  };
}

/** Resource identity overrides applied only on Struct's exported copy of telemetry. */
export interface StructExportIdentity {
  serviceName?: string;
  serviceVersion?: string;
  environment?: string;
}

/** Outcome of binding `init()`'s export identity onto a factory slot. */
export type IdentityBindStatus = "bound" | "conflict";

/** Per-factory identity slot stored directly on Struct's own processor/reader objects. */
export interface ExportIdentitySlot {
  bind(resource: object, identity: StructExportIdentity): IdentityBindStatus;
  resolve(resource: object | undefined): StructExportIdentity | undefined;
}

/** Non-enumerable slot on Struct factory instances (`StructSpanProcessor`, `StructLogRecordProcessor`, `StructMetricReader`). */
export const STRUCT_IDENTITY_SLOT = Symbol.for("@struct-ai/sdk.exportIdentitySlot");

/** Options for building a Struct OTLP exporter. */
export interface ExporterBuildOptions {
  /** Returns resource identity overrides (`service.name`, `service.version`, `deployment.environment*`)
   * for `resource` to apply on Struct's exported copy of telemetry without mutating host objects. */
  resolveResourceIdentity?: (resource: object | undefined) => StructExportIdentity | undefined;
}

export function sameExportIdentity(a: StructExportIdentity, b: StructExportIdentity): boolean {
  return (
    a.serviceName === b.serviceName &&
    a.serviceVersion === b.serviceVersion &&
    a.environment === b.environment
  );
}

/** Extracts non-empty explicit identity fields (`serviceName`, `serviceVersion`, `environment`). */
export function normalizeExportIdentity(
  input: StructExportIdentity | undefined
): StructExportIdentity | undefined {
  if (!input || typeof input !== "object") return undefined;
  const serviceName =
    typeof input.serviceName === "string" && input.serviceName.trim() !== "" ? input.serviceName : undefined;
  const serviceVersion =
    typeof input.serviceVersion === "string" && input.serviceVersion.trim() !== "" ? input.serviceVersion : undefined;
  const environment =
    typeof input.environment === "string" && input.environment.trim() !== "" ? input.environment : undefined;
  if (serviceName === undefined && serviceVersion === undefined && environment === undefined) return undefined;
  return {
    ...(serviceName !== undefined ? { serviceName } : {}),
    ...(serviceVersion !== undefined ? { serviceVersion } : {}),
    ...(environment !== undefined ? { environment } : {}),
  };
}

const PROVIDER_ROOT_KEYS = [
  "_activeSpanProcessor",
  "_spanProcessors",
  "spanProcessors",
  "activeProcessor",
  "processors",
  "_sharedState",
  "metricCollectors",
  "_metricReader",
  "readers",
] as const;

const SKIP_WALK_KEYS = new Set([
  "resource",
  "_resource",
  "_tracers",
  "loggers",
  "meterSharedStates",
  "viewRegistry",
  "life",
  "_exporter",
  "exporter",
  "_batch",
  "batch",
  "_logger",
  "logger",
  "_sharedState",
]);

function extractProviderResource(root: object): object | undefined {
  const candidates: Array<() => unknown> = [
    () => (root as { _resource?: unknown })._resource,
    () => (root as { resource?: unknown }).resource,
    () => (root as { _sharedState?: { resource?: unknown } })._sharedState?.resource,
  ];
  for (const read of candidates) {
    try {
      const value = read();
      if (value && typeof value === "object") return value;
    } catch {
      /* hostile getter */
    }
  }
  return undefined;
}

export type ProviderIdentityBindResult = "bound" | "unbound" | "conflict";

/**
 * Binds `identity` directly onto any discoverable Struct factory instances (`structSpanProcessor()`,
 * `structLogRecordProcessor()`, `structMetricReader()`, including enumerable processor wrappers)
 * attached to `provider`, keyed by `provider`'s `Resource` so a factory shared across providers
 * with distinct `Resource`s preserves each provider's identity. Never writes process-wide or
 * shared-resource fallback state, so unrelated providers can never inherit another SDK's identity.
 *
 * Returns:
 * - `"bound"` when at least one factory slot was bound cleanly;
 * - `"conflict"` when a shared factory also shares the exact same `Resource` under two conflicting
 *   identities (both overrides are cleared for that resource so neither provider misattributes the other);
 * - `"unbound"` when no Struct factory is reachable from `provider` (for example, an opaque
 *   public-interface provider adapter or a `#next` private-field wrapper — pass explicit
 *   `{ serviceName, serviceVersion, environment }` directly to the Struct factories instead).
 */
export function bindProviderExportIdentity(
  provider: unknown,
  identity: StructExportIdentity | undefined
): ProviderIdentityBindResult {
  if (!provider || typeof provider !== "object") return "bound";
  const normalized: StructExportIdentity = normalizeExportIdentity(identity) ?? {};

  // Unwrap proxy providers (e.g. `ProxyTracerProvider` from `trace.getTracerProvider()`).
  let root: unknown = provider;
  const seenProxies = new Set<unknown>([root]);
  for (let hop = 0; hop < 4; hop++) {
    let delegate: unknown;
    try {
      const getDelegate = (root as { getDelegate?: unknown }).getDelegate;
      delegate = typeof getDelegate === "function" ? (getDelegate as () => unknown).call(root) : undefined;
    } catch {
      break;
    }
    if (!delegate || typeof delegate !== "object" || seenProxies.has(delegate)) break;
    seenProxies.add(delegate);
    root = delegate;
  }

  const providerResource = extractProviderResource(root as object);
  if (!providerResource) return "unbound";
  const visited = new Set<object>();
  const queue: Array<{ node: object; depth: number }> = [];
  const enqueue = (value: unknown, depth: number) => {
    if (depth > 8 || visited.size >= 128 || !value || typeof value !== "object") return;
    if (visited.has(value)) return;
    visited.add(value);
    queue.push({ node: value, depth });
  };

  // Start only from provider processor/reader roots (and `_sharedState`'s processor/collector roots).
  visited.add(root as object);
  for (const key of PROVIDER_ROOT_KEYS) {
    try {
      const child = (root as Record<string, unknown>)[key];
      if (key === "_sharedState" && child && typeof child === "object") {
        visited.add(child);
        for (const subKey of ["activeProcessor", "processors", "metricCollectors"] as const) {
          try {
            enqueue((child as Record<string, unknown>)[subKey], 1);
          } catch {
            /* hostile getter */
          }
        }
      } else {
        enqueue(child, 1);
      }
    } catch {
      /* hostile getter */
    }
  }

  let boundSlots = 0;
  let hadConflict = false;
  for (let cursor = 0; cursor < queue.length; cursor++) {
    const { node, depth } = queue[cursor]!;
    try {
      const slot = (node as Record<symbol, unknown>)[STRUCT_IDENTITY_SLOT] as ExportIdentitySlot | undefined;
      if (slot && typeof slot.bind === "function") {
        const status = slot.bind(providerResource, normalized);
        if (status === "conflict") hadConflict = true;
        boundSlots += 1;
        continue;
      }
    } catch {
      /* hostile getter */
    }
    if (Array.isArray(node)) {
      for (let i = 0; i < node.length; i++) {
        try {
          enqueue(node[i], depth + 1);
        } catch {
          /* hostile index getter */
        }
      }
      continue;
    }
    let keys: string[];
    try {
      keys = Object.keys(node);
    } catch {
      continue;
    }
    for (let i = 0; i < keys.length; i++) {
      const key = keys[i]!;
      if (SKIP_WALK_KEYS.has(key)) continue;
      try {
        enqueue((node as Record<string, unknown>)[key], depth + 1);
      } catch {
        /* hostile getter */
      }
    }
  }

  if (hadConflict) return "conflict";
  return boundSlots > 0 ? "bound" : "unbound";
}

/** Copies a `SpanContext` without `traceState`, leaving the original untouched. */
function stripTraceState(ctx: SpanContext): SpanContext {
  if (ctx.traceState === undefined) return ctx;
  return {
    traceId: ctx.traceId,
    spanId: ctx.spanId,
    traceFlags: ctx.traceFlags,
    ...(ctx.isRemote !== undefined ? { isRemote: ctx.isRemote } : {}),
  };
}

function sanitizeLinks(links: Link[]): Link[] {
  if (!Array.isArray(links) || links.length === 0) return links;
  let hasTraceState = false;
  for (let i = 0; i < links.length; i++) {
    if (links[i]?.context?.traceState !== undefined) {
      hasTraceState = true;
      break;
    }
  }
  if (!hasTraceState) return links;
  return links.map((link) => {
    if (!link?.context || link.context.traceState === undefined) return link;
    return { ...link, context: stripTraceState(link.context) };
  });
}

function enrichResource(
  resource: Resource | undefined,
  identity: StructExportIdentity | undefined,
  cache: Map<unknown, Resource>
): Resource | undefined {
  if (!resource || !identity) return resource;
  const { serviceName, serviceVersion, environment } = identity;
  if (!serviceName && !serviceVersion && !environment) return resource;
  const cached = cache.get(resource);
  if (cached !== undefined) return cached;
  const attrs = resource.attributes ?? {};
  const needsService = Boolean(serviceName && attrs["service.name"] !== serviceName);
  const needsVersion = Boolean(serviceVersion && attrs["service.version"] !== serviceVersion);
  const needsEnv = Boolean(
    environment &&
      (attrs["deployment.environment.name"] !== environment ||
        attrs["deployment.environment"] !== environment)
  );
  if (!needsService && !needsVersion && !needsEnv) return resource;
  const merged: Attributes = { ...attrs };
  if (serviceName) merged["service.name"] = serviceName;
  if (serviceVersion) merged["service.version"] = serviceVersion;
  if (environment) {
    merged["deployment.environment.name"] = environment;
    merged["deployment.environment"] = environment;
  }
  const enriched = {
    attributes: merged,
    schemaUrl: resource.schemaUrl,
  } as Resource;
  cache.set(resource, enriched);
  return enriched;
}

function sanitizeSpan(
  span: ReadableSpan,
  identity: StructExportIdentity | undefined,
  resourceCache: Map<unknown, Resource>
): ReadableSpan {
  const ctx = span.spanContext();
  const cleanCtx = ctx ? stripTraceState(ctx) : ctx;
  const parentCtx = span.parentSpanContext;
  const cleanParentCtx = parentCtx ? stripTraceState(parentCtx) : parentCtx;
  const cleanLinks = sanitizeLinks(span.links);
  const cleanResource = enrichResource(span.resource, identity, resourceCache) ?? span.resource;
  if (
    cleanCtx === ctx &&
    cleanParentCtx === parentCtx &&
    cleanLinks === span.links &&
    cleanResource === span.resource
  ) {
    return span;
  }
  return {
    name: span.name,
    kind: span.kind,
    spanContext: () => cleanCtx,
    parentSpanContext: cleanParentCtx,
    startTime: span.startTime,
    endTime: span.endTime,
    status: span.status,
    attributes: span.attributes,
    links: cleanLinks,
    events: span.events,
    duration: span.duration,
    ended: span.ended,
    resource: cleanResource,
    instrumentationScope: span.instrumentationScope,
    droppedAttributesCount: span.droppedAttributesCount,
    droppedEventsCount: span.droppedEventsCount,
    droppedLinksCount: span.droppedLinksCount,
  };
}

function sanitizeLogRecord(
  record: ReadableLogRecord,
  identity: StructExportIdentity | undefined,
  resourceCache: Map<unknown, Resource>
): ReadableLogRecord {
  const ctx = record.spanContext;
  const cleanCtx = ctx ? stripTraceState(ctx) : ctx;
  const cleanResource = enrichResource(record.resource, identity, resourceCache) ?? record.resource;
  if (cleanCtx === ctx && cleanResource === record.resource) {
    return record;
  }
  return {
    hrTime: record.hrTime,
    hrTimeObserved: record.hrTimeObserved,
    spanContext: cleanCtx,
    severityText: record.severityText,
    severityNumber: record.severityNumber,
    body: record.body,
    eventName: record.eventName,
    resource: cleanResource,
    instrumentationScope: record.instrumentationScope,
    attributes: record.attributes,
    droppedAttributesCount: record.droppedAttributesCount,
  };
}

export function healthLogTransport(target: StructTarget, connections: ExportConnections) {
  return httpConfiguration(target, "logs", connections);
}

export function encodeHealthLog(record: ReadableLogRecord): Uint8Array | undefined {
  return ProtobufLogsSerializer.serializeRequest([sanitizeLogRecord(record, undefined, new Map())]);
}

function sanitizeResourceMetrics(
  metrics: ResourceMetrics,
  identity: StructExportIdentity | undefined
): ResourceMetrics {
  if (!identity) return metrics;
  const cleanResource = enrichResource(metrics.resource, identity, new Map());
  if (!cleanResource || cleanResource === metrics.resource) return metrics;
  return {
    resource: cleanResource,
    scopeMetrics: metrics.scopeMetrics,
  };
}

function wrapSerializer<TRequest, TResponse>(
  base: ISerializer<TRequest, TResponse>,
  transform: (request: TRequest) => TRequest
): ISerializer<TRequest, TResponse> {
  return {
    serializeRequest(request) {
      return request instanceof Uint8Array ? request : base.serializeRequest(transform(request));
    },
    deserializeResponse(data) {
      return base.deserializeResponse(data);
    },
  };
}

/** Struct's OTLP/HTTP protobuf span exporter: drops traceState on export, 3 s attempt cap, bounded concurrent exports. */
export function buildSpanExporter(
  target: StructTarget,
  logger: DebugLogger,
  options?: ExporterBuildOptions
): OTLPExporterBase<ReadableSpan[]> {
  const resolveIdentity = options?.resolveResourceIdentity;
  const traceSerializer = wrapSerializer(ProtobufTraceSerializer, (spans) => {
    const resourceCache = new Map<unknown, Resource>();
    return spans.map((span) => sanitizeSpan(span, resolveIdentity?.(span.resource), resourceCache));
  });
  const exporter = withConnections((connections) =>
    capAttempts(
      new OTLPExporterBase(
        createOtlpHttpExportDelegate(
          httpConfiguration(target, "traces", connections),
          traceSerializer,
          "otlp_http_span_exporter",
          SPAN_ITEMS,
          undefined
        )
      ),
      logger, target
    )
  );
  limitConcurrentExports(exporter, (spans) => traceSerializer.serializeRequest(spans));
  return exporter;
}

/** Struct's OTLP/HTTP protobuf log exporter: drops spanContext traceState on export, 3 s attempt cap, bounded concurrent exports. */
export function buildLogExporter(
  target: StructTarget,
  logger: DebugLogger,
  options?: ExporterBuildOptions
): OTLPExporterBase<ReadableLogRecord[]> {
  const resolveIdentity = options?.resolveResourceIdentity;
  const logSerializer = wrapSerializer(ProtobufLogsSerializer, (records) => {
    const resourceCache = new Map<unknown, Resource>();
    return records.map((record) =>
      sanitizeLogRecord(record, resolveIdentity?.(record.resource), resourceCache)
    );
  });
  const exporter = withConnections((connections) =>
    capAttempts(
      new OTLPExporterBase(
        createOtlpHttpExportDelegate(
          httpConfiguration(target, "logs", connections),
          logSerializer,
          "otlp_http_log_exporter",
          LOG_ITEMS,
          undefined
        )
      ),
      logger, target
    )
  );
  limitConcurrentExports(exporter, (records) => logSerializer.serializeRequest(records));
  return exporter;
}

function initMetricExport() {
  const { AggregationTemporality, InstrumentType } = otel.loadMetricSdk();
  const { OTLPMetricExporterBase, temporalityPreference, serializer } = otel.loadMetricExport();
  class StructMetricExporter extends OTLPMetricExporterBase {
    override selectAggregationTemporality(instrumentType: MetricInstrumentType) {
      switch (instrumentType) {
        case InstrumentType.COUNTER:
        case InstrumentType.OBSERVABLE_COUNTER:
        case InstrumentType.HISTOGRAM:
          return AggregationTemporality.DELTA;
        default:
          return AggregationTemporality.CUMULATIVE;
      }
    }
  }
  return { StructMetricExporter, temporalityPreference, serializer };
}

let metricExport: ReturnType<typeof initMetricExport> | undefined;

/** Struct's OTLP/HTTP protobuf metric exporter: Struct's temporality, 3 s attempt cap. */
export function buildMetricExporter(
  target: StructTarget,
  logger: DebugLogger,
  options?: ExporterBuildOptions
): OTLPMetricExporterBase {
  const { StructMetricExporter, temporalityPreference, serializer } = (metricExport ??= initMetricExport());
  const resolveIdentity = options?.resolveResourceIdentity;
  const metricSerializer = wrapSerializer(serializer, (metrics) =>
    sanitizeResourceMetrics(metrics, resolveIdentity?.(metrics.resource))
  );
  return withConnections((connections) =>
    capAttempts(
      new StructMetricExporter(
        createOtlpHttpExportDelegate(
          httpConfiguration(target, "metrics", connections),
          metricSerializer,
          "otlp_http_metric_exporter",
          METRIC_ITEMS,
          undefined
        ),
        // An explicit preference, so OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE is never read.
        { temporalityPreference }
      ),
      logger, target
    )
  );
}
