import { context as otelContext, SpanStatusCode, trace, type Span } from "@opentelemetry/api";
import {
  SeverityNumber,
  type AnyValueMap,
  type Logger,
} from "@opentelemetry/api-logs";

import { getAgentSpan, getSessionId } from "./context.js";
import { ERROR_TYPE, EVENT_NAME, EVENT_NAMES, GEN_AI } from "./semconv.js";
import {
  safeJsonStringify,
  truncateAndSerialize,
  truncateParts,
} from "./truncation.js";

/** Part in the GenAI spec format (provider-agnostic, already mapped). */
export type Part = Record<string, unknown>;

/**
 * Low-level LogRecord emitter — the single home for the OTel logs data-model
 * wiring both providers share:
 * - `body` (log record body) = event-tag string
 * - `attributes.body` = JSON-serialised structured payload
 * - `gen_ai.provider.name` always stamped; `gen_ai.conversation.id` when a
 *   session is active.
 *
 * Span-context is taken from the EXPLICIT `span` when given. This matters on
 * async resolution paths (provider `.then` continuations): OTel context does
 * NOT auto-propagate there (the SDK installs no global context manager), so
 * `otelContext.active()` would drop the chat span and mis-link the record.
 * Passing the span explicitly pins the linkage. (ALS-derived values like the
 * session id DO propagate via async_hooks, so `getSessionId()` stays correct.)
 */
function emitLogRecord(
  logger: Logger,
  eventName: string,
  payload: string,
  extraAttrs: AnyValueMap,
  span?: Span
): void {
  const sessionId = getSessionId();
  const attributes: AnyValueMap = {
    [EVENT_NAME]: eventName,
    body: payload,
    ...extraAttrs,
  };
  if (sessionId) attributes[GEN_AI.CONVERSATION_ID] = sessionId;
  const ctx = span
    ? trace.setSpan(otelContext.active(), span)
    : otelContext.active();
  logger.emit({
    body: eventName,
    severityNumber: SeverityNumber.INFO,
    attributes,
    context: ctx,
  });
}

/** Emit ONE per-message LogRecord from already-built spec parts. */
export function emitMessageEvent(opts: {
  logger: Logger;
  role: string;
  parts: Part[];
  eventName: string;
  provider: string;
  messageIndex: number;
  span?: Span;
}): void {
  const { logger, role, parts, eventName, provider, messageIndex, span } = opts;
  emitLogRecord(
    logger,
    eventName,
    safeJsonStringify({ role, parts: truncateParts(parts) }),
    {
      [GEN_AI.PROVIDER_NAME]: provider,
      [GEN_AI.MESSAGE_INDEX]: messageIndex,
    },
    span
  );
}

/**
 * Emit the `gen_ai.choice` LogRecord. `finishReason` is already spec-mapped by
 * the caller (mapping is provider-specific). Omits `gen_ai.message.index`.
 */
export function emitChoiceEvent(opts: {
  logger: Logger;
  parts: Part[];
  finishReason: string;
  provider: string;
  span?: Span;
}): void {
  const { logger, parts, finishReason, provider, span } = opts;
  const payload = safeJsonStringify({
    index: 0,
    finish_reason: finishReason || "stop",
    message: { role: "assistant", parts: truncateParts(parts) },
  });
  emitLogRecord(
    logger,
    EVENT_NAMES.CHOICE,
    payload,
    { [GEN_AI.PROVIDER_NAME]: provider },
    span
  );
}

/**
 * Stamp the last user message on the parent invoke_agent span (write-once).
 * Provider-agnostic: the caller extracts the last user message's spec parts
 * (Anthropic message blocks vs Responses items differ); this only stamps them.
 */
export function propagateUserPromptToParent(
  lastUserParts: Part[] | undefined
): void {
  try {
    // Skip when the last user message has no parts (null/empty content). This
    // matches Python's `_genai_content.propagate_user_prompt_to_parent`
    // (`if not last_user_parts: return`) — an intentional parity-aligned delta
    // from the old Anthropic-only helper, which stamped an empty stub here.
    if (!lastUserParts || lastUserParts.length === 0) return;
    const agentSpan = getAgentSpan();
    if (!agentSpan) return;
    // The SDK span type doesn't expose `attributes` — brand-check the
    // ReadableSpan-like shape (same as the prior anthropic.ts inline helper).
    const agentAttrs = (
      agentSpan as unknown as { attributes?: Record<string, unknown> }
    ).attributes;
    if (agentAttrs && agentAttrs[GEN_AI.INPUT_MESSAGES]) return; // write-once
    agentSpan.setAttribute(
      GEN_AI.INPUT_MESSAGES,
      truncateAndSerialize([{ role: "user", parts: lastUserParts }])
    );
  } catch {
    /* never fail the application for telemetry */
  }
}

// ---------------------------------------------------------------------------
// Provider detection — platform-aware gen_ai.provider.name
// ---------------------------------------------------------------------------

export type ProviderClassNameRule = readonly [ReadonlySet<string>, string];
export type ProviderHostRule = readonly [(host: string) => boolean, string];

