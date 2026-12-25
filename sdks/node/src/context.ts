import { AsyncLocalStorage } from "node:async_hooks";
import type { Span } from "@opentelemetry/api";

import { getGlobalState, peekGlobalState } from "./global-state.js";

export interface StructContext {
  sessionId?: string;
  conversationId?: string;
  agentSpan?: Span;
  pendingToolCalls?: Record<string, string[]>;
  /**
   * When true, a framework-layer integration (e.g. LangChain's
   * BaseChatModel.generate/.stream) already owns the chat span for the call
   * in progress. Provider-SDK patches (anthropic.ts) check this and skip
   * emitting their own chat span to avoid a duplicate.
   */
  suppressGenAi?: boolean;
  /**
   * Set by Struct's LangChain `stream()` wrappers: the live runs that stream started (containers,
   * chat models, tools, retrievers). When the caller stops the stream early, LangChain sends no
   * end callback, so the `return()` of the generator behind the stream ends these runs; without
   * it each early stop kept its runs, and their spans, forever.
   */
  streamRuns?: Set<string>;
  /**
   * Maps each active run ID in `streamRuns` to the `StructCallbackHandler` that recorded it,
   * so cancelling a stream with a pre-configured CallbackManager from another SDK cancels
   * each run on its actual owning handler.
   */
  streamRunOwners?: Map<string, { cancelRuns(runs: Set<string>): void }>;
  /**
   * The owning `StructCallbackHandler` of an active LangChain run tree. Inherited by
   * nested streams and descendant model calls so mid-stream SDK takeover or opt-out
   * keeps the existing tree's cleanup and provider suppression bound to its initiating handler.
   */
  langchainHandler?: unknown;
  /**
   * Set by `struct.agent()` while its body is running. Signals ownership:
   * when the LangChain callback handler sees a TOP-LEVEL chain start (no
   * parentRunId) while this is set, the manual `struct.agent()` call already
   * owns the `invoke_agent` span for this run — the handler must not emit a
   * duplicate ("twin") span, only register the run so descendants parent
   * under the manual span. Parity: python `_manual_agent_active` contextvar
   * (core.py:64-68).
   */
  manualAgentSpan?: Span;
  /**
   * The enclosing `struct.agent()` scopes' metadata, merged (inner wins).
   * `MetadataSpanProcessor` stamps it as `struct.metadata.*` on every span
   * started on Struct's provider inside the scope. Never Baggage:
   * propagated in-process only and exported as span attributes, never sent on
   * outgoing request headers. Parity: python `_current_metadata`.
   */
  metadata?: Readonly<Record<string, unknown>>;
  /** Set in work of Struct's own that goes on for a while, such as an export (`own-work.ts`). */
  ownWork?: true;
}

let fallbackAls: AsyncLocalStorage<StructContext> | undefined;

function peekAls(): AsyncLocalStorage<StructContext> | undefined {
  try {
    const storage = peekGlobalState()?.contextStorage;
    if (storage instanceof AsyncLocalStorage) {
      return storage as AsyncLocalStorage<StructContext>;
    }
  } catch {
    /* throwing contextStorage getter or hostile global state — degrade to module-local ALS */
  }
  return fallbackAls;
}

function getAls(): AsyncLocalStorage<StructContext> | undefined {
  try {
    const state = getGlobalState();
    const existing = state.contextStorage;
    if (existing instanceof AsyncLocalStorage) {
      return existing as AsyncLocalStorage<StructContext>;
    }
    const created = fallbackAls ?? new AsyncLocalStorage<StructContext>();
    try {
      state.contextStorage = created;
      return created;
    } catch {
      fallbackAls = created;
      return created;
    }
  } catch {
    try {
      if (fallbackAls === undefined) {
        fallbackAls = new AsyncLocalStorage<StructContext>();
      }
      return fallbackAls;
    } catch {
      return undefined;
    }
  }
}

export function getStore(): StructContext | undefined {
  try {
    return peekAls()?.getStore();
  } catch {
    return undefined;
  }
}

export function getSessionId(): string | undefined {
  return getStore()?.sessionId;
}

export function getConversationId(): string | undefined {
  return getStore()?.conversationId;
}

export function getAgentSpan(): Span | undefined {
  return getStore()?.agentSpan;
}

/**
 * The manually-created `struct.agent()` span for the currently-running
 * scope, if any. Read by the LangChain callback handler to detect
 * "manual struct.agent() wraps a top-level LangChain chain" and suppress
 * the twin `invoke_agent` span it would otherwise emit.
 */
export function getManualAgentSpan(): Span | undefined {
  return getStore()?.manualAgentSpan;
}

export function getMetadata(): Readonly<Record<string, unknown>> | undefined {
  return getStore()?.metadata;
}

export function getPendingToolCalls(): Record<string, string[]> | undefined {
  return getStore()?.pendingToolCalls;
}

