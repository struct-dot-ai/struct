import { defaultInternalLogger, safe, type StructSDK } from "../core.js";
import { getStore, runWithContext, type StructContext } from "../context.js";
import { getIntegrationsState, peekGlobalState } from "../global-state.js";
import { StructCallbackHandler } from "./langchain-callback.js";
import { loadCopies } from "./load.js";
import { followMethod, followStream, readIn } from "./stream-reader.js";
import { getSharedRegistry } from "./weak-registry.js";

/**
 * LangChain.js integration — registers a BaseCallbackHandler subclass with
 * LangChain's CallbackManager so every chain/LLM/tool/retriever run produces
 * an OTel span.
 *
 * Why callbacks instead of monkey-patching: LangChain's callbacks carry
 * parentRunId explicitly, so span parentage survives LangGraph's internal
 * async microtask shuffling (which otherwise drops OTel's active context).
 */

const STRUCT_WRAPPED = Symbol.for("struct.wrapped");

// eslint-disable-next-line @typescript-eslint/no-explicit-any
type ConfigureFn = (...args: any[]) => unknown;

interface ConfigureStore {
  mod:
    | {
        CallbackManager: {
          configure: ConfigureFn & { [STRUCT_WRAPPED]?: true };
          _configureSync?: ConfigureFn & { [STRUCT_WRAPPED]?: true };
          prototype: Record<string, unknown>;
        };
      }
    | undefined;
  originalConfigure?: ConfigureFn;
  originalConfigureSync?: ConfigureFn;
}

const SUPPRESS_ORIGINAL = Symbol.for("struct.suppress.original");
const STRUCT_CREATED_OWN = Symbol.for("struct.createdOwnProperty");

interface WrappedSuppressFn {
  (this: unknown, ...args: unknown[]): unknown;
  [STRUCT_WRAPPED]?: true;
  [SUPPRESS_ORIGINAL]?: Function;
  [STRUCT_CREATED_OWN]?: boolean;
}

interface SuppressionTarget {
  proto: Record<string, unknown>;
  method: string;
  /**
   * True when patching this target CREATED an own property that did not
   * exist before (e.g. shadowing `BaseChatModel.prototype.stream`, which is
   * normally inherited from `Runnable.prototype`). unpatch() must `delete`
   * such targets to restore inheritance rather than reassigning the
   * original function onto the prototype, which would leave a stray own
   * property and change prototype semantics.
   */
  createdOwnProperty: boolean;
}

type CallbackManagerModule = NonNullable<ConfigureStore["mod"]>;

type SharedLangchainState = {
  sdk: StructSDK;
  handler: StructCallbackHandler;
};

type SharedLangchainSlot = {
  sdk: StructSDK | undefined;
  handler: StructCallbackHandler | undefined;
};

function getSharedLangchain(): SharedLangchainState | undefined {
  try {
    const slot = peekGlobalState()?.integrations?.langchain as SharedLangchainSlot | undefined;
    if (slot === undefined || slot === null || slot.sdk === undefined || slot.handler === undefined) {
      return undefined;
    }
    return { sdk: slot.sdk, handler: slot.handler };
  } catch {
    return undefined;
  }
}

function setSharedLangchain(value: SharedLangchainState | undefined): void {
  try {
    const ints = getIntegrationsState();
    const existing = ints.langchain as SharedLangchainSlot | undefined;
    if (existing !== undefined && existing !== null && typeof existing === "object") {
      try {
        existing.sdk = value?.sdk;
        existing.handler = value?.handler;
      } catch {
        /* frozen slot object */
      }
      if (value === undefined) {
        try {
          ints.langchain = undefined;
        } catch {
          /* non-writable slot — existing.sdk and existing.handler are already cleared */
        }
      }
      return;
    }
    ints.langchain = value === undefined ? undefined : { sdk: value.sdk, handler: value.handler };
  } catch {
    /* ignore frozen/hostile integration slot */
  }
}

const STRUCT_HANDLER = Symbol.for("struct.langchain.handler");

function markStructHandler(handler: StructCallbackHandler): StructCallbackHandler {
  (handler as unknown as Record<symbol, unknown>)[STRUCT_HANDLER] = true;
  return handler;
}

function isStructHandler(value: unknown): boolean {
  return (
    typeof value === "object" &&
    value !== null &&
    (value as Record<symbol, unknown>)[STRUCT_HANDLER] === true
  );
}

/**
 * Inspects an explicit LangChain RunnableConfig (`args[1].callbacks`) for a
 * branded `StructCallbackHandler` carried in a caller-saved `CallbackManager`
 * or callbacks array, so cancellation cleanup still runs for that explicit
 * handler even after LangChain auto-instrumentation has been disabled globally.
 */
function findExplicitStructHandler(args: unknown[]): StructCallbackHandler | undefined {
  try {
    const config = args[1] as { callbacks?: unknown } | undefined;
    if (config === undefined || config === null || typeof config !== "object") return undefined;
    const callbacks = config.callbacks;
    if (callbacks === undefined || callbacks === null) return undefined;
    if (Array.isArray(callbacks)) {
      for (const item of callbacks) {
        if (isStructHandler(item)) return item as StructCallbackHandler;
      }
      return undefined;
    }
    if (typeof callbacks === "object") {
      const mgr = callbacks as { handlers?: unknown; inheritableHandlers?: unknown };
      for (const list of [mgr.handlers, mgr.inheritableHandlers]) {
        if (!Array.isArray(list)) continue;
        for (const item of list) {
          if (isStructHandler(item)) return item as StructCallbackHandler;
        }
      }
    }
  } catch {
    /* never fail host call on hostile config getters */
  }
  return undefined;
}

let fallbackGenerators: WeakMap<object, { return?: (...a: unknown[]) => unknown }> | undefined;

function sharedGenerators(): WeakMap<object, { return?: (...a: unknown[]) => unknown }> {
  try {
    const integrations = getIntegrationsState();
    let map = integrations.langchainGenerators;
    if (!(map instanceof WeakMap)) {
      map = fallbackGenerators ?? new WeakMap<object, { return?: (...a: unknown[]) => unknown }>();
      integrations.langchainGenerators = map;
    }
    return map;
  } catch {
    if (fallbackGenerators === undefined) {
      fallbackGenerators = new WeakMap<object, { return?: (...a: unknown[]) => unknown }>();
    }
    return fallbackGenerators;
  }
}

/** Shared weak restoration registries: never retain hot-reloaded modules or prototypes across dialects. */
const SUPPRESSION_METHODS = ["generate", "stream", "_streamIterator", "fromAsyncGenerator"] as const;

