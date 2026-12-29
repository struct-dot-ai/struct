import { randomUUID } from "node:crypto";
import {
  context as otelContext,
  SpanKind,
  SpanStatusCode,
  trace,
  type Span,
  type Tracer,
} from "@opentelemetry/api";
import type { Logger } from "@opentelemetry/api-logs";

import {
  getAgentSpan,
  getManualAgentSpan,
  getMetadata,
  getPendingToolCalls,
  getSessionId,
  getStore,
  stampProviderOnce,
} from "../context.js";
import {
  isWithinScope,
  safe,
  withCapturedMetadata,
  type InternalLogger,
  type SpanMetadata,
  type StructSDK,
} from "../core.js";
import {
  ERROR_TYPE,
  EVENT_NAMES,
  EVENT_NAME,
  GEN_AI,
  LANGCHAIN,
  LANGCHAIN_FINISH_REASON_MAP,
  ROLE_TO_EVENT_NAME,
  STRUCT,
} from "../semconv.js";
import {
  safeJsonStringify,
  truncateAndSerialize,
  truncateParts,
} from "../truncation.js";
import { recordSpanError } from "../genai-content.js";
import {
  MODULE_PROVIDER_MAP,
  detectProvider,
  langchainMessageToRoleAndParts,
  langchainToInputMessages,
  langchainToOutputMessages,
  lastUserMessageParts,
} from "./langchain-content.js";
import {
  answerAttempts,
  setAnthropicUsage,
  type AnthropicUsage,
} from "./anthropic-usage.js";

type Serialized = {
  lc?: number;
  type?: string;
  id?: string[];
  kwargs?: Record<string, unknown>;
  name?: string;
};

type UnknownMessage = unknown;

interface ChatGenerationLike {
  text?: string;
  message?: UnknownMessage;
  generationInfo?: Record<string, unknown>;
}

interface LLMResultLike {
  generations: ChatGenerationLike[][];
  llmOutput?: Record<string, unknown>;
}

interface RunState {
  /** Span we created, if any. Undefined when this run was a filtered chain (we tracked the runId but did not emit a span). */
  span: Span | undefined;
  /**
   * The nearest ancestor span any CHILD of this run should be parented to.
   * For runs that own their own span, this is the span itself.
   * For runs we skipped (non-agent chains), this is the parent's effective span.
   * Critical: LangGraph fires chainStart for every internal node (Branch,
   * ChannelWrite, RunnableSequence, ...). Without this pass-through, child
   * chat/tool spans whose parentRunId points to one of those filtered chains
   * would lose their agent-span parent and get orphaned into their own trace.
   */
  effectiveParentSpan: Span | undefined;
  /**
   * `gen_ai.conversation.id` value for this run's span (LLM / tool /
   * retriever / agent). `undefined` means this run is session-less — we
   * never fabricate a conversation id just to fill this in.
   */
  sessionId: string | undefined;
  /**
   * The `gen_ai.conversation.id` of the nearest ``invoke_agent`` ancestor.
   * - For agent runs (kind="chain"), this is the run's own sessionId.
   * - For every other kind (llm, tool, retriever, skipped-chain), this is
   *   inherited from the parent run.
   * Used when a SUBAGENT starts so we can set ``struct.agent.parent_session_id``
   * on the new agent span — even when the subagent is spawned from inside a
   * tool (in which case the immediate parentRunId points at the tool, not
   * the outer agent).
   */
  nearestAgentSessionId: string | undefined;
  /**
   * The nearest ``invoke_agent`` ancestor SPAN — mirrors
   * ``nearestAgentSessionId`` but carries the span pointer itself so
   * descendants can re-parent onto it (e.g. prompt propagation) without
   * walking the run tree. For agent runs (kind="chain") this is the run's
   * own span; for every other kind it is inherited from the parent run.
   * Parity: python `_RunState.nearest_agent_span` / `_inherited_agent_span`.
   */
  nearestAgentSpan: Span | undefined;
  /**
   * LangGraph's ``langgraph_checkpoint_ns`` metadata value, recorded only on
   * TOOL runs that carried one. Used so `handleToolEnd`/`handleToolError`
   * can evict the corresponding entry from `checkpointNsToolSpans` — bounds
   * that map to the set of currently-live tool calls.
   */
  checkpointNs?: string;
  /**
   * Name of the tool the model was FORCED to call via `tool_choice` (e.g.
   * Anthropic `{type:"tool",name}` / OpenAI `{type:"function",function:{name}}`
   * shapes) — typically a structured-output extraction call, not a real
   * tool invocation. Recorded on the LLM run's state in
   * `handleChatModelStart` so `handleLLMEnd` can exclude the matching
   * tool_call from the pending-queue bridge and mark the response as JSON
   * output. Parity: python `_forced_tool_name` (langchain.py:410-432).
   */
  forcedToolName?: string;
  /**
   * The pending-tool-call queue THIS run pushes tool_call ids into
   * (`handleLLMEnd`) and pops them from (`handleToolStart`), keyed by tool
   * name, FIFO per name.
   *
   * PINNED at the run-tree ROOT (via `resolveRunOwnership`) as an OBJECT
   * REFERENCE and INHERITED unchanged (same reference, not a copy) by every
   * descendant — never re-derived, and never re-read off the live ALS frame,
   * at each callback. This is deliberate, and it is the OBJECT that must be
   * pinned, not merely a manual-vs-bare ownership decision: a descendant
   * run's callback can fire in a lost or foreign ALS frame (framework
   * scheduling, a transient `suppressGenAi` scope, or genuine async-boundary
   * loss), and a prior design that pinned only a `manualQueueOwned` boolean
   * but still routed the actual push/pop through the ALS-reading
   * `pushPendingToolCalls`/`popPendingToolCallId` helpers (context.ts) was
   * still broken: those helpers read `als.getStore()?.pendingToolCalls`,
   * i.e. whatever the CURRENT frame happens to hold. If `handleLLMEnd` and
   * `handleToolStart` fire in two DIFFERENT lost/foreign frames, the id gets
   * pushed into one transient store and popped from a different one — lost,
   * even though the boolean correctly said "manual" in both. Pushing and
   * popping directly against `r.toolCallQueue` (this field, read straight
   * off the run's own `RunState`) sidesteps the ALS frame entirely: whatever
   * object the ROOT captured is what every descendant reads and writes,
   * regardless of what ALS frame is live when its own callback runs.
   *
   * Threaded through the SAME `runId`/`parentRunId` chain as
   * `nearestAgentSpan`/`nearestAgentSessionId`, per `resolveRunOwnership`:
   *   - a child run (known `parentRunId`) INHERITS its parent's
   *     `toolCallQueue` object verbatim;
   *   - a run-tree ROOT with a live manual `struct.agent()` scope
   *     (`getManualAgentSpan()` truthy) captures `getPendingToolCalls()` —
   *     the SAME queue object `struct.agent()` seeded onto the ALS store
   *     (`pendingToolCalls: {}` in core.ts's `agent()`) and that manual
   *     `struct.tool()` calls pop from via `popPendingToolCallId`
   *     (context.ts). Capturing that object BY REFERENCE at the root
   *     callback (which necessarily runs in-frame, inside the live manual
   *     scope) keeps the RunState-pinned queue and the ALS store's
   *     `pendingToolCalls` permanently in sync — a manual `struct.tool()`
   *     autofill and a LangChain-driven push/pop are reading and writing the
   *     identical object, so neither can starve the other regardless of
   *     which one the customer's code happens to exercise;
   *   - a run-tree ROOT with no manual scope (bare mode) mints a fresh `{}`.
   *
   * Deliberately NOT implemented via `AsyncLocalStorage.enterWith()` (an
   * earlier considered approach, self-initializing the ALS store from this
   * handler): empirically, `enterWith` leaks across CONCURRENT top-level
   * runs (e.g. `Promise.all` of independent `.invoke()` calls) — it has no
   * notion of "this synchronous burst belongs to run A, not run B", so a
   * second sibling run's top-level callback firing in the same synchronous
   * execution (or even the same microtask-queue drain) sees the first run's
   * just-entered store and reuses it, silently bleeding ids across unrelated
   * runs. `runId`/`parentRunId` linkage is LangChain's own per-call identity
   * instead of an ambient context, so it cannot bleed regardless of
   * scheduling. See MOPUP-REPORT.md's "After fix" section for the empirical
   * `enterWith` repro that ruled it out.
   */
  toolCallQueue?: Record<string, string[]>;
  /**
   * The manual `struct.agent()` span (`getManualAgentSpan()`) that was live
   * when THIS run's `toolCallQueue` was captured or last re-captured —
   * `undefined` when the queue is bare (no manual scope owned it).
   *
   * Self-audit round 5 (FIX F): `resolveRunOwnership` compares this
   * against the CURRENT ambient `getManualAgentSpan()` to detect "a NEW
   * manual scope began mid-tree" — e.g. a nested `struct.agent()` opened
   * from inside a tool body, whose LangChain graph gets threaded as a CHILD
   * of the outer run tree (its `parentRunId` resolves — via `resolveParent`
   * — to a REAL tool/agent span, not the (inner) manual span, so it never
   * reaches the suppressed-twin branch in `handleChainStart` regardless of
   * how many skipped chains that branch's 0.3.14 generalization now walks
   * through). Before this field existed, a run with a
   * resolvable parent unconditionally inherited the parent's queue OBJECT,
   * even when the live manual scope had changed — so the inner agent's own
   * LangChain/tool autofill read and wrote the OUTER agent's queue instead
   * of its own, losing or cross-contaminating tool-call ids. When the
   * ambient manual span is unchanged (or bare, in both parent and child),
   * this still inherits verbatim — preserving the F2 frame-independence
   * fix (a merely lost/foreign ALS frame reads `getManualAgentSpan()` as
   * `undefined`, which never differs-and-is-truthy, so no spurious
   * re-capture happens there).
   */
  queueManualSpan?: Span;
  /**
   * The `struct.agent()` scope's effective metadata for this run's spans,
   * captured by `resolveRunOwnership` at the run-tree root, or when a manual
   * scope began mid-tree (nested inside `metadataScope`, when there is one),
   * and otherwise inherited from the parent run. Callbacks run inline
   * (`awaitHandlers`), so the live scope is the initiating run's; the nesting
   * check also keeps a callback invoked from another request's frame from
   * supplying that request's metadata. A nested `struct.agent()` inside a tool body keeps the
   * outer tool as its graph's parent span, so without this its spans would
   * inherit the outer scope's metadata from that parent.
   */
  scopeMetadata?: SpanMetadata;
  /** The open run this one is part of. */
  parent?: RunState;
  /** When something last happened in this run, or in one that is part of it (`performance.now()`). */
  lastActive?: number;
  /**
   * The manual span whose scope `scopeMetadata` came from, inherited with it.
   * Kept apart from `queueManualSpan`: the queue re-captures in a foreign
   * frame, and a metadata owner taken from there would let that request's
   * nested scopes pass the nesting check.
   */
  metadataScope?: Span;
  /**
   * `"suppressed-twin"`: a TOP-LEVEL chain start (no parentRunId) observed
   * while `struct.agent()` owns the run (`getManualAgentSpan()` set). We
   * register the run so descendants parent correctly, but emit NO span —
   * `span: undefined` here is load-bearing: `handleChainEnd`/
   * `handleChainError`'s `if (!r || !r.span) return;` guard then naturally
   * never ends the customer's manual span. Parity: python `"suppressed-twin"`
   * kind (langchain.py:685-698).
   */
  kind: "chain" | "llm" | "tool" | "retriever" | "skipped-chain" | "suppressed-twin";
}

