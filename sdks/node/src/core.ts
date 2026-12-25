import {
  context as otelContext,
  createContextKey,
  createNoopMeter,
  ROOT_CONTEXT,
  SpanKind,
  SpanStatusCode,
  trace,
  type AttributeValue,
  type Context,
  type Link,
  type Meter,
  type MeterProvider,
  type Span,
  type SpanOptions,
  type Tracer,
  type TracerProvider,
} from "@opentelemetry/api";
import {
  createNoopLogger,
  type Logger,
  type LoggerProvider as AppLoggerProvider,
} from "@opentelemetry/api-logs";
import { isAttributeValue as otelIsAttributeValue } from "@opentelemetry/core";
import { resourceFromAttributes } from "@opentelemetry/resources";
import {
  BatchLogRecordProcessor,
  LoggerProvider,
  type LogRecordProcessor,
} from "@opentelemetry/sdk-logs";
import type { SpanProcessor } from "@opentelemetry/sdk-trace-base";
import type { NodeTracerProvider } from "@opentelemetry/sdk-trace-node";

import privateTrace from "./private-trace.cjs";
import {
  ContentCaptureMode,
  captureContentFor,
  emitEventsFor,
  emitSpanContentFor,
} from "./content-capture.js";
import { captureConsole, diagnostic, guardBatch } from "./console-logs.js";
import {
  getAgentSpan,
  getManualAgentSpan,
  getMetadata,
  getSessionId,
  popPendingToolCallId,
  runWithContext,
} from "./context.js";
import {
  BATCH_SETTINGS,
  bindProviderExportIdentity,
  buildLogExporter,
  buildSpanExporter,
  closeableExports,
  normalizeExportIdentity,
  sendAllAtShutdown,
} from "./exporters.js";
import {
  DEFAULT_FLUSH_TIMEOUT_MS,
  drainingAfter,
  FlushGate,
  flushStructComponents,
  flushTimeout,
  registerFlushable,
  scheduleRequestFlush,
} from "./flush.js";
import { recordSpanError } from "./genai-content.js";
import { getGlobalState, peekGlobalState, peekNodeStart } from "./global-state.js";
import { limitLastSend, monotonicNow, shutdownSent } from "./last-send.js";
import type { HealthLogProcessor } from "./health-logs.js";
import { startObservations, type ObservationsRuntime } from "./observations/runtime/index.js";
import { loadRuntime } from "./observations/runtime/load.js";
import { detectedAttributes, privateIdentity } from "./resource.js";
import { autoInstrument, releaseAutoInstrument } from "./integrations/index.js";
import {
  ERROR_TYPE,
  GEN_AI,
  STRUCT,
} from "./semconv.js";
import { safeJsonStringify } from "./truncation.js";
import { SDK_VERSION } from "./version.js";

/**
 * Saved at load for shutdown and Observations registration: an app that replaces the timer
 * functions or `Object.defineProperty` later can't make `shutdown()` reject or leave the
 * Observations runtime registered.
 */
const savedApply = Reflect.apply;
const savedSetTimeout = setTimeout;
const savedClearTimeout = clearTimeout;
const savedDefineProperty = Object.defineProperty;

export const DEFAULT_ENDPOINT = "https://ingest.struct.ai";

/** Per-library controls for AI-library auto-instrumentation. */
export interface AiInstrumentationsConfig {
  /** Master switch for all AI-library auto-instrumentations. Defaults to `true`. */
  enabled?: boolean;
  /** Instrument `openai` (`Responses.prototype.create`). Defaults to `true`. */
  openai?: boolean;
  /** Instrument `@anthropic-ai/sdk` (plus Bedrock/Vertex companions). Defaults to `true`. */
  anthropic?: boolean;
  /** Instrument `@langchain/core` / `@langchain/langgraph`. Defaults to `true`. */
  langchain?: boolean;
  /** Instrument Vercel AI SDK (`ai` + `@ai-sdk/otel`). Defaults to `true`. */
  vercelAi?: boolean;
  /** Alias for `vercelAi`. Defaults to `true`. */
  ai?: boolean;
}

export interface InitOptions {
  ingestKey: string;
  serviceName?: string;
  serviceVersion?: string;
  environment?: string;
  endpoint?: string;
  captureContent?: boolean;
  contentCapture?: ContentCaptureMode;
  /** Copy bounded console messages to the selected logger. Disabled by default. */
  consoleCapture?: boolean;
  /**
   * Controls lazy AI-library auto-instrumentation (`openai`, `@anthropic-ai/sdk`,
   * `@langchain/core`, and Vercel AI SDK `ai`). Pass `false` or `{ enabled: false }`
   * to disable all AI auto-instrumentation, or disable individual libraries.
   * Also honors the `STRUCT_DISABLED_INSTRUMENTATIONS` environment variable
   * (comma-separated library names, or `*` to disable all).
   */
  instrumentations?: false | AiInstrumentationsConfig;
  /**
   * Maximum time `shutdown()` is allowed to spend flushing telemetry providers
   * before returning. If the ingest endpoint is dead or slow, shutdown returns
   * within this budget rather than hanging the host process exit. Defaults to
   * 5000ms. Can be overridden per call via `shutdown(timeoutMs)`.
   */
  shutdownTimeoutMs?: number;
  /**
   * Observations (functions observed at runtime, configured from Struct with no redeploy).
   * On by default with a signed ingest key or runtime API key and an API URL. Capture requires guards from
   * `withStruct` or the Observations load-time entry. `false`, or `STRUCT_OBSERVATIONS=off`,
   * turns them off. An unsigned ingest key never polls for configuration.
   */
  observations?: boolean;
  observationRedactAttributes?: readonly string[];
  /**
   * Configuration poll interval for Observations in milliseconds. Defaults to
   * `STRUCT_OBSERVATIONS_POLL_INTERVAL_MS`, or 2000ms (2s) when unset. Positive
   * values below 500ms are clamped to 500ms; invalid or non-positive values
   * fall back to the default.
   */
  observationPollIntervalMs?: number;
  /**
   * Selects the host trace context for Observations instead of the active OpenTelemetry span.
   * Read synchronously from a snapshot the app already owns for its active local span. Return
   * a plain object with nonzero 32- and 16-digit hex IDs and a trace flags byte, or undefined.
   * Do not propagate context or make a sampling decision here. An invalid result or an
   * exception means no host context, not a fallback to OpenTelemetry.
   */
  readObservationTraceContext?: () => { traceId: string; spanId: string; traceFlags: number } | undefined;
  /**
   * The Struct API Observations poll for configuration. Defaults to `STRUCT_API_URL`, or to
   * `https://obs-api.struct.ai` when `endpoint` is Struct's own ingest. With a custom ingest
   * endpoint and no API URL, Observations don't start.
   */
  apiUrl?: string;
  /**
   * The app's own OpenTelemetry tracer provider. With it, Struct's agent, tool and model spans
   * start on the app's tracer, so they go through the app's sampler, resource, processors and
   * exporters, and only those. Struct then builds no tracer provider of its own, and flushes or
   * shuts down nothing of the app's: the app's setup does. Content capture defaults to `None`
   * everywhere; pass an explicit `contentCapture` (or `captureContent: true`) only if every
   * destination of these providers may receive prompts and outputs. When `serviceName`,
   * `serviceVersion`, or `environment` are also passed, Struct's processors and metric reader
   * apply them on Struct's exported copy of the resource without mutating the app's `Resource`.
   * Works on its own or alongside `loggerProvider` and `meterProvider`.
   */
  tracerProvider?: TracerProvider;
  /**
   * The app's own OpenTelemetry logger provider, for the GenAI log events of a content mode
   * that emits them. Works on its own (Struct still builds its private tracer provider if
   * `tracerProvider` is omitted) or alongside `tracerProvider` and `meterProvider`. Observations
   * health records never use it: they go only to Struct's private logger.
   */
  loggerProvider?: AppLoggerProvider;
  /**
   * The app's own OpenTelemetry meter provider. Struct builds no private meter provider and
   * never flushes or shuts down the app's: attach `structMetricReader()` to it to export
   * metrics to Struct. Works on its own or alongside `tracerProvider` and `loggerProvider`.
   */
  meterProvider?: MeterProvider;
}

export interface AgentScopeOptions {
  name: string;
  sessionId?: string;
  /**
   * Stable identifier for the agent DEFINITION — `gen_ai.agent.id` per the OTel
   * GenAI spec. Not the same as sessionId (which identifies a single
   * invocation / conversation). Omit if you don't have a stable ID.
   */
  agentId?: string;
  version?: string;
  metadata?: Record<string, string>;
}