/**
 * Export the handler so callers can register it explicitly
 * (e.g. `runnable.invoke(x, { callbacks: [struct.langchainHandler] })`)
 * when the global monkey-patch isn't an option.
 */
export function getLangchainHandler(): StructCallbackHandler | undefined {
  return getSharedLangchain()?.handler;
}

function ensureHandler(sdk: StructSDK): StructCallbackHandler {
  const current = getSharedLangchain();
  if (!current || current.sdk !== sdk) {
    const handler = markStructHandler(
      new StructCallbackHandler(
        sdk,
        sdk.getTracer("struct-sdk-langchain"),
        sdk.emitEvents ? sdk.getLogger("struct-sdk-langchain") : undefined
      )
    );
    setSharedLangchain({ sdk, handler });
    return handler;
  }
  return current.handler;
}

function recordSuppressionTargets(targets: SuppressionTarget[]): void {
  const protos = getSharedRegistry<Record<string, unknown>>("langchain:patchedProtos");
  for (const t of targets) {
    protos.add(t.proto);
    const fn = t.proto[t.method] as WrappedSuppressFn | undefined;
    if (fn && fn[STRUCT_WRAPPED] && fn[STRUCT_CREATED_OWN] === undefined) {
      fn[STRUCT_CREATED_OWN] = t.createdOwnProperty;
    }
  }
}

/** Patch one already-loaded `@langchain/core/callbacks/manager` copy synchronously. */
export function patchCallbacksCopy(sdk: StructSDK, copy: unknown): boolean {
  const mod = copy as CallbackManagerModule | undefined;
  if (typeof mod?.CallbackManager?.configure !== "function") return false;
  ensureHandler(sdk);
  getSharedRegistry<CallbackManagerModule>("langchain:callbacks").add(mod);
  try {
    patchCallbackManager(mod);
    return true;
  } catch {
    return false;
  }
}

/** Patch one already-loaded `@langchain/core/language_models/chat_models` copy synchronously. */
export function patchChatModelsCopy(sdk: StructSDK, copy: unknown): boolean {
  if (typeof copy !== "object" || copy === null) return false;
  const chatModelsMod = copy as { BaseChatModel?: { prototype: Record<string, unknown> } };
  const chatProto = chatModelsMod.BaseChatModel?.prototype;
  if (!chatProto) return false;
  ensureHandler(sdk);
  getSharedRegistry<object>("langchain:chat_models").add(copy as object);
  const targets: SuppressionTarget[] = [];
  try {
    const hadOwnProperty = Object.prototype.hasOwnProperty.call(chatProto, "generate");
    const alreadyWrapped = (chatProto.generate as WrappedSuppressFn | undefined)?.[STRUCT_WRAPPED] === true;
    wrapSuppressedGenerate(chatProto, "generate");
    if (!alreadyWrapped) {
      targets.push({ proto: chatProto, method: "generate", createdOwnProperty: !hadOwnProperty });
    }
  } catch {
    /* an unexpected module shape — skip this copy */
  }
  try {
    const createdOwnProperty = wrapSuppressedStreamShadow(chatProto, "stream");
    if (createdOwnProperty !== undefined) {
      targets.push({ proto: chatProto, method: "stream", createdOwnProperty });
    }
    if (wrapSuppressedStreamIterator(chatProto, "_streamIterator")) {
      targets.push({ proto: chatProto, method: "_streamIterator", createdOwnProperty: false });
    }
    let runnableProto = Object.getPrototypeOf(chatProto) as Record<string, unknown> | null;
    while (runnableProto && !Object.prototype.hasOwnProperty.call(runnableProto, "stream")) {
      runnableProto = Object.getPrototypeOf(runnableProto) as Record<string, unknown> | null;
    }
    if (runnableProto && wrapRunnableStream(runnableProto)) {
      targets.push({ proto: runnableProto, method: "stream", createdOwnProperty: false });
    }
  } catch {
    /* defensive against unexpected shape change */
  }
  recordSuppressionTargets(targets);
  return true;
}

/** Patch one already-loaded `@langchain/core/utils/stream` copy synchronously. */
export function patchStreamCopy(sdk: StructSDK, copy: unknown): boolean {
  try {
    const cls = (copy as { IterableReadableStream?: Record<string, unknown> } | undefined)?.IterableReadableStream;
    if (!cls) return false;
    ensureHandler(sdk);
    if ((typeof copy === "object" || typeof copy === "function") && copy !== null) {
      getSharedRegistry<object>("langchain:stream").add(copy as object);
    }
    if (wrapStreamSource(cls)) {
      recordSuppressionTargets([{ proto: cls, method: "fromAsyncGenerator", createdOwnProperty: false }]);
    }
    return true;
  } catch {
    return false;
  }
}

/** Patch one already-loaded `@langchain/core/runnables` copy synchronously. */
export function patchRunnablesCopy(sdk: StructSDK, copy: unknown): boolean {
  if (typeof copy !== "object" || copy === null) return false;
  let patchedAny = false;
  const targets: SuppressionTarget[] = [];
  try {
    for (const exported of Object.values(copy as Record<string, unknown>)) {
      const proto = (exported as { prototype?: Record<string, unknown> } | undefined)?.prototype;
      if (typeof exported !== "function" || !proto) continue;
      if (!Object.prototype.hasOwnProperty.call(proto, "stream")) continue;
      if (!patchedAny) {
        ensureHandler(sdk);
        getSharedRegistry<object>("langchain:runnables").add(copy as object);
        patchedAny = true;
      }
      if (wrapRunnableStream(proto)) {
        targets.push({ proto, method: "stream", createdOwnProperty: false });
      }
    }
  } catch {
    /* an unexpected module shape — skip this copy */
  }
  recordSuppressionTargets(targets);
  return patchedAny;
}