/** Something happened in `run` now, and so in every run it is part of. */
function markActive(run: RunState): void {
  const now = performance.now();
  for (let each: RunState | undefined = run; each; each = each.parent) each.lastActive = now;
}

/**
 * LangChain's own objects for the open runs. Only that object reports the run's end. Once Node has
 * cleared it, nobody can: the app dropped the stream it was reading, and LangChain says nothing then.
 */
const runManagers =
  typeof FinalizationRegistry === "function" ? new FinalizationRegistry<() => void>((endRun) => endRun()) : undefined;

/**
 * The handler's runs. A run started inside a LangChain `stream()` also joins that stream's
 * `streamRuns` (set by Struct's stream wrappers), so cancelling the stream can end it. The set is
 * pinned when the run starts and the run leaves it on every terminal path (end, error, cancel),
 * whatever frame that runs in, so a long stream's set holds only its live runs.
 */
class StreamTrackedRuns<V extends RunState> extends Map<string, V> {
  private readonly _owners = new Map<
    string,
    { runs: Set<string>; owners?: Map<string, { cancelRuns(runs: Set<string>): void }> }
  >();

  constructor(private readonly _handler: { cancelRuns(runs: Set<string>): void }) {
    super();
  }

  override set(runId: string, run: V): this {
    super.set(runId, run);
    markActive(run);
    try {
      const store = getStore();
      const owner = store?.streamRuns;
      if (owner) {
        owner.add(runId);
        store?.streamRunOwners?.set(runId, this._handler);
        this._owners.set(runId, { runs: owner, owners: store?.streamRunOwners });
      }
    } catch {
      /* tracking is best effort; the run itself is recorded */
    }
    return this;
  }

  override delete(runId: string): boolean {
    const run = this.get(runId);
    if (run) runManagers?.unregister(run);
    const entry = this._owners.get(runId);
    if (entry) {
      entry.runs.delete(runId);
      entry.owners?.delete(runId);
      this._owners.delete(runId);
    }
    return super.delete(runId);
  }
}

/**
 * LangChain CallbackHandler — creates OTel spans from LangChain callbacks.
 *
 * LangChain supplies parentRunId with each nested run. Struct uses it to
 * link spans even when LangGraph schedules callbacks in another task.
 *
 * thread_id vs gen_ai.conversation.id
 * -----------------------------------
 * These are distinct concepts and Struct keeps them separate:
 *
 * - `config.configurable.thread_id` is LangGraph's checkpoint identifier,
 *   keying a conversation's state in the checkpointer. Multiple turns of
 *   the same conversation reuse one thread_id so history accumulates.
 *
 * - `gen_ai.conversation.id` is the OTel GenAI-spec conversation identifier
 *   and Struct's UI grouping unit — one value = one entry in the sessions
 *   list. It is one id per run: every span belonging to a top-level agent
 *   invocation AND any subagents it spawns shares the SAME
 *   `gen_ai.conversation.id`, so the whole call tree collapses into one
 *   session (OTel's `conversation.id` models "the thread", not "the
 *   agent").
 *
 * SUBAGENTS (an agent invoked from inside another's tool body) therefore
 * INHERIT the parent run's `gen_ai.conversation.id` rather than minting
 * their own. Structural linkage — "this invoke_agent span was spawned by
 * that one" — is carried separately via the `struct.agent.parent_session_id`
 * span attribute (what powers "Spawned by" / subagent navigation in the
 * UI), not by giving the subagent a different session id.
 *
 * A subagent MAY still be started with its own explicit thread_id (e.g. a
 * LangGraph checkpoint key distinct from the parent's). When that happens
 * we preserve it as `struct.agent.thread_id` for observability, but it does
 * NOT split the session — `gen_ai.conversation.id` still follows the
 * parent, because the grouping unit is the run, not the checkpoint.
 *
 * Chat / tool / retriever spans NEVER fabricate a conversation id. If no
 * ancestor run, metadata thread_id, or ambient session supplies one, the
 * span (and any log events it emits) simply omits `gen_ai.conversation.id`
 * — an orphan span with no session is preferable to a fake one that can
 * never be joined to anything else.
 *
 * End-user guidance:
 *   - Use thread_id per conversation; multi-turn chats reuse it.
 *   - Subagents inherit the enclosing run's session automatically; you
 *     don't need to (and shouldn't) pass a different thread_id purely to
 *     separate them — use `struct.agent.parent_session_id` /
 *     "Spawned by" navigation in the UI instead.
 */
export class StructCallbackHandler {
  readonly name = "struct";
  readonly lc_namespace: readonly string[] = ["struct", "callbacks"];
  readonly lc_serializable = false;
  // Run inline, in the frame of the run that fired the callback, never on
  // LangChain's shared background queue (which drains in whichever request's
  // frame is current): run-tree roots, queues and metadata scopes read the
  // live AsyncLocalStorage store, so they must read the initiating run's.
  // The handlers are synchronous; awaiting one costs a microtask.
  readonly awaitHandlers = true;
  readonly ignoreLLM = false;
  readonly ignoreChain = false;
  readonly ignoreAgent = false;
  readonly ignoreRetriever = false;
  readonly ignoreCustomEvent = true;
  /**
   * LangChain reads `raiseError` to decide whether a callback throw should
   * abort the user's run. We keep this `false` because every callback method
   * is wrapped in `safe()` and never throws — but a `true` here would tell
   * LangChain to surface our (impossible) throws into the user's call.
   * Locked by `test_handler_raiseError_is_false`.
   */
  readonly raiseError = false;

  /** Each run also joins the stream it started in (`streamRuns`), so a cancelled stream ends it. */
  private readonly runs = new StreamTrackedRuns<RunState>(this);
  private readonly internalLogger: InternalLogger;
  /**
   * Index of live `execute_tool` spans by their `langgraph_checkpoint_ns`,
   * keyed to an ARRAY of currently-live spans rather than a single span.
   *
   * The re-parenting trick this supports: LangGraph stamps a namespace
   * (`tools:<uuid>`) on a tool-call branch AND the same value on the
   * sub-agent graph that tool triggers, so a sub-agent's chain-start (whose
   * `parentRunId` points at the parent GRAPH — a sibling of the tool in the
   * run tree, not the tool itself) can look itself up by ns and re-parent
   * under its triggering tool call instead of landing as a sibling.
   *
   * That assumption — "ns is unique even across parallel same-named tool
   * calls" — is FALSE on every `@langchain/langgraph` release checked, up
   * to and including the latest published as of this writing (`1.4.7`, and
   * confirmed byte-identical on `main` at HEAD): `ToolNode.run()`
   * (`0.2.x`: `dist/prebuilt/tool_node.js`; `1.x`: moved to
   * `libs/langgraph-core/src/prebuilt/tool_node.ts`) invokes every parallel
   * `tool_call` within one step (`Promise.all(...map(call => this.runTool(
   * call, config, input)))`) with the exact SAME `config` object reference
   * — no per-call config cloning, no call-index-derived namespace — so
   * `config.metadata.langgraph_checkpoint_ns` collides across parallel
   * same-named tool calls in that step on every version, not just 0.2.x.
   * (One opt-in exception: routing tool calls through LangGraph `Send`
   * objects gets Pregel's normal per-task namespacing —
   * but `createReactAgent`/`ToolNode`'s default path does not use it.) If a
   * future release fixes this, update this comment with the version and
   * consider re-enabling direct pairing unconditionally on it. (Python's
   * `langgraph.prebuilt.tool_node.ToolNode._afunc` does not have this
   * problem: it calls `get_config_list(config, len(tool_calls))` to build a
   * genuinely per-call config before fanning out.)
   *
   * An array-per-ns (instead of one span per ns) makes the collision
   * DETECTABLE instead of silently last-write-wins: at consume time
   * (`handleChainStart`'s sub-agent lookup), exactly one live candidate for
   * the ns is an unambiguous pair (re-parent as before); zero or more than
   * one live candidates means we cannot tell which tool call the sub-agent
   * actually belongs to, so we deliberately do NOT re-parent — the
   * sub-agent falls back to the normal `resolveParent` chain (renders as a
   * graph sibling: degraded, but never wrong). Cross-wiring two unrelated
   * spans is worse than under-wiring one. Entries are evicted (their
   * specific span removed, not the whole ns bucket) in
   * `handleToolEnd`/`handleToolError` so the map never grows unboundedly and
   * so a tool call that finishes frees its slot for ambiguity resolution.
   * Parity: python `_tool_spans_by_ns` / `_checkpoint_ns` (python's
   * `langgraph` >= 1.2.0 does not need this same guard, since its ns values
   * never collide — see above).
   */
  private readonly checkpointNsToolSpans = new Map<string, Span[]>();

  constructor(
    private readonly sdk: StructSDK,
    private readonly tracer: Tracer,
    private readonly logger: Logger | undefined
  ) {
    this.internalLogger = sdk.getInternalLogger();
  }

  // ─── Chain / Agent (Pregel, AgentExecutor, custom Runnables) ─────────────