export interface ToolScopeOptions {
  name: string;
  toolCallId?: string;
}

export interface InternalLogger {
  info(msg: string, ...args: unknown[]): void;
  warn(msg: string, ...args: unknown[]): void;
  debug(msg: string, ...args: unknown[]): void;
}

const LOG_ENABLED = process.env.STRUCT_SDK_LOG === "1";

/** The SDK's own `[struct-sdk]` console lines. Internal: not re-exported from `index.ts`. */
export const defaultInternalLogger: InternalLogger = {
  info: (msg, ...args) => {
    if (LOG_ENABLED) diagnostic(() => console.info(`[struct-sdk] ${msg}`, ...args));
  },
  warn: (msg, ...args) => diagnostic(() => console.warn(`[struct-sdk] ${msg}`, ...args)),
  debug: (msg, ...args) => {
    if (LOG_ENABLED) diagnostic(() => console.debug(`[struct-sdk] ${msg}`, ...args));
  },
};

/**
 * Sites that have already logged a first-failure WARN; subsequent failures at
 * the same site log at DEBUG. Mirrors `_first_failure_logged` in the Python
 * SDK.
 *
 * Exported for tests that need to clear the set between runs so log-level
 * assertions are deterministic. Internal — not re-exported from `index.ts`,
 * so consumers cannot reach it via the package's public API surface.
 */
export const firstFailureLogged: Set<string> = new Set();

let localContentCaptureNoticeLogged = false;

function claimContentCaptureNotice(): boolean {
  try {
    const state = getGlobalState();
    if (state.contentCaptureNoticeLogged === true) return false;
    state.contentCaptureNoticeLogged = true;
    return true;
  } catch {
    if (localContentCaptureNoticeLogged) return false;
    localContentCaptureNoticeLogged = true;
    return true;
  }
}

/** Reset the one-time content-capture warning state. Internal — for tests only. */
export function resetContentCaptureNotice(): void {
  localContentCaptureNoticeLogged = false;
  try {
    const state = peekGlobalState();
    if (state !== undefined) delete state.contentCaptureNoticeLogged;
  } catch {
    /* frozen shared state */
  }
}

/** The effective agent metadata a Struct span carries, kept ON the span. */
const SPAN_METADATA = Symbol("struct.metadata");

/** Most INHERITED metadata keys stamped per span. OTel JS DROPS new attributes
 * past the span's attribute count limit (128 by default, or the host's
 * OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT), so inherited metadata also leaves
 * `METADATA_HEADROOM` slots free after what the span already has: room for a
 * fully populated span's own fields (a model call's request, response, usage,
 * content and error attributes are about 25). */
export const MAX_METADATA_KEYS = 32;
export const METADATA_HEADROOM = 32;
const DEFAULT_ATTRIBUTE_COUNT_LIMIT = 128;

/** The first MAX_METADATA_KEYS entries of an effective metadata map, computed
 * once per map and kept ON it (the map is ours), not re-enumerated per span. */
const BOUNDED_ENTRIES = Symbol("struct.metadata.bounded");

export type SpanMetadata = Readonly<Record<string, AttributeValue>>;

/** OTel's own attribute-value rule, minus a top-level null/undefined (which
 * OTel accepts as "unset"; here it must inherit the enclosing value instead). */
function isAttributeValue(value: unknown): value is AttributeValue {
  return value !== null && value !== undefined && otelIsAttributeValue(value);
}

/** `{...outer, ...inner}` over values OTel can store: an inner null/undefined
 * or invalid value is dropped before merging, so it never hides an outer key. */
export function mergeMetadata(
  outer: Readonly<Record<string, unknown>> | undefined,
  inner: Readonly<Record<string, unknown>> | undefined
): SpanMetadata {
  // No prototype: a key named "__proto__" is an ordinary key here.
  const merged: Record<string, AttributeValue> = Object.create(null);
  for (const source of [outer, inner]) {
    for (const [key, value] of Object.entries(source ?? {})) {
      // Arrays are copied: the caller's array may change after the scope starts.
      const snapshot = Array.isArray(value) ? Array.from(value as unknown[]) : value;
      if (isAttributeValue(snapshot)) merged[key] = snapshot;
    }
  }
  return merged;
}

function boundedEntries(metadata: SpanMetadata): ReadonlyArray<[string, AttributeValue]> {
  const holder = metadata as unknown as { [BOUNDED_ENTRIES]?: Array<[string, AttributeValue]> };
  let entries = holder[BOUNDED_ENTRIES];
  if (entries === undefined) {
    entries = [];
    for (const key in metadata) {
      if (entries.length >= MAX_METADATA_KEYS) break;
      entries.push([key, metadata[key]!]);
    }
    Object.defineProperty(metadata, BOUNDED_ENTRIES, { value: entries, enumerable: false });
  }
  return entries;
}

/** Record the effective metadata ON a span the SDK created (`agent()` sets its merged scope). */
export function setSpanMetadata(span: Span, metadata: SpanMetadata): void {
  (span as unknown as { [SPAN_METADATA]?: SpanMetadata })[SPAN_METADATA] = metadata;
}

/** Inherited metadata keys a span still has room for, within its attribute limit. */
function inheritedBudget(span: Span): number {
  const limit = (span as unknown as { _spanLimits?: { attributeCountLimit?: number } })._spanLimits
    ?.attributeCountLimit ?? DEFAULT_ATTRIBUTE_COUNT_LIMIT;
  const used = Object.keys((span as unknown as { attributes?: object }).attributes ?? {}).length;
  return Math.min(MAX_METADATA_KEYS, limit - used - METADATA_HEADROOM);
}

/** Stamp inherited entries the span doesn't already carry, within its budget. */
function stampInherited(span: Span, metadata: SpanMetadata): void {
  const existing = (span as unknown as { attributes?: Record<string, unknown> }).attributes ?? {};
  let budget = inheritedBudget(span);
  for (const [key, value] of boundedEntries(metadata)) {
    if (budget <= 0) break;
    const attribute = `${STRUCT.METADATA_PREFIX}${key}`;
    if (attribute in existing) continue;
    span.setAttribute(attribute, value);
    budget -= 1;
  }
}

/** The empty effective map (unfrozen: boundedEntries caches on maps). */
const NO_METADATA: SpanMetadata = Object.create(null);

function spanMetadata(span: unknown): SpanMetadata | undefined {
  return (span as { [SPAN_METADATA]?: SpanMetadata } | undefined)?.[SPAN_METADATA];
}

const CAPTURED_METADATA = createContextKey("struct.metadata.captured");

/** The enclosing manual agent span, used to identify nested scopes. */
const ENCLOSING_SCOPE = Symbol("struct.enclosingScope");

/**
 * Whether `span` is the manual `struct.agent()` span `scope` or one opened
 * inside it (in-process nesting, not trace parentage). An integration uses it
 * to tell a nested scope from another request's that happens to be live in
 * the frame its callback runs in.
 */
export function isWithinScope(span: Span | undefined, scope: Span): boolean {
  for (let current = span; current !== undefined; current = (current as { [ENCLOSING_SCOPE]?: Span })[ENCLOSING_SCOPE]) {
    if (current === scope) return true;
  }
  return false;
}

/**
 * A start context whose span inherits `metadata` (a scope's effective map that
 * an integration captured at a run boundary) instead of its parent span's: a
 * LangChain run started inside a nested `struct.agent()` keeps the outer tool
 * as its parent but takes the inner scope's metadata. In-process only.
 */
export function withCapturedMetadata(
  ctx: Context,
  metadata: SpanMetadata | undefined,
  site: string,
  logger: InternalLogger
): Context {
  // The context is the host's (its context manager's): a fault setting the
  // value loses only the captured metadata, never the span or its parent.
  let captured = ctx;
  if (metadata) safe(() => { captured = ctx.setValue(CAPTURED_METADATA, metadata); }, site, logger);
  return captured;
}