/**
 * Best-knowledge `gen_ai.provider.name` from a bound resource. TS twin of
 * python `_genai_content.detect_provider_from_resource`.
 *
 * The platform client flavors (@anthropic-ai/bedrock-sdk, /vertex-sdk,
 * AzureOpenAI) reuse the same resource prototypes as the first-party clients,
 * so the platform is read at call time from the resource's owning client:
 * EXACT constructor names up the prototype chain first (exact, not substring
 * — a class named `NotAzureOpenAI` must not match; subclasses match via their
 * inherited base's name), then per-platform `baseURL` host predicates matching
 * only official endpoint shapes.
 *
 * Takes the RESOURCE: the `_client` property access is a host-boundary read (a
 * proxied resource can throw from its getter), so it happens inside this
 * function's guard. Falls back whenever routing is not positively detectable;
 * never throws.
 */
export function detectProviderFromResource(
  resource: unknown,
  classNameRules: readonly ProviderClassNameRule[],
  hostRules: readonly ProviderHostRule[],
  fallback: string
): string {
  try {
    const client = (resource as { _client?: unknown } | null | undefined)
      ?._client;
    if (!client || typeof client !== "object") return fallback;
    let proto: unknown = Object.getPrototypeOf(client);
    while (proto) {
      const name = (proto as { constructor?: { name?: unknown } }).constructor
        ?.name;
      if (typeof name === "string") {
        for (const [names, provider] of classNameRules) {
          if (names.has(name)) return provider;
        }
      }
      proto = Object.getPrototypeOf(proto);
    }
    const raw = (client as { baseURL?: unknown }).baseURL;
    const host = raw ? new URL(String(raw)).hostname : "";
    if (host) {
      for (const [matchesHost, provider] of hostRules) {
        if (matchesHost(host)) return provider;
      }
    }
  } catch {
    /* detection must never fault the host call */
  }
  return fallback;
}

/**
 * Mark `span` failed by `err`: `error.type` and status ERROR always. With span
 * content on (`span_only`, `span_and_event`) the status message is the error's message and
 * `recordException` adds its message and stack; otherwise the status message is the type name
 * and the `exception` event carries only `exception.type`. Error text can quote prompts, tool
 * input or answers, so it goes where message content goes. Mirrors python `_record_span_error`.
 */
export function recordSpanError(span: Span, err: unknown, emitSpanContent: boolean): void {
  const errorType = err instanceof Error ? err.constructor.name : typeof err;
  span.setAttribute(ERROR_TYPE, errorType);
  if (emitSpanContent) {
    const message = err instanceof Error ? err.message : String(err);
    span.setStatus({ code: SpanStatusCode.ERROR, message });
    if (err instanceof Error) span.recordException(err);
    return;
  }
  span.setStatus({ code: SpanStatusCode.ERROR, message: errorType });
  if (err instanceof Error) {
    const type = typeof err.name === "string" && err.name ? err.name : errorType;
    span.addEvent("exception", { "exception.type": type });
  }
}

// ---------------------------------------------------------------------------
// Platform host predicates shared by the OpenAI and Anthropic integrations.
//
// Bedrock, Vertex and Snowflake each serve BOTH an OpenAI-compatible surface and
// the Anthropic Messages API on the same hosts, so both integrations need the
// same predicate, and pydantic-ai-style platform resolution relies on the two
// rule sets naming the same platform wherever they overlap. One copy here means
// they cannot drift. Official endpoint host shapes only: a generic cloud host
// (API gateway, storage, an arbitrary *.amazonaws.com or *.googleapis.com proxy)
// is NOT platform routing and stays on the fallback.
// Parity: python struct_sdk/_genai_content.py is_bedrock_host / is_vertex_host /
// is_snowflake_host.
// ---------------------------------------------------------------------------

// Bedrock's runtime endpoints, which serve both APIs. AWS: "bedrock-runtime.
// {region}.amazonaws.com (recommended) ... The OpenAI-compatible APIs are called
// on the /openai/v1 paths of this endpoint", and "bedrock-mantle.{region}.api.aws
// ... using the OpenAI-compatible endpoints and the Anthropic Messages API".
// Without the OpenAI side, a call from an unmodified OpenAI SDK reported
// first-party "openai" (seen in production as global.openai.gpt-6-sol). The
// mantle host ends in ".api.aws", not ".amazonaws.com".
export function isBedrockHost(host: string): boolean {
  if (
    (host.startsWith("bedrock-runtime.") ||
      host.startsWith("bedrock-runtime-fips.")) &&
    (host.endsWith(".amazonaws.com") || host.endsWith(".amazonaws.com.cn"))
  ) {
    return true;
  }
  return host.startsWith("bedrock-mantle.") && host.endsWith(".api.aws");
}

// Vertex AI's endpoints, global and regional. Google documents pointing an
// unmodified OpenAI client at "https://aiplatform.googleapis.com/v1/projects/
// {project_id}/locations/{location}/endpoints/openapi" or the
// "${LOCATION}-aiplatform.googleapis.com" form (read 2026-11-17). A generic GCP
// host (storage.googleapis.com) is not routing.
export function isVertexHost(host: string): boolean {
  return (
    host === "aiplatform.googleapis.com" ||
    host.endsWith("-aiplatform.googleapis.com")
  );
}

// A Snowflake ACCOUNT host (open-enum extension "snowflake"). Cortex serves its
// OpenAI-compatible Chat Completions surface (which "follows the OpenAI
// specification") and an Anthropic Messages surface ("follows the Anthropic
// specification and supports Claude models only") on paths of the customer's
// own <account-identifier>.snowflakecomputing.com host (read 2026-11-17). A
// suffix rule, never a bare snowflakecomputing.com.
export function isSnowflakeHost(host: string): boolean {
  return host.endsWith(".snowflakecomputing.com");
}
