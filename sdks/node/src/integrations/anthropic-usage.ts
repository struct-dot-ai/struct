import type { Span } from "@opentelemetry/api";

import { GEN_AI } from "../semconv.js";

/** Token counts from the Messages API: a whole response's, or one entry's in its `iterations`. */
export interface AnthropicUsage {
  type?: string;
  input_tokens?: number | null;
  output_tokens?: number | null;
  cache_read_input_tokens?: number | null;
  cache_creation_input_tokens?: number | null;
  output_tokens_details?: { thinking_tokens?: number | null } | null;
  iterations?: AnthropicUsage[] | null;
}

/**
 * A stream reports its counts as running totals, first in `message_start` and again in
 * `message_delta`, which leaves out or nulls the ones that haven't changed. The latest wins.
 */
export function updateUsage(usage: AnthropicUsage, reported: AnthropicUsage | null | undefined): void {
  for (const [key, value] of Object.entries(reported ?? {})) {
    if (value != null) (usage as Record<string, unknown>)[key] = value;
  }
}

/**
 * Every model that tried to answer. When one declines and a fallback model takes over, the
 * top-level counts cover only the one that answered.
 */
export function answerAttempts(usage: AnthropicUsage | undefined): AnthropicUsage[] {
  const entries = Array.isArray(usage?.iterations) ? usage.iterations : [];
  return entries.filter((entry) => entry?.type === "message" || entry?.type === "fallback_message");
}

export function setAnthropicUsage(span: Span, usage: AnthropicUsage): void {
  const attempts = answerAttempts(usage);
  const counted = attempts.length > 0 ? attempts : [usage];
  const total = (
    count: "input_tokens" | "output_tokens" | "cache_read_input_tokens" | "cache_creation_input_tokens"
  ): number => counted.reduce((sum, entry) => sum + (entry[count] ?? 0), 0);

  const cacheRead = total("cache_read_input_tokens");
  const cacheCreation = total("cache_creation_input_tokens");
  // Anthropic's input_tokens excludes cached tokens — add them back for the true total.
  span.setAttribute(GEN_AI.USAGE_INPUT_TOKENS, total("input_tokens") + cacheRead + cacheCreation);
  span.setAttribute(GEN_AI.USAGE_OUTPUT_TOKENS, total("output_tokens"));
  if (cacheRead) {
    span.setAttribute(GEN_AI.USAGE_CACHE_READ_INPUT_TOKENS, cacheRead);
  }
  if (cacheCreation) {
    span.setAttribute(GEN_AI.USAGE_CACHE_CREATION_INPUT_TOKENS, cacheCreation);
  }
  const thinking = usage.output_tokens_details?.thinking_tokens;
  if (thinking) {
    span.setAttribute(GEN_AI.USAGE_REASONING_OUTPUT_TOKENS, thinking);
  }
}
