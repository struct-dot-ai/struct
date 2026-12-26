/**
 * Vercel AI SDK (`ai` 7+) integration — OTel GenAI semantic conventions.
 *
 * The AI SDK's own OpenTelemetry integration, `@ai-sdk/otel`, already emits
 * GenAI-convention spans (`invoke_agent`, `chat`, `execute_tool`) for
 * `generateText` / `streamText` and friends. Struct registers one instance of
 * it globally (`registerTelemetry`) with a Struct tracer facade, rather than
 * mapping the AI SDK's events itself. The facade makes those spans follow
 * Struct's rules:
 *
 * - **Content capture.** Message, system-instruction, tool-definition and tool
 *   argument/result attributes are kept, dropped or turned into
 *   `gen_ai.*.message` / `gen_ai.choice` log events by `ContentCaptureMode`,
 *   like the provider patches. The agent span keeps its prompt as the preview
 *   whenever content is captured.
 * - **Owner per span.** Inside `struct.agent()`, the AI SDK's top-level
 *   `invoke_agent` is a twin of the manual span: it is not emitted, and its
 *   children nest under the manual span.
 *   The AI SDK's per-step `step N` spans (`agent_step`, not a GenAI operation)
 *   are folded into their parent the same way, so model and tool calls sit
 *   directly under their agent.
 * - **Parents and sessions.** A top-level AI SDK span with no active
 *   OpenTelemetry parent nests under the AI SDK tool that is running it, else
 *   under the enclosing Struct agent; every span carries the `struct.agent()`
 *   session; the first model call's provider is stamped on the Struct agent.
 *   Each span pins the Struct context it started in, so writes the AI SDK
 *   makes later from another frame (a stream read elsewhere) keep it.
 * - **Limits.** Message and system content is cut to Struct's field limits,
 *   tool definitions keep their shape, tool arguments and results are capped
 *   like `struct.tool()`'s, and content is held for log events only when
 *   events are emitted.
 * - **Usage.** Token usage stays on the `chat` spans. The AI SDK repeats the
 *   sum of its chats on its agent span; an emitted agent span drops it, because
 *   Struct's session totals add every span's usage.
 * - **Errors.** An ERROR span gets `error.type` from the failing error's class
 *   name, like core and the other integrations (`@ai-sdk/otel` records only a
 *   copy of its name, message and stack, so the facade holds the error itself
 *   while the integration's `onError` or `onStepError` runs). A call aborted mid-stream ends
 *   its open spans ERROR with `error.type` `AbortError`: `@ai-sdk/otel`'s
 *   `onAbort` ends them with no status, which would otherwise read as OK.
 *
 * The AI SDK's providers call their APIs with `fetch`, not the OpenAI or
 * Anthropic SDKs, so Struct's provider patches never see these calls.
 *
 * Applied by `struct.init()` when both `ai` and `@ai-sdk/otel` are installed. A
 * call that passes its own `experimental_telemetry.integrations` replaces the
 * global ones (AI SDK behavior), and `isEnabled: false` turns telemetry off for
 * that call.
 */
import { AsyncLocalStorage } from "node:async_hooks";
import { pathToFileURL } from "node:url";

import {
  context as otelContext,
  trace,
  type Attributes,
  type AttributeValue,
  type Context,
  type Exception,
  type Link,
  type Span,
  type SpanAttributes,
  type SpanContext,
  type SpanOptions,
  type SpanStatus,
  type TimeInput,
  type Tracer,
} from "@opentelemetry/api";
import { INVALID_SPAN_CONTEXT, SpanStatusCode } from "@opentelemetry/api";
import type { Logger } from "@opentelemetry/api-logs";

import {
  getAgentSpan,
  getManualAgentSpan,
  getSessionId,
  getStore,
  runWithStore,
  stampProviderOnce,
  type StructContext,
} from "../context.js";
import { safe, type StructSDK } from "../core.js";
import { emitChoiceEvent, emitMessageEvent, propagateUserPromptToParent } from "../genai-content.js";
import { getIntegrationsState, STRUCT_STATE_KEY } from "../global-state.js";
import { nodeRequire } from "../node-require.js";
import { ROLE_TO_EVENT_NAME } from "../semconv.js";
import { MAX_CONTENT_SIZE, serializeToolDefinitions, truncateAndSerialize, truncateField } from "../truncation.js";

const TRACER_NAME = "struct-sdk-vercel-ai";

const INPUT_MESSAGES = "gen_ai.input.messages";
const OUTPUT_MESSAGES = "gen_ai.output.messages";
const SYSTEM_INSTRUCTIONS = "gen_ai.system_instructions";
const TOOL_DEFINITIONS = "gen_ai.tool.definitions";
const TOOL_ARGUMENTS = "gen_ai.tool.call.arguments";
const TOOL_RESULT = "gen_ai.tool.call.result";
const MESSAGE_KEYS: ReadonlySet<string> = new Set([INPUT_MESSAGES, OUTPUT_MESSAGES, SYSTEM_INSTRUCTIONS]);

/** `struct.tool()` and the LangChain handler cap tool arguments and results the same way. */
const TOOL_CONTENT_LIMIT = 8192;

/**
 * The AI SDK's `ai.*` attributes that describe a call rather than carry its
 * content. Every other `ai.*` attribute (speech text, transcripts, documents,
 * embeddings) is content and goes only where span content may go.
 */