  handleChainStart = (
    chain: Serialized,
    inputs: unknown,
    runId: string,
    parentRunId?: string,
    _tags?: string[],
    metadata?: Record<string, unknown>,
    runType?: string,
    runName?: string
  ): void => {
    // Non-agent chain (RunnableSequence, ChannelWrite, Branch, internal
    // LangGraph nodes): don't create a span, but record the runId so
    // downstream children with parentRunId pointing here can still find
    // their effective parent span.
    if (!isAgentChain(chain, runType, runName, metadata)) {
      // Skipped chains inherit session from parent (so chat/tool spans
      // created under them stay tied to the enclosing agent's session).
      const sessionId = this.resolveSessionId(parentRunId, metadata);
      const { parentSpan } = this.resolveParent(parentRunId);
      this.runs.set(runId, {
        span: undefined,
        effectiveParentSpan: parentSpan,
        sessionId,
        nearestAgentSessionId: this.inheritedAgentSessionId(parentRunId),
        nearestAgentSpan: this.inheritedAgentSpan(parentRunId),
        ...this.resolveRunOwnership(parentRunId),
        kind: "skipped-chain",
      });
      return;
    }

    // Manual struct.agent() wins over the framework's chain — twin
    // suppression (ownership: manual > framework > provider).
    //
    // Generalized check (0.3.14; was: only a TOP-LEVEL chain, gated on
    // `if (!parentRunId)`): suppress THIS agent chain as a
    // "suppressed-twin" whenever a manual struct.agent() scope is live
    // (`getManualAgentSpan()`) AND the run's EFFECTIVE parent span —
    // resolved exactly like every other span's parent, via
    // `resolveParent`, which already walks THROUGH intervening
    // skipped-chains (RunnableSequence, ChannelWrite, Branch, a
    // `prompt | graph` composition, ...) — resolves to that manual span
    // itself. That condition means this run is the FIRST real agent chain
    // reachable from the manual root through ONLY skipped chains, with no
    // real framework `invoke_agent` in between.
    //
    // This SUBSUMES the old top-level-only case: a genuine top-level
    // chain's effective parent is `resolveParent`'s no-known-parent
    // fallback, `getAgentSpan()` — which core.ts's `agent()` seeds to the
    // SAME span object as `manualAgentSpan`, so it equals `manual`
    // whenever a manual scope is live. It ALSO now catches what the old
    // `!parentRunId` gate missed: `sdk.agent(() => sequence.invoke(...))`
    // wrapping `RunnableSequence -> CompiledStateGraph` (or any skipped
    // chain wrapping the real graph). The sequence is registered as a
    // `skipped-chain` whose `effectiveParentSpan` already resolves to the
    // manual span; the graph's chain-start DOES carry a `parentRunId` (the
    // sequence's) — which used to bypass this check entirely and fall
    // through to a REAL `invoke_agent`, emitting a duplicate — but now
    // resolves ITS OWN effective parent (via the same `resolveParent` every
    // other span uses) to the manual span too, and gets suppressed exactly
    // like a top-level twin would.
    //
    // A genuine nested sub-agent (agent -> tool -> sub-agent, or a
    // sub-agent spawned under a REAL framework `invoke_agent`) instead
    // resolves its effective parent to that real tool/agent SPAN — never
    // the manual span — so `parentSpan !== manual` and it is correctly NOT
    // suppressed, emitting its own `invoke_agent` as before.
    //
    // Record the run pointing at the manual span so descendants parent
    // under it — but emit NO twin invoke_agent span, and NEVER end the
    // manual span from chain callbacks (span: undefined guards that via
    // the `if (!r || !r.span) return;` early-returns in
    // handleChainEnd/handleChainError).
    //
    // Python parity note: `struct-sdk-python`'s `on_chain_start`
    // (langchain.py:681-698) gates the identical suppression on
    // `parent_key is None` — i.e. Python has this SAME top-level-only
    // limitation today; it is not something this TS fix introduces or
    // widens. This fix intentionally puts TS ahead of Python on the
    // RunnableSequence/skipped-chain-wrapped-graph scenario until a
    // matching Python fix lands — filed as a follow-up rather than silently
    // diverging.
    const manual = getManualAgentSpan();
    const { parentSpan, parentSpanIsAgent: parentSpanIsAgentChain } =
      this.resolveParent(parentRunId);
    void parentSpanIsAgentChain;
    const parentAgentSessionId = this.inheritedAgentSessionId(parentRunId);
    if (manual && parentSpan === manual) {
      // Self-audit round 5 (FIX C): `getSessionId()` alone is the AMBIENT
      // session — `undefined` for a SESSION-LESS manual `struct.agent()`
      // (no explicit/enclosing sessionId; core.ts never fabricates one for
      // its OWN span). Python still gives the suppressed-twin's
      // descendants a COHERENT conversation.id in that case: it resolves
      // `session_id` via `_resolve_agent_session_id` (metadata thread_id,
      // then ambient session, then a fresh UUID) BEFORE checking manual
      // ownership, then falls back to it — `_current_session_id.get(None)
      // or session_id` (langchain.py:685-696) — rather than leaving the
      // suppressed-twin subtree session-less just because the manual scope
      // itself chose not to fabricate one. Mirror that fallback exactly:
      // ambient session first, else the same resolution a real invoke_agent
      // for THIS run would use — `resolveAgentSessionId(metadata,
      // parentAgentSessionId)`, identical to the real-agent path below, so
      // a suppressed twin reached through skipped chains resolves exactly
      // like the real invoke_agent it stands in for would (for a genuinely
      // top-level twin, parentAgentSessionId is undefined, same as before).
      const session =
        getSessionId() ?? this.resolveAgentSessionId(metadata, parentAgentSessionId);
      this.runs.set(runId, {
        span: undefined,
        effectiveParentSpan: manual,
        sessionId: session,
        nearestAgentSessionId: session,
        nearestAgentSpan: manual,
        // Queue ownership generalizes the same way as everything else here:
        // `resolveRunOwnership` already inherits verbatim from a
        // registered parent (the skipped chain(s) in between) when the live
        // manual span matches what the parent captured, and only
        // re-captures `getPendingToolCalls()` fresh when there's no
        // resolvable parent (the genuinely-top-level case, matching the old
        // hardcoded direct-capture behavior) or a NEW nested manual scope
        // began (FIX F). No behavior change for the top-level twin; correct
        // inheritance for the new skipped-chain-reached twin.
        ...this.resolveRunOwnership(parentRunId),
        kind: "suppressed-twin",
      });
      return;
    }

    const agentName =
      runName ??
      extractClassName(chain) ??
      (typeof inputs === "object" && inputs
        ? (inputs as { name?: string }).name
        : undefined) ??
      "agent";

    // Agent-start: every agent invocation shares ONE gen_ai.conversation.id
    // with the run it belongs to — subagents INHERIT the parent agent's
    // session rather than minting their own (OTel: conversation.id models
    // the thread, not the agent). Only when there's no parent session at
    // all do we fall back to metadata.thread_id, the ambient session, or
    // (as a last resort, so agent spans always have a coherent id) a fresh
    // UUID.
    //
    // Convention (documented publicly):
    //   * thread_id is a LangGraph checkpoint identifier. Multiple turns
    //     of one conversation reuse a thread_id → we group them into one
    //     session.
    //   * Subagents don't need a distinct thread_id to appear distinctly —
    //     they surface via ``struct.agent.parent_session_id`` linkage
    //     ("Spawned by" navigation) while staying in the same session.
    //
    // A subagent MAY still supply its own thread_id (e.g. a distinct
    // LangGraph checkpoint key). We preserve that as ``struct.agent.thread_id``
    // below for observability, but it does not override the inherited
    // conversation.id.
    //
    // For the struct.agent.parent_session_id attribute, we need the
    // NEAREST agent ancestor's session — not just the immediate parent
    // run, which might be a tool span. That's what
    // ``inheritedAgentSessionId`` walks. Both `parentAgentSessionId` and
    // `parentSpan` were already resolved above (twin-suppression check),
    // and are reused verbatim here — the run tree hasn't changed between
    // the two reads within this single synchronous callback.
    const sessionId = this.resolveAgentSessionId(metadata, parentAgentSessionId);
    if (process.env.STRUCT_SDK_DEBUG === "1") {
      // eslint-disable-next-line no-console
      console.error(
        "[struct-sdk] agent-start",
        agentName,
        "metadata.thread_id=",
        (metadata as { thread_id?: string } | undefined)?.thread_id,
        "parent.agent.session=",
        parentAgentSessionId,
        "→ resolved session=",
        sessionId
      );
    }

    // LangChain agent-as-tool: a sub-agent graph runs as a SIBLING of its
    // triggering execute_tool (parentRunId points at the parent graph, not
    // the tool), so normal resolution would emit this invoke_agent as a
    // sibling. LangGraph stamps the tool branch and its sub-agent with the
    // same `langgraph_checkpoint_ns`, so on versions where that ns really is
    // unique per tool call we re-parent under the matching live execute_tool
    // span to nest natively (the UI's direct-tool-child path).
    //
    // But on every `@langchain/langgraph` release checked (0.2.x through the
    // latest published, 1.4.7 — see the doc comment on
    // `checkpointNsToolSpans`) the ns is NOT unique across parallel
    // same-named tool calls in one step — so we only ever act on an
    // UNAMBIGUOUS match: exactly one live tool span currently registered
    // under this ns. Zero candidates (no tool ever registered this ns, or it
    // already ended) or two-or-more candidates (a collision — we cannot tell
    // which tool call this sub-agent belongs to) both fall back to the
    // normal resolved parent instead of guessing. Cross-wiring two unrelated
    // spans is a worse outcome than under-wiring one to a sibling position.
    // Parity: python `delegating_tool_span` in `on_chain_start` (python's
    // `langgraph` does not need this ambiguity guard — see above).
    const ns = checkpointNs(metadata);
    const nsCandidates = ns ? this.checkpointNsToolSpans.get(ns) : undefined;
    const nsToolSpan =
      nsCandidates?.length === 1 ? nsCandidates[0] : undefined;
    const effectiveParent = nsToolSpan ?? parentSpan;
    const ownership = this.resolveRunOwnership(parentRunId);
    const parentCtx = withCapturedMetadata(
      effectiveParent ? trace.setSpan(otelContext.active(), effectiveParent) : otelContext.active(),
      ownership.scopeMetadata,
      "langchain.handleChainStart.capture_metadata",
      this.internalLogger
    );

    // Span creation can fail (custom tracer / broken context). Skip
    // run-state insertion when it does — end/error callbacks already
    // tolerate missing run state via the early `_runs.get(...) === undefined`
    // short-circuit at the top of each method.
    let span: Span | undefined;
    safe(
      () => {
        span = this.tracer.startSpan(
          `invoke_agent ${agentName}`,
          { kind: SpanKind.INTERNAL },
          parentCtx
        );
      },
      "langchain.handleChainStart.create_span",
      this.internalLogger
    );

    if (span === undefined) return;
    const startedSpan: Span = span;

    safe(
      () => {
        startedSpan.setAttribute(GEN_AI.OPERATION_NAME, "invoke_agent");
        // gen_ai.provider.name is stamped later by the first chat run under
        // this agent (write-once) — "langchain" is a framework, not a
        // provider, and the real one isn't known at chain start.
        startedSpan.setAttribute(GEN_AI.AGENT_NAME, String(agentName));
        // Do NOT set gen_ai.agent.id from sessionId — that conflates agent
        // identity (spec: stable agent-definition id) with a per-invocation
        // session. LangChain doesn't surface a stable agent-id to us, so we
        // leave the attribute unset. Callers who use struct.agent() directly
        // can pass their own agentId via the scope options.
        if (sessionId) startedSpan.setAttribute(GEN_AI.CONVERSATION_ID, sessionId);

        // A subagent may supply its own local thread_id distinct from the
        // inherited conversation.id (e.g. its own LangGraph checkpoint key).
        // Preserve it for observability WITHOUT letting it split the
        // session — struct.agent.thread_id is non-grouping metadata.
        const localThread = metadataThreadId(metadata);
        if (localThread && localThread !== sessionId) {
          startedSpan.setAttribute(STRUCT.AGENT_THREAD_ID, localThread);
        }

        // Link subagents back to the parent agent's session. Use the nearest
        // agent ancestor (NOT the immediate parent run) — a subagent spawned
        // from inside a tool has the tool as its immediate parent, but we want
        // to point at the outer agent's session.
        //
        // Always set when there's a parent agent — even if the value matches
        // sessionId. When the SDK's ambient session (e.g. ``struct.agent({
        // sessionId: convId })``) propagates through nested invoke_agent
        // spans, parent and child share sessionId. The attribute still
        // encodes the structural "this span has a parent agent"
        // relationship; the UI uses it to render an inline subagent
        // expansion under the triggering tool call (vs the "View sub-agent →"
        // drill-in flow used when sessionIds differ).
        if (parentAgentSessionId) {
          startedSpan.setAttribute(
            STRUCT.AGENT_PARENT_SESSION_ID,
            parentAgentSessionId
          );
        }

        // User prompt propagation — set gen_ai.input.messages on the agent
        // span so the waterfall UI shows the question without drilling into
        // chat spans.
        if (this.sdk.emitSpanContent) {
          const messages = extractChainInputMessages(inputs);
          if (messages && messages.length > 0) {
            startedSpan.setAttribute(
              GEN_AI.INPUT_MESSAGES,
              langchainToInputMessages(messages)
            );
          }
        }
      },
      "langchain.handleChainStart.set_attrs",
      this.internalLogger
    );

    this.runs.set(runId, {
      span: startedSpan,
      effectiveParentSpan: startedSpan,
      sessionId,
      // This agent IS itself the nearest agent ancestor for everything nested inside.
      nearestAgentSessionId: sessionId,
      nearestAgentSpan: startedSpan,
      // Unlike nearestAgentSessionId/nearestAgentSpan, this INHERITS rather
      // than owns — a nested subagent (bare mode) shares its ancestor's
      // queue so a tool call fired from deep inside a subagent's own
      // tool-call cycle still resolves against the same run-tree queue.
      ...ownership,
      kind: "chain",
    });
  };

