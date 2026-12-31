import {
  SpanKind,
  SpanStatusCode,
  context as otelContext,
  trace,
  type Span,
  type Tracer,
} from "@opentelemetry/api";
import type { Logger } from "@opentelemetry/api-logs";

import {
  ensurePendingToolCallsSlot,
  getAgentSpan,
  getSessionId,
  propagateProviderToParent,
  isGenAiSuppressed,
  pushPendingToolCalls,
  runWithContext,
  runWithStore,
  snapshotStore,
} from "../context.js";

function childParentContext() {
  const agentSpan = getAgentSpan();
  return agentSpan
    ? trace.setSpan(otelContext.active(), agentSpan)
    : otelContext.active();
}
import { defaultInternalLogger, safe, type InternalLogger, type StructSDK } from "../core.js";
import {
  detectProviderFromResource,
  isBedrockHost,
  isSnowflakeHost,
  isVertexHost,
  recordSpanError,
  type ProviderClassNameRule,
  type ProviderHostRule,
} from "../genai-content.js";
import {
  emitAnthropicChoiceEvent,
  emitAnthropicMessageEvents,
} from "../events.js";
import { propagateUserPromptToParent as sharedPropagateUserPromptToParent } from "../genai-content.js";
import { instrumentCall } from "../instrument.js";
import { observeAnswer, type AnswerObserver } from "../observe-answer.js";
import { loadCopies, loadOptionalCopies } from "./load.js";
import { createOwnershipSlot } from "./shared-ownership.js";
import { followStream, readIn, settle, standIn } from "./stream-reader.js";
import { getSharedRegistry } from "./weak-registry.js";
import {
  GEN_AI,
  STRUCT,
} from "../semconv.js";
import {
  iterToolUses,
  lastUserMessageParts,
  safeJsonForTool,
  toInputMessages,
  toOutputMessages,
  toSystemInstructions,
} from "./anthropic-content.js";
import {
  setAnthropicUsage,
  updateUsage,
  type AnthropicUsage,
} from "./anthropic-usage.js";

const STRUCT_WRAPPED = Symbol.for("struct.wrapped");
const STRUCT_ORIGINAL = Symbol.for("struct.original");

interface WrappableMethod {
  [STRUCT_WRAPPED]?: true;
  [STRUCT_ORIGINAL]?: Function;
}

interface PatchContext {
  tracer: Tracer;
  sdk: StructSDK;
  logger: Logger | undefined;
}

const patchSlot = createOwnershipSlot<PatchContext>("anthropic");

const activePatchCtx = {
  get value(): PatchContext | undefined {
    return patchSlot.get();
  },
  set value(ctx: PatchContext | undefined) {
    patchSlot.set(ctx);
  },
};

interface CreateParams {
  model?: string;
  max_tokens?: number;
  temperature?: number;
  top_p?: number;
  top_k?: number;
  stop_sequences?: string[];
  messages?: unknown[];
  system?: unknown;
  tools?: unknown[];
  stream?: boolean;
}

interface ResponseMessage {
  id?: string;
  model?: string;
  stop_reason?: string | null;
  content?: unknown;
  usage?: AnthropicUsage;
}

function setActiveContext(sdk: StructSDK): void {
  activePatchCtx.value = {
    tracer: sdk.getTracer("struct-sdk-anthropic"),
    sdk,
    logger: sdk.emitEvents ? sdk.getLogger("struct-sdk-anthropic") : undefined,
  };
}

/** Patch one already-loaded `@anthropic-ai/*` module copy synchronously. */
export function patchCopy(sdk: StructSDK, anthropicMod: unknown): boolean {
  const classes = collectMessagesClasses(anthropicMod);
  if (classes.length === 0) return false;
  setActiveContext(sdk);
  if ((typeof anthropicMod === "object" || typeof anthropicMod === "function") && anthropicMod !== null) {
    getSharedRegistry<object>("anthropic").add(anthropicMod as object);
  }
  const patchedProtos = getSharedRegistry<Record<string, unknown>>("anthropic:patchedProtos");
  let wrappedAny = false;
  for (const cls of classes) {
    patchedProtos.add(cls.prototype);
    try {
      wrapMethod(cls.prototype, "create", wrapCreate);
      wrappedAny = true;
    } catch {
      /* frozen or non-writable create — skip without throwing */
    }
    try {
      wrapMethod(cls.prototype, "stream", wrapStream);
      wrappedAny = true;
    } catch {
      /* frozen or non-writable stream — skip without throwing */
    }
    safe(() => wrapThreads(cls.prototype), "anthropic.wrap_threads", defaultInternalLogger);
  }
  return wrappedAny;
}

/** Rebind any previously patched Anthropic copies or live patched prototypes to a newly initialized SDK without importing. */
export function rebind(sdk: StructSDK): boolean {
  const copies = getSharedRegistry<object>("anthropic").values();
  const hasLiveProtos = getSharedRegistry<Record<string, unknown>>("anthropic:patchedProtos").hasAny();
  if (copies.length === 0 && !hasLiveProtos) return false;
  setActiveContext(sdk);
  let patched = hasLiveProtos;
  for (const anthropicMod of copies) {
    if (patchCopy(sdk, anthropicMod)) patched = true;
  }
  return patched;
}

/**
 * Deactivate active Anthropic instrumentation. When `owner` is supplied (on shutdown),
 * only deactivates if `owner` is still the active SDK so another active SDK is untouched.
 */
export function deactivate(owner?: StructSDK): void {
  if (owner === undefined || activePatchCtx.value?.sdk === owner) {
    activePatchCtx.value = undefined;
  }
}

export async function patch(sdk: StructSDK): Promise<void> {
  // Every copy the app can call: in a CommonJS app, `require("@anthropic-ai/sdk")` is a
  // different copy from the one `import()` loads.
  const copies = await loadCopies("@anthropic-ai/sdk");
  setActiveContext(sdk);

  for (const anthropicMod of copies) {
    patchCopy(sdk, anthropicMod);
  }

  // Best-effort: also patch bedrock + vertex packages if installed.
  await tryPatchCompanion(sdk, "@anthropic-ai/bedrock-sdk");
  await tryPatchCompanion(sdk, "@anthropic-ai/vertex-sdk");
}

