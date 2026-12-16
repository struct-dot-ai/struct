import {
  serializeToolDefinitions,
  truncateAndSerialize,
  truncateField,
} from "../truncation.js";
import { ANTHROPIC_FINISH_REASON_MAP } from "../semconv.js";

/** Part in the GenAI spec format. */
export type Part = Record<string, unknown>;

interface ToolUseBlock {
  type: "tool_use";
  id: string;
  name: string;
  input?: unknown;
}

interface TextBlock {
  type: "text";
  text: string;
}

interface ThinkingBlock {
  type: "thinking";
  thinking: string;
}

interface ToolResultBlock {
  type: "tool_result";
  tool_use_id?: string;
  content?: unknown;
  is_error?: boolean;
}

interface ImageBlock {
  type: "image";
  source?: {
    type?: string;
    data?: string;
    url?: string;
    media_type?: string;
  };
}

type ContentBlock =
  | TextBlock
  | ToolUseBlock
  | ThinkingBlock
  | ToolResultBlock
  | ImageBlock
  | { type: string };

/**
 * Walk Anthropic response content blocks, return (name, id) pairs for tool_use blocks.
 * Port of _iter_tool_uses from anthropic.py.
 */
export function iterToolUses(blocks: unknown): Array<[string, string]> {
  const out: Array<[string, string]> = [];
  if (!Array.isArray(blocks)) return out;
  for (const block of blocks) {
    if (!block || typeof block !== "object") continue;
    const b = block as Record<string, unknown>;
    if (b.type !== "tool_use") continue;
    const name = typeof b.name === "string" ? b.name : "";
    const id = typeof b.id === "string" ? b.id : "";
    if (name && id) out.push([name, id]);
  }
  return out;
}

/**
 * Read a boolean flag defensively. A hostile getter/Proxy trap must not
 * poison the whole message capture — toInputMessages replaces the ENTIRE
 * payload with "[]" on an escape from contentToParts — so an unreadable
 * flag is simply absent while the rest of the block survives. Mirrors
 * python _flag_is_true in anthropic.py — keep in lockstep.
 */
function flagIsTrue(block: object, key: string): boolean {
  try {
    return (block as Record<string, unknown>)[key] === true;
  } catch {
    return false;
  }
}

/**
 * Convert arbitrary content (string | block[] | unknown) → GenAI parts.
 * Port of _content_to_parts from anthropic.py.
 */
export function contentToParts(content: unknown): Part[] {
  if (content == null) return [];
  if (typeof content === "string") {
    return [{ type: "text", content }];
  }
  if (!Array.isArray(content)) {
    return [{ type: "text", content: String(content) }];
  }

  const parts: Part[] = [];
  for (const item of content) {
    if (item == null) continue;
    if (typeof item === "string") {
      parts.push({ type: "text", content: item });
      continue;
    }
    if (typeof item !== "object") continue;
    const block = item as ContentBlock & Record<string, unknown>;
    const blockType =
      typeof block.type === "string" ? block.type : undefined;

    if (blockType === "text") {
      const text = typeof block.text === "string" ? block.text : "";
      parts.push({ type: "text", content: text });
    } else if (blockType === "tool_use") {
      const name = typeof block.name === "string" ? block.name : "";
      const part: Part = { type: "tool_call", name };
      if (block.id) part.id = block.id;
      if (block.input !== undefined) part.arguments = block.input;
      parts.push(part);
    } else if (blockType === "tool_result") {
      const part: Part = { type: "tool_call_response" };
      if (block.tool_use_id) part.id = block.tool_use_id;
      part.response = block.content ?? "";
      if (flagIsTrue(block, "is_error")) part.is_error = true;
      parts.push(part);
    } else if (blockType === "thinking") {
      const thinking = typeof block.thinking === "string" ? block.thinking : "";
      parts.push({ type: "reasoning", content: thinking });
    } else if (blockType === "image") {
      const source = (block.source as Record<string, unknown> | undefined) ?? {};
      if (source.type === "base64" && typeof source.data === "string") {
        parts.push({
          type: "blob",
          modality: "image",
          content: source.data.slice(0, 256) + "...",
          mime_type: source.media_type,
        });
      } else if (source.type === "url" && typeof source.url === "string") {
        parts.push({
          type: "uri",
          modality: "image",
          uri: source.url,
        });
      } else {
        parts.push({ type: "image" });
      }
    } else {
      parts.push({ type: blockType || "unknown" });
    }
  }
  return parts;
}

interface InputMessage {
  role?: string;
  content?: unknown;
}

/** Convert Anthropic message list → GenAI input-messages JSON string. */
export function toInputMessages(messages: unknown): string {
  if (!Array.isArray(messages)) return "[]";
  try {
    const result = messages.map((msg) => {
      const m = (msg ?? {}) as InputMessage;
      const role = typeof m.role === "string" ? m.role : "user";
      const parts = contentToParts(m.content);
      return { role, parts };
    });
    return truncateAndSerialize(result);
  } catch {
    return "[]";
  }
}

/** Convert response content blocks → GenAI output-messages JSON string. */
export function toOutputMessages(
  contentBlocks: unknown,
  stopReason: string | null | undefined
): string {
  try {
    const parts = contentToParts(contentBlocks);
    const msg: Record<string, unknown> = { role: "assistant", parts };
    if (stopReason) {
      msg.finish_reason = ANTHROPIC_FINISH_REASON_MAP[stopReason] ?? stopReason;
    }
    return truncateAndSerialize([msg]);
  } catch {
    return "[]";
  }
}

/** Convert system prompt (string | block[]) → GenAI system_instructions JSON string. */
export function toSystemInstructions(system: unknown): string {
  try {
    if (typeof system === "string") {
      return truncateAndSerialize([{ type: "text", content: system }]);
    }
    if (Array.isArray(system)) {
      const parts = contentToParts(system);
      return truncateAndSerialize(parts);
    }
    return "[]";
  } catch {
    return "[]";
  }
}

export function safeJsonForTool(obj: unknown): string {
  return serializeToolDefinitions(obj);
}

/** Extract the last user message's parts for parent-span propagation. */
export function lastUserMessageParts(messages: unknown): Part[] | undefined {
  if (!Array.isArray(messages)) return undefined;
  for (let i = messages.length - 1; i >= 0; i--) {
    const msg = messages[i] as InputMessage | undefined;
    if (msg && msg.role === "user") {
      return contentToParts(msg.content);
    }
  }
  return undefined;
}

export { truncateField };