/** Rebind any previously seen `@langchain/core` copies or live patched targets to a newly initialized SDK without importing. */
export function rebind(sdk: StructSDK): boolean {
  const callbacks = getSharedRegistry<CallbackManagerModule>("langchain:callbacks").values();
  const chatModels = getSharedRegistry<object>("langchain:chat_models").values();
  const streams = getSharedRegistry<object>("langchain:stream").values();
  const runnables = getSharedRegistry<object>("langchain:runnables").values();
  const hasLiveTargets =
    getSharedRegistry<Record<string, unknown>>("langchain:patchedProtos").hasAny() ||
    getSharedRegistry<object>("langchain:patchedCallbackManagers").hasAny() ||
    getSharedRegistry<CallbackManagerModule>("langchain:patchedCallbacks").hasAny();
  if (
    callbacks.length === 0 &&
    chatModels.length === 0 &&
    streams.length === 0 &&
    runnables.length === 0 &&
    !hasLiveTargets
  ) {
    return false;
  }
  ensureHandler(sdk);
  for (const mod of callbacks) patchCallbacksCopy(sdk, mod);
  for (const mod of chatModels) patchChatModelsCopy(sdk, mod);
  for (const mod of streams) patchStreamCopy(sdk, mod);
  for (const mod of runnables) patchRunnablesCopy(sdk, mod);
  return true;
}

/**
 * Deactivate active LangChain instrumentation for future runs without disrupting
 * streams already in progress (whose cleanup callbacks pin their owning handler).
 */
export function deactivate(owner?: StructSDK): void {
  const current = getSharedLangchain();
  if (current !== undefined && (owner === undefined || current.sdk === owner)) {
    setSharedLangchain(undefined);
  }
}

export async function patch(sdk: StructSDK): Promise<void> {
  // Always create a fresh handler for explicit patch() calls (e.g. tests).
  const handler = markStructHandler(
    new StructCallbackHandler(
      sdk,
      sdk.getTracer("struct-sdk-langchain"),
      sdk.emitEvents ? sdk.getLogger("struct-sdk-langchain") : undefined
    )
  );
  setSharedLangchain({ sdk, handler });

  // Monkey-patch CallbackManager.configure so every invoke/stream/batch call
  // picks up our handler as an inheritable callback. Patch every copy the
  // application can call. In a CommonJS app, `require("@langchain/core/...")` is a
  // different copy from the one `import()` loads.
  for (const copy of await loadCopies("@langchain/core/callbacks/manager")) {
    patchCallbacksCopy(sdk, copy);
  }

  await patchChatModelSuppression(sdk);

  // The generator behind each LangChain stream, for ending a stopped stream's runs.
  let streamCopies: unknown[] = [];
  try {
    streamCopies = await loadCopies("@langchain/core/utils/stream");
  } catch {
    /* @langchain/core/utils/stream not installed — skip */
  }
  for (const copy of streamCopies) {
    patchStreamCopy(sdk, copy);
  }

  // Runnables that build their own stream (RunnableMap and RunnableParallel, RunnableLambda,
  // RunnableAssign, RunnablePick, RunnableBinding, RouterRunnable) never reach
  // `Runnable.prototype.stream`: each own `stream()` is tracked the same way.
  let runnableCopies: unknown[] = [];
  try {
    runnableCopies = await loadCopies("@langchain/core/runnables");
  } catch {
    /* @langchain/core/runnables not installed — skip */
  }
  for (const copy of runnableCopies) {
    patchRunnablesCopy(sdk, copy);
  }
}

function patchCallbackManager(mod: CallbackManagerModule): void {
  const cm = mod.CallbackManager;
  getSharedRegistry<CallbackManagerModule>("langchain:patchedCallbacks").add(mod);
  getSharedRegistry<object>("langchain:patchedCallbackManagers").add(cm as unknown as object);

  if (!cm.configure[STRUCT_WRAPPED]) {
    const rawConfigure = cm.configure;
    const originalConfigure = rawConfigure.bind(cm);
    const wrappedConfigure: ConfigureFn & { [STRUCT_WRAPPED]?: true; [SUPPRESS_ORIGINAL]?: ConfigureFn } = function (
      this: unknown,
      ...args: unknown[]
    ) {
      const active = getSharedLangchain()?.handler;
      if (active) {
        // Self-audit round 5 (FIX D): resolveConfigureHandlerArgs invokes
        // FALLIBLE methods on a CUSTOMER-supplied callback manager
        // (mgr.addHandler / mgr.removeHandler, reading mgr.handlers) —
        // operations vanilla LangChain's own configure() never makes on
        // these exact caller-supplied objects. A throwing/exotic manager
        // (broken subclass, hostile proxy) must not turn an otherwise
        // successful invoke/stream/batch call into a thrown exception.
        // Degrade: fall through to the ORIGINAL configure with the
        // customer's UNMODIFIED args (args[0]/[1] are only reassigned AFTER
        // resolveConfigureHandlerArgs returns, so a throw here leaves them
        // untouched) — maybe no struct handler gets injected for this call,
        // but the customer's call never breaks.
        try {
          [args[0], args[1]] = resolveConfigureHandlerArgs(args[0], args[1], active);
        } catch {
          return originalConfigure.apply(cm, args);
        }
      }
      return originalConfigure.apply(cm, args);
    };
    wrappedConfigure[STRUCT_WRAPPED] = true;
    wrappedConfigure[SUPPRESS_ORIGINAL] = rawConfigure;
    cm.configure = wrappedConfigure;
  }
  if (cm._configureSync && !cm._configureSync[STRUCT_WRAPPED]) {
    const rawSync = cm._configureSync;
    const originalSync = rawSync.bind(cm);
    const wrappedSync: ConfigureFn & { [STRUCT_WRAPPED]?: true; [SUPPRESS_ORIGINAL]?: ConfigureFn } = function (
      this: unknown,
      ...args: unknown[]
    ) {
      const active = getSharedLangchain()?.handler;
      if (active) {
        // Same hazard as wrappedConfigure above — see its comment.
        try {
          [args[0], args[1]] = resolveConfigureHandlerArgs(args[0], args[1], active);
        } catch {
          return originalSync.apply(cm, args);
        }
      }
      return originalSync.apply(cm, args);
    };
    wrappedSync[STRUCT_WRAPPED] = true;
    wrappedSync[SUPPRESS_ORIGINAL] = rawSync;
    cm._configureSync = wrappedSync;
  }
  safe(() => wrapRunStarts(cm.prototype), "langchain.wrap_run_starts", defaultInternalLogger);
}

/** LangChain's object for a run. */
interface RunManager {
  runId: string;
  handlers: Array<Partial<StructCallbackHandler>>;
}

/** What starts a run. Each gives LangChain's object for it, or one for each prompt. */
const RUN_STARTS = ["handleLLMStart", "handleChatModelStart", "handleChainStart", "handleToolStart", "handleRetrieverStart"] as const;