export async function unpatch(): Promise<void> {
  activePatchCtx.value = undefined;
  const patchedProtos = getSharedRegistry<Record<string, unknown>>("anthropic:patchedProtos");
  for (const proto of patchedProtos.values()) {
    try {
      for (const name of WRAPPED_METHODS) restoreMethod(proto, name);
    } catch {
      /* frozen prototype */
    }
  }
  patchedProtos.clear();
}

function collectMessagesClasses(
  copy: unknown
): Array<{ prototype: Record<string, unknown> }> {
  const classes: Array<{ prototype: Record<string, unknown> }> = [];
  if ((typeof copy !== "object" && typeof copy !== "function") || copy === null) return classes;
  const mod = copy as Record<string, unknown>;
  // An ESM namespace or CommonJS exports object, or a CommonJS `module.exports = Anthropic`.
  const Anthropic =
    (mod as { default?: unknown }).default ?? mod.Anthropic ?? (typeof copy === "function" ? copy : undefined);
  if (typeof Anthropic === "function") {
    const ctor = Anthropic as { Messages?: Function; Beta?: { Messages?: Function } };
    if (typeof ctor.Messages === "function") {
      classes.push(ctor.Messages as unknown as { prototype: Record<string, unknown> });
    }
    if (ctor.Beta && typeof ctor.Beta.Messages === "function") {
      classes.push(ctor.Beta.Messages as unknown as { prototype: Record<string, unknown> });
    }
  }
  return classes;
}

async function tryPatchCompanion(sdk: StructSDK, moduleName: string): Promise<void> {
  try {
    for (const mod of await loadOptionalCopies(moduleName)) {
      patchCopy(sdk, mod);
    }
  } catch {
    /* not installed */
  }
}

const WRAPPED_METHODS = ["create", "stream", "thread", "_toolRunnerThread", "_stream", "fromSSEResponse"] as const;

function wrapMethod(
  owner: Record<string, unknown>,
  methodName: (typeof WRAPPED_METHODS)[number],
  wrap: (original: any) => Function
): void {
  const original = owner[methodName] as unknown;
  if (typeof original !== "function") return;
  const existing = original as WrappableMethod;
  if (existing[STRUCT_WRAPPED]) return;

  const wrapper = wrap(original);

  (wrapper as WrappableMethod)[STRUCT_WRAPPED] = true;
  (wrapper as WrappableMethod)[STRUCT_ORIGINAL] = original as Function;

  owner[methodName] = wrapper;
  getSharedRegistry<Record<string, unknown>>("anthropic:patchedProtos").add(owner);
}

function restoreMethod(proto: Record<string, unknown>, methodName: string): void {
  const current = proto[methodName] as WrappableMethod | undefined;
  if (current && current[STRUCT_WRAPPED] && current[STRUCT_ORIGINAL]) {
    proto[methodName] = current[STRUCT_ORIGINAL];
  }
}

type CreateMethod = (this: unknown, params: CreateParams, opts?: unknown) => unknown;
type StreamMethod = (this: unknown, params: CreateParams, opts?: unknown) => unknown;

// Exact client class names per platform (prototype chain covers subclasses)
// and official endpoint host shapes only — a generic cloud host (API-gateway,
// storage, arbitrary *.amazonaws.com/*.googleapis.com proxies) is NOT
// platform routing and must stay on the fallback. Parity: python anthropic.py.
const CLASS_NAME_RULES: readonly ProviderClassNameRule[] = [
  // Mantle flavor extends BaseMantleClient, NOT the plain Bedrock base, so it
  // needs its own names; default endpoint bedrock-mantle.{region}.api.aws.
  [
    new Set([
      "AnthropicBedrock",
      "BaseAnthropicBedrock",
      "AnthropicBedrockMantle",
      "BaseMantleClient",
    ]),
    "aws.bedrock",
  ],
  [new Set(["AnthropicVertex", "BaseAnthropicVertex"]), "gcp.vertex_ai"],
];

// Vendors that serve an ANTHROPIC-compatible Messages surface on their own
// host; without these the call is attributed to first-party "anthropic", which
// is wrong for both the platform breakdown and lifecycle dates. Exact host
// match, so a lookalike still falls back. From Baseten's own docs, 2026-11-16,
// verbatim: "Set the Anthropic SDK's base URL to https://inference.baseten.co"
// — the same host openai.ts maps for its Model APIs.
// Parity: python anthropic.py's _ANTHROPIC_COMPATIBLE_HOSTS.
const ANTHROPIC_COMPATIBLE_HOSTS: ReadonlyMap<string, string> = new Map([
  ["inference.baseten.co", "baseten"],
  // ---- added 2026-11-17, row-for-row with python anthropic.py -----------
  // REGISTRY values: these vendors serve the Messages API on their own
  // first-party host, so the call is the VENDOR's, not Anthropic's.
  //   DeepSeek, verbatim: "the base_url being https://api.deepseek.com/anthropic".
  ["api.deepseek.com", "deepseek"],
  //   Moonshot (Kimi), verbatim: "ANTHROPIC_BASE_URL":
  //   "https://api.moonshot.ai/anthropic".
  //   api.moonshot.cn ADDED 2026-11-29: this comment used to say the .cn
  //   platform "documents no Anthropic surface today", and that is no longer
  //   true. platform.moonshot.cn/docs/api/overview prints, verbatim:
  //     Anthropic Messages | https://api.moonshot.cn/anthropic | /messages |
  //     Anthropic 官方 SDK、Claude Code 等工具
  //   Until this entry those calls were attributed to `anthropic`.
  ["api.moonshot.ai", "moonshot_ai"],
  ["api.moonshot.cn", "moonshot_ai"],
  // Open-enum EXTENSION: MiniMax calls its Anthropic-compatible endpoint the
  // "recommended" one, verbatim "https://api.minimax.io/anthropic"; its China
  // platform serves the same product on api.minimax.cn.
  ["api.minimax.io", "minimax"],
  ["api.minimax.cn", "minimax"],
  // openai.ts already maps each of these hosts to its vendor, so without an
  // entry here an Anthropic-SDK call to the same host was reported as
  // "anthropic". Each vendor documents the host as an Anthropic base URL:
  //   Together, docs.together.ai/docs/inference/messages-api: "Together AI
  //   implements the Anthropic Messages API at `POST /v1/messages`", with
  //   baseURL: "https://api.together.ai".
  //   Novita, docs.novita.ai/guides/llm-anthropic-compatibility:
  //   ANTHROPIC_BASE_URL="https://api.novita.ai/anthropic".
  //   AI/ML API, docs.aimlapi.com/integrations/claude-code:
  //   ANTHROPIC_BASE_URL=https://api.aimlapi.com.
  //   Ollama Cloud, docs.ollama.com/integrations/claude-code:
  //   ANTHROPIC_BASE_URL=https://ollama.com. Local Ollama uses
  //   http://localhost:11434, a loopback host that names no platform, so it
  //   stays "anthropic".
  ["api.together.ai", "together"],
  ["api.novita.ai", "novita"],
  ["api.aimlapi.com", "aimlapi"],
  ["ollama.com", "ollama"],
]);