/** True when a framework layer (e.g. LangChain) already owns the chat span. */
export function isGenAiSuppressed(): boolean {
  return getStore()?.suppressGenAi === true;
}

export function runWithContext<T>(patch: Partial<StructContext>, fn: () => T): T {
  let als: AsyncLocalStorage<StructContext> | undefined;
  let next: StructContext | undefined;
  try {
    als = getAls();
    if (als !== undefined) {
      const current = als.getStore() ?? {};
      next = { ...current, ...patch };
    }
  } catch {
    als = undefined;
  }
  if (als !== undefined && next !== undefined) {
    return als.run(next, fn);
  }
  return fn();
}

export function ensurePendingToolCallsSlot(): Record<string, string[]> {
  const store = getStore();
  if (store) {
    if (!store.pendingToolCalls) {
      store.pendingToolCalls = {};
    }
    return store.pendingToolCalls;
  }
  // No active store — nothing to attach to. Caller is expected to handle this.
  return {};
}

/**
 * Pop the first pending tool_use id matching `name`, or undefined.
 * FIFO semantics match Python struct-sdk-python.
 */
export function popPendingToolCallId(name: string): string | undefined {
  const pending = getPendingToolCalls();
  if (!pending) return undefined;
  const ids = pending[name];
  if (!ids || ids.length === 0) return undefined;
  return ids.shift();
}

/**
 * Push (name, id) pairs into the active pending-tool-calls slot.
 * Initializes a transient dict if no active agent scope.
 */
export function pushPendingToolCalls(pairs: readonly [string, string][]): void {
  if (pairs.length === 0) return;
  const store = getStore();
  if (!store) return;
  if (!store.pendingToolCalls) {
    store.pendingToolCalls = {};
  }
  for (const [name, id] of pairs) {
    if (!store.pendingToolCalls[name]) store.pendingToolCalls[name] = [];
    store.pendingToolCalls[name].push(id);
  }
}

/** Snapshot the store for wrapping async iterators. */
export function snapshotStore(): StructContext | undefined {
  const store = getStore();
  if (!store) return undefined;
  if (!store.pendingToolCalls) store.pendingToolCalls = {}; // materialize BEFORE copying so the queue object is shared by reference
  return { ...store };
}

export function runWithStore<T>(store: StructContext | undefined, fn: () => T): T {
  if (!store) return fn();
  let als: AsyncLocalStorage<StructContext> | undefined;
  try {
    als = getAls();
  } catch {
    als = undefined;
  }
  return als !== undefined ? als.run(store, fn) : fn();
}

/** Test-only: run `fn` inside a completely fresh context (no parent store). */
export function runInFreshContext<T>(fn: () => T): T {
  let als: AsyncLocalStorage<StructContext> | undefined;
  try {
    als = getAls();
  } catch {
    als = undefined;
  }
  return als !== undefined ? als.run({}, fn) : fn();
}

/**
 * Write-once `gen_ai.provider.name` on an invoke_agent span.
 *
 * The GenAI spec puts `gen_ai.provider.name` on invoke_agent spans, but the
 * layer that CREATES those spans (`struct.agent()`, the LangChain handler) is
 * provider-agnostic and can't know the value yet — only the child inference
 * call can. The first chat call within the agent scope stamps it (best
 * knowledge; first one wins); an agent that never reaches a model omits the
 * attribute rather than carrying a framework name. Parity: python
 * `_genai_content.stamp_provider_once`.
 */
const PROVIDER_STAMPED = Symbol.for("struct.providerStamped");

/**
 * Write-once `gen_ai.provider.name` on an invoke_agent span.
 *
 * Struct creates agentSpan in struct.agent() or the LangChain handler.
 * Struct marks the first successful provider write with a private symbol
 * on the span. The marker expires with the span.
 *
 * Semantics: "a real child provider" — racing children with different
 * providers may pick either; the sentinel is set only after a successful
 * write so a transient failure can be retried. Parity: python
 * `stamp_provider_once`.
 */
export function stampProviderOnce(
  agentSpan: Span | undefined,
  provider: string | undefined
): void {
  try {
    if (!agentSpan || !provider) return;
    const marked = agentSpan as unknown as Record<symbol, boolean>;
    if (marked[PROVIDER_STAMPED]) return;
    agentSpan.setAttribute("gen_ai.provider.name", provider);
    try {
      marked[PROVIDER_STAMPED] = true;
    } catch {
      /* frozen span — worst case a later child re-stamps a real provider */
    }
  } catch {
    /* never fail the application for telemetry */
  }
}

/** Stamp the ambient agent span with the child call's provider (write-once). */
export function propagateProviderToParent(provider: string | undefined): void {
  try {
    stampProviderOnce(getAgentSpan(), provider);
  } catch {
    /* never fail the application for telemetry */
  }
}