  handleChainEnd = (_outputs: unknown, runId: string): void => {
    const r = this.takeEnded(runId);
    if (!r || !r.span) return;
    const span = r.span;
    safe(
      () => span.setStatus({ code: SpanStatusCode.OK }),
      "langchain.handleChainEnd.set_status",
      this.internalLogger
    );
    safe(
      () => span.end(),
      "langchain.handleChainEnd.span_end",
      this.internalLogger
    );
  };

  handleChainError = (err: Error, runId: string): void => {
    const r = this.takeEnded(runId);
    if (!r || !r.span) return;
    const span = r.span;
    safe(
      () => recordSpanError(span, err, this.sdk.emitSpanContent),
      "langchain.handleChainError.record_error",
      this.internalLogger
    );
    safe(
      () => span.end(),
      "langchain.handleChainError.span_end",
      this.internalLogger
    );
  };

  // ─── LLM / Chat model ────────────────────────────────────────────────────

  handleChatModelStart = (
    llm: Serialized,
    messages: UnknownMessage[][],
    runId: string,
    parentRunId?: string,
    extraParams?: Record<string, unknown>,
    _tags?: string[],
    metadata?: Record<string, unknown>,
    runName?: string
  ): void => {
    const provider = detectProviderFromSerialized(llm);
    // Note: we emit a chat span from the callback handler even when a
    // provider-direct SDK monkey-patch is also active. The two integration
    // layers often run against different @anthropic-ai/sdk instances due to
    // pnpm hoisting; skipping here would silently drop the only chat span.
    // Duplicate-span de-dup is done server-side if ever needed.

    const model =
      extractParam(extraParams, "model") ??
      extractParam(extraParams?.invocation_params, "model") ??
      extractParam(extraParams?.invocation_params, "modelName") ??
      extractParam(metadata, "ls_model_name") ??
      runName ??
      "unknown";

    const { parentSpan } = this.resolveParent(parentRunId);
    const ownership = this.resolveRunOwnership(parentRunId);
    const parentCtx = withCapturedMetadata(
      parentSpan ? trace.setSpan(otelContext.active(), parentSpan) : otelContext.active(),
      ownership.scopeMetadata,
      "langchain.handleChatModelStart.capture_metadata",
      this.internalLogger
    );

    // CLASS RULE: detection => propagation BEFORE any child-span telemetry —
    // a throwing tracer or failing chat-span write must not leave the healthy
    // ancestor agent provider-less. ("langchain" is the unknown-model
    // fallback sentinel, never propagated.) Parity: python
    // on_chat_model_start stamp_ancestor.
    safe(
      () => {
        const providerAncestor = this.inheritedAgentSpan(parentRunId);
        if (providerAncestor && provider !== "langchain") {
          stampProviderOnce(providerAncestor, provider);
        }
      },
      "langchain.handleChatModelStart.stamp_provider",
      this.internalLogger
    );

    let span: Span | undefined;
    safe(
      () => {
        span = this.tracer.startSpan(
          `chat ${model}`,
          { kind: SpanKind.CLIENT },
          parentCtx
        );
      },
      "langchain.handleChatModelStart.create_span",
      this.internalLogger
    );

    if (span === undefined) return;
    const startedSpan: Span = span;

    const sessionId = this.resolveSessionId(parentRunId, metadata);

    safe(
      () => {
        startedSpan.setAttribute(GEN_AI.OPERATION_NAME, "chat");
        startedSpan.setAttribute(GEN_AI.PROVIDER_NAME, provider);
        startedSpan.setAttribute(GEN_AI.REQUEST_MODEL, String(model));
        if (sessionId) startedSpan.setAttribute(GEN_AI.CONVERSATION_ID, sessionId);

        setRequestAttrsFromInvocation(startedSpan, extraParams?.invocation_params);

        const flat = messages.flat();
        if (flat.length > 0) {
          startedSpan.setAttribute(STRUCT.INPUT_MESSAGE_COUNT, flat.length);
          if (this.sdk.emitEvents && this.logger) {
            emitMessageEvents(this.logger, flat, provider, sessionId, startedSpan);
          }
          if (this.sdk.emitSpanContent) {
            startedSpan.setAttribute(
              GEN_AI.INPUT_MESSAGES,
              langchainToInputMessages(flat)
            );
          }
          // Propagate the most recent user message onto the nearest AGENT
          // span — never a tool/chat span. `resolveParent(...).parentSpan`
          // is the immediate parent (which may be a tool span when the chat
          // fires from inside a tool body), so we must use the cached
          // nearest-agent-ancestor lookup instead. Parity: python
          // `_find_agent_ancestor` used at `on_chat_model_start` (:905-907).
          const ancestorAgentSpan = this.inheritedAgentSpan(parentRunId);
          if (ancestorAgentSpan) this.propagateUserPrompt(ancestorAgentSpan, flat);
        }
      },
      "langchain.handleChatModelStart.set_attrs",
      this.internalLogger
    );

    this.runs.set(runId, {
      span: startedSpan,
      effectiveParentSpan: startedSpan,
      sessionId,
      nearestAgentSessionId: this.inheritedAgentSessionId(parentRunId),
      nearestAgentSpan: this.inheritedAgentSpan(parentRunId),
      // No `parentRunId` here means a graph-less bare chat flow (e.g. a
      // bound-tools chat model invoked directly, no AgentExecutor/graph
      // wrapping it) — this run IS the top level, so it gets a fresh queue
      // when bare, exactly like handleChainStart's top-level case.
      ...ownership,
      forcedToolName: extractForcedToolName(extraParams?.invocation_params),
      kind: "llm",
    });
  };

  /** A model gave the next piece of its answer. */
  handleLLMNewToken = (_token: string, _idx: unknown, runId: string): void => this.stillActive(runId);

  /** Something happened in a run just now. If the app drops it later, it ends at the last such time. */
  stillActive = (runId: string): void => {
    const r = this.runs.get(runId);
    if (r) markActive(r);
  };

  /** Takes a run off the open ones, because LangChain reported its end. */
  private takeEnded(runId: string): RunState | undefined {
    const r = this.runs.get(runId);
    if (r) markActive(r);
    this.runs.delete(runId);
    return r;
  }

  /**
   * End the runs a stream started that are still open, because its caller stopped it early and
   * LangChain sends no end or error callback then: chains, chat models, tools and retrievers,
   * the latest started first, so children end before their parents. Each span ends once, with
   * its status unset (not an error); finished runs are already gone. Other runs are untouched.
   * They end now, or at `endTime`.
   */
  cancelRuns = (runIds: Iterable<string>, endTime?: number): void => {
    for (const runId of [...runIds].reverse()) {
      const r = this.runs.get(runId);
      if (!r) continue;
      this.runs.delete(runId);
      // A cancelled tool's later end callback finds no run, so its namespace entry goes now.
      this.evictCheckpointNsSpan(r.checkpointNs, r.span);
      const span = r.span;
      if (span) safe(() => span.end(endTime), "langchain.cancelRuns.span_end", this.internalLogger);
    }
  };

  /**
   * `runManager` is LangChain's object for a run. Once it is gone, the run ends as if the app had
   * stopped it when something last happened in it.
   */
  watchRun = (runManager: { runId: string }): void => {
    const { runId } = runManager;
    const r = this.runs.get(runId);
    if (!r) return;
    const endRun = () => {
      // An app can give a later run the same id. That one goes on.
      if (this.runs.get(runId) === r) this.cancelRuns([runId], r.lastActive);
    };
    runManagers?.register(runManager, () => safe(endRun, "langchain.watch_run.end", this.internalLogger), r);
  };

  /** The number of runs still open (for tests). */
  get openRuns(): number {
    return this.runs.size;
  }

  /** The tool spans held per checkpoint namespace (for tests). */
  get checkpointNsSpans(): number {
    let count = 0;
    for (const bucket of this.checkpointNsToolSpans.values()) count += bucket.length;
    return count;
  }

  handleLLMStart = (
    llm: Serialized,
    prompts: string[],
    runId: string,
    parentRunId?: string,
    extraParams?: Record<string, unknown>,
    tags?: string[],
    metadata?: Record<string, unknown>,
    runName?: string
  ): void => {
    // Treat completion-style LLMs as chat with a single user message.
    const messages: UnknownMessage[][] = prompts.map((p) => [
      { _getType: () => "human", content: p },
    ]);
    this.handleChatModelStart(
      llm,
      messages,
      runId,
      parentRunId,
      extraParams,
      tags,
      metadata,
      runName
    );
  };

  handleLLMEnd = (output: LLMResultLike, runId: string): void => {
    const r = this.takeEnded(runId);
    if (!r || !r.span) return;
    const span = r.span;
    const sessionId = r.sessionId;

    safe(
      () => {
        const gen = output.generations?.[0]?.[0];
        const message = gen?.message;
        if (!message) return;
        setLlmResponseAttrs(
          span,
          this.sdk,
          this.logger,
          message,
          (span as unknown as { attributes?: Record<string, unknown> }).attributes?.[
            GEN_AI.PROVIDER_NAME
          ] as string | undefined,
          sessionId
        );
      },
      "langchain.handleLLMEnd.set_response_attrs",
      this.internalLogger
    );

    safe(
      () => {
        const gen = output.generations?.[0]?.[0];
        const message = gen?.message;
        if (!message) return;
        // Bridge tool_calls into the pending queue so @struct.tool() can autofill.
        const toolCalls = (message as { tool_calls?: unknown[] }).tool_calls;
        if (!Array.isArray(toolCalls) || toolCalls.length === 0) return;
        const pairs: Array<[string, string]> = [];
        let forcedToolConsumed = false;
        for (const tc of toolCalls) {
          if (tc && typeof tc === "object") {
            const n = (tc as { name?: unknown }).name;
            const id = (tc as { id?: unknown }).id;
            if (typeof n === "string" && typeof id === "string" && n && id) {
              // A forced tool_choice (structured output extraction) is not a
              // real tool call the agent should autofill via @struct.tool() —
              // exclude it from the pending queue. Parity: python forced-tool
              // exclusion in `on_llm_end` (langchain.py:998-1027).
              if (n === r.forcedToolName) {
                forcedToolConsumed = true;
                continue;
              }
              pairs.push([n, id]);
            }
          }
        }
        if (pairs.length > 0 && r.toolCallQueue) {
          // Push directly onto the RunState-PINNED queue OBJECT (decided
          // once at the run-tree root and inherited by reference — see
          // RunState's `toolCallQueue` doc comment), NOT via the
          // ALS-reading `pushPendingToolCalls` helper: this run's callback
          // may fire in a lost/foreign ALS frame, and reading/writing the
          // pinned object directly sidesteps that entirely (in manual mode
          // this object IS the same one context.ts's ALS-scoped helpers
          // read, since it was captured via `getPendingToolCalls()` at the
          // run-tree root — see `resolveRunOwnership`).
          const q = r.toolCallQueue;
          for (const [name, id] of pairs) {
            (q[name] ??= []).push(id);
          }
        }
        if (forcedToolConsumed) {
          span.setAttribute(GEN_AI.OUTPUT_TYPE, "json");
        }
      },
      "langchain.handleLLMEnd.record_pending_tool_calls",
      this.internalLogger
    );

    safe(
      () => span.setStatus({ code: SpanStatusCode.OK }),
      "langchain.handleLLMEnd.set_status",
      this.internalLogger
    );
    safe(
      () => span.end(),
      "langchain.handleLLMEnd.span_end",
      this.internalLogger
    );
  };