const AI_METADATA_KEYS: ReadonlySet<string> = new Set([
  "ai.request.audio.size",
  "ai.request.audio.media_type",
  "ai.response.audio.size",
  "ai.response.audio.media_type",
  "ai.response.audio.format",
  "ai.ranking.type",
]);

/** Tags each span with its AI SDK call id (through `enrichSpan`); stripped before the span starts. */
const CALL_ID = "struct.internal.ai_sdk_call_id";

/** Bound on tool spans remembered while their tools run. */
const MAX_RUNNING_TOOLS = 1024;

/**
 * The AI SDK tool span whose `execute` is running. The AI SDK enters the tool's
 * span with `context.with`, which does nothing without a global context manager
 * (Struct installs none), so the facade carries it in its own scope.
 */
const runningTool = new AsyncLocalStorage<Span>();

type ToolExecution = { callId: string; toolCallId: string; execute: () => PromiseLike<unknown> };

const CHOICE_FINISH_REASONS: Record<string, string> = {
  stop: "stop",
  length: "length",
  "content-filter": "content_filter",
  content_filter: "content_filter",
  "tool-calls": "tool_calls",
  tool_calls: "tool_calls",
  tool_call: "tool_calls",
  error: "error",
};

type Kind = "agent" | "chat" | "tool" | "other";

/** An AI SDK call. Nothing in it may keep its spans once they have ended. */
interface Call {
  /** Not unique: the AI SDK can give several calls the same ID, such as all runs of a `WorkflowAgent`. */
  readonly id: string;
  /** Its spans that haven't ended. */
  readonly open: Set<StructSpan>;
  /** When the AI SDK last reported something about it (`performance.now()`). */
  lastActive: number;
}

interface OtelIntegrationModule {
  OpenTelemetry: new (options: Record<string, unknown>) => unknown;
}

type WrappedOtelIntegration = Record<string, unknown> & {
  executeTool?: (execution: ToolExecution) => PromiseLike<unknown>;
  executeLanguageModelCall?: (execution: { callId: string; execute: () => PromiseLike<unknown> }) => PromiseLike<unknown>;
  /** Not public. Forgets a call without recording anything. */
  cleanupCallState?: (callId: string) => void;
  onStart?: (event: unknown) => unknown;
  onEnd?: (event: unknown) => unknown;
  onError?: (event: unknown) => unknown;
  onStepError?: (event: unknown) => unknown;
  onAbort?: (event: unknown) => unknown;
};

type SharedVercelEntry = {
  entry: unknown;
  sdk: StructSDK | undefined;
  lazySdk?: { value: StructSDK | undefined };
  revoke?: () => void;
  materialized?: boolean;
};

function getSharedVercel(): SharedVercelEntry | undefined {
  try {
    const root = (globalThis as unknown as Record<symbol, unknown>)[STRUCT_STATE_KEY] as
      | { integrations?: { vercelAi?: unknown } }
      | undefined;
    if (root === null || typeof root !== "object") return undefined;
    return root.integrations?.vercelAi as SharedVercelEntry | undefined;
  } catch {
    return undefined;
  }
}

/**
 * Atomically publishes Vercel AI SDK ownership on the process-shared
 * `globalThis[STRUCT_STATE_KEY].integrations.vercelAi` slot (never a
 * module-local fallback, which would break cross-dialect ownership).
 * Returns `true` only when the write succeeded and reads back identically.
 */
function setSharedVercel(value: SharedVercelEntry | undefined): boolean {
  try {
    const holder = globalThis as unknown as Record<symbol, unknown>;
    if (holder[STRUCT_STATE_KEY] === null || typeof holder[STRUCT_STATE_KEY] !== "object") {
      getIntegrationsState();
    }
    const root = holder[STRUCT_STATE_KEY] as { integrations?: Record<string, unknown> } | undefined;
    if (root === null || typeof root !== "object") return false;
    let ints = root.integrations;
    if (ints === null || typeof ints !== "object") {
      getIntegrationsState();
      ints = root.integrations;
    }
    if (ints === null || typeof ints !== "object") return false;
    ints.vercelAi = value;
    return ints.vercelAi === value;
  } catch {
    return false;
  }
}

function getTelemetryRegistry(): unknown[] | undefined {
  try {
    const holder = globalThis as unknown as { AI_SDK_TELEMETRY_INTEGRATIONS?: unknown[] };
    return Array.isArray(holder.AI_SDK_TELEMETRY_INTEGRATIONS)
      ? holder.AI_SDK_TELEMETRY_INTEGRATIONS
      : undefined;
  } catch {
    return undefined;
  }
}

function appendTelemetryEntry(entry: unknown): boolean {
  try {
    const holder = globalThis as unknown as { AI_SDK_TELEMETRY_INTEGRATIONS?: unknown[] };
    if (!Array.isArray(holder.AI_SDK_TELEMETRY_INTEGRATIONS)) {
      holder.AI_SDK_TELEMETRY_INTEGRATIONS = [];
    }
    holder.AI_SDK_TELEMETRY_INTEGRATIONS.push(entry);
    return true;
  } catch {
    return false;
  }
}

function canResolve(pkg: string): boolean {
  try {
    nodeRequire.resolve(pkg);
    return true;
  } catch {
    try {
      nodeRequire.resolve(pkg, { paths: [process.cwd()] });
      return true;
    } catch {
      return false;
    }
  }
}