const HOST_RULES: readonly ProviderHostRule[] = [
  [isBedrockHost, "aws.bedrock"],
  [isVertexHost, "gcp.vertex_ai"],
  [isSnowflakeHost, "snowflake"],
  // One (predicate, provider) entry per fixed vendor host — the detector
  // returns the first matching rule's value.
  ...[...ANTHROPIC_COMPATIBLE_HOSTS].map(
    ([vendorHost, provider]): ProviderHostRule => [
      (host: string) => host === vendorHost,
      provider,
    ]
  ),
];

function detectProvider(resource: unknown): string {
  return detectProviderFromResource(
    resource,
    CLASS_NAME_RULES,
    HOST_RULES,
    "anthropic"
  );
}

/** @internal */
export const _detectProviderForTest = detectProvider;
/** @internal */
export const _setChatRequestAttrsForTest = (
  span: Span,
  params: CreateParams | undefined,
  sdk: StructSDK,
  logger: Logger | undefined,
  provider?: string
): void => setChatRequestAttrs(span, params, sdk, logger, provider);

export function wrapCreate(original: CreateMethod): CreateMethod {
  return function wrappedCreate(
    this: unknown,
    params: CreateParams,
    _opts?: unknown
  ): unknown {
    const patchCtx = activePatchCtx.value;
    if (!patchCtx) {
      return (original as Function).apply(this, arguments);
    }
    // CLASS RULE: detection => propagation, immediately and on EVERY path
    // (see openai.ts). Guarded; write-once makes repeats harmless.
    const provider = detectProvider(this);
    propagateProviderToParent(provider);
    if (isGenAiSuppressed()) {
      // A framework layer owns this chat span — run the call, emit no span.
      return (original as Function).apply(this, arguments);
    }
    // Preflight reads touch CALLER-owned `params` — a Proxy / lazy request
    // object can have throwing getters; a throw here would prevent the API
    // call. Degrade: exactly one plain, uninstrumented original.call.
    let streaming = false;
    let model = "unknown";
    try {
      streaming = !!(params && params.stream === true);
      model = params?.model ?? "unknown";
    } catch {
      return (original as Function).apply(this, arguments);
    }
    // If params.stream is true, Messages.create delegates to the streaming path.
    // We still need to instrument the returned stream like we do in messages.stream.
    if (streaming) {
      return (wrapStream(original as StreamMethod) as Function).apply(this, arguments);
    }

    const { tracer, sdk, logger } = patchCtx;

    // All host-boundary safety lives in the shared instrumentCall harness: the
    // host call runs exactly once, nothing host-controllable wraps it, and every
    // telemetry side-effect degrades via safe(). Log-record→span linkage is
    // carried by the explicit span passed to the emitters, so no
    // `otelContext.with(...)` is needed around the call.
    return instrumentCall(() => (original as Function).apply(this, arguments), {
      tracer,
      spanName: `chat ${model}`,
      spanKind: SpanKind.CLIENT,
      parentContext: childParentContext,
      sitePrefix: "anthropic.create",
      internalLogger: sdk.getInternalLogger(),
      onStart: (span) => setChatRequestAttrs(span, params, sdk, logger, provider),
      onSuccess: (span, result) =>
        setChatResponseAttrs(span, sdk, result as ResponseMessage, logger, provider),
      onError: (span, err) => recordSpanError(span, err, sdk.emitSpanContent),
    });
  };
}

/** What ends a streamed call when the app leaves its loop, by the abort signal the call was made with. */
const onLeaving = new WeakMap<object, () => void>();

/**
 * Message threads, and the tool runner that uses them, read the stream of `create()` and give the app
 * another one. When the app leaves its loop over that, the package aborts the request, as it does when
 * the app cancels. Only the app's stream tells the two apart. It passes its abort signal to `create()`.
 */
function wrapThreads(proto: Record<string, unknown>): void {
  const wrapMaker = (threadOf: (made: any) => object) => (original: Function) =>
    function (this: unknown, ...args: unknown[]): unknown {
      const made = Reflect.apply(original, this, args);
      const wrap = () => wrapMethod(Object.getPrototypeOf(threadOf(made)), "_stream", wrapHelperStream);
      safe(wrap, "anthropic.wrap_thread", defaultInternalLogger);
      return made;
    };
  wrapMethod(proto, "thread", wrapMaker((made) => made));
  wrapMethod(proto, "_toolRunnerThread", wrapMaker((made) => made.thread));
}

function wrapHelperStream(original: Function): Function {
  return function (this: unknown, stream: any, ...rest: unknown[]): unknown {
    const onLeave = () => {
      const { signal } = stream.controller;
      if (!signal.aborted) onLeaving.get(signal)?.();
    };
    observeLeaving(stream, onLeave, defaultInternalLogger);
    return Reflect.apply(original, this, [stream, ...rest]);
  };
}

/** What to do with the stream that the package makes from a response. */
type HelperObserver = Pick<AnswerObserver, "parsed" | "failed">;
const awaitedStreams = new WeakMap<object, HelperObserver>();

/**
 * Observes the stream that a helper makes from the response in `props`.
 *
 * The package makes every stream with one method of its stream class. The client doesn't lead to that
 * class, so take it from a stream of this same response, which nobody reads.
 */