/** Lets Struct's handler watch LangChain's object for each run, to end the run if the app drops it. */
function wrapRunStarts(proto: Record<string, unknown>): void {
  for (const method of RUN_STARTS) {
    const original = proto[method] as WrappedSuppressFn | undefined;
    if (typeof original !== "function" || original[STRUCT_WRAPPED]) continue;
    const wrapped: WrappedSuppressFn = async function (this: unknown, ...args: unknown[]) {
      const started = (await original.apply(this, args)) as RunManager | RunManager[];
      const watch = () => (Array.isArray(started) ? started.forEach(watchRun) : watchRun(started));
      safe(watch, "langchain.watch_run", defaultInternalLogger);
      return started;
    };
    wrapped[STRUCT_WRAPPED] = true;
    wrapped[SUPPRESS_ORIGINAL] = original;
    proto[method] = wrapped;
  }
}

function watchRun(runManager: RunManager): void {
  for (const handler of runManager.handlers) if (isStructHandler(handler)) handler.watchRun?.(runManager);
}

/**
 * Chat-suppression handshake: wrap the base-class methods that every
 * BaseChatModel subclass routes through (subclasses override `_generate` /
 * `_streamResponseChunks`, never `generate` / `stream` directly) in an ALS
 * scope with `suppressGenAi: true`. The provider-SDK patch (anthropic.ts)
 * checks `isGenAiSuppressed()` inside that scope and skips emitting its own
 * chat span, since the LangChain callback handler already owns it.
 *
 * `generate` lives directly on `BaseChatModel.prototype`. `stream` does NOT
 * — LangChain's `BaseChatModel` inherits it, unmodified, from
 * `Runnable.prototype` (in `@langchain/core/runnables`); subclasses hook
 * streaming via `_streamResponseChunks`, which `Runnable.stream()` reaches
 * through `_streamIterator` — verified against the installed @langchain/core
 * (0.3.80) via `Object.getPrototypeOf` walk + `hasOwnProperty` checks.
 *
 * Critically, `Runnable` is also the base class of chains, tools, AND
 * compiled LangGraph graphs (`CompiledStateGraph` / `Pregel`), and
 * `Pregel.invoke()` delegates internally to `this.stream()`. Wrapping
 * `Runnable.prototype.stream` directly would therefore suppress GenAI spans
 * for the ENTIRE graph run, not just one LLM call — a direct
 * `@anthropic-ai/sdk` call made from inside a tool/node body during
 * `graph.stream()`/`graph.invoke()` would incorrectly see
 * `isGenAiSuppressed() === true` and drop its chat span.
 *
 * So `stream` is SHADOWED on `BaseChatModel.prototype` instead of patched on
 * `Runnable.prototype`: we read the inherited `Runnable.prototype.stream`
 * (property lookup walks the prototype chain) and assign the wrapped
 * version as an OWN property of `BaseChatModel.prototype` (assignment never
 * walks the chain — it always creates/overwrites an own property). Chat
 * model subclasses (`ChatAnthropic`, `ChatOpenAI`, etc.) resolve `stream` to
 * this new own property and get the suppression scope; plain Runnables,
 * tools, and compiled graphs never had an own `stream` and keep resolving to
 * the untouched `Runnable.prototype.stream`.
 *
 * Execution-scoped via AsyncLocalStorage (JS has no imperative
 * context.attach/detach), so this is parallel-safe: concurrent
 * `model.generate()` calls each get their own ALS frame.
 */
async function patchChatModelSuppression(sdk: StructSDK): Promise<void> {
  // Every copy the app can call (ESM and, for CommonJS apps, CommonJS).
  let copies: unknown[] = [];
  try {
    copies = await loadCopies("@langchain/core/language_models/chat_models");
  } catch {
    /* @langchain/core/language_models/chat_models not installed — skip */
  }

  for (const copy of copies) {
    patchChatModelsCopy(sdk, copy);
  }
}

/** Wrap `proto[method]` (BaseChatModel.generate) in an ALS-suppressed scope while LangChain is active or inside an inherited run tree. */
function wrapSuppressedGenerate(proto: Record<string, unknown>, method: string): void {
  const original = proto[method] as WrappedSuppressFn | undefined;
  if (typeof original !== "function" || original[STRUCT_WRAPPED]) return;
  const wrapped: WrappedSuppressFn = function (this: unknown, ...args: unknown[]) {
    const ownerHandler =
      (getStore()?.langchainHandler as StructCallbackHandler | undefined) ?? getSharedLangchain()?.handler;
    if (ownerHandler === undefined) {
      return (original as Function).apply(this, args);
    }
    return runWithContext({ suppressGenAi: true, langchainHandler: ownerHandler }, () =>
      (original as Function).apply(this, args)
    );
  };
  wrapped[STRUCT_WRAPPED] = true;
  wrapped[SUPPRESS_ORIGINAL] = original;
  proto[method] = wrapped;
}

/**
 * Shadow `proto[method]` (BaseChatModel.prototype.stream) with an
 * ALS-suppressed wrapper around the INHERITED implementation
 * (Runnable.prototype.stream), without putting suppression on
 * Runnable.prototype itself (its `stream` is wrapped only to track a stream's
 * runs: `wrapRunnableStream`).
 *
 * Reading `proto[method]` resolves up the prototype chain to
 * `Runnable.prototype.stream` (BaseChatModel has no own `stream`).
 * Assigning `proto[method] = wrapped` then creates a NEW OWN property on
 * `BaseChatModel.prototype` that shadows the inherited one — subclasses of
 * BaseChatModel resolve to this own property; plain Runnables (chains,
 * tools, compiled LangGraph graphs), which don't inherit from
 * BaseChatModel, are completely unaffected.
 *
 * `stream()` is async but returns an `IterableReadableStream` whose
 * underlying provider call happens lazily on first pull — the `await
 * original.apply(...)` below only awaits the initial buffering (see
 * `AsyncGeneratorWithSetup` in @langchain/core), not the full generation. So
 * the suppression scope must also wrap the returned stream's
 * `Symbol.asyncIterator` and re-enter a suppressed store snapshot on every
 * `next()/return()/throw()` — same pattern as the iterator wrap in
 * anthropic.ts's `wrapStream` (lines ~414-437).
 *
 * Returns whether this call created a new own property (true), found one
 * already shadowed by a prior patch (false — idempotent no-op), or could
 * not proceed because there's no inherited method to wrap (undefined).
 */