/**
 * Stamps agent metadata as `struct.metadata.*` on each span as it starts, so
 * chat, tool and the host's own spans carry it without a join back to
 * `invoke_agent`.
 *
 * The metadata comes from a map an integration captured at its run boundary
 * (`withCapturedMetadata`), else from the span's EXPLICIT PARENT when that
 * parent is a Struct span (its effective metadata lives on it), and only
 * otherwise from the AsyncLocalStorage store. Absent a captured map, a span
 * parented to a Struct span keeps that parent's metadata whatever frame it
 * starts in. A callback run in another request's frame (for example, a host's
 * background handler) therefore keeps the explicit parent's metadata.
 * An attribute the span already has at start wins. Runs inside `startSpan`:
 * nothing escapes.
 */
class MetadataSpanProcessor implements SpanProcessor {
  constructor(private readonly logger: InternalLogger) {}

  onStart(...[span, parentContext]: Parameters<SpanProcessor["onStart"]>): void {
    stampScopeMetadata(span as unknown as Span, parentContext, this.logger);
  }

  onEnd(): void {}

  forceFlush(): Promise<void> {
    return Promise.resolve();
  }

  shutdown(): Promise<void> {
    return Promise.resolve();
  }
}

/** What `MetadataSpanProcessor` does as a span starts, for a span Struct started. Never throws. */
function stampScopeMetadata(span: Span, parentContext: Context, logger: InternalLogger): void {
  safe(
    () => {
      const parent = trace.getSpan(parentContext);
      // The store holds the scope's already-validated effective map: reused
      // as is (and its bounded entries cached on it), never re-validated.
      const base = (parentContext.getValue(CAPTURED_METADATA) as SpanMetadata | undefined)
        ?? spanMetadata(parent) ?? (getMetadata() as SpanMetadata | undefined) ?? NO_METADATA;
      const existing = (span as unknown as { attributes?: Record<string, unknown> }).attributes ?? {};
      // Metadata supplied when this span starts is part of what its children
      // inherit (initial overrides only; later writes don't change inheritance).
      let overrides: Record<string, unknown> | undefined;
      for (const name of Object.keys(existing)) {
        if (name.startsWith(STRUCT.METADATA_PREFIX)) {
          (overrides ??= Object.create(null) as Record<string, unknown>)[name.slice(STRUCT.METADATA_PREFIX.length)] = existing[name];
        }
      }
      const metadata = overrides ? mergeMetadata(base, overrides) : base;
      setSpanMetadata(span, metadata);
      stampInherited(span, metadata);
    },
    "metadata.on_start",
    logger
  );
}

/**
 * The app's tracer, for `init({ tracerProvider })`. Each span Struct starts on it gets the
 * enclosing scope's metadata as it starts, as `MetadataSpanProcessor` gives it in the private
 * provider. Only Struct's own spans: the app's provider gets no processor.
 */
class MetadataTracer implements Tracer {
  constructor(
    private readonly tracer: Tracer,
    private readonly logger: InternalLogger
  ) {}

  startSpan(name: string, options?: SpanOptions, ctx?: Context): Span {
    const span = this.tracer.startSpan(name, options, ctx);
    stampScopeMetadata(span, ctx ?? otelContext.active(), this.logger);
    return span;
  }

  startActiveSpan<F extends (span: Span) => unknown>(name: string, fn: F): ReturnType<F>;
  startActiveSpan<F extends (span: Span) => unknown>(name: string, options: SpanOptions, fn: F): ReturnType<F>;
  startActiveSpan<F extends (span: Span) => unknown>(
    name: string,
    options: SpanOptions,
    context: Context,
    fn: F
  ): ReturnType<F>;
  startActiveSpan<F extends (span: Span) => unknown>(name: string, ...args: unknown[]): ReturnType<F> {
    const fn = args[args.length - 1] as F;
    const options = (args.length > 1 ? args[0] : {}) as SpanOptions;
    const ctx = (args.length > 2 ? args[1] : otelContext.active()) as Context;
    const span = this.startSpan(name, options, ctx);
    return otelContext.with(trace.setSpan(ctx, span), () => fn(span)) as ReturnType<F>;
  }
}

/**
 * Schedules the per-request flush on Vercel as a Struct span starts.
 * Without `withStruct`'s marker, or outside Vercel, it does nothing. `scheduleRequestFlush` never throws.
 */
class RequestFlushSpanProcessor implements SpanProcessor {
  onStart(): void {
    scheduleRequestFlush();
  }

  onEnd(): void {}

  forceFlush(): Promise<void> {
    return Promise.resolve();
  }

  shutdown(): Promise<void> {
    return Promise.resolve();
  }
}

/** `LoggerProvider`'s default `forceFlushTimeoutMillis`. */
const PRIVATE_LOG_FLUSH_TIMEOUT_MS = 30_000;

/**
 * The private logger's batch processor behind a `FlushGate`: a flush that arrives while another
 * is draining (a large queue can take longer than a caller's deadline) waits for it and runs one
 * more, rather than returning at once from the still-flushing batch processor.
 */
export class GatedLogRecordProcessor implements LogRecordProcessor {
  readonly gate: FlushGate;

  constructor(private readonly inner: LogRecordProcessor) {
    this.gate = new FlushGate(() => inner.forceFlush());
  }

  // Explicit parameters and index loops in the record path: no array iterator or spread runs, so
  // a host that replaced `Array.prototype[Symbol.iterator]` still gets every record.
  onEmit(logRecord: Parameters<LogRecordProcessor["onEmit"]>[0], context?: Parameters<LogRecordProcessor["onEmit"]>[1]): void {
    this.inner.onEmit(logRecord, context);
  }

  /** The `LoggerProvider`'s own flush, bounded like its processor timeout. */
  forceFlush(): Promise<void> {
    return this.gate.flushWithin(PRIVATE_LOG_FLUSH_TIMEOUT_MS).then(() => undefined);
  }

  /** Struct's flushes wait at most their own deadline, and leave nothing behind. */
  flushWithin(timeoutMs: number): Promise<boolean> {
    return this.gate.flushWithin(timeoutMs);
  }

  /** Waits for any running or queued flush first: the batch processor's shutdown skips its own
   * final flush while another runs, which would leave records emitted during it queued. */
  shutdown(): Promise<void> {
    return this.gate.idle().then(() => this.inner.shutdown());
  }
}

/** The same for the private logger: a log record emitted in a request with no Struct span
 * schedules the flush too. */
class RequestFlushLogRecordProcessor implements LogRecordProcessor {
  onEmit(): void {
    scheduleRequestFlush();
  }

  forceFlush(): Promise<void> {
    return Promise.resolve();
  }

  shutdown(): Promise<void> {
    return Promise.resolve();
  }
}

/**
 * OTel SDK 2.x providers accept processors only at construction time —
 * `addSpanProcessor` / `addLogRecordProcessor` no longer exist on the
 * providers. These fan-outs are registered at construction and delegate to a
 * mutable list, preserving the SDK's test-only `addSpanProcessor` /
 * `addLogRecordProcessor` hooks.
 */
class FanoutSpanProcessor implements SpanProcessor {
  readonly delegates: SpanProcessor[] = [];

  onStart(span: Parameters<SpanProcessor["onStart"]>[0], parentContext: Parameters<SpanProcessor["onStart"]>[1]): void {
    const delegates = this.delegates;
    for (let i = 0; i < delegates.length; i++) delegates[i].onStart(span, parentContext);
  }

  onEnd(span: Parameters<SpanProcessor["onEnd"]>[0]): void {
    const delegates = this.delegates;
    for (let i = 0; i < delegates.length; i++) delegates[i].onEnd(span);
  }

  forceFlush(): Promise<void> {
    return Promise.all(this.delegates.map((p) => p.forceFlush())).then(
      () => undefined
    );
  }

  shutdown(): Promise<void> {
    return Promise.all(this.delegates.map((p) => p.shutdown())).then(
      () => undefined
    );
  }
}

class FanoutLogRecordProcessor implements LogRecordProcessor {
  readonly delegates: LogRecordProcessor[] = [];

  onEmit(logRecord: Parameters<LogRecordProcessor["onEmit"]>[0], context?: Parameters<LogRecordProcessor["onEmit"]>[1]): void {
    const delegates = this.delegates;
    for (let i = 0; i < delegates.length; i++) delegates[i].onEmit(logRecord, context);
  }

  forceFlush(): Promise<void> {
    return Promise.all(this.delegates.map((p) => p.forceFlush())).then(
      () => undefined
    );
  }

  shutdown(): Promise<void> {
    return Promise.all(this.delegates.map((p) => p.shutdown())).then(
      () => undefined
    );
  }
}