  handleLLMError = (err: Error, runId: string): void => {
    const r = this.takeEnded(runId);
    if (!r || !r.span) return;
    const span = r.span;
    safe(
      () => recordSpanError(span, err, this.sdk.emitSpanContent),
      "langchain.handleLLMError.record_error",
      this.internalLogger
    );
    safe(
      () => span.end(),
      "langchain.handleLLMError.span_end",
      this.internalLogger
    );
  };

  // ─── Tool ────────────────────────────────────────────────────────────────

  handleToolStart = (
    tool: Serialized,
    input: string,
    runId: string,
    parentRunId?: string,
    _tags?: string[],
    metadata?: Record<string, unknown>,
    runName?: string
  ): void => {
    const toolName =
      runName ??
      (typeof tool === "object" && tool?.name) ??
      extractClassName(tool) ??
      "tool";

    const { parentSpan } = this.resolveParent(parentRunId);
    const queueOwnership = this.resolveRunOwnership(parentRunId);
    const parentCtx = withCapturedMetadata(
      parentSpan ? trace.setSpan(otelContext.active(), parentSpan) : otelContext.active(),
      queueOwnership.scopeMetadata,
      "langchain.handleToolStart.capture_metadata",
      this.internalLogger
    );

    let span: Span | undefined;
    safe(
      () => {
        span = this.tracer.startSpan(
          `execute_tool ${toolName}`,
          { kind: SpanKind.INTERNAL },
          parentCtx
        );
      },
      "langchain.handleToolStart.create_span",
      this.internalLogger
    );

    if (span === undefined) return;
    const startedSpan: Span = span;

    const sessionId = this.resolveSessionId(parentRunId, metadata);

    safe(
      () => {
        startedSpan.setAttribute(GEN_AI.OPERATION_NAME, "execute_tool");
        // No gen_ai.provider.name: the spec's execute_tool span does not
        // define that attribute.
        startedSpan.setAttribute(GEN_AI.TOOL_NAME, String(toolName));

        // Tool call id from metadata (LangChain passes it there for ToolCall
        // inputs) or fallback to the pending queue populated by the LLM's
        // tool_calls — popped directly off THIS run's PINNED queue OBJECT
        // (`queueOwnership.toolCallQueue`, inherited from the run-tree root —
        // see RunState's `toolCallQueue` doc comment), NOT via the
        // ALS-reading `popPendingToolCallId` helper: this callback may fire
        // in a lost/foreign ALS frame, and popping from the pinned object
        // directly sidesteps that entirely (in manual mode this object IS
        // the same one context.ts's ALS-scoped helpers read/write, since it
        // was captured via `getPendingToolCalls()` at the run-tree root).
        const callId =
          (metadata?.tool_call_id as string | undefined) ??
          extractToolCallIdFromInput(input) ??
          popFromQueue(queueOwnership.toolCallQueue, String(toolName));
        if (callId) startedSpan.setAttribute(GEN_AI.TOOL_CALL_ID, callId);

        if (sessionId) startedSpan.setAttribute(GEN_AI.CONVERSATION_ID, sessionId);

        if (this.sdk.captureContent && input !== undefined) {
          startedSpan.setAttribute(
            GEN_AI.TOOL_CALL_ARGUMENTS,
            safeJsonStringify(input).slice(0, 8192)
          );
        }
      },
      "langchain.handleToolStart.set_attrs",
      this.internalLogger
    );

    const tool_ns = checkpointNs(metadata);

    this.runs.set(runId, {
      span: startedSpan,
      effectiveParentSpan: startedSpan,
      sessionId,
      nearestAgentSessionId: this.inheritedAgentSessionId(parentRunId),
      nearestAgentSpan: this.inheritedAgentSpan(parentRunId),
      // Carried forward (not re-resolved) so a bare sub-agent spawned from
      // inside this tool call inherits the SAME run-tree queue and pinned
      // ownership.
      ...queueOwnership,
      checkpointNs: tool_ns,
      kind: "tool",
    });

    // Index by checkpoint ns so a sub-agent graph triggered inside this tool
    // (sharing this exact ns) can re-parent its invoke_agent span under us —
    // PUSH onto the ns's candidate list rather than overwrite it, since
    // `@langchain/langgraph@0.2.x` can hand two parallel same-named tool
    // calls the identical ns (see `checkpointNsToolSpans`'s doc comment).
    // Consume-side (`handleChainStart`) only acts when exactly one candidate
    // is live for the ns; a 2+ list here is exactly the collision case it's
    // built to detect.
    if (tool_ns !== undefined) {
      const bucket = this.checkpointNsToolSpans.get(tool_ns);
      if (bucket) bucket.push(startedSpan);
      else this.checkpointNsToolSpans.set(tool_ns, [startedSpan]);
    }
  };

  /**
   * Remove one specific span from its checkpoint-ns bucket (not the whole
   * bucket) — a sibling parallel tool call under the same colliding ns may
   * still be live and must keep its own candidate-list membership. Deletes
   * the ns key entirely once its bucket is empty so the map never grows
   * unboundedly.
   */
  private evictCheckpointNsSpan(ns: string | undefined, span: Span | undefined): void {
    if (ns === undefined || span === undefined) return;
    const bucket = this.checkpointNsToolSpans.get(ns);
    if (!bucket) return;
    const idx = bucket.indexOf(span);
    if (idx !== -1) bucket.splice(idx, 1);
    if (bucket.length === 0) this.checkpointNsToolSpans.delete(ns);
  }

  handleToolEnd = (output: unknown, runId: string): void => {
    const r = this.takeEnded(runId);
    this.evictCheckpointNsSpan(r?.checkpointNs, r?.span);
    if (!r || !r.span) return;
    const span = r.span;

    safe(
      () => {
        if (this.sdk.captureContent && output != null) {
          span.setAttribute(
            GEN_AI.TOOL_CALL_RESULT,
            safeJsonStringify(output).slice(0, 8192)
          );
        }
      },
      "langchain.handleToolEnd.set_result",
      this.internalLogger
    );
    safe(
      () => {
        if (toolOutputSignalsError(output)) {
          span.setAttribute(ERROR_TYPE, "tool_error");
          span.setStatus({
            code: SpanStatusCode.ERROR,
            message: "tool returned an error result",
          });
        } else {
          span.setStatus({ code: SpanStatusCode.OK });
        }
      },
      "langchain.handleToolEnd.set_status",
      this.internalLogger
    );
    safe(
      () => span.end(),
      "langchain.handleToolEnd.span_end",
      this.internalLogger
    );
  };

  handleToolError = (err: Error, runId: string): void => {
    const r = this.takeEnded(runId);
    this.evictCheckpointNsSpan(r?.checkpointNs, r?.span);
    if (!r || !r.span) return;
    const span = r.span;
    safe(
      () => recordSpanError(span, err, this.sdk.emitSpanContent),
      "langchain.handleToolError.record_error",
      this.internalLogger
    );
    safe(
      () => span.end(),
      "langchain.handleToolError.span_end",
      this.internalLogger
    );
  };

  // ─── Retriever ───────────────────────────────────────────────────────────

  handleRetrieverStart = (
    retriever: Serialized,
    query: string,
    runId: string,
    parentRunId?: string,
    _tags?: string[],
    metadata?: Record<string, unknown>,
    runName?: string
  ): void => {
    const name =
      runName ??
      (retriever as { name?: string } | undefined)?.name ??
      extractClassName(retriever) ??
      "retriever";

    const { parentSpan } = this.resolveParent(parentRunId);
    const ownership = this.resolveRunOwnership(parentRunId);
    const parentCtx = withCapturedMetadata(
      parentSpan ? trace.setSpan(otelContext.active(), parentSpan) : otelContext.active(),
      ownership.scopeMetadata,
      "langchain.handleRetrieverStart.capture_metadata",
      this.internalLogger
    );

    let span: Span | undefined;
    safe(
      () => {
        span = this.tracer.startSpan(
          `retrieval ${name}`,
          { kind: SpanKind.INTERNAL },
          parentCtx
        );
      },
      "langchain.handleRetrieverStart.create_span",
      this.internalLogger
    );

    if (span === undefined) return;
    const startedSpan: Span = span;

    const sessionId = this.resolveSessionId(parentRunId, metadata);

    safe(
      () => {
        startedSpan.setAttribute(GEN_AI.OPERATION_NAME, "retrieval");
        // No gen_ai.provider.name: not an inference span, and "langchain"
        // isn't a provider.
        startedSpan.setAttribute(GEN_AI.DATA_SOURCE_ID, String(name));
        if (sessionId) startedSpan.setAttribute(GEN_AI.CONVERSATION_ID, sessionId);

        if (this.sdk.captureContent && typeof query === "string") {
          startedSpan.setAttribute(
            GEN_AI.RETRIEVAL_QUERY_TEXT,
            query.slice(0, 4096)
          );
        }
      },
      "langchain.handleRetrieverStart.set_attrs",
      this.internalLogger
    );

    this.runs.set(runId, {
      span: startedSpan,
      effectiveParentSpan: startedSpan,
      sessionId,
      nearestAgentSessionId: this.inheritedAgentSessionId(parentRunId),
      nearestAgentSpan: this.inheritedAgentSpan(parentRunId),
      ...ownership,
      kind: "retriever",
    });
  };

  handleRetrieverEnd = (documents: unknown[], runId: string): void => {
    const r = this.takeEnded(runId);
    if (!r || !r.span) return;
    const span = r.span;

    safe(
      () => {
        if (Array.isArray(documents)) {
          span.setAttribute(GEN_AI.RETRIEVAL_DOCUMENTS, documents.length);
        }
      },
      "langchain.handleRetrieverEnd.set_doc_count",
      this.internalLogger
    );
    safe(
      () => span.setStatus({ code: SpanStatusCode.OK }),
      "langchain.handleRetrieverEnd.set_status",
      this.internalLogger
    );
    safe(
      () => span.end(),
      "langchain.handleRetrieverEnd.span_end",
      this.internalLogger
    );
  };

