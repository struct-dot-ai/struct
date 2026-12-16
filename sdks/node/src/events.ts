import type { Logger } from "@opentelemetry/api-logs";
import type { Span } from "@opentelemetry/api";

import {
  emitChoiceEvent,
  emitMessageEvent,
  type Part,
} from "./genai-content.js";
import {
  ANTHROPIC_FINISH_REASON_MAP,
  EVENT_NAMES,
  ROLE_TO_EVENT_NAME,
} from "./semconv.js";
import { contentToParts } from "./integrations/anthropic-content.js";
import {
  inputItemToEvent,
  mapChoiceFinishReason,
  normalizeInput,
  outputItemToChoiceParts,
} from "./integrations/openai-content.js";

/**
 * Emit per-message log events for an Anthropic messages.create() call.
 * Delegates the LogRecord wiring to the shared genai-content emitters; this
 * function is only the Anthropic message → parts mapping + ordering.
 */
export function emitAnthropicMessageEvents(
  logger: Logger,
  messages: unknown,
  system: unknown,
  span?: Span,
  provider = "anthropic"
): void {
  if (!Array.isArray(messages)) return;
  let msgIndex = 0;

  if (system) {
    const parts: Part[] =
      typeof system === "string"
        ? [{ type: "text", content: system }]
        : Array.isArray(system)
          ? contentToParts(system)
          : [{ type: "text", content: String(system) }];
    emitMessageEvent({
      logger,
      role: "system",
      parts,
      eventName: EVENT_NAMES.SYSTEM_MESSAGE,
      provider,
      messageIndex: msgIndex,
      span,
    });
    msgIndex++;
  }

  for (const msg of messages) {
    if (!msg || typeof msg !== "object") continue;
    const m = msg as { role?: unknown; content?: unknown };
    const role = typeof m.role === "string" ? m.role : "user";
    const parts = contentToParts(m.content);
    const eventName = ROLE_TO_EVENT_NAME[role] ?? `gen_ai.${role}.message`;
    emitMessageEvent({
      logger,
      role,
      parts,
      eventName,
      provider,
      messageIndex: msgIndex,
      span,
    });
    msgIndex++;
  }
}

/** Emit a gen_ai.choice LogRecord for an Anthropic response. */
export function emitAnthropicChoiceEvent(
  logger: Logger,
  contentBlocks: unknown,
  stopReason: string | null | undefined,
  span?: Span,
  provider = "anthropic"
): void {
  const parts = contentToParts(contentBlocks);
  const mappedReason =
    (stopReason && (ANTHROPIC_FINISH_REASON_MAP[stopReason] ?? stopReason)) ||
    "stop";
  emitChoiceEvent({
    logger,
    parts,
    finishReason: mappedReason,
    provider,
    span,
  });
}

/**
 * Emit per-message log events for an OpenAI responses.create() call.
 * `instructions` (the Responses system prompt) is emitted FIRST at index 0.
 * Delegates LogRecord wiring to the shared emitters; only the Responses
 * item → event mapping + ordering lives here.
 */
export function emitOpenAIInputMessageEvents(
  logger: Logger,
  input: unknown,
  instructions: unknown,
  span?: Span,
  provider = "openai"
): void {
  let msgIndex = 0;

  if (instructions) {
    const parts: Part[] =
      typeof instructions === "string"
        ? [{ type: "text", content: instructions }]
        : [{ type: "text", content: String(instructions) }];
    emitMessageEvent({
      logger,
      role: "system",
      parts,
      eventName: EVENT_NAMES.SYSTEM_MESSAGE,
      provider,
      messageIndex: msgIndex,
      span,
    });
    msgIndex++;
  }

  for (const item of normalizeInput(input)) {
    const mapped = inputItemToEvent(item);
    if (!mapped) continue;
    const [eventName, role, parts] = mapped;
    emitMessageEvent({
      logger,
      role,
      parts,
      eventName,
      provider,
      messageIndex: msgIndex,
      span,
    });
    msgIndex++;
  }
}

/**
 * Emit the gen_ai.choice LogRecord from an OpenAI response.output.
 * `finishReason` is mapped inside this emitter using mapChoiceFinishReason.
 */
export function emitOpenAIChoiceEvent(
  logger: Logger,
  output: unknown,
  finishReason: string | undefined,
  span?: Span,
  provider = "openai"
): void {
  const parts: Part[] = [];
  for (const item of Array.isArray(output) ? output : []) {
    parts.push(...outputItemToChoiceParts(item));
  }
  emitChoiceEvent({
    logger,
    parts,
    finishReason: mapChoiceFinishReason(finishReason),
    provider,
    span,
  });
}