/**
 * Run `fn`; swallow any exception. The first failure per `site` logs at WARN
 * (with the error attached); subsequent failures at the same site log at
 * DEBUG. The caller's logger is passed explicitly so this helper stays a free
 * module-level function — usable from instrumentation modules that don't
 * carry an SDK reference of their own.
 *
 * Mirrors `_safe(fn, *, site)` in the Python SDK.
 */
export function safe(
  fn: () => void,
  site: string,
  logger: InternalLogger
): void {
  try {
    fn();
  } catch (err) {
    reportSuppressed(err, site, logger);
  }
}

/**
 * Log a fault `safe()` (or an equivalent guard around a promise) swallowed:
 * WARN the first time per `site`, DEBUG after that.
 */
export function reportSuppressed(err: unknown, site: string, logger: InternalLogger): void {
  // The diagnostic log MUST NOT itself throw into the host: the default
  // logger reaches `console.warn`, which a host may have replaced with a
  // throwing implementation, and callers pass custom loggers. A throw here
  // would escape `safe()` and defeat its whole purpose (e.g. block the host
  // call when span creation fails). Guard the logging too.
  try {
    if (firstFailureLogged.has(site)) {
      logger.debug(`Struct SDK suppressed exception at ${site}`, err);
    } else {
      firstFailureLogged.add(site);
      logger.warn(`Struct SDK suppressed exception at ${site}`, err);
    }
  } catch {
    /* diagnostic logging failed — never propagate into the host path */
  }
}

export class StructSDK {
  private _releaseConsole?: () => void;
  private _initialized = false;
  private _tracerProvider: NodeTracerProvider | undefined;
  private _loggerProvider: LoggerProvider | undefined;
  private _closeSpanExports?: () => void;
  private _closeLogExports?: () => void;
  private _spanFanout: FanoutSpanProcessor | undefined;
  private _logFanout: FanoutLogRecordProcessor | undefined;
  private _ingestKey = "";
  private _endpoint: string = DEFAULT_ENDPOINT;
  private _contentCapture: ContentCaptureMode = ContentCaptureMode.None;
  /** Removes the private providers from the flush registry (`flush.ts`). */
  private _unregisterFlushables: Array<() => void> = [];
  // Always set so `shutdown()` can read it even when init() was never called
  // or failed before reaching the assignment in init(). Mirrors the Python
  // SDK's `_shutdown_timeout_seconds` default in `__init__`.
  private _shutdownTimeoutMs = 5000;
  private _internalLogger: InternalLogger = defaultInternalLogger;
  private _readyPromise: Promise<void> = Promise.resolve();
  /** The Observations runtime `init()` started, if it started one. */
  private _observations: ObservationsRuntime | undefined;
  /** `init({ tracerProvider, loggerProvider, meterProvider })`: the app's providers, which Struct never flushes or shuts down. */
  private _appTracerProvider: TracerProvider | undefined;
  private _appLoggerProvider: AppLoggerProvider | undefined;
  private _appMeterProvider: MeterProvider | undefined;
  private readonly _appTracers = new Map<string, Tracer>();
  private _buildHealthLogs: (() => void) | undefined;
  private _healthLogs?: { provider: LoggerProvider; processor: HealthLogProcessor };

  /** Resolves once auto-instrumentation has attempted to patch every detected library. */
  get ready(): Promise<void> {
    return this._readyPromise;
  }

  get initialized(): boolean {
    return this._initialized;
  }

  get endpoint(): string {
    return this._endpoint;
  }

  get ingestKey(): string {
    return this._ingestKey;
  }

  get contentCapture(): ContentCaptureMode {
    return this._contentCapture;
  }

  get captureContent(): boolean {
    return captureContentFor(this._contentCapture);
  }

  get emitEvents(): boolean {
    return emitEventsFor(this._contentCapture);
  }

  get emitSpanContent(): boolean {
    return emitSpanContentFor(this._contentCapture);
  }