  handleRetrieverError = (err: Error, runId: string): void => {
    const r = this.takeEnded(runId);
    if (!r || !r.span) return;
    const span = r.span;
    safe(
      () => recordSpanError(span, err, this.sdk.emitSpanContent),
      "langchain.handleRetrieverError.record_error",
      this.internalLogger
    );
    safe(
      () => span.end(),
      "langchain.handleRetrieverError.span_end",
      this.internalLogger
    );
  };

  // ─── Internals ───────────────────────────────────────────────────────────

  private resolveParent(parentRunId?: string): {
    parentSpan: Span | undefined;
    parentSpanIsAgent: boolean;
  } {
    if (parentRunId) {
      const p = this.runs.get(parentRunId);
      if (p) {
        // Use the effective parent span, which correctly skips over
        // filtered chains (RunnableSequence, ChannelWrite, ...).
        return {
          parentSpan: p.effectiveParentSpan,
          parentSpanIsAgent: p.kind === "chain" || p.kind === "suppressed-twin",
        };
      }
    }
    return { parentSpan: getAgentSpan(), parentSpanIsAgent: true };
  }

  /**
   * Conversation-id resolution for chat/tool/retriever spans — INHERIT from
   * the parent run so everything rolls up under one gen_ai.conversation.id.
   * Returns `undefined` (never fabricates a UUID) when no ancestor run,
   * metadata thread_id, or ambient session supplies one — an orphan span
   * with no conversation.id is preferable to a fake one that can never be
   * joined to anything else (parity: python `_resolve_session_id`).
   */
  private resolveSessionId(
    parentRunId?: string,
    metadata?: Record<string, unknown>
  ): string | undefined {
    if (parentRunId) {
      const p = this.runs.get(parentRunId);
      if (p?.sessionId) return p.sessionId;
    }
    const threadId = metadataThreadId(metadata);
    if (threadId) return threadId;
    return getSessionId();
  }

  /**
   * Walk the run tree to find the nearest ``invoke_agent`` ancestor's
   * gen_ai.conversation.id.
   *
   * The immediate ``parentRunId`` might be a tool, LLM, retriever, or a
   * filtered RunnableSequence — none of which are agents themselves. We
   * populate ``nearestAgentSessionId`` at each run's creation so any
   * descendant can read it in O(1).
   *
   * Used to set ``struct.agent.parent_session_id`` on nested ``invoke_agent``
   * spans (our UI's "Spawned by" / "Subagents" linkage).
   */
  private inheritedAgentSessionId(parentRunId?: string): string | undefined {
    if (!parentRunId) return undefined;
    return this.runs.get(parentRunId)?.nearestAgentSessionId;
  }

  /**
   * Nearest ``invoke_agent`` ancestor SPAN — O(1) lookup, mirrors
   * ``inheritedAgentSessionId`` for the span pointer itself. Cached at every
   * RunState creation so descendants (and prompt propagation) can reach the
   * ancestor without walking a parent chain we don't retain.
   *
   * Unlike ``inheritedAgentSessionId``, a missing ``parentRunId`` falls back
   * to the ambient `getAgentSpan()` (matching `resolveParent`'s top-level
   * fallback) rather than `undefined` — a run with no LangChain parent may
   * still be nested inside a manually-created `struct.agent()` span.
   * Parity: python `_inherited_agent_span`.
   */
  private inheritedAgentSpan(parentRunId?: string): Span | undefined {
    if (!parentRunId) return getAgentSpan();
    return this.runs.get(parentRunId)?.nearestAgentSpan ?? getAgentSpan();
  }

  /**
   * Resolve the pending-tool-call queue OBJECT a run should push/pop
   * against for `gen_ai.tool.call.id` autofill, per `RunState.toolCallQueue`'s
   * doc comment.
   *
   * PINNED AT THE RUN-TREE ROOT, INHERITED DOWN AS THE SAME OBJECT
   * REFERENCE — this is the crux of the design, and it is the OBJECT that
   * must be pinned, not merely a manual-vs-bare boolean. Whenever a parent
   * run is known (`parentRunId` resolves to a live `RunState`), we copy its
   * `toolCallQueue` reference VERBATIM rather than re-deriving anything from
   * the live ALS frame. Only a run with no resolvable parent (a genuine
   * root, or an orphaned `parentRunId` whose `RunState` was never
   * registered) consults the live `getManualAgentSpan()` signal — and even
   * then, only ONCE, at that run's creation.
   *
   * Why the OBJECT, not just a boolean: a descendant run's OWN callback can
   * fire in a lost or foreign ALS frame — the LangChain FRAMEWORK layer
   * (`langchain.ts`'s `BaseChatModel.generate`/`.stream` patch) opens its
   * own short-lived ALS scope (`runWithContext({ suppressGenAi: true },
   * fn)`) around each chat completion, entirely independent of any customer
   * `struct.agent()` call; more generally, LangGraph's internal scheduling
   * can run a node's callback outside the async context that originally
   * held the manual scope. A design that pins only a manual-vs-bare
   * ownership BOOLEAN but still routes the actual push (`handleLLMEnd`) and
   * pop (`handleToolStart`) through the ALS-reading
   * `pushPendingToolCalls`/`popPendingToolCallId` helpers (context.ts) is
   * still broken: those helpers read whatever `pendingToolCalls` object is
   * on the CURRENT frame, so a push in one lost/foreign frame and a pop in a
   * DIFFERENT lost/foreign frame silently disagree, even though both frames
   * correctly resolved the same boolean. Operating directly on the
   * RunState-pinned `toolCallQueue` object sidesteps the ALS frame entirely
   * for both operations: whatever object the root observed is what the
   * whole run tree pushes into and pops from, regardless of ALS frame state
   * at either callback.
   *
   * Three cases:
   *   1. `parentRunId` resolves to a registered parent `RunState` — inherit
   *      `toolCallQueue` from it verbatim (decided once at the tree root) —
   *      UNLESS a NEW manual scope began mid-tree (see FIX F below).
   *   2. No parent (root, or an orphaned `parentRunId`) AND a MANUAL
   *      `struct.agent()` scope is live right now (`getManualAgentSpan()`
   *      set) — capture `getPendingToolCalls()`, the SAME object
   *      `struct.agent()` seeded onto the ALS store and that manual
   *      `struct.tool()` calls pop from via `popPendingToolCallId`
   *      (context.ts). Captured IN-FRAME here (this callback necessarily
   *      runs inside the live manual scope), so the RunState-pinned
   *      reference and the ALS store's `pendingToolCalls` stay identical.
   *   3. No parent AND no manual scope — this run IS the top of a bare run
   *      tree; mint a fresh queue `{}`.
   *
   * Self-audit round 5 (FIX F): case 1's "inherit verbatim" is only correct
   * when the parent's queue was captured under the SAME manual ownership
   * that is live right now. A NESTED manual `struct.agent()` — opened from
   * inside a tool body, whose own LangChain graph LangChain threads as a
   * CHILD of the outer run tree, parented on a REAL tool span rather than
   * reaching the manual span through skipped chains (so it never reaches
   * the suppressed-twin branch in `handleChainStart`) — would otherwise
   * silently inherit the OUTER run's
   * queue object, even though the CURRENT ambient `getManualAgentSpan()` is
   * the INNER agent's own (different) span and the inner agent's own
   * `pendingToolCalls` (a fresh object seeded by that inner `struct.agent()`
   * call) is what its descendants actually push/pop against. Detect this by
   * comparing the live `getManualAgentSpan()` against the PARENT run's
   * `queueManualSpan` (the manual span that owned the parent's queue): if
   * they differ and the live one is truthy, a new manual scope has begun —
   * re-capture `getPendingToolCalls()` fresh, exactly like case 2. When they
   * match (including both `undefined`, i.e. bare on both sides — preserves
   * the F2 frame-independence fix, where a merely lost/foreign ALS frame
   * reads as `undefined` and must NOT trigger a spurious re-capture),
   * inherit verbatim as before.
   */
  private resolveRunOwnership(parentRunId?: string): {
    toolCallQueue?: Record<string, string[]>;
    queueManualSpan?: Span;
    scopeMetadata?: SpanMetadata;
    metadataScope?: Span;
    parent?: RunState;
  } {
    const manual = getManualAgentSpan();
    const parent = parentRunId ? this.runs.get(parentRunId) : undefined;
    const live = manual
      ? { scopeMetadata: getMetadata() as SpanMetadata | undefined, metadataScope: manual }
      : {};
    if (parent) {
      const owner = parent.metadataScope;
      const metadata =
        manual && manual !== owner && (owner === undefined || isWithinScope(manual, owner))
          ? live
          : { scopeMetadata: parent.scopeMetadata, metadataScope: owner };
      if (manual && manual !== parent.queueManualSpan) {
        return { toolCallQueue: getPendingToolCalls() ?? {}, queueManualSpan: manual, ...metadata, parent };
      }
      return { toolCallQueue: parent.toolCallQueue, queueManualSpan: parent.queueManualSpan, ...metadata, parent };
    }
    return {
      toolCallQueue: manual ? (getPendingToolCalls() ?? {}) : {},
      queueManualSpan: manual,
      ...live,
    };
  }

  /**
   * Conversation-id resolution for AGENT spans — INHERIT from the parent
   * run first, so a subagent shares its outer agent's gen_ai.conversation.id
   * (one id per run; parity: python `_resolve_agent_session_id`). Only when
   * there's no parent session do we fall back to metadata.thread_id, the
   * ambient session, or — as a last resort, since agent spans should always
   * have a coherent id — a fresh UUID. A subagent's own divergent thread_id
   * (if any) is preserved separately as `struct.agent.thread_id`; see the
   * caller in `handleChainStart`.
   */
  private resolveAgentSessionId(
    metadata: Record<string, unknown> | undefined,
    parentSessionId: string | undefined
  ): string {
    if (parentSessionId) return parentSessionId; // inherit — one id per run
    const threadId = metadataThreadId(metadata);
    if (threadId) return threadId;
    const ambient = getSessionId();
    if (ambient) return ambient;
    return randomUUID(); // agents always get a coherent id
  }

  private propagateUserPrompt(parentSpan: Span, messages: UnknownMessage[]): void {
    try {
      // Parent-prompt preview is CONTENT — never emit it in ContentCaptureMode
      // .None (same gate as the anthropic/openai provider paths; kept in
      // EventOnly deliberately: shipped behavior the waterfall UI reads).
      if (!this.sdk.captureContent) return;
      const attrs = (parentSpan as unknown as { attributes?: Record<string, unknown> })
        .attributes;
      if (attrs && attrs[GEN_AI.INPUT_MESSAGES]) return;
      const parts = lastUserMessageParts(messages);
      if (!parts) return;
      parentSpan.setAttribute(
        GEN_AI.INPUT_MESSAGES,
        truncateAndSerialize([{ role: "user", parts }])
      );
    } catch {
      /* never fail telemetry */
    }
  }
}

// ─── helpers ─────────────────────────────────────────────────────────────────