function wrapSuppressedStreamShadow(
  proto: Record<string, unknown>,
  method: string
): boolean | undefined {
  const hadOwnProperty = Object.prototype.hasOwnProperty.call(proto, method);
  const current = proto[method] as WrappedSuppressFn | undefined;
  if (typeof current !== "function") return undefined;
  if (hadOwnProperty && current[STRUCT_WRAPPED]) return false;
  // If inherited Runnable.prototype.stream was already wrapped by wrapRunnableStream
  // before BaseChatModel loaded, unwrap to the underlying stream implementation so
  // BaseChatModel.prototype.stream doesn't double-wrap streamRuns.
  const original =
    !hadOwnProperty && current[STRUCT_WRAPPED] && typeof current[SUPPRESS_ORIGINAL] === "function"
      ? (current[SUPPRESS_ORIGINAL] as WrappedSuppressFn)
      : current;
  const wrapped: WrappedSuppressFn = function (this: unknown, ...args: unknown[]) {
    // Inherit the active run tree's handler when nested inside an outer LangChain stream
    // so mid-stream SDK takeover or opt-out keeps cleanup and suppression on the owning tree.
    const activeOwner =
      (getStore()?.langchainHandler as StructCallbackHandler | undefined) ?? getSharedLangchain()?.handler;
    const explicitOwner = activeOwner === undefined ? findExplicitStructHandler(args) : undefined;
    const ownerHandler = activeOwner ?? explicitOwner;
    if (ownerHandler === undefined) {
      return (original as Function).apply(this, args);
    }
    // This stream's own chat runs, ended by an early return (`cancelRuns`), tracking each
    // run's actual owning handler (handling pre-configured CallbackManagers from another SDK).
    // When LangChain is globally disabled and cleanup is attached only for an explicit saved
    // manager, do not re-enable provider suppression globally.
    const streamRuns = new Set<string>();
    const streamRunOwners: StreamRunOwners = new Map();
    const suppressPatch = activeOwner !== undefined ? { suppressGenAi: true as const } : {};
    return runWithContext(
      { ...suppressPatch, streamRuns, streamRunOwners, langchainHandler: ownerHandler },
      async () => {
        const call = streamCall(streamRuns, streamRunOwners, ownerHandler);
        const result = await streamOrEndRuns(original, this, args, call);
        const suppressedSnapshot = {
          ...(getStore() ?? {}),
          ...suppressPatch,
          streamRuns,
          streamRunOwners,
          langchainHandler: ownerHandler,
        };
        if (activeOwner !== undefined) {
          wrapIteratorWithSuppression(result, suppressedSnapshot, call);
        }
        endRunsOnReturn(result, call);
        return result;
      }
    );
  };
  wrapped[STRUCT_WRAPPED] = true;
  wrapped[SUPPRESS_ORIGINAL] = original;
  proto[method] = wrapped;
  // If BaseChatModel.prototype already had its own `stream` (unexpected on
  // current @langchain/core, but defensive against future versions), this
  // wrap only reassigned an existing own property — restoring on unpatch()
  // must reassign the original back, not delete.
  return !hadOwnProperty;
}

type StreamRunOwner = { cancelRuns(runs: Set<string>): void; stillActive?(run: string): void };
type StreamRunOwners = Map<string, StreamRunOwner>;

function cancelStreamRuns(
  runs: Set<string>,
  owners: StreamRunOwners | undefined,
  fallbackHandler: StructCallbackHandler | undefined
): void {
  if (runs.size === 0) return;
  const byHandler = new Map<StreamRunOwner, Set<string>>();
  const fallbackIds = new Set<string>();
  for (const runId of runs) {
    const owner = owners?.get(runId);
    if (owner !== undefined) {
      let bucket = byHandler.get(owner);
      if (bucket === undefined) {
        bucket = new Set<string>();
        byHandler.set(owner, bucket);
      }
      bucket.add(runId);
    } else {
      fallbackIds.add(runId);
    }
  }
  runs.clear();
  owners?.clear();
  for (const [handler, ids] of byHandler) {
    try {
      handler.cancelRuns(ids);
    } catch {
      /* never fail host cancellation */
    }
  }
  if (fallbackIds.size > 0) {
    try {
      (fallbackHandler ?? getSharedLangchain()?.handler)?.cancelRuns(fallbackIds);
    } catch {
      /* never fail host cancellation */
    }
  }
}

/** A `stream()` call, until the stream it got has ended. Other calls may get that stream too. */
interface StreamCall {
  /** Each of these takes the call off one of the stream's methods, or off its signal. */
  letGo: Array<() => void>;
  /** Takes those steps, or only the ones added since there were `from`. */
  leave: (from?: number) => void;
  /** Whether Struct would see a later `return()`, and end the runs that are still open then. */
  seesReturn: boolean;
  /** Takes `step` once no run is open. */
  afterRuns: (step: () => void) => void;
  /** The stream is there, and so is its first piece. */
  opened: () => void;
  /** There is nothing left to read. */
  ended: () => void;
  /** The caller stopped the stream. LangChain sends no end callback then, so the open runs end here. */
  stopped: () => void;
}

function streamCall(
  runs: Set<string>,
  owners: StreamRunOwners,
  ownerHandler: StructCallbackHandler | undefined
): StreamCall {
  const call: StreamCall = {
    letGo: [],
    leave: (from = 0) => {
      for (const step of call.letGo.splice(from)) safe(step, "langchain.stream.let_go", defaultInternalLogger);
    },
    seesReturn: false,
    afterRuns: (step) => {
      if (runs.size === 0) return step();
      runs.delete = (run) => {
        const deleted = Set.prototype.delete.call(runs, run);
        if (runs.size === 0) step();
        return deleted;
      };
    },
    opened: () => owners.forEach((owner, run) => owner.stillActive?.(run)),
    ended: () => {
      // LangChain may still report the end of an open run, so it doesn't end here.
      if (call.seesReturn) call.afterRuns(call.leave);
      else call.leave();
    },
    stopped: () => {
      safe(() => cancelStreamRuns(runs, owners, ownerHandler), "langchain.stream.end_runs", defaultInternalLogger);
      call.leave();
    },
  };
  return call;
}

/**
 * Wraps `BaseChatModel.prototype._streamIterator` so its generator runs every step in a
 * suppressed scope, as `stream()` does: a composed stream reaches the chat model through
 * `transform()`, never its `stream()`, and the patched provider call inside would otherwise
 * emit a second chat span. Returns whether it wrapped (an own method: unpatch reassigns it).
 */