function loadOtelSync(): OtelIntegrationModule | undefined {
  try {
    return nodeRequire("@ai-sdk/otel") as OtelIntegrationModule;
  } catch {
    try {
      const resolved = nodeRequire.resolve("@ai-sdk/otel", { paths: [process.cwd()] });
      return nodeRequire(resolved) as OtelIntegrationModule;
    } catch {
      return undefined;
    }
  }
}

function buildIntegration(sdk: StructSDK, otelIntegration: OtelIntegrationModule): WrappedOtelIntegration {
  const tracer = new StructTracer(sdk);
  const integration = new otelIntegration.OpenTelemetry({
    tracer,
    agentSpanName: "functionId",
    enrichSpan: ({ callId }: { callId?: string }) => (callId ? { [CALL_ID]: callId } : {}),
  }) as WrappedOtelIntegration;
  const executeTool = integration.executeTool?.bind(integration);
  if (executeTool !== undefined) {
    integration.executeTool = (execution) =>
      executeTool({ ...execution, execute: () => tracer.runInTool(execution.callId, execution.toolCallId, execution.execute) });
  }
  // @ai-sdk/otel 1.0.154 and later end a failed step's chat span in onStepError,
  // before onError ends the rest: both record the error as a plain copy.
  for (const hook of ["onError", "onStepError"] as const) {
    const original = integration[hook]?.bind(integration);
    if (original !== undefined) integration[hook] = (event) => tracer.whileFailing(event, () => original(event));
  }
  const onAbort = integration.onAbort?.bind(integration);
  if (onAbort !== undefined) {
    integration.onAbort = (event) => tracer.whileAborting(() => onAbort(event));
  }
  const callModel = integration.executeLanguageModelCall?.bind(integration);
  if (callModel !== undefined) {
    integration.executeLanguageModelCall = async (execution) => {
      const call = tracer.calls.get(execution.callId);
      const answer = await callModel(execution);
      if (call !== undefined) call.lastActive = performance.now();
      return answer;
    };
  }
  watchCalls(integration, tracer, sdk);
  return integration;
}

/**
 * Ends the calls that the app drops. The AI SDK reads `onStart` and `onEnd` when a call begins, and holds
 * them while it can still report something about it. Both hold the call's `reporter`. Once Node has cleared
 * that, nothing can go on with the call.
 */
function watchCalls(integration: WrappedOtelIntegration, tracer: StructTracer, sdk: StructSDK): void {
  const onStart = integration.onStart?.bind(integration);
  const onEnd = integration.onEnd?.bind(integration);
  if (onStart === undefined || onEnd === undefined || typeof FinalizationRegistry !== "function") return;
  const reporters = new FinalizationRegistry<Call>((call) =>
    safe(() => {
      // If a later call has taken the ID, the integration's state is that call's.
      if (tracer.endCall(call)) integration.cleanupCallState?.(call.id);
    }, "vercel_ai.dropped_call", sdk.getInternalLogger())
  );
  let beginning: { heldByEnd: boolean } | undefined;
  Object.defineProperties(integration, {
    onStart: {
      configurable: true,
      get: () => {
        const reporter = (beginning = { heldByEnd: false });
        return (event: unknown) => {
          const { callId } = event as { callId: string };
          // An earlier call can have the same ID. The integration forgets it here too.
          tracer.calls.delete(callId);
          const started = onStart(event);
          const call = tracer.calls.get(callId);
          // An AI SDK that reads `onEnd` only when a call ends doesn't hold it, so its calls can't be watched.
          if (reporter.heldByEnd && call !== undefined) reporters.register(reporter, call);
          return started;
        };
      },
    },
    onEnd: {
      configurable: true,
      get: () => {
        const reporter = beginning;
        if (reporter === undefined) return onEnd;
        beginning = undefined;
        reporter.heldByEnd = true;
        // It's bound already. Binding it again only makes it hold the reporter.
        return onEnd.bind(reporter);
      },
    },
  });
}

function removeEntryFromRegistry(entry: unknown): void {
  const list = getTelemetryRegistry();
  if (list === undefined) return;
  const index = list.indexOf(entry);
  if (index < 0) return;
  try {
    list.splice(index, 1);
  } catch {
    // Non-writable but configurable element: delete the index first so splice can compact cleanly.
    try {
      delete list[index];
      list.splice(index, 1);
    } catch {
      /* non-configurable element — references are still cleared below */
    }
  }
}

function removeRegistered(): void {
  const current = getSharedVercel();
  if (current === undefined) return;
  const entry = current.entry;
  // Revoke the delegating proxy FIRST so even if AI_SDK_TELEMETRY_INTEGRATIONS is
  // frozen or the element is non-configurable, no further calls emit through this SDK
  // and the proxy releases its strong references to `real` and `sdk`.
  try {
    current.revoke?.();
    current.revoke = undefined;
  } catch {
    /* ignore */
  }
  try {
    if (entry !== undefined) removeEntryFromRegistry(entry);
  } catch {
    /* registry removal must not skip ownership cleanup */
  }
  try {
    if (current.lazySdk !== undefined) current.lazySdk.value = undefined;
    current.lazySdk = undefined;
    current.sdk = undefined;
    current.entry = undefined;
  } catch {
    /* ignore frozen entry */
  }
  setSharedVercel(undefined);
}