/**
 * Only promote explicit agent classes to `invoke_agent`. LangGraph fires
 * chain-start for every internal node (`ChannelWrite`, `Branch`, `prompt`,
 * `tools`, `__start__`, etc.); those are plumbing, not user-meaningful
 * agent invocations, so we drop them to avoid flooding the waterfall.
 *
 * Users of non-standard agent frameworks can opt in by setting
 * `runType: "agent"` in the Runnable config.
 */
const AGENT_CLASSES = new Set([
  "AgentExecutor",
  "CompiledStateGraph",
  "CompiledGraph",
  "Pregel",
  "LangGraph",
]);

/**
 * LangChain/LangGraph fires chain-start for every internal Runnable. In
 * Python, ``serialized`` is usually ``None`` for these, so we filter on
 * run_name via a denylist.
 * Parity: python `_INTERNAL_RUN_NAMES` (langchain.py:267-306).
 */
const INTERNAL_RUN_NAMES = new Set([
  // Runnable wiring/plumbing
  "RunnableSequence",
  "RunnableLambda",
  "RunnablePassthrough",
  "RunnableParallel",
  "RunnableBinding",
  "RunnableMap",
  "RunnableAssign",
  "RunnableBranch",
  "RunnableWithFallbacks",
  "RunnableEach",
  "RunnablePick",
  "RunnableGenerator",
  // Prompt templates
  "Prompt",
  "ChatPromptTemplate",
  "PromptTemplate",
  // langchain.agents (1.x) / legacy create_react_agent internal node names
  "agent",
  "tools",
  "call_model",
  "should_continue",
  "__start__",
  "__end__",
  // Output parsers — invoked as Runnables but not agents. LangChain's
  // ``langchain.agents.create_agent`` with ``ToolStrategy`` (or fallback
  // from ``ProviderStrategy`` on models without native structured output)
  // invokes these as a separate step and they fire on_chain_start.
  "PydanticToolsParser",
  "PydanticOutputParser",
  "JsonOutputParser",
  "JsonOutputToolsParser",
  "JsonOutputKeyToolsParser",
  "StrOutputParser",
  "OutputParser",
  "BaseOutputParser",
  "OpenAIToolsAgentOutputParser",
  "OpenAIFunctionsAgentOutputParser",
  // TS-ecosystem addition beyond the Python `_INTERNAL_RUN_NAMES` list: this
  // class only exists in @langchain/anthropic (JS), not in Python LangChain,
  // so the byte-identical port doesn't cover it. `ChatAnthropic
  // .withStructuredOutput(schema)` (without `include_raw`) internally chains
  // through @langchain/anthropic's AnthropicToolsOutputParser
  // (dist/output_parsers.js), which fires on_chain_start with this run name.
  // Do not remove this during a cross-SDK denylist diff against Python.
  "AnthropicToolsOutputParser",
  // TS-ecosystem addition beyond Python's `_INTERNAL_RUN_NAMES`: needed for
  // @langchain/langgraph 0.2.x internal sub-chains. `createReactAgent`'s
  // prompt-application step (dist/prebuilt/react_agent_executor.js,
  // `PROMPT_RUNNABLE_NAME = "prompt"`) is wired via
  // `RunnableLambda.from(...).withConfig({ runName: "prompt" })` and invoked
  // as a step INSIDE the "agent" Pregel node — so its own
  // `metadata.langgraph_node` is stamped with the PARENT node's name (e.g.
  // "agent"), not "prompt" itself, and the self-match rule (3 above) can't
  // suppress it. Confirmed live: this fires on_chain_start once per model
  // turn on installed @langchain/langgraph@0.2.74, producing spurious
  // `invoke_agent prompt` spans (live-parity REPORT.md). Python's
  // currently-resolved langgraph (1.2.0, via `create_agent`) doesn't hit
  // this — a LangGraph major-version confound, not something struct-sdk
  // controls. Do not remove this during a cross-SDK denylist diff against
  // Python.
  "prompt",
]);

const INTERNAL_RUN_NAME_PREFIXES = ["ChannelWrite<", "Branch<", "RunnableSequence<"];

/**
 * Threading-id metadata keys, in resolution order.
 *
 * Prefer the LangGraph checkpoint key. Accept session_id and conversation_id
 * when the caller supplies a conversation identifier through run metadata.
 */
const THREAD_KEYS = ["thread_id", "session_id", "conversation_id"] as const;

/**
 * Pull the conversation/thread id from a LangChain ``metadata`` dict.
 * Returns ``undefined`` if no recognised key is present as a non-empty
 * string, so callers chain to their own fallbacks (ambient session,
 * fresh UUID).
 */
function metadataThreadId(metadata: Record<string, unknown> | undefined): string | undefined {
  if (!metadata) return undefined;
  for (const key of THREAD_KEYS) {
    const v = metadata[key];
    if (typeof v === "string" && v.length > 0) return v;
  }
  return undefined;
}

/**
 * LangGraph stamps a unique `langgraph_checkpoint_ns` (`tools:<uuid>`) on
 * each tool-call branch, and the SAME value on the sub-agent graph that the
 * tool triggers — even across parallel same-named tool calls. Used to
 * re-parent a sub-agent's `invoke_agent` span under its triggering
 * `execute_tool` span. Returns the namespace, or `undefined` if absent.
 * Parity: python `_checkpoint_ns` (langchain.py:325-341).
 */
function checkpointNs(metadata: Record<string, unknown> | undefined): string | undefined {
  if (!metadata || typeof metadata !== "object") return undefined;
  const ns = metadata["langgraph_checkpoint_ns"];
  return typeof ns === "string" && ns.length > 0 ? ns : undefined;
}

/**
 * Only promote user-meaningful chains to `invoke_agent` spans.
 *
 * Decision order (parity: python `_is_agent_chain`, langchain.py:360-407):
 *
 * 1. Explicit `runType === "agent"` (legacy AgentExecutor) → agent.
 * 2. `chain` class identifies a Pregel/CompiledStateGraph → agent.
 * 3. `metadata.langgraph_node === runName` → INTERNAL Pregel node (every
 *    internal step of a `create_agent` Pregel fires chain-start with
 *    metadata.langgraph_node set to its node name; for real top-level
 *    agents or sub-agents the names differ or langgraph_node is absent).
 * 4. Known LangChain plumbing run names (denylist) → not agent.
 * 5. Otherwise, if there's a runName → agent (user-named chain).
 */
function isAgentChain(
  chain: Serialized,
  runType: string | undefined,
  runName: string | undefined,
  metadata: Record<string, unknown> | undefined
): boolean {
  if (runType === "agent") return true;
  const cls = extractClassName(chain);
  if (cls && AGENT_CLASSES.has(cls)) return true;
  // Internal Pregel node detection: LangGraph populates metadata with
  // `langgraph_node` (and `langgraph_step`) on every internal node
  // callback. The run_name of an internal node matches its langgraph_node;
  // for the top-level Pregel invocation, langgraph_node is absent; for a
  // sub-agent invoked from a tool body, langgraph_node may be set BUT
  // contains the *parent's* node name (e.g. "tools"), which differs from
  // the sub-agent's own run_name. So equality is the discriminator.
  if (metadata && runName) {
    const lgNode = metadata["langgraph_node"];
    if (typeof lgNode === "string" && lgNode && lgNode === runName) return false;
  }
  if (runName) {
    // LangChain names parametrized runnables `Base<...>` — e.g.
    // `RunnableParallel<raw>` and `RunnableAssign<parsed,parsing_error>`
    // from `with_structured_output(include_raw=True)`. Strip the `<...>`
    // so the base class matches the denylist instead of falling through to
    // the user-named-chain promotion below (a real production phantom-agent
    // bug found via a customer's structured-output topology).
    const baseName = runName.split("<", 1)[0];
    if (INTERNAL_RUN_NAMES.has(baseName)) return false;
    if (INTERNAL_RUN_NAME_PREFIXES.some((p) => runName.startsWith(p))) return false;
    return true; // user-named chain → promoted
  }
  return false;
}

function extractClassName(obj: Serialized | undefined): string | undefined {
  if (!obj) return undefined;
  if (Array.isArray(obj.id) && obj.id.length > 0) {
    const last = obj.id[obj.id.length - 1];
    if (typeof last === "string") return last;
  }
  if (typeof obj.name === "string") return obj.name;
  return undefined;
}

function detectProviderFromSerialized(llm: Serialized): string {
  const cls = extractClassName(llm) ?? "";
  const fake = { constructor: { name: cls }, _llmType: undefined };
  const byClass = detectProvider(fake);
  if (byClass !== "langchain") return byClass;
  // Module-path fallback (parity with python's _detect_provider_from_serialized):
  // an unknown/wrapped class under a known provider module (e.g.
  // langchain_openai) still resolves to the real provider.
  const ids = (llm as { id?: unknown }).id;
  const modulePath = Array.isArray(ids) && typeof ids[0] === "string" ? ids[0] : "";
  // SEGMENT-exact matching, scoped to langchain partner packages — substring
  // classified lookalikes (langchain_notopenai -> openai), and the value gets
  // write-once stamped onto agent spans, so a false positive is sticky.
  if (
    modulePath === "langchain" ||
    modulePath.startsWith("langchain_") ||
    modulePath.startsWith("langchain.")
  ) {
    const segments = modulePath.split(/[._]/).filter(Boolean);
    for (const [key, provider] of Object.entries(MODULE_PROVIDER_MAP)) {
      if (segments.includes(key)) return provider;
    }
  }
  return "langchain";
}

/** @internal */
export const _detectProviderFromSerializedForTest = detectProviderFromSerialized;

function extractParam(
  obj: unknown,
  key: string
): string | undefined {
  if (!obj || typeof obj !== "object") return undefined;
  const v = (obj as Record<string, unknown>)[key];
  return typeof v === "string" && v.length > 0 ? v : undefined;
}

/**
 * Extract the tool name the model was forced to call via `tool_choice`, if
 * any. Handles both provider shapes LangChain forwards in
 * `invocation_params.tool_choice`:
 *   - Anthropic: `{type:"tool", name}`
 *   - OpenAI:    `{type:"function", function:{name}}`
 * `invocation` is unknown-typed (LangChain's `extraParams.invocation_params`
 * is untyped provider passthrough) — every layer is defensively checked.
 * Parity: python `_forced_tool_name` (langchain.py:410-432).
 */
function extractForcedToolName(invocation: unknown): string | undefined {
  if (!invocation || typeof invocation !== "object") return undefined;
  const tc = (invocation as Record<string, unknown>)["tool_choice"];
  if (!tc || typeof tc !== "object") return undefined;
  const t = tc as Record<string, unknown>;
  if (t.type === "tool" && typeof t.name === "string") return t.name;
  if (t.type === "function") {
    const fn = t.function;
    if (fn && typeof fn === "object" && typeof (fn as Record<string, unknown>).name === "string") {
      return (fn as Record<string, string>).name;
    }
  }
  return undefined;
}