async function onStreamMade(
  request: any,
  client: unknown,
  props: any,
  observer: HelperObserver
): Promise<void> {
  const unread = await request.parseResponse(client, props);
  if (typeof unread.constructor.fromSSEResponse !== "function") throw new TypeError("no fromSSEResponse()");
  wrapMethod(unread.constructor, "fromSSEResponse", wrapFromResponse);
  awaitedStreams.set(props.response, observer);
}

function wrapFromResponse(original: Function): Function {
  return function (this: unknown, response: object, ...rest: unknown[]): unknown {
    const observer = awaitedStreams.get(response);
    if (!observer) return Reflect.apply(original, this, [response, ...rest]);
    awaitedStreams.delete(response);
    let stream: unknown;
    try {
      stream = Reflect.apply(original, this, [response, ...rest]);
    } catch (err) {
      observer.failed(err);
      throw err;
    }
    observer.parsed(stream);
    return stream;
  };
}

// Leaving the loop makes MessageStream abort its own request, so `onLeave`
// runs before it does. Otherwise that abort would be taken for a failure.
function observeLeaving(
  target: { [Symbol.asyncIterator]?: () => AsyncIterator<unknown> },
  onLeave: () => void,
  logger: InternalLogger
): void {
  const guarded = (step: () => void) => safe(step, "anthropic.stream.observe_leaving", logger);
  guarded(() => {
    const iterate = target[Symbol.asyncIterator]?.bind(target);
    if (!iterate) return;
    target[Symbol.asyncIterator] = () => {
      const inner = iterate();
      guarded(() => {
        const leave = inner.return?.bind(inner);
        if (!leave) return;
        inner.return = (value?: unknown) => {
          guarded(onLeave);
          return leave(value);
        };
      });
      return inner;
    };
  });
}

type Reader = AsyncIterator<unknown>;
type StreamRead = ReturnType<Reader["next"]>;

function readersFor(methods: {
  next(reader: Reader, ...args: [] | [unknown]): StreamRead;
  return(reader: Reader, value?: unknown): StreamRead;
  throw(reader: Reader, error?: unknown): StreamRead;
}) {
  let call: typeof methods | undefined = methods;
  const follow = (reader: Reader) =>
    standIn(reader, (inner) => ({
      next: (...args) => call ? call.next(inner, ...args) : inner.next(...args),
      return: (value) => {
        if (call) return call.return(inner, value);
        return inner.return ? inner.return(value) : Promise.resolve({ done: true, value });
      },
      throw: (error) => {
        if (call) return call.throw(inner, error);
        return inner.throw ? inner.throw(error) : Promise.reject(error);
      },
    }));
  const release = () => { call = undefined; };
  return { follow, release };
}