/**
 * Builds a stable revocable delegating proxy around either a pre-built integration
 * or a lazy synchronous loader. Keeping the proxy in `AI_SDK_TELEMETRY_INTEGRATIONS`
 * (instead of swapping it for `real`) ensures revocation and GC cleanup still work
 * even if the host later freezes the array or locks the element non-configurable.
 */
function createRevocableProxy(
  sdkRef: { value: StructSDK | undefined },
  initial: WrappedOtelIntegration | undefined,
  onMaterialize?: () => void
): { proxy: Record<string, unknown>; revoke: () => void } {
  let active = true;
  let materialized: WrappedOtelIntegration | null | undefined = initial;
  let onMaterializeFn = onMaterialize;
  const resolveTarget = (): WrappedOtelIntegration | null => {
    if (!active) return null;
    if (materialized !== undefined) return materialized;
    const activeSdk = sdkRef.value;
    if (activeSdk === undefined) return null;
    materialized = null;
    try {
      const otelIntegration = loadOtelSync();
      if (!otelIntegration || typeof otelIntegration.OpenTelemetry !== "function") return null;
      const real = buildIntegration(activeSdk, otelIntegration);
      materialized = real;
      onMaterializeFn?.();
      onMaterializeFn = undefined;
      return real;
    } catch {
      return null;
    }
  };
  const proxy: Record<string, unknown> = new Proxy(
    {},
    {
      get(_target, prop) {
        if (!active || typeof prop === "symbol") return undefined;
        const real = resolveTarget();
        if (!real) return undefined;
        const value = real[prop];
        return typeof value === "function" ? (value as Function).bind(real) : value;
      },
      has(_target, prop) {
        if (!active || typeof prop === "symbol") return false;
        const real = resolveTarget();
        return real ? prop in real : false;
      },
    }
  );
  const revoke = () => {
    active = false;
    materialized = null;
    onMaterializeFn = undefined;
    sdkRef.value = undefined;
  };
  return { proxy, revoke };
}

/**
 * True on Node releases where `require(esm)` is enabled by default (`>=22.12.0`
 * or `process.features.require_module === true`), allowing the lazy Proxy to
 * load ESM `@ai-sdk/otel` synchronously on first call without eagerly importing it.
 */
export function supportsSyncOtelLoad(): boolean {
  const features = process.features as { require_module?: boolean } | undefined;
  if (features?.require_module === true) return true;
  if (features?.require_module === false) return false;
  const parts = process.versions.node.split(".");
  const major = Number(parts[0]);
  const minor = Number(parts[1]);
  return major > 22 || (major === 22 && minor >= 12);
}

async function loadOtelAsync(): Promise<OtelIntegrationModule | undefined> {
  try {
    return (await import("@ai-sdk/otel")) as OtelIntegrationModule;
  } catch {
    try {
      const resolved = nodeRequire.resolve("@ai-sdk/otel", { paths: [process.cwd()] });
      return (await import(pathToFileURL(resolved).href)) as OtelIntegrationModule;
    } catch {
      return undefined;
    }
  }
}

/**
 * Asynchronous fallback for Node 22.0–22.11 (where `require(esm)` throws
 * `ERR_REQUIRE_ESM` with default flags): dynamically imports `@ai-sdk/otel`
 * (trying the literal specifier first for bundlers, then cwd-relative resolution),
 * fences ownership via `isStillCurrent()`, and registers the integration on
 * `globalThis.AI_SDK_TELEMETRY_INTEGRATIONS`.
 */
export async function registerAsyncFallback(
  sdk: StructSDK,
  isStillCurrent: () => boolean
): Promise<boolean> {
  if (!canResolve("@ai-sdk/otel")) return false;
  const otelIntegration = await loadOtelAsync();
  if (!isStillCurrent()) return false;
  if (typeof otelIntegration?.OpenTelemetry !== "function") return false;
  const current = getSharedVercel();
  if (current !== undefined) {
    const inList = current.entry !== undefined && getTelemetryRegistry()?.includes(current.entry) === true;
    if (inList && current.sdk === sdk) return true;
    removeRegistered();
  }
  const real = buildIntegration(sdk, otelIntegration);
  const sdkRef: { value: StructSDK | undefined } = { value: sdk };
  const { proxy, revoke } = createRevocableProxy(sdkRef, real);
  if (!setSharedVercel({ entry: proxy, sdk, lazySdk: sdkRef, revoke, materialized: true })) {
    revoke();
    return false;
  }
  if (!appendTelemetryEntry(proxy)) {
    revoke();
    setSharedVercel(undefined);
    return false;
  }
  return true;
}

/**
 * Registers a stable revocable lazy Proxy integration on
 * `globalThis.AI_SDK_TELEMETRY_INTEGRATIONS` without importing `ai` or `@ai-sdk/otel`
 * at `init()` time. Only checks that `@ai-sdk/otel` is resolvable so apps that bundle
 * `ai` without `node_modules/ai` still receive instrumentation when `ai` reads the
 * global registry.
 */