/**
 * `@langchain/anthropic` (JS) keys whose value is a negative sentinel
 * meaning "not set by the caller" rather than a real request parameter.
 * `dist/chat_models.js` defaults BOTH `topK` and `topP` to `-1` and always
 * includes them in `invocationParams()` as `top_k`/`top_p` — unlike
 * Python's `ChatAnthropic`, which never forwards `top_k`/`top_p` unless the
 * caller genuinely set them. Confirmed live: TS was stamping
 * `gen_ai.request.top_k = -1` on every chat span (live-parity REPORT.md).
 * Scoped tightly to these two keys — do NOT extend blanket-negative
 * filtering to `frequencyPenalty`/`presencePenalty`, which are legitimately
 * negative in OpenAI's real range (-2.0..2.0). JS-ecosystem sentinel;
 * python parity: absent-when-unset.
 */
const NEGATIVE_SENTINEL_KEYS = new Set(["topK", "top_k", "topP", "top_p"]);

function setRequestAttrsFromInvocation(
  span: Span,
  invocation: unknown
): void {
  if (!invocation || typeof invocation !== "object") return;
  const m = invocation as Record<string, unknown>;
  const mapping: Array<[string, string]> = [
    ["temperature", GEN_AI.REQUEST_TEMPERATURE],
    ["maxTokens", GEN_AI.REQUEST_MAX_TOKENS],
    ["max_tokens", GEN_AI.REQUEST_MAX_TOKENS],
    ["topP", GEN_AI.REQUEST_TOP_P],
    ["top_p", GEN_AI.REQUEST_TOP_P],
    ["topK", GEN_AI.REQUEST_TOP_K],
    ["top_k", GEN_AI.REQUEST_TOP_K],
    ["frequencyPenalty", GEN_AI.REQUEST_FREQUENCY_PENALTY],
    ["presencePenalty", GEN_AI.REQUEST_PRESENCE_PENALTY],
  ];
  for (const [src, dst] of mapping) {
    const v = m[src];
    if (typeof v !== "number") continue;
    if (NEGATIVE_SENTINEL_KEYS.has(src) && v < 0) continue;
    span.setAttribute(dst, v);
  }
  const stop = m.stop ?? m.stopSequences ?? m.stop_sequences;
  if (Array.isArray(stop) && stop.length > 0) {
    span.setAttribute(GEN_AI.REQUEST_STOP_SEQUENCES, stop as string[]);
  }
}

function setLlmResponseAttrs(
  span: Span,
  sdk: StructSDK,
  logger: Logger | undefined,
  message: unknown,
  provider: string | undefined,
  sessionId: string | undefined
): void {
  if (!message || typeof message !== "object") return;
  const m = message as Record<string, unknown>;
  const respMeta = (m.response_metadata as Record<string, unknown>) ?? {};

  const usage = m.usage_metadata as
    | {
        input_tokens?: number;
        output_tokens?: number;
        input_token_details?: { cache_read?: number; cache_creation?: number };
        output_token_details?: { reasoning?: number };
      }
    | undefined;
  // For an answer from its own cache, LangChain reports 0 tokens and passes along the first call's usage.
  const stored = usage?.input_tokens === 0 && usage.output_tokens === 0;
  // ChatAnthropic passes Anthropic's own usage along. Its usage_metadata covers
  // only the attempt that answered, and older versions leave out thinking.
  const anthropicUsage = stored ? undefined : (respMeta.usage as AnthropicUsage | undefined);
  if (anthropicUsage && answerAttempts(anthropicUsage).length > 0) {
    setAnthropicUsage(span, anthropicUsage);
  } else if (usage) {
    if (typeof usage.input_tokens === "number")
      span.setAttribute(GEN_AI.USAGE_INPUT_TOKENS, usage.input_tokens);
    if (typeof usage.output_tokens === "number")
      span.setAttribute(GEN_AI.USAGE_OUTPUT_TOKENS, usage.output_tokens);
    const cr = usage.input_token_details?.cache_read;
    const cc = usage.input_token_details?.cache_creation;
    if (typeof cr === "number" && cr > 0)
      span.setAttribute(GEN_AI.USAGE_CACHE_READ_INPUT_TOKENS, cr);
    if (typeof cc === "number" && cc > 0)
      span.setAttribute(GEN_AI.USAGE_CACHE_CREATION_INPUT_TOKENS, cc);
    const reasoning =
      usage.output_token_details?.reasoning ??
      anthropicUsage?.output_tokens_details?.thinking_tokens;
    if (typeof reasoning === "number" && reasoning > 0)
      span.setAttribute(GEN_AI.USAGE_REASONING_OUTPUT_TOKENS, reasoning);
  }

  const respModel =
    (typeof respMeta.model_name === "string" && respMeta.model_name) ||
    (typeof respMeta.model === "string" && respMeta.model) ||
    null;
  if (respModel) span.setAttribute(GEN_AI.RESPONSE_MODEL, respModel);

  const finish =
    (typeof respMeta.finish_reason === "string" && respMeta.finish_reason) ||
    (typeof respMeta.stop_reason === "string" && respMeta.stop_reason) ||
    null;
  if (finish) {
    const mapped = LANGCHAIN_FINISH_REASON_MAP[finish] ?? finish;
    span.setAttribute(GEN_AI.RESPONSE_FINISH_REASONS, [mapped]);
  }
  // Prefer the provider message id (`msg_...` / `chatcmpl-...`) from
  // response_metadata over LangChain's own run id. ChatAnthropic (and most
  // LangChain chat model adapters) place the real API-level id in
  // `response_metadata.id` while `message.id` carries a LangChain-internal
  // run id. gen_ai.response.id is used as the duplicate-detection
  // fingerprint downstream, so the provider id must take priority. The
  // LangChain run id is preserved under `langchain.run.id` (only when it
  // diverges) so consumers can still join back to LangChain run
  // data. Parity: python `_set_llm_response_attrs` (langchain.py:1560-1576).
  const providerId = typeof respMeta.id === "string" ? respMeta.id : undefined;
  const lcRunId = typeof m.id === "string" ? m.id : undefined;
  const respId = providerId ?? lcRunId ?? null;
  if (respId) {
    span.setAttribute(GEN_AI.RESPONSE_ID, respId);
    if (lcRunId && lcRunId !== respId) {
      span.setAttribute(LANGCHAIN.RUN_ID, lcRunId);
    }
  }

  if (sdk.emitEvents && logger) {
    emitChoiceEvent(logger, message, provider ?? "langchain", sessionId, span);
  }
  if (sdk.emitSpanContent) {
    span.setAttribute(GEN_AI.OUTPUT_MESSAGES, langchainToOutputMessages(message));
  }
}

// OTel logs convention for our emitted log events:
//   - Body column = event tag string (human-readable signal)
//   - LogAttributes["body"] = JSON-serialised structured payload
// Both emitMessageEvents and emitChoiceEvent bypass the central emitLogRecord
// helper in events.ts because they need to bind a specific span context (the
// callback handler creates spans directly and doesn't enter them with
// context.with). The flip is inlined at both sites.
function emitMessageEvents(
  logger: Logger,
  messages: UnknownMessage[],
  provider: string,
  sessionId: string | undefined,
  span: Span
): void {
  // Bind the log record's context to the chat span so the exported LogRecord
  // carries non-zero TraceId/SpanId. Using `otelContext.active()` here would
  // only work if the caller had entered `context.with(spanCtx, ...)` first —
  // the LangChain callback handler doesn't (it creates the span directly).
  const logCtx = trace.setSpan(otelContext.active(), span);
  for (let i = 0; i < messages.length; i++) {
    const { role, parts } = langchainMessageToRoleAndParts(messages[i]);
    const eventName = ROLE_TO_EVENT_NAME[role] ?? `gen_ai.${role}.message`;
    const payload = safeJsonStringify({ role, parts: truncateParts(parts) });
    logger.emit({
      body: eventName,
      context: logCtx,
      attributes: {
        [EVENT_NAME]: eventName,
        body: payload,
        [GEN_AI.PROVIDER_NAME]: provider,
        [GEN_AI.MESSAGE_INDEX]: i,
        ...(sessionId ? { [GEN_AI.CONVERSATION_ID]: sessionId } : {}),
      },
    });
  }
}

function emitChoiceEvent(
  logger: Logger,
  message: unknown,
  provider: string,
  sessionId: string | undefined,
  span: Span
): void {
  const { parts } = langchainMessageToRoleAndParts(message);
  const respMeta =
    (message && typeof message === "object"
      ? (message as { response_metadata?: Record<string, unknown> }).response_metadata
      : undefined) ?? {};
  const finish =
    (typeof respMeta.finish_reason === "string" && respMeta.finish_reason) ||
    (typeof respMeta.stop_reason === "string" && respMeta.stop_reason) ||
    "stop";
  const mapped = LANGCHAIN_FINISH_REASON_MAP[finish] ?? finish;
  const payload = safeJsonStringify({
    index: 0,
    finish_reason: mapped,
    message: { role: "assistant", parts: truncateParts(parts) },
  });
  logger.emit({
    body: EVENT_NAMES.CHOICE,
    context: trace.setSpan(otelContext.active(), span),
    attributes: {
      [EVENT_NAME]: EVENT_NAMES.CHOICE,
      body: payload,
      [GEN_AI.PROVIDER_NAME]: provider,
      ...(sessionId ? { [GEN_AI.CONVERSATION_ID]: sessionId } : {}),
    },
  });
}

function extractChainInputMessages(inputs: unknown): UnknownMessage[] | undefined {
  if (!inputs || typeof inputs !== "object") return undefined;
  const msgs = (inputs as { messages?: unknown }).messages;
  if (Array.isArray(msgs)) return msgs;
  return undefined;
}

function extractToolCallIdFromInput(input: unknown): string | undefined {
  if (input && typeof input === "object" && !Array.isArray(input)) {
    const id = (input as { id?: unknown }).id;
    if (typeof id === "string" && id.length > 0) return id;
  }
  return undefined;
}

/**
 * Pop the first pending tool_use id matching `name` from a RunState-pinned
 * (run-tree-scoped, not ALS-scoped) queue object. FIFO semantics identical
 * to `context.ts`'s `popPendingToolCallId` — see `RunState.toolCallQueue`.
 * Used for BOTH manual and bare ownership: in manual mode the queue object
 * passed in is the same one `getPendingToolCalls()` (context.ts) reads, so
 * popping here and popping via that ALS-scoped helper observe the same
 * state.
 */
function popFromQueue(
  queue: Record<string, string[]> | undefined,
  name: string
): string | undefined {
  if (!queue) return undefined;
  const ids = queue[name];
  if (!ids || ids.length === 0) return undefined;
  return ids.shift();
}


/**
 * Whether a LangChain tool OUTPUT signals in-band failure: a
 * ToolMessage with status "error", or an MCP-style isError/is_error
 * boolean-true flag on the top-level object. Mirrors python
 * langchain.on_tool_end semantics — keep in lockstep.
 */
function toolOutputSignalsError(output: unknown): boolean {
  if (typeof output !== "object" || output === null) return false;
  // Per-key probe isolation: a hostile getter on one key must not mask a
  // readable sibling. Mirrors python _tool_output_signals_error.
  return (
    probe(output, "status") === "error" ||
    probe(output, "isError") === true ||
    probe(output, "is_error") === true
  );
}

/** Isolated single-property read of untrusted host data (see core.ts
 * safeProbe — duplicated here because it is module-private there). */
function probe(obj: object, key: string): unknown {
  try {
    return (obj as Record<string, unknown>)[key];
  } catch {
    return undefined;
  }
}