export function wrapStream(original: StreamMethod): StreamMethod {
  return function wrappedStream(
    this: unknown,
    params: CreateParams,
    _opts?: unknown
  ): unknown {
    const patchCtx = activePatchCtx.value;
    if (!patchCtx) {
      return (original as Function).apply(this, arguments);
    }
    // CLASS RULE: detection => propagation, immediately and on EVERY path —
    // when suppressed (langchain owns the span), the raw client here is the
    // only layer that can detect the real platform for the agent span.
    const streamProvider = detectProvider(this);
    propagateProviderToParent(streamProvider);
    if (isGenAiSuppressed()) {
      // A framework layer owns this chat span — run the call, emit no span.
      return (original as Function).apply(this, arguments);
    }
    const { tracer, sdk, logger } = patchCtx;
    const internalLogger = sdk.getInternalLogger();
    // Preflight read of CALLER-owned params — a throwing `model` getter must
    // degrade to one plain uninstrumented call, never block the stream.
    let model = "unknown";
    try {
      model = params?.model ?? "unknown";
    } catch {
      return (original as Function).apply(this, arguments);
    }

    // Span creation itself can fail. If it does, fall through to calling
    // `original` directly so the user's stream call always runs. Mirrors
    // the Python `_wrap_stream` fall-through pattern.
    let span: Span | undefined;
    let ctx: ReturnType<typeof trace.setSpan> | undefined;
    safe(
      () => {
        const parentCtx = childParentContext();
        span = tracer.startSpan(
          `chat ${model}`,
          { kind: SpanKind.CLIENT },
          parentCtx
        );
        ctx = trace.setSpan(parentCtx, span);
      },
      "anthropic.stream.start_span",
      internalLogger
    );

    if (!span || !ctx) {
      return (original as Function).apply(this, arguments);
    }

    const liveSpan: Span = span;
    const liveCtx = ctx;
    const storeSnapshot = snapshotStore();

    // What Anthropic has reported so far, recorded however the stream ends.
    const usage: AnthropicUsage = {};
    let fallbackModel: string | undefined;
    const readEvent = (event: {
      message?: { usage?: AnthropicUsage };
      usage?: AnthropicUsage;
      content_block?: { type?: string; to?: { model?: string } };
    }): void => {
      updateUsage(usage, event?.message?.usage ?? event?.usage);
      // Another model takes over here. message_start named the one that declined.
      if (event?.content_block?.type === "fallback") {
        fallbackModel = event.content_block.to?.model ?? fallbackModel;
      }
    };
    /** Takes the call off its stream, and off the stream's signal. Other calls may get that stream. */
    const letGo: Array<() => void> = [];
    let finalized = false;
    const finalize = (
      result: ResponseMessage | undefined,
      err: unknown,
      endTime?: number
    ) => {
      if (finalized) return;
      finalized = true;
      for (const step of letGo) safe(step, "anthropic.stream.let_go", internalLogger);
      runWithStore(storeSnapshot, () => {
        if (err) {
          if (Object.keys(usage).length > 0) {
            safe(
              () => setAnthropicUsage(liveSpan, usage),
              "anthropic.stream.set_usage",
              internalLogger
            );
          }
          safe(
            () => recordSpanError(liveSpan, err, sdk.emitSpanContent),
            "anthropic.stream.record_error",
            internalLogger
          );
        } else if (result) {
          safe(
            () =>
              otelContext.with(liveCtx, () =>
                setChatResponseAttrs(
                  liveSpan,
                  sdk,
                  {
                    ...result,
                    model: fallbackModel ?? result.model,
                    usage: result.usage && { ...result.usage, ...usage },
                  },
                  logger,
                  streamProvider
                )
              ),
            "anthropic.stream.set_response_attrs",
            internalLogger
          );
          safe(
            () => liveSpan.setStatus({ code: SpanStatusCode.OK }),
            "anthropic.stream.set_ok_status",
            internalLogger
          );
        } else {
          safe(
            () => liveSpan.setStatus({ code: SpanStatusCode.OK }),
            "anthropic.stream.set_ok_status",
            internalLogger
          );
        }
        safe(
          () => liveSpan.end(endTime),
          "anthropic.stream.span_end",
          internalLogger
        );
      });
    };

    // Enter the span's context BEFORE request-side log emission so logs
    // link back to the chat span via TraceId. Same rationale as wrapCreate.
    // @anthropic-ai/sdk's `stream()` returns a MessageStream synchronously,
    // but `messages.create({stream:true})` (delegated here from wrapCreate)
    // returns an APIPromise-like thenable resolving to a raw event Stream —
    // both shapes are handled below.
    //
    // Suppress nested instrumentation: the real `Messages.prototype.stream()`
    // (`original` here) internally calls `MessageStream.createMessage`, whose
    // executor synchronously invokes `messages.create({ ...params, stream:
    // true }, ...)` — on the SAME patched `Messages` prototype — before its
    // first `await` yields control. That resolves to our `wrapCreate`
    // wrapper, which would otherwise see `params.stream === true` and
    // re-delegate to a brand-new `wrapStream(original)`, instrumenting the
    // same underlying raw stream a second time (2 chat spans, same
    // gen_ai.response.id). `runWithContext({ suppressGenAi: true }, ...)`
    // scopes an ALS store patch around exactly this synchronous call (plus
    // any promise chain it kicks off internally, since AsyncLocalStorage
    // propagates into `.then` continuations created within the `run()`
    // callback) — `wrapCreate` checks `isGenAiSuppressed()` before its
    // `stream === true` branch and, when suppressed, falls through to
    // calling the TRUE raw `create` directly (no span, no re-wrap). This
    // must NOT leak into user code: the store patch is popped the instant
    // `original.call(...)` returns (it returns the MessageStream
    // synchronously), so by the time control returns to the caller of
    // `.stream()`, suppression is already off again — user code that later
    // iterates the stream, or that itself calls `messages.create`/`.stream`,
    // runs with a clean (unsuppressed) ALS store.
    let stream: unknown;
    try {
      safe(
        () => setChatRequestAttrs(liveSpan, params, sdk, logger, streamProvider),
        "anthropic.stream.set_request_attrs",
        internalLogger
      );
      // `suppressGenAi` is ALS-based (`als.run`), NOT host-controllable, so it
      // may wrap the original stream call. We deliberately do NOT wrap it in
      // `otelContext.with(liveCtx, ...)`: a customer's global ContextManager
      // could throw there and block the stream (host-fault). Log-record→span
      // linkage is carried by the explicit span passed inside
      // setChatRequestAttrs, not by ambient context.
      stream = runWithContext({ suppressGenAi: true }, () =>
        (original as Function).apply(this, arguments)
      );
    } catch (err) {
      // Sync throw from the original call would otherwise leak the span —
      // no stream/promise is ever produced to drive finalize() below.
      finalize(undefined, err);
      throw err;
    }

    // The entire branch-dispatch region below — reading `ee.on`/`.then`/
    // `Symbol.asyncIterator`, registering `.on(...)` listeners, invoking
    // `.then(...)`, and calling `instrumentSyncIterable` — runs SYNCHRONOUSLY
    // on the success path of the customer's `.stream()`/`.create()` call, and
    // was previously unguarded (round-4 only hardened the ASYNC observer
    // callbacks registered inside it, e.g. the onFulfilled/onRejected
    // handlers below). A hostile/broken stream-like object — a throwing
    // `.on`/`.then`/`Symbol.asyncIterator` getter, or a `.on()` registration
    // call that itself throws — would throw synchronously OUT of the
    // customer's call. Wrap the whole dispatch in try/catch so a successful
    // request never becomes a hard failure purely because OUR observer
    // wiring couldn't attach: degrade to no telemetry and hand back the
    // ORIGINAL stream object unchanged.
    try {
      const ee = stream as unknown as {
        on?: (event: string, cb: (arg?: unknown, snapshot?: unknown) => void) => unknown;
        then?: (
          onFulfilled: (v: unknown) => unknown,
          onRejected: (e: unknown) => unknown
        ) => unknown;
        controller?: { signal?: AbortSignal };
        [Symbol.asyncIterator]?: () => AsyncIterator<unknown>;
      };

      // Emitter path wins first — a real MessageStream (`.on`) is never
      // thenable, but check `.on` before `.then` defensively in case some
      // future stream shape exposes both.
      if (ee && typeof ee.on === "function") {
        let soFar: ResponseMessage | undefined;
        ee.on("streamEvent", (event: unknown, snapshot: unknown) => {
          soFar = snapshot as ResponseMessage;
          safe(
            () => readEvent(event as Parameters<typeof readEvent>[0]),
            "anthropic.stream.read_event",
            internalLogger
          );
        });
        const onLeave = () => {
          // An abort the caller asked for is still an abort.
          if (!ee.controller?.signal?.aborted) finalize(soFar, undefined);
        };
        observeLeaving(ee, onLeave, internalLogger);
        ee.on("finalMessage", (msg: unknown) => {
          finalize(msg as ResponseMessage, undefined);
        });
        ee.on("error", (err: unknown) => {
          finalize(undefined, err);
        });
        // Abort fires before "end" on an aborted stream — without this
        // listener the "end" handler below finalizes with OK status even
        // though the request was aborted. `finalized` makes the subsequent
        // "end" a no-op.
        ee.on("abort", (err: unknown) => {
          finalize(undefined, err ?? new Error("aborted"));
        });
        // If the stream is created and never iterated / finalized, at least
        // don't hang on test exit — "end" fires after iteration completes.
        ee.on("end", () => {
          // Only fires if no finalMessage / error / abort fired first (rare
          // path for a healthy, fully-drained stream).
          finalize(undefined, undefined);
        });
      } else if (ee && typeof ee.then === "function") {
        // `create({stream:true})` shape: an APIPromise-like thenable that
        // resolves to a raw event Stream (no `.on`, no synchronous
        // asyncIterator until resolved). Observe the resolution to instrument
        // the resolved Stream BY MUTATION, but return the ORIGINAL thenable —
        // Anthropic's APIPromise exposes methods like `.withResponse()` /
        // `.asResponse()` that a native `Promise.resolve(...).then(...)` would
        // strip, breaking customer code only when instrumentation is enabled.
        // Our observer runs before the caller's own continuation, so
        // instrumentRawStream mutates the same resolved object the caller
        // receives, before they iterate it.
        observeAnswer(
          stream,
          {
            parsed: (raw, byHelper) => {
              // instrumentRawStream can itself throw at points outside its OWN
              // internal try/catch (e.g. a hostile `Symbol.asyncIterator`
              // getter, read before that internal guard). An uncaught throw
              // here becomes an unhandled rejection, even though the
              // customer's request succeeded. Degrade: end the span with no
              // telemetry and swallow.
              try {
                instrumentRawStream(raw, byHelper);
              } catch {
                finalize(undefined, undefined);
              }
            },
            // The caller reads the raw response body itself, so the stream's
            // end is out of sight: the span ends where the response arrived.
            unseen: (endTime) => finalize(undefined, undefined, endTime),
            failed: (err) => finalize(undefined, err),
            streamedByHelper: onStreamMade.bind(undefined, stream, (this as { _client?: unknown } | undefined)?._client),
          },
          "anthropic.stream",
          internalLogger
        );
        return stream;
      } else if (ee && typeof ee[Symbol.asyncIterator] === "function") {
        // Wrap the async iterator so each .next() runs inside the captured
        // ALS store.
        instrumentSyncIterable(ee);
      }

      return stream;
    } catch {
      finalize(undefined, undefined);
      return stream;
    }

    function instrumentRawStream(raw: unknown, byHelper = false): unknown {
      const it = raw as {
        [Symbol.asyncIterator]?: () => AsyncIterator<unknown>;
      };
      if (!it || typeof it[Symbol.asyncIterator] !== "function") {
        finalize(undefined, undefined); // not iterable — end the span rather than leak it
        return raw;
      }
      // A raw stream that is awaited but never iterated would otherwise leak
      // its span — finalize() only fires through the iterator hooks below.
      // Anthropic's Stream carries an AbortController; close the span if the
      // request is aborted before/without iteration. Residual (documented,
      // accepted): a stream awaited, never iterated, AND never aborted stays
      // open until process exit — no lifecycle signal exists to close it.
      //
      // This whole section reads a `controller` getter and calls
      // `addEventListener` on whatever object the SDK (or a hostile/broken
      // caller-supplied stand-in) hands us — both are fallible and, unlike
      // the `Symbol.asyncIterator` assignment below, were previously
      // unguarded. Wrap it so a throwing getter degrades to "no abort-driven
      // finalize wiring" rather than aborting instrumentRawStream entirely
      // (which would also skip the Symbol.asyncIterator instrumentation
      // below and lose the whole stream's telemetry, not just the abort
      // hook). The caller (the observer's onFulfilled, or the synchronous
      // `.on()`/asyncIterator paths in wrapStream) also guards its own call
      // to instrumentRawStream, so this is defense-in-depth, not the only
      // guard.
      //
      // Anthropic's Stream also aborts its own request whenever its iterator
      // stops before the last event: when the caller leaves the loop, and when
      // reading fails. So an abort during an iterator call says nothing by
      // itself. How that call settles does.
      let iteratorCalls = 0;
      let abortReason: unknown;
      try {
        const ctrl = (raw as { controller?: { signal?: AbortSignal } }).controller;
        const sig = ctrl?.signal;
        if (sig) {
          const onAbort = () => {
            abortReason = new Error("aborted");
            const readReason = () => {
              abortReason = (sig as { reason?: unknown }).reason ?? abortReason;
            };
            safe(readReason, "anthropic.stream.abort_reason", internalLogger);
            if (iteratorCalls === 0) finalize(undefined, abortReason);
          };
          if (sig.aborted) onAbort();
          else sig.addEventListener("abort", onAbort, { once: true });
          letGo.push(() => sig.removeEventListener("abort", onAbort));
        }
      } catch {
        // Swallow — no abort-driven finalize wiring for this stream, but
        // fall through to installing the Symbol.asyncIterator override
        // below so normal iteration still drives accumulate()/finalize().
      }
      const acc: {
        id?: string;
        model?: string;
        stopReason?: string;
      } = {};
      if (finalized) return raw; // aborted before the app got the stream
      const signal = byHelper && (_opts as { signal?: AbortSignal } | undefined)?.signal;
      if (signal) {
        const left = () => finalize(accToResponseMessage(acc), undefined);
        onLeaving.set(signal, left);
        letGo.push(() => onLeaving.get(signal) === left && onLeaving.delete(signal));
      }
      try {
        const { follow, release } = readersFor(
          {
            next: (inner, ...args) =>
              runWithStore(storeSnapshot, () => {
                iteratorCalls++;
                return settle(
                  () => inner.next(...args),
                  (res) => {
                    iteratorCalls--;
                    // accumulate()/accToResponseMessage() inspect provider-owned
                    // values (a proxy getter can throw; accToResponseMessage
                    // JSON.parses input_json_delta, which may be malformed). A
                    // successfully yielded item must NEVER become a rejected
                    // next(): on any instrumentation failure, degrade telemetry
                    // (finalize with no result) and return the original res.
                    try {
                      if (!res.done) accumulate(acc, res.value);
                      if (abortReason !== undefined) finalize(undefined, abortReason);
                      else if (res.done) finalize(accToResponseMessage(acc), undefined);
                    } catch {
                      finalize(undefined, undefined);
                    }
                    return res;
                  },
                  (err) => {
                    iteratorCalls--;
                    finalize(undefined, err);
                    throw err;
                  }
                );
              }),
            return: (inner, v) =>
              runWithStore(storeSnapshot, () => {
                // Settle the inner iterator's cleanup BEFORE finalizing, so a
                // cleanup rejection is recorded as ERROR rather than the span
                // being closed OK while the caller receives a rejection.
                iteratorCalls++;
                return settle(
                  () => (inner.return ? inner.return(v) : Promise.resolve({ value: v, done: true as const })),
                  (res) => {
                    let message: ResponseMessage | undefined;
                    const assemble = () => {
                      message = accToResponseMessage(acc);
                    };
                    safe(assemble, "anthropic.stream.assemble", internalLogger);
                    finalize(message, undefined); // early break — close OK
                    return res;
                  },
                  (err) => {
                    finalize(undefined, err); // cleanup rejected — record ERROR
                    throw err; // propagate the original rejection unchanged
                  }
                );
              }),
            throw: (inner, e) =>
              runWithStore(storeSnapshot, () => {
                // The thrown value IS the error condition, so finalize ERROR
                // with it regardless of the inner iterator's cleanup outcome.
                finalize(undefined, e);
                return inner.throw ? inner.throw(e) : Promise.reject(e);
              }),
          }
        );
        if (byHelper) letGo.push(release);
        const end = (err?: unknown) => finalize(undefined, err);
        letGo.push(followStream(it as AsyncIterable<unknown>, { follow, end }));
      } catch {
        // The resolved stream object is frozen/sealed or the property is
        // non-writable — assigning Symbol.asyncIterator threw. A successful
        // request must never become a rejected promise because OUR
        // instrumentation couldn't attach; degrade gracefully (end the span
        // with no telemetry) and hand back the untouched object. No Proxy
        // fallback — that would change the stream's identity, which is its
        // own hazard.
        finalize(undefined, undefined);
      }
      return raw;
    }

    function instrumentSyncIterable(target: {
      [Symbol.asyncIterator]?: () => AsyncIterator<unknown>;
    }): void {
      try {
        const end = () => leave();
        const follow = (reader: AsyncIterator<unknown>) => readIn(storeSnapshot, reader, end);
        const leave: () => void = followStream(target as AsyncIterable<unknown>, { follow, end });
      } catch {
        // Same hazard class as instrumentRawStream above: the target is
        // frozen/sealed or the property is non-writable. This call happens
        // synchronously inside wrapStream itself (not inside a promise
        // callback), so an uncaught throw here would surface as a
        // SYNCHRONOUS exception out of the user's `.stream()`/`.create()`
        // call — turning a successful request into a hard failure. Degrade
        // gracefully instead: end the span with no telemetry and leave the
        // iterable completely untouched (the failed assignment never took
        // effect).
        finalize(undefined, undefined);
      }
    }

    function accumulate(acc: Record<string, unknown>, ev: unknown): void {
      const e = ev as {
        type?: string;
        index?: number;
        message?: ResponseMessage;
        content_block?: {
          type?: string;
          id?: string;
          name?: string;
          text?: string;
          to?: { model?: string };
        };
        delta?: {
          type?: string;
          stop_reason?: string;
          text?: string;
          partial_json?: string;
        };
        usage?: AnthropicUsage;
      };
      readEvent(e);
      if (e?.type === "message_start" && e.message) {
        acc.id = e.message.id;
        acc.model = e.message.model;
      } else if (e?.type === "content_block_start" && typeof e.index === "number") {
        // Assemble content blocks so the synthesized response carries
        // `content` — without it, setChatResponseAttrs's `if (response.content)`
        // block never runs on this raw-stream path, dropping
        // gen_ai.output.messages, the gen_ai.choice event, and (critically)
        // recordPendingToolCalls, so a streamed tool_use never links to its
        // execute_tool span. Mirrors MessageStream's finalMessage assembly,
        // minimally: text blocks and tool_use blocks only.
        const blocks = (acc.blocks ??= {}) as Record<number, RawBlock>;
        const cb = e.content_block;
        if (cb?.type === "tool_use") {
          blocks[e.index] = {
            type: "tool_use",
            id: cb.id,
            name: cb.name,
            jsonBuf: "",
          };
        } else if (cb?.type === "text") {
          blocks[e.index] = { type: "text", text: cb.text ?? "" };
        } else if (cb?.type) {
          blocks[e.index] = { type: cb.type };
        }
      } else if (e?.type === "content_block_delta" && typeof e.index === "number") {
        const blocks = (acc.blocks ??= {}) as Record<number, RawBlock>;
        const b = blocks[e.index];
        if (!b) return;
        if (e.delta?.type === "text_delta" && typeof e.delta.text === "string") {
          b.text = (b.text ?? "") + e.delta.text;
        } else if (
          e.delta?.type === "input_json_delta" &&
          typeof e.delta.partial_json === "string"
        ) {
          b.jsonBuf = (b.jsonBuf ?? "") + e.delta.partial_json;
        }
      } else if (e?.type === "content_block_stop" && typeof e.index === "number") {
        const blocks = (acc.blocks ??= {}) as Record<number, RawBlock>;
        const b = blocks[e.index];
        if (b?.type === "tool_use") {
          // Parse the accumulated partial_json into the tool_use input; fall
          // back to the raw string if the model streamed malformed JSON (the
          // block still links via id/name, which is what tool-call linkage
          // needs).
          try {
            b.input = b.jsonBuf ? JSON.parse(b.jsonBuf) : {};
          } catch {
            b.input = b.jsonBuf;
          }
        }
      } else if (e?.type === "message_delta") {
        if (e.delta?.stop_reason) acc.stopReason = e.delta.stop_reason;
      }
    }

    // NOTE (parity, intentional divergence — self-audit round 5, item G):
    // this synthesizes a FULL ResponseMessage (content, usage, stop_reason,
    // id, model) from the raw SSE event stream, matching what the
    // non-streaming `create()` path and `MessageStream`'s `finalMessage`
    // event already carry. struct-sdk-python's `create(stream=True)` raw
    // path does NOT do this reconstruction yet and emits none of these
    // response-side attributes for that one call shape. This is TS being
    // MORE complete than Python here, not a TS bug — do not remove it to
    // "match" Python. Bringing Python's raw-stream path up to parity is a
    // separate, independent follow-up.
    function accToResponseMessage(
      acc: Record<string, unknown>
    ): ResponseMessage | undefined {
      const blocks = acc.blocks as Record<number, RawBlock> | undefined;
      if (acc.id === undefined && usage.input_tokens === undefined && !blocks) {
        return undefined;
      }
      // Rebuild content in ascending block index, shaped like the SDK's own
      // parsed message content so setChatResponseAttrs / iterToolUses read it
      // identically to the non-streaming path.
      let content: Array<Record<string, unknown>> | undefined;
      if (blocks) {
        content = Object.keys(blocks)
          .map((k) => Number(k))
          .sort((a, b) => a - b)
          .map((i) => {
            const b = blocks[i];
            if (b.type === "tool_use") {
              return { type: "tool_use", id: b.id, name: b.name, input: b.input ?? {} };
            }
            if (b.type === "text") {
              return { type: "text", text: b.text ?? "" };
            }
            return { type: b.type };
          });
      }
      return {
        id: acc.id as string | undefined,
        model: acc.model as string | undefined,
        stop_reason: acc.stopReason as string | undefined,
        content: content as ResponseMessage["content"],
        usage,
      };
    }
  };
}