function wrapSuppressedStreamIterator(proto: Record<string, unknown>, method: string): boolean {
  if (!Object.prototype.hasOwnProperty.call(proto, method)) return false;
  const original = proto[method] as WrappedSuppressFn | undefined;
  if (typeof original !== "function" || original[STRUCT_WRAPPED]) return false;
  const wrapped: WrappedSuppressFn = function (this: unknown, ...args: unknown[]) {
    const ownerHandler =
      (getStore()?.langchainHandler as StructCallbackHandler | undefined) ?? getSharedLangchain()?.handler;
    if (ownerHandler === undefined) {
      return (original as Function).apply(this, args);
    }
    let generator = (original as Function).apply(this, args) as AsyncIterator<unknown>;
    const snapshot = { ...(getStore() ?? {}), suppressGenAi: true, langchainHandler: ownerHandler };
    safe(() => (generator = readIn(snapshot, generator)), "langchain.stream.read_in", defaultInternalLogger);
    return generator;
  };
  wrapped[STRUCT_WRAPPED] = true;
  wrapped[SUPPRESS_ORIGINAL] = original;
  proto[method] = wrapped;
  return true;
}

/** Lets `call` follow a method of `target`. Returns whether that worked. */
function follows(call: StreamCall, ...method: Parameters<typeof followMethod>): boolean {
  try {
    call.letGo.push(followMethod(...method));
    return true;
  } catch {
    return false;
  }
}

function endRunsOnReturn(stream: unknown, call: StreamCall): void {
  try {
    const generator = (typeof stream === "object" && stream !== null ? sharedGenerators().get(stream) : undefined) as
      | { return?: unknown; signal?: unknown }
      | undefined;
    if (typeof generator?.return !== "function") return;
    // LangChain's own generator holds the effective signal: the caller's `signal` and `timeout`
    // already combined. Reading it there never touches the caller's options again.
    let signal: unknown;
    try {
      signal = generator.signal;
    } catch {
      signal = undefined;
    }
    const detach = endRunsOnAbort(signal, call);
    if (!detach) return;
    // The abort listener goes once the stream ends: completed, failed or aborted.
    const ended = () => {
      detach();
      call.ended();
    };
    const from = call.letGo.length;
    call.letGo.push(detach);
    const seesEnd = follows(call, generator, "next", { over: ended });
    call.seesReturn = follows(call, generator, "return", { before: detach, over: call.stopped });
    // If Struct doesn't see all of that, the call leaves the generator with its last run.
    if (!seesEnd || !call.seesReturn) call.afterRuns(() => call.leave(from));
  } catch {
    // A generator we can't instrument still works; an early stop then keeps its runs.
  }
}

/**
 * Calls the original `stream()` once. If it fails while setting up (an abort or timeout before
 * the first output, say), LangChain sends no end callback for the runs it started, so they end
 * here; the error itself is rethrown unchanged.
 */
async function streamOrEndRuns(
  original: Function,
  self: unknown,
  args: unknown[],
  call: StreamCall
): Promise<unknown> {
  try {
    const stream = await original.apply(self, args);
    safe(call.opened, "langchain.stream.opened", defaultInternalLogger);
    return stream;
  } catch (err) {
    call.stopped();
    throw err;
  }
}

/**
 * A stream given `{ signal }` or `{ timeout }`: LangChain's generator checks the signal before each pull and races
 * a pending pull against it, so an abort fails the stream without an end or error callback and
 * without returning the generator. One listener per call ends its runs on abort; the returned
 * function removes it, called when the stream ends. If the signal is already aborted, there is
 * nothing to remove or to follow. The abort error itself reaches the caller unchanged.
 */
function endRunsOnAbort(signal: unknown, call: StreamCall): (() => void) | undefined {
  const target = signal as
    | {
        aborted?: boolean;
        addEventListener?: (type: string, listener: () => void, options?: { once?: boolean }) => void;
        removeEventListener?: (type: string, listener: () => void) => void;
      }
    | undefined;
  if (
    typeof target !== "object" ||
    target === null ||
    typeof target.addEventListener !== "function" ||
    typeof target.removeEventListener !== "function"
  ) {
    return () => undefined;
  }
  if (target.aborted === true) {
    call.stopped();
    return undefined;
  }
  let attached = true;
  const onAbort = () => {
    attached = false;
    call.stopped();
  };
  target.addEventListener("abort", onAbort, { once: true });
  return () => {
    if (!attached) return;
    attached = false;
    const detach = () => target.removeEventListener?.("abort", onAbort);
    safe(detach, "langchain.stream.let_go", defaultInternalLogger);
  };
}

/**
 * Records the generator behind each stream `fromAsyncGenerator` makes (`generatorOf`), for the
 * `stream()` wrappers; behaviour is unchanged. Returns whether it wrapped.
 */
function wrapStreamSource(cls: Record<string, unknown>): boolean {
  const original = cls.fromAsyncGenerator as WrappedSuppressFn | undefined;
  if (typeof original !== "function" || original[STRUCT_WRAPPED]) return false;
  const wrapped: WrappedSuppressFn = function (this: unknown, generator: unknown) {
    const stream = (original as Function).apply(this, arguments) as unknown;
    try {
      if (typeof stream === "object" && stream !== null && typeof generator === "object" && generator !== null) {
        sharedGenerators().set(stream, generator as { return?: (...a: unknown[]) => unknown });
      }
    } catch {
      /* tracking only */
    }
    return stream;
  };
  wrapped[STRUCT_WRAPPED] = true;
  wrapped[SUPPRESS_ORIGINAL] = original;
  cls.fromAsyncGenerator = wrapped;
  return true;
}

/**
 * Wraps `Runnable.prototype.stream` for tracking only (no suppression, so provider calls inside
 * graph tools keep their spans): the runs a composed stream (`prompt.pipe(model).stream()`, a
 * sequence, a graph) starts join its own set, ended if the caller stops it early.
 */
function wrapRunnableStream(proto: Record<string, unknown>): boolean {
  const original = proto.stream as WrappedSuppressFn | undefined;
  if (typeof original !== "function" || original[STRUCT_WRAPPED]) return false;
  const wrapped: WrappedSuppressFn = function (this: unknown, ...args: unknown[]) {
    const activeOwner =
      (getStore()?.langchainHandler as StructCallbackHandler | undefined) ?? getSharedLangchain()?.handler;
    const explicitOwner = activeOwner === undefined ? findExplicitStructHandler(args) : undefined;
    const ownerHandler = activeOwner ?? explicitOwner;
    if (ownerHandler === undefined) {
      return (original as Function).apply(this, args);
    }
    const streamRuns = new Set<string>();
    const streamRunOwners: StreamRunOwners = new Map();
    return runWithContext({ streamRuns, streamRunOwners, langchainHandler: ownerHandler }, async () => {
      const call = streamCall(streamRuns, streamRunOwners, ownerHandler);
      const result = await streamOrEndRuns(original, this, args, call);
      endRunsOnReturn(result, call);
      return result;
    });
  };
  wrapped[STRUCT_WRAPPED] = true;
  wrapped[SUPPRESS_ORIGINAL] = original;
  proto.stream = wrapped;
  return true;
}