export function registerLazy(sdk: StructSDK): boolean {
  const current = getSharedVercel();
  if (current !== undefined) {
    const inList = current.entry !== undefined && getTelemetryRegistry()?.includes(current.entry) === true;
    if (inList && current.lazySdk !== undefined && current.lazySdk.value !== undefined && current.materialized !== true) {
      try {
        current.lazySdk.value = sdk;
        current.sdk = sdk;
        return true;
      } catch {
        /* frozen entry — replace below if ownership slot is writable */
      }
    }
    if (inList && current.sdk === sdk) return true;
    // Already materialized or removed: revoke & clear previous entry before publishing a new one.
    removeRegistered();
  }
  if (!canResolve("@ai-sdk/otel")) return false;
  const sdkRef: { value: StructSDK | undefined } = { value: sdk };
  const sharedEntry: SharedVercelEntry = {
    entry: undefined,
    sdk,
    lazySdk: sdkRef,
    materialized: false,
  };
  const { proxy, revoke } = createRevocableProxy(sdkRef, undefined, () => {
    try {
      sharedEntry.materialized = true;
    } catch {
      /* ignore */
    }
  });
  sharedEntry.entry = proxy;
  sharedEntry.revoke = revoke;
  if (!setSharedVercel(sharedEntry)) {
    revoke();
    return false;
  }
  if (!appendTelemetryEntry(proxy)) {
    revoke();
    setSharedVercel(undefined);
    return false;
  }
  return true;
}

/**
 * Deactivate active Vercel AI SDK instrumentation across dialects. When `owner`
 * is supplied (on shutdown), only removes the registry entry if `owner` is still
 * the active SDK.
 */
export function deactivate(owner?: StructSDK): void {
  const current = getSharedVercel();
  if (current !== undefined && (owner === undefined || current.sdk === owner)) {
    removeRegistered();
  }
}

export async function patch(sdk: StructSDK): Promise<void> {
  if (getSharedVercel() !== undefined) return;
  const ai = (await import("ai")) as { registerTelemetry?: (...integrations: unknown[]) => void };
  const otelIntegration = (await import("@ai-sdk/otel")) as OtelIntegrationModule;
  if (typeof ai.registerTelemetry !== "function") return; // AI SDK before 7
  const integration = buildIntegration(sdk, otelIntegration);
  if (!setSharedVercel({ entry: integration, sdk })) return;
  try {
    ai.registerTelemetry(integration);
  } catch {
    setSharedVercel(undefined);
  }
}

/** Remove Struct's integration from the AI SDK's global registry. Primarily for tests. */
export async function unpatch(): Promise<void> {
  removeRegistered();
}

function kindOf(name: string, attributes: Attributes | undefined): Kind | "step" {
  const op = attributes?.["gen_ai.operation.name"];
  if (op === "agent_step" || name.startsWith("step ")) return "step";
  if (op === "invoke_agent") return "agent";
  if (op === "chat" || op === "text_completion" || op === "generate_content") return "chat";
  if (op === "execute_tool") return "tool";
  return "other";
}

/** The tracer the AI SDK's OpenTelemetry integration writes through. Exported for tests. */
export class StructTracer implements Tracer {
  private readonly tracer: Tracer;
  private readonly logger: Logger | undefined;
  private readonly runningTools = new Map<string, Span>();
  /** The calls that aren't over, by ID. Only the latest one if several have the same ID. */
  readonly calls = new Map<string, Call>();
  /** The error of the AI SDK call whose spans `onError` is failing, while it runs. */
  private failing: unknown;
  /** True while the integration's `onAbort` ends an aborted call's open spans. */
  private aborting = false;

  constructor(private readonly sdk: StructSDK) {
    this.tracer = sdk.getTracer(TRACER_NAME);
    this.logger = sdk.emitEvents ? sdk.getLogger(TRACER_NAME) : undefined;
  }