interface RawBlock {
  type: string;
  id?: string;
  name?: string;
  text?: string;
  jsonBuf?: string;
  input?: unknown;
}

function setChatRequestAttrs(
  span: Span,
  params: CreateParams | undefined,
  sdk: StructSDK,
  logger: Logger | undefined,
  provider = "anthropic"
): void {
  span.setAttribute(GEN_AI.OPERATION_NAME, "chat");
  span.setAttribute(GEN_AI.PROVIDER_NAME, provider);

  const model = params?.model ?? "unknown";
  span.setAttribute(GEN_AI.REQUEST_MODEL, model);

  const sessionId = getSessionId();
  if (sessionId) {
    span.setAttribute(GEN_AI.CONVERSATION_ID, sessionId);
  }

  if (params?.max_tokens !== undefined) {
    span.setAttribute(GEN_AI.REQUEST_MAX_TOKENS, params.max_tokens);
  }
  if (params?.temperature !== undefined) {
    span.setAttribute(GEN_AI.REQUEST_TEMPERATURE, params.temperature);
  }
  if (params?.top_p !== undefined) {
    span.setAttribute(GEN_AI.REQUEST_TOP_P, params.top_p);
  }
  if (params?.top_k !== undefined) {
    span.setAttribute(GEN_AI.REQUEST_TOP_K, params.top_k);
  }
  if (params?.stop_sequences && params.stop_sequences.length > 0) {
    span.setAttribute(GEN_AI.REQUEST_STOP_SEQUENCES, params.stop_sequences);
  }

  if (Array.isArray(params?.messages)) {
    span.setAttribute(STRUCT.INPUT_MESSAGE_COUNT, params.messages.length);
    // Parent-prompt preview is CONTENT — never emit it in ContentCaptureMode.None.
    // Deliberately kept in EventOnly: shipped behavior in both
    // SDKs and what the waterfall UI reads.
    if (sdk.captureContent) {
      sharedPropagateUserPromptToParent(lastUserMessageParts(params.messages));
    }
  }

  if (sdk.emitEvents && logger && Array.isArray(params?.messages)) {
    emitAnthropicMessageEvents(logger, params.messages, params.system, span, provider);
  }

  if (sdk.emitSpanContent) {
    if (Array.isArray(params?.messages)) {
      span.setAttribute(GEN_AI.INPUT_MESSAGES, toInputMessages(params.messages));
    }
    if (params?.system) {
      span.setAttribute(
        GEN_AI.SYSTEM_INSTRUCTIONS,
        toSystemInstructions(params.system)
      );
    }
    if (params?.tools && Array.isArray(params.tools)) {
      span.setAttribute(GEN_AI.TOOL_DEFINITIONS, safeJsonForTool(params.tools));
    }
  }
}