function wrapIteratorWithSuppression(
  streamLike: unknown,
  suppressedSnapshot: StructContext | undefined,
  call: StreamCall
): void {
  const it = streamLike as Partial<AsyncIterator<unknown>> & {
    [Symbol.asyncIterator]?: () => AsyncIterator<unknown>;
  };
  try {
    // The read is INSIDE the guard: a hostile/proxy Symbol.asyncIterator
    // getter throws on the property READ (not just the assignment), and this
    // runs synchronously right after `await original.stream()` resolves — an
    // escaped throw would reject the customer's successful call.
    if (!it || typeof it[Symbol.asyncIterator] !== "function") return;
    let onStream = true;
    const follow = (reader: AsyncIterator<unknown>) =>
      onStream && reader === it ? reader : readIn(suppressedSnapshot, reader, call.ended);
    // First what opens the stream. Without that, Struct may not see the app read it.
    call.letGo.push(followStream(it as AsyncIterable<unknown>, { follow, end: call.ended }));
    // LangChain's stream is its own reader, and native methods such as getReader() refuse a
    // stand-in. So these go on the stream itself. If one of them can't, the app does get a stand-in.
    for (const name of ["next", "return", "throw"] as const) {
      onStream = follows(call, it, name, { store: suppressedSnapshot, over: call.ended }) && onStream;
    }
  } catch {
    // Same hazard class as anthropic.ts's instrumentRawStream /
    // instrumentSyncIterable (Task-10 review fix): the LangChain-created
    // stream returned by `Runnable.prototype.stream` (a host-owned
    // IterableReadableStream-like object) may be frozen/sealed, or otherwise
    // have a non-writable/non-configurable Symbol.asyncIterator — assigning
    // to it throws a TypeError in strict mode. This call happens
    // synchronously inside `wrapSuppressedStreamShadow`'s async body, right
    // after `await original.apply(...)` resolves — an uncaught throw here
    // would turn the customer's SUCCESSFUL `.stream()` call into a rejected
    // promise purely because OUR suppression instrumentation couldn't
    // attach. Degrade gracefully instead: leave the stream's own iterator
    // untouched (the failed assignment never took effect) and let the
    // caller return the original object unchanged. Consequence: a raw
    // provider-SDK call made while consuming this stream won't see
    // `suppressGenAi` and may emit a duplicate chat span — acceptable;
    // breaking the host is not.
  }
}

function unpatchChatModelSuppression(): void {
  const protos = getSharedRegistry<Record<string, unknown>>("langchain:patchedProtos");
  for (const proto of protos.values()) {
    for (const method of SUPPRESSION_METHODS) {
      if (!Object.prototype.hasOwnProperty.call(proto, method)) continue;
      const current = proto[method] as WrappedSuppressFn | undefined;
      if (!current?.[STRUCT_WRAPPED]) continue;
      if (current[STRUCT_CREATED_OWN] === true) {
        delete proto[method];
      } else if (current[SUPPRESS_ORIGINAL]) {
        proto[method] = current[SUPPRESS_ORIGINAL];
      }
    }
  }
  protos.clear();
}

function restoreCallbackManager(cm: CallbackManagerModule["CallbackManager"]): void {
  const cfgFn = cm.configure as (ConfigureFn & { [STRUCT_WRAPPED]?: true; [SUPPRESS_ORIGINAL]?: ConfigureFn }) | undefined;
  if (cfgFn?.[STRUCT_WRAPPED] && cfgFn[SUPPRESS_ORIGINAL]) {
    cm.configure = cfgFn[SUPPRESS_ORIGINAL];
  }
  const syncFn = cm._configureSync as (ConfigureFn & { [STRUCT_WRAPPED]?: true; [SUPPRESS_ORIGINAL]?: ConfigureFn }) | undefined;
  if (syncFn?.[STRUCT_WRAPPED] && syncFn[SUPPRESS_ORIGINAL]) {
    cm._configureSync = syncFn[SUPPRESS_ORIGINAL];
  }
  const proto = cm.prototype as Record<string, WrappedSuppressFn | undefined>;
  for (const method of RUN_STARTS) {
    const start = proto[method];
    if (start?.[STRUCT_WRAPPED] && start[SUPPRESS_ORIGINAL]) proto[method] = start[SUPPRESS_ORIGINAL] as WrappedSuppressFn;
  }
}

export async function unpatch(): Promise<void> {
  const managers = getSharedRegistry<CallbackManagerModule["CallbackManager"]>("langchain:patchedCallbackManagers");
  for (const cm of managers.values()) {
    try {
      restoreCallbackManager(cm);
    } catch {
      /* ignore frozen manager */
    }
  }
  managers.clear();
  const callbacks = getSharedRegistry<CallbackManagerModule>("langchain:patchedCallbacks");
  for (const mod of callbacks.values()) {
    try {
      restoreCallbackManager(mod.CallbackManager);
    } catch {
      /* ignore frozen manager */
    }
  }
  callbacks.clear();
  unpatchChatModelSuppression();
  setSharedLangchain(undefined);
}