  init(options: InitOptions): void {
    if (this._initialized) {
      this._internalLogger.warn("struct.init() called multiple times — ignoring");
      return;
    }

    const {
      ingestKey,
      serviceName: explicitServiceName,
      serviceVersion: explicitServiceVersion,
      environment: explicitEnvironment,
      endpoint = DEFAULT_ENDPOINT,
      captureContent,
      contentCapture,
      shutdownTimeoutMs = 5000,
      observations,
      apiUrl,
      tracerProvider,
      loggerProvider,
      meterProvider,
    } = options;
    const identity = privateIdentity(explicitServiceName, explicitServiceVersion, explicitEnvironment);
    const serviceName = identity["service.name"];
    const hasAppTracer = tracerProvider !== undefined;
    const hasAppLogger = loggerProvider !== undefined;
    const hasAppMeter = meterProvider !== undefined;
    const shared = hasAppTracer || hasAppLogger || hasAppMeter;

    this._ingestKey = ingestKey;
    this._endpoint = endpoint.replace(/\/+$/, "");
    // Stored before any code that could throw so shutdown() always sees
    // the user-configured timeout, even on a partially-failed init.
    this._shutdownTimeoutMs = shutdownTimeoutMs;

    if (contentCapture !== undefined) {
      this._contentCapture = contentCapture;
    } else if (captureContent === true) {
      this._contentCapture = ContentCaptureMode.EventOnly;
    } else {
      this._contentCapture = ContentCaptureMode.None;
    }

    // Everything from here through autoInstrument() can fail in the wild —
    // exporter constructors validate URLs, the resource builder may reject
    // attribute values, processors allocate buffers, etc. The SDK contract
    // is that init() never raises; on failure we leave the SDK in a clean
    // disabled state and let the user's app keep running. Decorator-style
    // calls (`agent`, `tool`) already short-circuit when `_initialized`
    // is false, so a disabled SDK is a no-op rather than a hazard.
    try {
      // Explicit settings isolate Struct from OTEL_EXPORTER_OTLP_* and cap attempts at 3 s.
      const startup = peekNodeStart();
      const target = {
        endpoint: this._endpoint,
        ingestKey: typeof ingestKey === "string" ? ingestKey : "",
        preload: startup?.sdk === this,
      };
      const resourceAttributes = { ...detectedAttributes(), ...identity };

      // Validate each supplied provider independently so any combination works on its own.
      if (hasAppTracer && typeof (tracerProvider as { getTracer?: unknown }).getTracer !== "function") {
        throw new Error("tracerProvider must be the app's OpenTelemetry TracerProvider");
      }
      if (hasAppLogger && typeof (loggerProvider as { getLogger?: unknown }).getLogger !== "function") {
        throw new Error("loggerProvider must be the app's OpenTelemetry LoggerProvider");
      }
      if (hasAppMeter && typeof (meterProvider as { getMeter?: unknown }).getMeter !== "function") {
        throw new Error("meterProvider must be the app's OpenTelemetry MeterProvider");
      }

      const privateResource =
        !hasAppTracer ? resourceFromAttributes(resourceAttributes) : undefined;

      if (hasAppTracer) {
        this._appTracerProvider = tracerProvider;
      } else {
        const { NodeTracerProvider, BatchSpanProcessor } = privateTrace.loadPrivateTrace();
        const spanExporter = buildSpanExporter(target, this._internalLogger);
        if (startup?.sdk === this) startup.exporters.push(spanExporter);
        const SpanBatch = (target.preload && startup?.batches?.BatchSpanProcessor) || BatchSpanProcessor;
        const spanProcessor = sendAllAtShutdown(new SpanBatch(spanExporter, { ...BATCH_SETTINGS }), spanExporter);

        this._spanFanout = new FanoutSpanProcessor();
        this._closeSpanExports = closeableExports(spanExporter);
        this._tracerProvider = new NodeTracerProvider({
          resource: privateResource!,
          spanProcessors: [
            new MetadataSpanProcessor(this._internalLogger),
            new RequestFlushSpanProcessor(),
            guardBatch(spanProcessor),
            this._spanFanout,
          ],
        });
        // Spans: flush the provider, then wait for exports already in flight.
        this._keepUnregister(
          registerFlushable(drainingAfter(this._tracerProvider, spanExporter), "provider")
        );
      }

      if (hasAppLogger) {
        this._appLoggerProvider = loggerProvider;
      }
      this._buildHealthLogs = () => {
        const { HealthLogProcessor } = loadRuntime();
        const processor = guardBatch(new HealthLogProcessor(target));
        const provider = new LoggerProvider({
          resource: privateResource ?? resourceFromAttributes(resourceAttributes),
          processors: [new RequestFlushLogRecordProcessor(), processor],
        });
        const startup = peekNodeStart();
        if (startup?.sdk === this) startup.exporters.push(processor);
        this._keepUnregister(registerFlushable(processor, "provider"));
        this._healthLogs = { provider, processor };
      };
      if (!hasAppLogger && !hasAppTracer) {
        const logFlushables = this._buildPrivateLogs(target, privateResource!);
        for (let i = 0; i < logFlushables.length; i++) this._keepUnregister(logFlushables[i]);
      }

      if (hasAppMeter) {
        this._appMeterProvider = meterProvider;
      }

      if (shared) {
        const explicitIdentity = normalizeExportIdentity({
          serviceName: explicitServiceName,
          serviceVersion: explicitServiceVersion,
          environment: explicitEnvironment,
        });
        const unbound: string[] = [];
        const conflicted: string[] = [];
        const recordBind = (label: string, result: "bound" | "unbound" | "conflict") => {
          if (result === "unbound" && explicitIdentity) unbound.push(label);
          else if (result === "conflict") conflicted.push(label);
        };
        if (hasAppTracer) recordBind("tracerProvider", bindProviderExportIdentity(tracerProvider, explicitIdentity));
        if (hasAppLogger) recordBind("loggerProvider", bindProviderExportIdentity(loggerProvider, explicitIdentity));
        if (hasAppMeter) recordBind("meterProvider", bindProviderExportIdentity(meterProvider, explicitIdentity));
        if (conflicted.length > 0) {
          this._internalLogger.warn(
            `Struct SDK detected conflicting serviceName/serviceVersion/environment overrides on a factory shared across providers that share one Resource (${conflicted.join(", ")}); use separate factory instances or distinct Resources, or pass explicit { serviceName, serviceVersion, environment } options to each factory.`
          );
        }
        if (unbound.length > 0) {
          this._internalLogger.warn(
            `Struct SDK could not associate serviceName/serviceVersion/environment from init() with supplied provider(s) (${unbound.join(", ")}); pass { serviceName, serviceVersion, environment } directly to structSpanProcessor(), structLogRecordProcessor(), or structMetricReader() when using opaque provider adapters or private-field (#next) processor wrappers.`
          );
        }
      }

      this._initialized = true;

      let instrumentations: InitOptions["instrumentations"];
      try {
        instrumentations = options.instrumentations;
      } catch {
        instrumentations = undefined;
      }
      this._readyPromise = autoInstrument(this, instrumentations).catch(() => undefined);
      let readObservationTraceContext: InitOptions["readObservationTraceContext"];
      try {
        readObservationTraceContext = options.readObservationTraceContext;
      } catch {
        readObservationTraceContext = () => undefined;
      }
      let observationRedactAttributes: InitOptions["observationRedactAttributes"] | null;
      try {
        observationRedactAttributes = options.observationRedactAttributes;
      } catch {
        observationRedactAttributes = null;
      }
      let observationPollIntervalMs: InitOptions["observationPollIntervalMs"];
      try {
        observationPollIntervalMs = options.observationPollIntervalMs;
      } catch {
        observationPollIntervalMs = undefined;
      }
      this._startObservations({
        observations,
        observationRedactAttributes,
        observationPollIntervalMs,
        readObservationTraceContext,
        apiUrl,
        ingestKey: typeof ingestKey === "string" ? ingestKey : "",
        serviceName,
        environment: identity["deployment.environment.name"],
        resource: resourceAttributes,
      });
    } catch (err) {
      this._internalLogger.warn(
        `Struct SDK init failed; SDK disabled: service=${serviceName} endpoint=${this._endpoint}`,
        err
      );
      this._dropFlushables();
      this._initialized = false;
      this._tracerProvider = undefined;
      this._loggerProvider = undefined;
      this._closeSpanExports = undefined;
      this._closeLogExports = undefined;
      this._spanFanout = undefined;
      this._logFanout = undefined;
      this._appTracerProvider = undefined;
      this._appLoggerProvider = undefined;
      this._appMeterProvider = undefined;
      this._appTracers.clear();
      this._buildHealthLogs = undefined;
      safe(() => this._closeHealthLogs(), "observations.health_shutdown", this._internalLogger);
      this._readyPromise = Promise.resolve();
      return;
    }

    this._internalLogger.info(
      `Struct SDK initialized: service=${serviceName} endpoint=${this._endpoint} content_capture=${this._contentCapture} opentelemetry=${shared ? "app" : "private"}`
    );

    try {
      const destination = loggerProvider ?? (hasAppTracer ? undefined : this._loggerProvider);
      if (destination && options.consoleCapture === true) {
        this._releaseConsole = captureConsole(destination, hasAppLogger);
      }
    } catch {}
    if (this.captureContent) {
      try {
        if (claimContentCaptureNotice()) {
          this._internalLogger.warn(
            `LLM content capture is enabled (contentCapture=${this._contentCapture}); prompts, responses, and tool inputs/outputs will be exported.`
          );
        }
      } catch {
        /* diagnostic logging or globalThis notice slot failed — never propagate into the host path */
      }
    }
  }

  /** Starts Observations; a failure here leaves the rest of the SDK running. */
  private _startObservations(settings: {
    observations: boolean | undefined;
    observationRedactAttributes: InitOptions["observationRedactAttributes"] | null;
    observationPollIntervalMs: InitOptions["observationPollIntervalMs"];
    readObservationTraceContext: InitOptions["readObservationTraceContext"];
    apiUrl: string | undefined;
    ingestKey: string;
    serviceName: string;
    environment: string;
    resource: Record<string, unknown>;
  }): void {
    safe(
      () => {
        const started = startObservations({
          observations: settings.observations,
          observationRedactAttributes: settings.observationRedactAttributes,
          observationPollIntervalMs: settings.observationPollIntervalMs,
          readObservationTraceContext: settings.readObservationTraceContext,
          apiUrl: settings.apiUrl,
          apiKey: settings.ingestKey,
          endpoint: this._endpoint,
          service: settings.serviceName,
          environment: settings.environment,
          resource: settings.resource,
          sdkVersion: SDK_VERSION,
          logger: () => this._healthLogger(),
          log: (message) => this._internalLogger.warn(message),
          onCapture: scheduleRequestFlush,
        });
        if ("notStarted" in started) {
          if (peekNodeStart()?.sdk === this) {
            if (started.notStarted === "no_api_url") {
              this._internalLogger.warn("Observation polling is off. Set STRUCT_API_URL when using a custom ingest endpoint.");
            } else if (started.notStarted === "ingest_only_key") {
              this._internalLogger.warn("Observation polling is off. Use a signed key with telemetry:write and observations:read for this service and environment.");
            }
          }
          this._internalLogger.debug(
            started.notStarted === "worker_thread"
              ? "Struct SDK Observations run on the main thread only; this worker thread captures nothing"
              : `Struct SDK Observations not started: ${started.notStarted}`
          );
          return;
        }
        this._observations = started.runtime;
        this._keepUnregister(registerFlushable(started.runtime, "observations"));
      },
      "observations.start",
      this._internalLogger
    );
  }

  /**
   * Keeps a flush registration for shutdown with an own-property write (no `push`, no inherited
   * setter); if it can't be kept, the registration is undone, so shutdown never leaves a Struct
   * component in the shared registry.
   */
  private _keepUnregister(unregister: () => void): void {
    const list = this._unregisterFlushables;
    try {
      savedDefineProperty(list, list.length, { __proto__: null, value: unregister, writable: true, enumerable: true, configurable: true } as PropertyDescriptor);
    } catch (err) {
      unregister();
      throw err;
    }
  }

  /**
   * Struct's private logger provider: its log exporter behind a `FlushGate`, the request flush,
   * and the test hooks. Returns the flush registrations. The logger's processors register
   * themselves rather than the LoggerProvider: its forceFlush gives up after its own 30 s timeout
   * while the batch processor keeps draining, and only the caller's deadline should bound the wait.
   */
  private _buildPrivateLogs(target: { endpoint: string; ingestKey: string }, resource: ReturnType<typeof resourceFromAttributes>): Array<() => void> {
    const logExporter = buildLogExporter(target, this._internalLogger);
    this._closeLogExports = closeableExports(logExporter);
    const startup = peekNodeStart();
    if (startup?.sdk === this) startup.exporters.push(logExporter);
    const LogBatch = (startup?.sdk === this && startup.batches?.BatchLogRecordProcessor) || BatchLogRecordProcessor;
    const logProcessor = sendAllAtShutdown(
      new GatedLogRecordProcessor(guardBatch(new LogBatch({ exporter: logExporter, ...BATCH_SETTINGS }))),
      logExporter
    );
    const logFanout = new FanoutLogRecordProcessor();
    this._logFanout = logFanout;
    this._loggerProvider = new LoggerProvider({
      resource,
      processors: [new RequestFlushLogRecordProcessor(), logProcessor, logFanout],
    });
    return [registerFlushable(logProcessor, "provider"), registerFlushable(logFanout, "provider")];
  }