  startSpan(name: string, options: SpanOptions = {}, ctx?: Context): Span {
    let result: Span | undefined;
    safe(
      () => {
        result = this.start(name, options, ctx);
      },
      "vercel_ai.start_span",
      this.sdk.getInternalLogger()
    );
    // The integration expects a span back; a failed start degrades to a
    // non-recording one (trace.wrapSpanContext of an invalid context).
    return result ?? trace.wrapSpanContext(INVALID_SPAN_CONTEXT);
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

  /**
   * Run the AI SDK integration's `onError` or `onStepError` with the call's error at hand: it records
   * the error on each open span as a plain `{ name, message, stack }` copy.
   */
  whileFailing<T>(event: unknown, fn: () => T): T {
    const previous = this.failing;
    safe(() => {
      this.failing = (event as { error?: unknown } | null | undefined)?.error ?? event;
    }, "vercel_ai.on_error", this.sdk.getInternalLogger());
    try {
      return fn();
    } finally {
      this.failing = previous;
    }
  }

  /**
   * Run the AI SDK integration's `onAbort`, which ends the aborted call's open spans
   * synchronously and with no status: each span ending inside it ends ERROR.
   */
  whileAborting<T>(fn: () => T): T {
    const previous = this.aborting;
    this.aborting = true;
    try {
      return fn();
    } finally {
      this.aborting = previous;
    }
  }

  isAborting(): boolean {
    return this.aborting;
  }

  /** `error.type` for a recorded exception: the error's class name, like core and the other integrations. */
  errorClass(exception: Exception): string | undefined {
    for (const candidate of [exception, this.failing]) {
      if (candidate instanceof Error && candidate.constructor.name) return candidate.constructor.name;
    }
    return undefined;
  }

  /** Run an AI SDK tool's `execute` with its tool span as the parent of the spans it starts. */
  runInTool(callId: string, toolCallId: string, execute: () => PromiseLike<unknown>): PromiseLike<unknown> {
    let toolSpan: Span | undefined;
    safe(() => {
      toolSpan = this.runningTools.get(toolKey(callId, toolCallId));
    }, "vercel_ai.tool_scope", this.sdk.getInternalLogger());
    return toolSpan === undefined ? execute() : runningTool.run(toolSpan, execute);
  }

  /**
   * A call is over. Ends the spans that the AI SDK left open, as failed if the call has failed.
   * Returns whether the call was still the latest one with its ID.
   */
  endCall(call: Call, failed = false, endTime: TimeInput = call.lastActive): boolean {
    const latest = this.calls.get(call.id) === call && this.calls.delete(call.id);
    for (const span of call.open) span.endUnreported(failed, endTime);
    return latest;
  }

  private start(name: string, options: SpanOptions, ctx: Context | undefined): Span {
    const attributes: Attributes = { ...options.attributes };
    const callId = attributes[CALL_ID];
    delete attributes[CALL_ID];
    const kind = kindOf(name, attributes);
    let parentContext = ctx ?? otelContext.active();
    let parent = trace.getSpan(parentContext);
    if (parent === undefined) {
      const tool = runningTool.getStore();
      if (tool !== undefined) {
        parent = tool;
        parentContext = trace.setSpan(parentContext, tool);
      }
    }
    const store = getStore();
    if (kind === "step") {
      // Not a GenAI operation: its children belong to the agent.
      return new FoldedSpan(parent ?? trace.wrapSpanContext(INVALID_SPAN_CONTEXT), this.sdk);
    }
    let call = typeof callId === "string" ? this.calls.get(callId) : undefined;
    const opensCall = call === undefined && typeof callId === "string";
    if (opensCall) this.calls.set(callId, (call = { id: callId, open: new Set(), lastActive: performance.now() }));
    const onEnd = (failed: boolean, endTime?: TimeInput): void => {
      if (call === undefined) return;
      call.lastActive = performance.now();
      if (opensCall) this.endCall(call, failed, endTime); // the first span lasts as long as the call
    };
    const manual = getManualAgentSpan();
    if (
      kind === "agent" &&
      manual !== undefined &&
      (parent === undefined || parent.spanContext().spanId === manual.spanContext().spanId)
    ) {
      // A top-level twin of the struct.agent() span: children nest under it.
      const twin = new FoldedSpan(manual, this.sdk, { store, onEnd });
      twin.setAttributes(attributes);
      return twin;
    }
    if (parent === undefined) {
      const agentSpan = getAgentSpan();
      if (agentSpan !== undefined) parentContext = trace.setSpan(parentContext, agentSpan);
    }
    const span = this.tracer.startSpan(name, { ...options, attributes: {} }, parentContext);
    const toolCallId = attributes["gen_ai.tool.call.id"];
    const key = kind === "tool" && typeof callId === "string" && typeof toolCallId === "string" ? toolKey(callId, toolCallId) : undefined;
    const wrapped: StructSpan = new StructSpan(
      span,
      kind,
      this.sdk,
      this.logger,
      store,
      (exception) => this.errorClass(exception),
      () => this.isAborting(),
      (failed, endTime) => {
        if (key !== undefined) this.runningTools.delete(key);
        call?.open.delete(wrapped);
        onEnd(failed, endTime);
      }
    );
    if (call !== undefined) {
      call.open.add(wrapped);
      call.lastActive = performance.now();
    }
    if (key !== undefined) {
      if (this.runningTools.size >= MAX_RUNNING_TOOLS) this.runningTools.delete(this.runningTools.keys().next().value!);
      this.runningTools.set(key, wrapped);
    }
    const sessionId = getSessionId();
    if (sessionId) wrapped.setAttribute("gen_ai.conversation.id", sessionId);
    wrapped.setAttributes(attributes);
    return wrapped;
  }
}

function toolKey(callId: string, toolCallId: string): string {
  return `${callId}\u0000${toolCallId}`;
}

/**
 * A span Struct does not emit (an AI SDK step, or the AI SDK's twin of a
 * `struct.agent()` span): it carries its target's context, so children nest
 * under the target, and drops its own writes. For a twin, the prompt still
 * reaches the manual span as its preview.
 */
class FoldedSpan implements Span {
  private failed = false;

  constructor(
    private readonly target: Span,
    private readonly sdk: StructSDK,
    /** Set for the twin of a `struct.agent()` span, with the Struct context it started in. */
    private readonly twin?: { store: StructContext | undefined; onEnd: (failed: boolean, endTime?: TimeInput) => void }
  ) {}