/**
 * Decide the (inheritable, local) pair to hand to the original
 * `configure`/`_configureSync` so our handler fires EXACTLY ONCE per run,
 * no matter how the caller already arranged their `inheritableHandlers` /
 * `localHandlers` (LangChain's `configure(inheritable, local, ...)`
 * parameter order — `args[0]`/`args[1]` at the call sites above).
 *
 * Dedup is by IDENTITY against `handler` (`state.handler`, our own exact
 * instance) — never by `name === "struct"`. A caller-supplied handler that
 * merely happens to be named "struct" (but isn't ours) must survive
 * untouched; matching by name would incorrectly strip or remove it.
 *
 * `existing`/`local` can each be `undefined`, a plain array of handlers, or
 * a `BaseCallbackManager` instance (has `.handlers`/`.addHandler`/
 * `.removeHandler`) — LangChain accepts both shapes for either parameter.
 *
 * Three cases, checked by identity via `containsHandler`:
 *   1. Not present in `local` at all — inject into `inheritable`
 *      (idempotent: `injectHandler` no-ops if it's already there, e.g. via
 *      legitimate inheritance from a parent run's already-configured
 *      inheritable list). This is the common case.
 *   2. Present in `local` only (not yet in `inheritable`) — do NOT inject.
 *      The local copy alone will fire once for this run; injecting a
 *      second (inheritable) copy would double-fire it, and there's no need
 *      to mutate the caller's local value to avoid that — simply not
 *      adding it to `inheritable` is enough.
 *   3. Present in BOTH already (e.g. the caller wired the exact same
 *      instance into both parameters themselves) — leaving both would
 *      double-fire regardless of what we do to `inheritable`, so as a
 *      narrow, targeted fallback we remove ONLY our exact instance from
 *      `local` (array: pure filter, no mutation of caller state; manager:
 *      its own sanctioned `removeHandler` API) and keep the inheritable
 *      copy, which is the one that also propagates to descendant runs.
 *
 *      EXCEPTION — aliased MANAGER (`inheritable === local`, the exact same
 *      `BaseCallbackManager` instance passed as BOTH configure args): that
 *      object has only ONE `.handlers` array and ONE `.inheritableHandlers`
 *      array. Calling `mgr.removeHandler(handler)` on it removes our handler
 *      from BOTH, on the ONE shared object — since `inheritable` and `local`
 *      are the same reference, that strips it from the "inheritable" side
 *      too, and struct fires ZERO times instead of once. In this case, do
 *      NOT call `removeHandler` at all: keep the shared manager instance on
 *      the inheritable side (unmodified — it still carries our handler and
 *      still propagates to descendant runs) and hand back an empty array for
 *      `local` so nothing double-delivers. This exception is manager-only:
 *      array aliasing (the same array reference passed as both parameters)
 *      has no such hazard — `removeHandlerFromLocal`'s array branch is a
 *      pure `.filter` that returns a new array without mutating the shared
 *      one `inheritable` still points at, so the general case below already
 *      handles it correctly (and preserves any other handlers on that array,
 *      which blanket-emptying to `[]` would incorrectly drop).
 */
function resolveConfigureHandlerArgs(
  inheritable: unknown,
  local: unknown,
  handler: StructCallbackHandler
): [unknown, unknown] {
  // If a descendant run already carries another Struct handler inherited from an
  // active parent run tree (e.g. SDK A started a composed stream before SDK B
  // initialized), keep that tree on its owning handler rather than injecting B
  // beside A. Customer handlers merely named "struct" lack the internal symbol
  // brand and remain unaffected.
  if (containsOtherStructHandler(inheritable, handler) || containsOtherStructHandler(local, handler)) {
    return [inheritable, local];
  }
  const localHasIt = containsHandler(local, handler);
  if (!localHasIt) {
    return [injectHandler(inheritable, handler), local];
  }
  if (containsHandler(inheritable, handler)) {
    if (inheritable === local && !Array.isArray(local)) {
      // Aliased manager instance on both sides — see the EXCEPTION note
      // above. Keep it on the inheritable side and supply an empty local
      // value instead of calling removeHandler, which would mutate the one
      // shared object out from under both parameters.
      return [inheritable, []];
    }
    return [inheritable, removeHandlerFromLocal(local, handler)];
  }
  return [inheritable, local];
}

/** True when `v` contains a Struct-branded handler other than `handler`. */
function containsOtherStructHandler(v: unknown, handler: StructCallbackHandler): boolean {
  if (Array.isArray(v)) return v.some((h) => h !== handler && isStructHandler(h));
  const mgr = v as { handlers?: unknown[]; inheritableHandlers?: unknown[] } | null | undefined;
  if (!mgr) return false;
  if (Array.isArray(mgr.handlers) && mgr.handlers.some((h) => h !== handler && isStructHandler(h))) {
    return true;
  }
  return (
    Array.isArray(mgr.inheritableHandlers) &&
    mgr.inheritableHandlers.some((h) => h !== handler && isStructHandler(h))
  );
}

/** Identity check: does `v` (array or BaseCallbackManager-shaped) already
 *  contain our EXACT `handler` instance? */
function containsHandler(v: unknown, handler: StructCallbackHandler): boolean {
  if (Array.isArray(v)) return v.some((h) => h === handler);
  const mgr = v as { handlers?: unknown[] } | null | undefined;
  return !!mgr && Array.isArray(mgr.handlers) && mgr.handlers.some((h) => h === handler);
}

/**
 * Remove our exact `handler` instance from a LOCAL value — used only for
 * the narrow "present on both sides already" fallback in
 * `resolveConfigureHandlerArgs`. Array form is a pure filter (returns a new
 * array; the caller's array is never mutated). Manager form calls the
 * manager's own `removeHandler` (BaseCallbackManager's sanctioned API,
 * removes from both `.handlers` and `.inheritableHandlers`) — a targeted,
 * supported mutation, not raw array splicing.
 */
function removeHandlerFromLocal(v: unknown, handler: StructCallbackHandler): unknown {
  if (Array.isArray(v)) return v.filter((h) => h !== handler);
  const mgr = v as { removeHandler?: (h: unknown) => void } | null | undefined;
  if (mgr && typeof mgr.removeHandler === "function") mgr.removeHandler(handler);
  return v;
}

function injectHandler(existing: unknown, handler: StructCallbackHandler): unknown {
  if (existing == null) return [handler];
  if (Array.isArray(existing)) {
    if (existing.some((h) => h === handler)) return existing;
    return [...existing, handler];
  }
  // BaseCallbackManager instance: addHandler on it.
  const mgr = existing as {
    handlers?: unknown[];
    addHandler?: (h: unknown, inherit?: boolean) => void;
  };
  if (
    typeof mgr.addHandler === "function" &&
    !mgr.handlers?.some((h) => h === handler)
  ) {
    mgr.addHandler(handler, true);
  }
  return existing;
}

// ---------------------------------------------------------------------------
// Test-only export — mirrors anthropic.ts's `_wrapStreamForTest` pattern.
// Lets the mutation-guard test drive `wrapIteratorWithSuppression` directly
// against a synthetic (possibly frozen) stream-like object without needing
// to mock `@langchain/core`'s BaseChatModel prototype chain.
// ---------------------------------------------------------------------------

/** @internal */
export function _wrapIteratorWithSuppressionForTest(
  streamLike: unknown,
  suppressedSnapshot: ReturnType<typeof getStore>
): void {
  wrapIteratorWithSuppression(streamLike, suppressedSnapshot, streamCall(new Set(), new Map(), undefined));
}