  /**
   * The logger Observations health records go to: always Struct's private one, never the app's.
   * With the app's providers it is built on the first health record, so a process without
   * Observations builds no logger provider.
   */
  private _healthLogger(): Logger | undefined {
    const build = this._buildHealthLogs;
    if (build !== undefined) {
      this._buildHealthLogs = undefined;
      safe(build, "observations.health_logger", this._internalLogger);
    }
    return this._healthLogs?.provider.getLogger("struct-sdk.observations", SDK_VERSION);
  }

  private _closeHealthLogs(): void {
    const health = this._healthLogs;
    this._healthLogs = undefined;
    if (!health) return;
    health.processor.close();
    void health.provider.shutdown().catch(() => undefined);
  }

  /** Unregisters every flushable by index, each step contained: shutdown never throws here. */
  private _dropFlushables(): void {
    const unregisters = this._unregisterFlushables;
    this._unregisterFlushables = [];
    for (let i = 0; i < unregisters.length; i++) {
      try {
        unregisters[i]();
      } catch {
        // The registry contains its own removal; one failure leaves the others to run.
      }
    }
  }

  getTracer(name: string = "struct-sdk"): Tracer {
    const app = this._appTracerProvider;
    if (app !== undefined) {
      let tracer = this._appTracers.get(name);
      if (tracer === undefined) {
        tracer = new MetadataTracer(app.getTracer(name, SDK_VERSION), this._internalLogger);
        this._appTracers.set(name, tracer);
      }
      return tracer;
    }
    if (!this._tracerProvider) {
      throw new Error("Call struct.init() before using the SDK");
    }
    return this._tracerProvider.getTracer(name, SDK_VERSION);
  }

  getLogger(name: string = "struct-sdk"): Logger {
    if (this._appLoggerProvider !== undefined) {
      return this._appLoggerProvider.getLogger(name, SDK_VERSION);
    }
    if (this._appTracerProvider !== undefined) {
      // Without the app's logger provider, GenAI log events have no destination.
      return createNoopLogger();
    }
    if (!this._loggerProvider) {
      throw new Error("Call struct.init() before using the SDK");
    }
    return this._loggerProvider.getLogger(name, SDK_VERSION);
  }

  getMeter(name: string = "struct-sdk"): Meter {
    if (this._appMeterProvider !== undefined) {
      return this._appMeterProvider.getMeter(name, SDK_VERSION);
    }
    if (!this._initialized) {
      throw new Error("Call struct.init() before using the SDK");
    }
    return createNoopMeter();
  }

  getInternalLogger(): InternalLogger {
    return this._internalLogger;
  }

  /** Test-only: attach a custom span processor to the internal provider. */
  addSpanProcessor(processor: SpanProcessor): void {
    this._spanFanout?.delegates.push(processor);
  }

  /** Test-only: attach a custom log record processor. */
  addLogRecordProcessor(processor: LogRecordProcessor): void {
    this._logFanout?.delegates.push(processor);
  }

  /**
   * Shut down the SDK and flush pending telemetry.
   *
   * Returns within `timeoutMs` (default: SDK init's `shutdownTimeoutMs`,
   * fallback 5000ms). At the deadline, cancel SDK-owned span and log exports
   * and their retries, unless Struct still answers. Then they go on for as long
   * as it does and the process runs, at most nine seconds from this call.
   * Undelivered telemetry may be dropped.
   *
   * The application owns shutdown: `init()` installs no `beforeExit` or
   * signal hooks. Call `await struct.flush()` (the SDK keeps running) or
   * `await struct.shutdown()` explicitly before your process exits or before
   * a serverless function returns. A Next.js app on Vercel using `withStruct`
   * and `enableRequestFlush` schedules a bounded flush after each request on
   * its own.
   *
   * Safe to call multiple times. Safe to call on an SDK that failed to init
   * or was never initialized.
   *
   * @param timeoutMs - Override the configured shutdown timeout for this call.
   */
  async shutdown(timeoutMs?: number): Promise<void> {
    await this._shutdown(timeoutMs ?? this._shutdownTimeoutMs, false);
  }

  /** `shutdown()`, which with `untilSent` also waits for what is still sent after the timeout. */
  private async _shutdown(timeout: number, untilSent: boolean): Promise<void> {
    const startedAt = monotonicNow();
    this._releaseConsole?.();
    this._releaseConsole = undefined;

    safe(() => releaseAutoInstrument(this), "auto_instrument.release", this._internalLogger);
    this._dropFlushables();

    const observations = this._observations;
    this._observations = undefined;
    // Capture, polling and the controller timer stop now, whatever the export below takes; the
    // core and delivery stay for the final drain.
    if (observations) safe(() => observations.quiesce(), "observations.quiesce", this._internalLogger);

    // Order matches the previous behavior (logger first, tracer second) so
    // any consumer that depended on relative ordering keeps working.
    const flushAll = async (): Promise<void> => {
      const captures = observations?.forceFlush().catch(() => undefined);
      const health = this._healthLogs?.processor.flushWithin(timeout);
      if (captures) await captures;
      await this._loggerProvider?.shutdown().catch(() => undefined);
      await this._tracerProvider?.shutdown().catch(() => undefined);
      await health;
    };

    // The deadline race uses timer functions saved at load and no `Promise.race` (it iterates its
    // array), and the runtime is stopped in `finally`: whatever the app replaced, shutdown resolves,
    // the deadline timer is cancelled, and the runtime gives up ownership.
    let timedOut = false;
    let handle: ReturnType<typeof setTimeout> | undefined;
    let cancelLimit: (() => void) | undefined;
    let result: "done" | "timeout" = "done";
    try {
      result = await new Promise<"done" | "timeout">((resolve) => {
        const onDeadline = () => {
          timedOut = true;
          resolve("timeout");
        };
        try {
          if (untilSent) {
            cancelLimit = limitLastSend(onDeadline, timeout, false);
          } else {
            handle = savedApply(savedSetTimeout, globalThis, [onDeadline, timeout]) as ReturnType<typeof setTimeout>;
            // Don't keep the event loop alive for this timer: once the flush resolves, the process
            // is free to exit even though the timer hasn't fired.
            (handle as { unref?: () => unknown }).unref?.();
          }
        } catch {
          // No deadline: the flush below still ends the wait.
        }
        void (async () => {
          try {
            await flushAll();
          } catch {
            // Each step contains its own failure.
          }
          shutdownSent(startedAt);
          resolve("done");
        })();
      });
    } finally {
      // The deadline timer would otherwise keep this shutdown's promises, and through them the
      // Observations runtime and the providers, reachable until it fires.
      try {
        if (handle !== undefined) savedApply(savedClearTimeout, globalThis, [handle]);
        cancelLimit?.();
      } catch {
        // Saved at load; nothing more to do.
      }
      // Whether or not the export finished in time, the runtime ends here.
      if (observations) safe(() => observations.stop(), "observations.stop", this._internalLogger);
      this._buildHealthLogs = undefined;
      this._dropFlushables();
      safe(() => this._closeHealthLogs(), "observations.health_shutdown", this._internalLogger);
    }

    if (timedOut || result === "timeout") {
      const closeExports = () => {
        if (this._closeLogExports) safe(this._closeLogExports, "shutdown.logs", this._internalLogger);
        if (this._closeSpanExports) safe(this._closeSpanExports, "shutdown.spans", this._internalLogger);
      };
      safe(() => limitLastSend(closeExports, 0, false, startedAt), "shutdown.limit", this._internalLogger);
      // DEBUG-only: atexit context is noisy enough; a WARN here would
      // clutter user stderr for a fault we already handled.
      this._internalLogger.debug(
        `Struct SDK shutdown timed out after ${timeout}ms (ingest may be unreachable)`
      );
    }
  }