  spanContext(): SpanContext {
    return this.target.spanContext();
  }
  setAttribute(key: string, value: AttributeValue): this {
    const sdk = this.sdk;
    const twin = this.twin;
    if (twin !== undefined && key === INPUT_MESSAGES && sdk.captureContent && typeof value === "string") {
      safe(
        () => {
          const messages = JSON.parse(value) as Array<{ role?: string; parts?: unknown[] }>;
          const lastUser = [...messages].reverse().find((m) => m.role === "user");
          if (lastUser && Array.isArray(lastUser.parts)) {
            const parts = lastUser.parts as Parameters<typeof propagateUserPromptToParent>[0];
            runWithStore(twin.store ?? {}, () => propagateUserPromptToParent(parts));
          }
        },
        "vercel_ai.twin_prompt",
        sdk.getInternalLogger()
      );
    }
    return this;
  }
  setAttributes(attributes: SpanAttributes): this {
    safe(
      () => {
        for (const [key, value] of Object.entries(attributes)) {
          if (value !== undefined) this.setAttribute(key, value);
        }
      },
      "vercel_ai.folded_set_attributes",
      this.sdk.getInternalLogger()
    );
    return this;
  }
  addEvent(): this {
    return this;
  }
  addLink(_link: Link): this {
    return this;
  }
  addLinks(_links: Link[]): this {
    return this;
  }
  setStatus(status: SpanStatus): this {
    if (status.code === SpanStatusCode.ERROR) this.failed = true;
    return this;
  }
  updateName(_name: string): this {
    return this;
  }
  end(endTime?: TimeInput): void {
    safe(() => this.twin?.onEnd(this.failed, endTime), "vercel_ai.twin_end", this.sdk.getInternalLogger());
  }
  isRecording(): boolean {
    return false;
  }
  recordException(_exception: Exception, _time?: TimeInput): void {}
}

/** An AI SDK span Struct emits, with Struct's content routing applied. */
class StructSpan implements Span {
  private ended = false;
  private errored = false;
  /** The AI SDK never reported this span's end, so nobody knows how it went. */
  private unreported = false;
  private errorType: string | undefined;
  private provider = "";
  private readonly content = new Map<string, string>();

  constructor(
    private readonly span: Span,
    private readonly kind: Kind,
    private readonly sdk: StructSDK,
    private readonly logger: Logger | undefined,
    /** The Struct context the span started in: the AI SDK may write later from another frame. */
    private readonly store: StructContext | undefined,
    private readonly errorClass: (exception: Exception) => string | undefined,
    private readonly aborting: () => boolean,
    private readonly onEnd: (failed: boolean, endTime?: TimeInput) => void
  ) {}

  spanContext(): SpanContext {
    return this.span.spanContext();
  }

  setAttribute(key: string, value: AttributeValue): this {
    safe(() => this.route(key, value), "vercel_ai.set_attribute", this.sdk.getInternalLogger());
    return this;
  }

  setAttributes(attributes: SpanAttributes): this {
    safe(
      () => {
        for (const [key, value] of Object.entries(attributes)) {
          if (value !== undefined) this.setAttribute(key, value);
        }
      },
      "vercel_ai.set_attributes",
      this.sdk.getInternalLogger()
    );
    return this;
  }

  private route(key: string, value: AttributeValue): void {
    // Usage lives on the inference spans, as in every other integration: the AI SDK's
    // agent span repeats the sum of its chats, and Struct's session totals add every span.
    if (this.kind === "agent" && key.startsWith("gen_ai.usage.")) return;
    if (key === "gen_ai.provider.name" && typeof value === "string") {
      this.provider = value;
      if (this.kind === "chat") stampProviderOnce(this.store?.agentSpan, value);
    }
    const keep = this.contentPolicy(key);
    if (keep === undefined) {
      this.span.setAttribute(key, value);
      return;
    }
    // The message events at end() need the chat's messages; nothing else does.
    const hold = this.logger !== undefined && this.kind === "chat" && MESSAGE_KEYS.has(key) && typeof value === "string";
    if (!keep && !hold) return;
    const bounded = boundContent(key, value);
    if (hold) this.content.set(key, String(bounded));
    if (keep) this.span.setAttribute(key, bounded);
  }

  /** Whether a content attribute stays on the span; undefined when the key is not content. */
  private contentPolicy(key: string): boolean | undefined {
    const sdk = this.sdk;
    switch (key) {
      case INPUT_MESSAGES:
        return this.kind === "agent" ? sdk.captureContent : sdk.emitSpanContent;
      case OUTPUT_MESSAGES:
      case SYSTEM_INSTRUCTIONS:
      case TOOL_DEFINITIONS:
        return sdk.emitSpanContent;
      case TOOL_ARGUMENTS:
      case TOOL_RESULT:
        return sdk.captureContent;
    }
    if (key.startsWith("ai.") && !AI_METADATA_KEYS.has(key)) return sdk.emitSpanContent;
    return undefined;
  }

  addEvent(name: string, attributesOrStartTime?: Attributes | TimeInput, startTime?: TimeInput): this {
    safe(
      () => {
        this.span.addEvent(name, attributesOrStartTime as Attributes, startTime);
      },
      "vercel_ai.add_event",
      this.sdk.getInternalLogger()
    );
    return this;
  }
  addLink(link: Link): this {
    safe(() => void this.span.addLink(link), "vercel_ai.add_link", this.sdk.getInternalLogger());
    return this;
  }
  addLinks(links: Link[]): this {
    safe(() => void this.span.addLinks(links), "vercel_ai.add_links", this.sdk.getInternalLogger());
    return this;
  }
  setStatus(status: SpanStatus): this {
    safe(
      () => {
        // The AI SDK describes an ERROR with the error's message, which can quote the prompt:
        // span text only with span content on.
        const typeOnly = status.code === SpanStatusCode.ERROR && !this.sdk.emitSpanContent;
        this.span.setStatus(typeOnly ? { code: status.code, message: this.errorType ?? "_OTHER" } : status);
        if (status.code === SpanStatusCode.ERROR) {
          this.errored = true;
          this.span.setAttribute("error.type", this.errorType ?? "_OTHER");
        }
      },
      "vercel_ai.set_status",
      this.sdk.getInternalLogger()
    );
    return this;
  }
  updateName(name: string): this {
    safe(() => void this.span.updateName(name), "vercel_ai.update_name", this.sdk.getInternalLogger());
    return this;
  }
  isRecording(): boolean {
    let recording = false;
    safe(() => {
      recording = this.span.isRecording();
    }, "vercel_ai.is_recording", this.sdk.getInternalLogger());
    return recording;
  }
  recordException(exception: Exception, time?: TimeInput): void {
    safe(
      () => {
        // The class name, like core and the other integrations: the AI SDK names its
        // errors `AI_APICallError` and so on, while the class is `APICallError`. The
        // recorded name is the fallback when no class is known.
        const named = typeof exception === "object" && exception !== null ? (exception as { name?: unknown }).name : undefined;
        const type = this.errorClass(exception) ?? named;
        if (typeof type === "string" && type) this.errorType = type;
        if (this.sdk.emitSpanContent) this.span.recordException(exception, time);
        else if (typeof type === "string" && type) this.span.addEvent("exception", { "exception.type": type }, time);
      },
      "vercel_ai.record_exception",
      this.sdk.getInternalLogger()
    );
  }