function setChatResponseAttrs(
  span: Span,
  sdk: StructSDK,
  response: ResponseMessage,
  logger: Logger | undefined,
  provider = "anthropic"
): void {
  if (response.usage) setAnthropicUsage(span, response.usage);

  if (response.model) {
    span.setAttribute(GEN_AI.RESPONSE_MODEL, response.model);
  }
  if (response.stop_reason) {
    span.setAttribute(GEN_AI.RESPONSE_FINISH_REASONS, [response.stop_reason]);
  }
  if (response.id) {
    span.setAttribute(GEN_AI.RESPONSE_ID, response.id);
  }

  if (response.content) {
    // Always runs — populates pending queue regardless of content-capture mode.
    recordPendingToolCalls(response.content);

    if (sdk.emitEvents && logger) {
      emitAnthropicChoiceEvent(logger, response.content, response.stop_reason, span, provider);
    }
    if (sdk.emitSpanContent) {
      span.setAttribute(
        GEN_AI.OUTPUT_MESSAGES,
        toOutputMessages(response.content, response.stop_reason)
      );
    }
  }
}

function recordPendingToolCalls(contentBlocks: unknown): void {
  const pairs = iterToolUses(contentBlocks);
  if (pairs.length === 0) return;
  // Ensure the current store has a slot — initializes a transient dict if we're
  // not inside a struct.agent() scope (matches Python behavior).
  ensurePendingToolCallsSlot();
  pushPendingToolCalls(pairs);
}


// ---------------------------------------------------------------------------
// Test-only exports — fault-isolation tests drive the wrappers directly
// with a chosen tracer / sdk / logger triple. Not part of the public API
// surface (consumers access these only through the patched Anthropic
// prototype). Mirrors the Python `_wrap_create` / `_wrap_stream` private
// helpers used in `tests/test_fault_isolation.py`.
// ---------------------------------------------------------------------------

/** @internal */
export type _PatchContextForTest = PatchContext;

/** @internal */
export function _wrapCreateForTest(original: CreateMethod): CreateMethod {
  return wrapCreate(original);
}

/** @internal */
export function _wrapStreamForTest(original: StreamMethod): StreamMethod {
  return wrapStream(original);
}

/** @internal */
export function _setActivePatchCtxForTest(
  ctx: PatchContext | undefined
): void {
  activePatchCtx.value = ctx;
}