  /**
   * Flush Struct's own telemetry and wait at most `timeoutMs` (default 2000 ms).
   *
   * Calls `forceFlush()` on Struct's components only: the private providers of
   * `struct.init()`, and Struct's span processor, log processor and metric
   * reader inside the app's providers. It never flushes or shuts down the app's
   * own processors, readers or providers; the
   * app's OpenTelemetry setup flushes those. The deadline only stops the wait:
   * records no export has taken stay queued for the next flush or scheduled
   * export. Everything keeps running afterwards, unlike `shutdown()`.
   *
   * A Next.js app on Vercel that uses `withStruct` and hands its marker to
   * `enableRequestFlush` in `instrumentation.ts` already schedules this wait
   * after each request through the request context's `waitUntil` (skipping
   * Struct's span processor, which `@vercel/otel` flushes). Otherwise call this
   * yourself before a serverless function returns. Span exports already in
   * flight are waited for too. The wait is bounded; it doesn't guarantee delivery.
   * Inside a marked Vercel request, Struct's span processor in the app's
   * providers has a 2 s wait cap regardless of `timeoutMs`. Reaching the cap logs no diagnostic.
   *
   * Never rejects. Safe to call before `init()` or after `shutdown()`.
   *
   * @param timeoutMs - The most this call waits, in milliseconds.
   */
  flush(timeoutMs?: number): Promise<void> {
    const timeout = flushTimeout(timeoutMs ?? DEFAULT_FLUSH_TIMEOUT_MS);
    const began = Date.now();
    return flushStructComponents(timeout).then(
      (completed) => {
        if (completed) return;
        safe(
          () => this._internalLogger.debug(
            `Struct SDK flush stopped waiting after ${Math.min(timeout, Date.now() - began)}ms (ingest may be slow)`
          ),
          "flush.timeout_log",
          this._internalLogger
        );
      },
      () => undefined
    );
  }

  /**
   * Run `fn` inside an `invoke_agent` span scope.
   * Matches Python's _AgentContext behavior.
   */
  async agent<T>(options: AgentScopeOptions, fn: () => Promise<T> | T): Promise<T> {
    if (!this._initialized) {
      return await fn();
    }

    const agentName = options.name;
    const explicitSessionId = options.sessionId;
    // Parent the new agent span on the nearest enclosing agent span (if
    // any) so nested `struct.agent()` / `struct.tool()` calls build a
    // single trace tree. Falls back to OTel's active context (which may
    // include the caller's own OTel span), or a fresh trace when there's
    // nothing to hang off. We do NOT rely on the global OTel context
    // manager being installed — the SDK manages its own parent chain via
    // StructContext ALS to stay neutral in multi-tenant OTel setups.
    //
    // Captured BEFORE we resolve/overwrite anything below — mirrors
    // python's `enclosing_session_id` / `enclosing_agent_span` capture at
    // core.py:625-626. Used to (1) resolve this agent's own session id via
    // ambient inheritance, (2) detect break-out, and (3) decide whether to
    // stamp `struct.agent.parent_session_id`.
    const enclosingSessionId = getSessionId();
    const enclosingAgentSpan = getAgentSpan();

    // ── Resolve sessionId (REVISION R1 grouping model) ──────────────────
    // Resolution order: explicit caller arg > ambient (enclosing agent) >
    // session-less. We never fabricate a uuid — a caller that omits
    // sessionId with no enclosing agent gets a SESSION-LESS run (no
    // `gen_ai.conversation.id` attribute at all). Ports core.py:628-644
    // exactly (`self._session_id = ""` there is `undefined` here).
    const sessionId: string | undefined =
      explicitSessionId !== undefined
        ? explicitSessionId
        : enclosingSessionId !== undefined
          ? enclosingSessionId
          : undefined;

    // ── Break-out detection (spawned-by Link) ───────────────────────────
    // Caller supplied an EXPLICIT session id that differs from the
    // enclosing agent's session AND there IS an enclosing Struct agent
    // span in scope. This agent starts a fresh ROOT trace (no OTel
    // parent) and carries a causal Link back to the enclosing agent's
    // span context. Ports struct_sdk.core._AgentContext._start_span's
    // `break_out` branch (struct-sdk-python/src/struct_sdk/core.py:651-656)
    // exactly.
    const breakOut =
      explicitSessionId !== undefined &&
      enclosingSessionId !== undefined &&
      explicitSessionId !== enclosingSessionId &&
      enclosingAgentSpan !== undefined;

    // Keep the active OpenTelemetry parent so a host request and its nested
    // agents share a trace. Only an explicit change of session inside an
    // agent starts a new trace. Group turns using gen_ai.conversation.id.
    // Clear stale context at the boundary that propagated it.
    let startContext: ReturnType<typeof otelContext.active>;
    let links: Link[] | undefined;
    if (breakOut) {
      // Explicit different session under another Struct agent: fresh ROOT
      // trace + a spawned-by Link. The one deliberate, opt-in re-root.
      // enclosingAgentSpan is guaranteed defined by the breakOut guard above.
      links = [{ context: enclosingAgentSpan!.spanContext() }];
      startContext = ROOT_CONTEXT;
    } else {
      startContext = enclosingAgentSpan
        ? trace.setSpan(otelContext.active(), enclosingAgentSpan)
        : otelContext.active();
    }

    // The agent's own metadata, read ONCE (a host getter may return different
    // values per read) and validated; a fault reading it loses only metadata.
    let own: SpanMetadata | undefined;
    safe(
      () => {
        const supplied = options.metadata;
        if (supplied) own = mergeMetadata(undefined, supplied);
      },
      "agent.read_metadata",
      this._internalLogger
    );

    // The agent span's START attributes, in priority order: its required
    // fields first, then its own metadata keys (not capped, as before). OTel
    // drops attributes past the span's limit newest-first, so the required
    // fields always survive; the metadata processor then adds inherited keys
    // within the budget left after these, and treats the own keys as this
    // span's start-time overrides (what its children inherit).
    const startAttributes: Record<string, AttributeValue> = {};
    safe(
      () => {
        startAttributes[GEN_AI.OPERATION_NAME] = "invoke_agent";
        // gen_ai.provider.name is NOT set here: this layer is
        // provider-agnostic, and a framework name ("struct") isn't a
        // provider. The first child inference call stamps the real one via
        // propagateProviderToParent (write-once, best knowledge).
        startAttributes[GEN_AI.AGENT_NAME] = agentName;
        // gen_ai.agent.id is the stable identifier of the agent
        // DEFINITION. Only set it when the caller provides one — we do
        // not auto-derive it from sessionId (that would conflate agent
        // identity with invocation).
        if (options.agentId) startAttributes[GEN_AI.AGENT_ID] = options.agentId;
        if (options.version) startAttributes[GEN_AI.AGENT_VERSION] = options.version;
        // gen_ai.conversation.id is the spec-blessed name for
        // session/thread id. Omitted when session-less (never fabricated).
        // Ports core.py:723-725 (`if self._session_id:`) exactly.
        if (sessionId) startAttributes[GEN_AI.CONVERSATION_ID] = sessionId;
        // ``struct.agent.parent_session_id`` is a SPAWNED-BY marker — set it
        // ONLY when this agent has an enclosing session that DIFFERS from
        // its own resolved session id. An inline nested agent (same session
        // as the enclosing agent, whether by explicit same id or ambient
        // inheritance) already has its parent relationship encoded by the
        // OTel span tree (ParentSpanId) — stamping
        // parent_session_id === own sessionId would be self-referential
        // noise. Structure comes from the tree/Link, not this attr
        // (Link-canonical decision). Ports core.py:736-745 exactly (both
        // the break-out and the "legacy" differing-id-no-span branches
        // collapse to this one condition).
        if (enclosingSessionId !== undefined && enclosingSessionId !== sessionId) {
          startAttributes[STRUCT.AGENT_PARENT_SESSION_ID] = enclosingSessionId;
        }
        for (const key in own ?? {}) startAttributes[`${STRUCT.METADATA_PREFIX}${key}`] = own![key]!;
      },
      "agent.set_attrs",
      this._internalLogger
    );

    // Tracer acquisition or span creation can fail. If it
    // does, fall through to running `fn` directly so the user's call
    // always runs uninstrumented rather than blowing up on telemetry.
    let span: Span | undefined;
    safe(
      () => {
        span = this.getTracer("struct-sdk").startSpan(
          `invoke_agent ${agentName}`,
          { kind: SpanKind.INTERNAL, links, attributes: startAttributes },
          startContext
        );
      },
      "agent.start_span",
      this._internalLogger
    );

    if (span === undefined) {
      return await fn();
    }
    const startedSpan: Span = span;


    // This scope's effective metadata: what the span inherited at start, with
    // its own entries on top. Kept on the span (children parented to it inherit
    // it whatever frame they start in) and in the store (for unparented spans).
    let scopeMetadata: SpanMetadata | undefined;
    // The processor already recorded what the span inherited, with the own
    // keys that survived its attribute limit on top. The full own map goes on
    // top again (an own key past the limit still overrides for children). The
    // scope (store + span) always carries it, own metadata or not, so
    // unparented spans inside inherit it.
    safe(
      () => {
        const inherited = spanMetadata(startedSpan)
          ?? (getMetadata() as SpanMetadata | undefined) ?? NO_METADATA;
        scopeMetadata = own ? mergeMetadata(inherited, own) : inherited;
        setSpanMetadata(startedSpan, scopeMetadata);
        (startedSpan as unknown as { [ENCLOSING_SCOPE]?: Span })[ENCLOSING_SCOPE] = getManualAgentSpan();
      },
      "agent.scope_metadata",
      this._internalLogger
    );

    return await runWithContext(
      {
        sessionId,
        conversationId: sessionId,
        agentSpan: startedSpan,
        pendingToolCalls: {},
        manualAgentSpan: startedSpan,
        // Every span started inside gets the merged metadata (this agent's own
        // span got the enclosing scope's from the processor, then its keys on top).
        ...(scopeMetadata ? { metadata: scopeMetadata } : {}),
      },
      async () => {
        const activeCtx = trace.setSpan(otelContext.active(), startedSpan);
        try {
          const result = await otelContext.with(activeCtx, fn);
          safe(
            () => startedSpan.setStatus({ code: SpanStatusCode.OK }),
            "agent.set_ok_status",
            this._internalLogger
          );
          return result;
        } catch (err) {
          safe(
            () => recordSpanError(startedSpan, err, this.emitSpanContent),
            "agent.record_error",
            this._internalLogger
          );
          throw err;
        } finally {
          safe(
            () => startedSpan.end(),
            "agent.span_end",
            this._internalLogger
          );
        }
      }
    );
  }