  /** Ends a span whose end the AI SDK doesn't report. */
  endUnreported(failed: boolean, endTime: TimeInput): void {
    if (failed) this.setStatus({ code: SpanStatusCode.ERROR });
    else this.unreported = true;
    this.end(endTime);
  }

  end(endTime?: TimeInput): void {
    if (this.ended) return;
    this.ended = true;
    if (this.kind === "chat" && this.logger !== undefined) {
      const logger = this.logger;
      safe(() => runWithStore(this.store ?? {}, () => this.emitEvents(logger)), "vercel_ai.events", this.sdk.getInternalLogger());
    }
    this.content.clear();
    // An aborted call is not a success: ERROR, like an aborted Anthropic stream.
    if (!this.errored && this.aborting()) {
      this.errorType = "AbortError";
      this.setStatus({ code: SpanStatusCode.ERROR, message: "aborted" });
    }
    // Struct's spans end OK on success, like the provider patches.
    if (!this.errored && !this.unreported) safe(() => void this.span.setStatus({ code: SpanStatusCode.OK }), "vercel_ai.ok", this.sdk.getInternalLogger());
    safe(() => this.onEnd(this.errored, endTime), "vercel_ai.on_end", this.sdk.getInternalLogger());
    safe(() => this.span.end(endTime), "vercel_ai.end", this.sdk.getInternalLogger());
  }

  private emitEvents(logger: Logger): void {
    let index = 0;
    const system = parseArray(this.content.get(SYSTEM_INSTRUCTIONS));
    if (system.length > 0) {
      emitMessageEvent({
        logger,
        role: "system",
        parts: system as never,
        eventName: ROLE_TO_EVENT_NAME.system,
        provider: this.provider,
        messageIndex: index++,
        span: this.span,
      });
    }
    for (const message of parseArray(this.content.get(INPUT_MESSAGES))) {
      const role = typeof (message as { role?: unknown }).role === "string" ? (message as { role: string }).role : "user";
      emitMessageEvent({
        logger,
        role,
        parts: ((message as { parts?: unknown }).parts ?? []) as never,
        eventName: ROLE_TO_EVENT_NAME[role] ?? `gen_ai.${role}.message`,
        provider: this.provider,
        messageIndex: index++,
        span: this.span,
      });
    }
    const output = parseArray(this.content.get(OUTPUT_MESSAGES))[0] as
      | { parts?: unknown; finish_reason?: unknown }
      | undefined;
    if (output !== undefined) {
      const raw = typeof output.finish_reason === "string" ? output.finish_reason : "";
      emitChoiceEvent({
        logger,
        parts: (output.parts ?? []) as never,
        finishReason: CHOICE_FINISH_REASONS[raw] ?? "stop",
        provider: this.provider,
        span: this.span,
      });
    }
  }
}

function parseArray(value: string | undefined): unknown[] {
  if (value === undefined) return [];
  try {
    const parsed: unknown = JSON.parse(value);
    return Array.isArray(parsed) ? parsed : [];
  } catch {
    return [];
  }
}

/**
 * Struct's limits for a content attribute; the AI SDK writes uncapped JSON.
 * Messages and system parts are cut per field (valid JSON), tool definitions
 * keep each tool's shape, and tool arguments and results are capped like
 * `struct.tool()`'s.
 */
function boundContent(key: string, value: AttributeValue): AttributeValue {
  if (Array.isArray(value)) {
    return value.map((item) => (typeof item === "string" ? truncateField(item) : item)) as AttributeValue;
  }
  if (typeof value !== "string") return value;
  switch (key) {
    case TOOL_DEFINITIONS:
      return fromJson(value, serializeToolDefinitions);
    case TOOL_ARGUMENTS:
    case TOOL_RESULT:
      return value.slice(0, TOOL_CONTENT_LIMIT);
    case INPUT_MESSAGES:
    case OUTPUT_MESSAGES:
    case SYSTEM_INSTRUCTIONS:
      return fromJson(value, (data) => truncateAndSerialize(data));
    default:
      return truncateField(value);
  }
}

function fromJson(value: string, serialize: (data: unknown) => string): string {
  let data: unknown;
  try {
    data = JSON.parse(value);
  } catch {
    return truncateField(value, MAX_CONTENT_SIZE);
  }
  return serialize(data);
}