  /**
   * Run `fn` inside an `execute_tool` span scope.
   * Matches Python's _ToolContext behavior.
   */
  async tool<T>(options: ToolScopeOptions, fn: () => Promise<T> | T): Promise<T> {
    if (!this._initialized) {
      return await fn();
    }

    const toolName = options.name;
    let toolCallId = options.toolCallId;
    if (!toolCallId) {
      toolCallId = popPendingToolCallId(toolName);
    }

    // Parent on the enclosing agent span (StructContext ALS) so tool spans
    // live under their agent in the same trace. See the comment in
    // `agent()` — we manage our own parent chain rather than depend on the
    // global OTel context manager being registered.
    const parentSpan = getAgentSpan();
    const parentCtx = parentSpan
      ? trace.setSpan(otelContext.active(), parentSpan)
      : otelContext.active();

    // Tracer acquisition or span creation can fail. Fall through to running `fn` so the
    // user's tool call always runs uninstrumented rather than failing
    // because of telemetry.
    let span: Span | undefined;
    safe(
      () => {
        span = this.getTracer("struct-sdk").startSpan(
          `execute_tool ${toolName}`,
          { kind: SpanKind.INTERNAL },
          parentCtx
        );
      },
      "tool.start_span",
      this._internalLogger
    );

    if (span === undefined) {
      return await fn();
    }
    const startedSpan: Span = span;

    safe(
      () => {
        startedSpan.setAttribute(GEN_AI.OPERATION_NAME, "execute_tool");
        // No gen_ai.provider.name: the spec's execute_tool span does not
        // define that attribute.
        startedSpan.setAttribute(GEN_AI.TOOL_NAME, toolName);
        if (toolCallId) {
          startedSpan.setAttribute(GEN_AI.TOOL_CALL_ID, toolCallId);
        }
        const sessionId = getSessionId();
        if (sessionId) {
          startedSpan.setAttribute(GEN_AI.CONVERSATION_ID, sessionId);
        }
      },
      "tool.set_attrs",
      this._internalLogger
    );

    const activeCtx = trace.setSpan(otelContext.active(), startedSpan);
    try {
      const result = await otelContext.with(activeCtx, fn);
      if (this.captureContent && result !== undefined && result !== null) {
        safe(
          () =>
            startedSpan.setAttribute(
              GEN_AI.TOOL_CALL_RESULT,
              safeJsonStringify(result).slice(0, 8192)
            ),
          "tool.set_result_attr",
          this._internalLogger
        );
      }
      if (toolResultSignalsError(result)) {
        safe(
          () => {
            startedSpan.setAttribute(ERROR_TYPE, "tool_error");
            // The status message is content placed on a SPAN — it follows
            // the span-content routing gate (emitSpanContent), not merely
            // "any capture on": under EventOnly (the default) content
            // routes to log events, so span text gets the fixed literal.
            // Deliberate boundary: gen_ai.tool.call.result above stays on
            // captureContent — tool spans have no log-event equivalent for
            // results, so the attribute is the sanctioned tool-content
            // channel in every non-None mode. Mirrors python _note_result.
            startedSpan.setStatus({
              code: SpanStatusCode.ERROR,
              message: this.emitSpanContent
                ? toolErrorStatusMessage(result as object)
                : "tool returned is_error=true",
            });
          },
          "tool.set_tool_error_status",
          this._internalLogger
        );
      } else {
        safe(
          () => startedSpan.setStatus({ code: SpanStatusCode.OK }),
          "tool.set_ok_status",
          this._internalLogger
        );
      }
      return result;
    } catch (err) {
      safe(
        () => recordSpanError(startedSpan, err, this.emitSpanContent),
        "tool.record_error",
        this._internalLogger
      );
      throw err;
    } finally {
      safe(
        () => startedSpan.end(),
        "tool.span_end",
        this._internalLogger
      );
    }
  }
}


/**
 * Read one property from untrusted host data, isolating the read in its
 * own try — a hostile getter/Proxy trap on ONE key must never throw into
 * tool()'s try block (rejecting the host's successful call) nor mask a
 * readable value on a SIBLING key (callers probe each supported alias
 * independently). Mirrors python `_safe_probe` — keep in lockstep.
 */
function safeProbe(obj: unknown, key: string): unknown {
  if (typeof obj !== "object" || obj === null) return undefined;
  try {
    return (obj as Record<string, unknown>)[key];
  } catch {
    return undefined;
  }
}

/**
 * Whether a tool's RETURN VALUE signals in-band failure (MCP
 * CallToolResult.isError / Anthropic tool_result.is_error). Strictly
 * boolean `true` on the top-level object — truthy strings/numbers and
 * nested flags do not trigger (host data is untrusted; be conservative).
 * Each alias is probed independently so a hostile getter on one cannot
 * mask the other. Mirrors python `_tool_result_signals_error`.
 */
function toolResultSignalsError(result: unknown): boolean {
  return (
    safeProbe(result, "isError") === true ||
    safeProbe(result, "is_error") === true
  );
}

/** Short status message from an error result's content, else a fixed one.
 *
 * TOTAL FUNCTION: never throws and does bounded work. It runs inside the
 * safe() closure that also sets span status — a hostile Proxy whose
 * `length`/index traps throw must not abort that closure (which would
 * leave the span UNSET instead of ERROR). Two layers: per-key safeProbe
 * isolation (one hostile item cannot mask a later readable one) INSIDE a
 * whole-body catch (collection machinery itself is untrusted), index
 * loop instead of for..of (iterator protocol is trappable), traversal
 * capped at 20 items. Mirrors python `_tool_error_status_message`. */
function toolErrorStatusMessage(result: object): string {
  try {
    const content = safeProbe(result, "content");
    if (typeof content === "string" && content) return content.slice(0, 256);
    if (Array.isArray(content)) {
      const len = Math.min(content.length, 20);
      for (let i = 0; i < len; i++) {
        const item = safeProbe(content, String(i));
        const text = safeProbe(item, "text");
        // Truthiness (not just typeof) matches the python twin: empty-string
        // text items are skipped, falling through to the fixed message.
        if (typeof text === "string" && text) return text.slice(0, 256);
      }
    }
  } catch {
    // Hostile collection — fall through to the fixed message.
  }
  return "tool returned is_error=true";
}
