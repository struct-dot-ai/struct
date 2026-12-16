import { truncateAndSerialize } from "../truncation.js";
import type { Part } from "./anthropic-content.js";
import { LANGCHAIN_FINISH_REASON_MAP } from "../semconv.js";

// Values MUST be `gen_ai.provider.name` well-known values from the OTel GenAI
// registry. The attribute MOVED repositories: it now lives in
// open-telemetry/semantic-conventions-genai, and the old core-repo path
// returns HTTP 404 (verified 2026-11-30).
//
// RE-READ AGAINST THE LIVE REGISTRY 2026-11-30 — exactly SEVENTEEN members:
// openai, gcp.gen_ai, gcp.vertex_ai, gcp.gemini, anthropic, cohere,
// azure.ai.inference, azure.ai.openai, ibm.watsonx.ai, aws.bedrock,
// perplexity, x_ai, deepseek, groq, mistral, moonshot_ai, ollama.
//
// Two corrections to what this comment used to assert:
//   * `mistral_ai` IS NOT a registry value; the registry value is `mistral`.
//     The 2026-09-30 note had it backwards.
//   * `ollama` IS a registry value now, so it is not an open-enum extension.
//     `fireworks` and `together` still are.
//
// ⚠️ The mappings below still EMIT `mistral_ai`, deliberately — only the false
// claim is corrected. Renaming an emitted value retires a live GenAiProvider
// rollup series and needs a human plus a migration. See langchain.py.
//
// This map is a cross-language contract: keep it in step with
// struct-sdk-python's _PROVIDER_MAP / _MODULE_PROVIDER_MAP in langchain.py.
export const PROVIDER_MAP: Record<string, string> = {
  ChatOpenAI: "openai",
  AzureChatOpenAI: "azure.ai.openai",
  ChatAnthropic: "anthropic",
  ChatGoogleGenerativeAI: "gcp.gemini",
  ChatVertexAI: "gcp.vertex_ai",
  ChatCohere: "cohere",
  ChatMistralAI: "mistral_ai",
  ChatGroq: "groq",
  ChatBedrock: "aws.bedrock",
  ChatBedrockConverse: "aws.bedrock",
  BedrockChat: "aws.bedrock",
  ChatFireworks: "fireworks",
  ChatTogether: "together",
  ChatOllama: "ollama",
  ChatDeepSeek: "deepseek",
};

export const MODULE_PROVIDER_MAP: Record<string, string> = {
  openai: "openai",
  anthropic: "anthropic",
  // Order matters: first matching segment wins. langchain_google_vertexai
  // splits into [langchain, google, vertexai], so "vertexai" must precede
  // "google" or Vertex traffic is labelled gcp.gemini (the AI Studio endpoint).
  vertexai: "gcp.vertex_ai",
  google: "gcp.gemini",
  cohere: "cohere",
  // The partner package is langchain_mistralai, whose segment is "mistralai".
  mistralai: "mistral_ai",
  mistral: "mistral_ai",
  groq: "groq",
  bedrock: "aws.bedrock",
  fireworks: "fireworks",
  together: "together",
  ollama: "ollama",
  deepseek: "deepseek",
};

/** Detect LLM provider from a LangChain model instance. */
export function detectProvider(model: unknown): string {
  if (!model || typeof model !== "object") return "langchain";
  const m = model as { constructor?: { name?: string }; _llmType?: () => string };
  const className = m.constructor?.name ?? "";
  if (className in PROVIDER_MAP) return PROVIDER_MAP[className];
  // LangChain's _llmType() returns the provider string directly (e.g. "openai", "anthropic").
  if (typeof m._llmType === "function") {
    try {
      const t = m._llmType();
      if (typeof t === "string" && t in MODULE_PROVIDER_MAP) {
        return MODULE_PROVIDER_MAP[t];
      }
      if (typeof t === "string" && t) return t;
    } catch {
      /* ignore */
    }
  }
  return "langchain";
}

/** Probe `modelName`, `model`, `modelId` attrs in order. */
export function detectModel(model: unknown): string {
  if (!model || typeof model !== "object") return "unknown";
  const m = model as Record<string, unknown>;
  for (const attr of ["modelName", "model", "modelId"]) {
    const val = m[attr];
    if (typeof val === "string" && val.length > 0) return val;
  }
  return "unknown";
}

/**
 * Extract the messages list from LangChain invoke()'s input argument.
 * Handles: BaseMessage[], string, PromptValue (via toChatMessages/toMessages),
 * dict with .messages key.
 */
export function extractInputMessages(input: unknown): unknown[] {
  if (input == null) return [];
  if (Array.isArray(input)) return input;
  if (typeof input === "string") {
    return [{ role: "user", content: input }];
  }
  if (typeof input === "object") {
    const obj = input as { toChatMessages?: () => unknown[]; toMessages?: () => unknown[]; messages?: unknown };
    if (typeof obj.toChatMessages === "function") {
      try {
        return obj.toChatMessages() ?? [];
      } catch {
        /* ignore */
      }
    }
    if (typeof obj.toMessages === "function") {
      try {
        return obj.toMessages() ?? [];
      } catch {
        /* ignore */
      }
    }
    if (Array.isArray(obj.messages)) return obj.messages;
  }
  return [];
}

/**
 * Extract thread_id from LangChain/LangGraph RunnableConfig.
 * Signature: (input, config?, ...).  Config has shape { configurable: { thread_id: "..." } }.
 */
export function extractThreadId(
  args: readonly unknown[],
  options?: unknown
): string | undefined {
  const config =
    (args.length > 1 ? args[1] : undefined) ?? options ?? undefined;
  if (!config || typeof config !== "object") return undefined;
  const configurable = (config as { configurable?: unknown }).configurable;
  if (!configurable || typeof configurable !== "object") return undefined;
  const threadId = (configurable as { thread_id?: unknown }).thread_id;
  if (typeof threadId === "string" && threadId.length > 0) return threadId;
  return undefined;
}

/**
 * Extract tool_call_id from LangChain ToolCall input.
 * LangChain tool invocation input shape: { name, args, id, type: "tool_call" }.
 */
export function extractToolCallId(args: readonly unknown[]): string | undefined {
  const input = args.length > 0 ? args[0] : undefined;
  if (!input || typeof input !== "object" || Array.isArray(input)) return undefined;
  const id = (input as { id?: unknown }).id;
  if (typeof id === "string" && id.length > 0) return id;
  return undefined;
}

interface ToolCallLite {
  name?: unknown;
  id?: unknown;
  args?: unknown;
}

/** Convert a LangChain message to (role, parts). Uses ._getType() first, falls back to class name. */
export function langchainMessageToRoleAndParts(
  msg: unknown
): { role: string; parts: Part[] } {
  if (msg && typeof msg === "object" && !Array.isArray(msg)) {
    const m = msg as Record<string, unknown>;

    // Plain dict form
    if (typeof m.role === "string" && !("_getType" in m) && !("constructor" in m && (m.constructor as { name?: string })?.name?.endsWith("Message"))) {
      const parts: Part[] = [];
      if (m.content) parts.push({ type: "text", content: String(m.content) });
      return { role: m.role, parts };
    }

    let type: string | undefined;
    if (typeof m._getType === "function") {
      try {
        type = (m._getType as () => string)();
      } catch {
        /* ignore */
      }
    }
    if (!type) {
      const cname = (m.constructor as { name?: string } | undefined)?.name ?? "";
      if (cname === "HumanMessage") type = "human";
      else if (cname === "SystemMessage") type = "system";
      else if (cname === "AIMessage" || cname === "AIMessageChunk") type = "ai";
      else if (cname === "ToolMessage") type = "tool";
    }

    const parts: Part[] = [];
    const content = m.content;

    if (type === "tool") {
      const toolCallId =
        typeof m.tool_call_id === "string" ? m.tool_call_id : "";
      parts.push({
        type: "tool_call_response",
        id: toolCallId,
        response:
          typeof content === "string" ? content : String(content ?? ""),
      });
      return { role: "tool", parts };
    }

    // Text content (string) → text part
    if (typeof content === "string" && content.length > 0) {
      parts.push({ type: "text", content });
    } else if (Array.isArray(content)) {
      for (const block of content) {
        if (typeof block === "string") {
          parts.push({ type: "text", content: block });
        } else if (block && typeof block === "object") {
          const b = block as Record<string, unknown>;
          const btype = b.type;
          if (btype === "text") {
            parts.push({ type: "text", content: String(b.text ?? "") });
          } else if (btype === "image_url") {
            const url = b.image_url;
            if (url && typeof url === "object") {
              const u = (url as { url?: unknown }).url;
              if (typeof u === "string") {
                parts.push({ type: "uri", modality: "image", uri: u });
              }
            } else if (typeof url === "string") {
              parts.push({ type: "uri", modality: "image", uri: url });
            }
          }
        }
      }
    }

    // AI tool_calls → tool_call parts
    if (type === "ai" || type === "assistant") {
      const toolCalls = m.tool_calls as ToolCallLite[] | undefined;
      if (Array.isArray(toolCalls)) {
        for (const tc of toolCalls) {
          const name = typeof tc.name === "string" ? tc.name : "";
          const part: Part = { type: "tool_call", name };
          if (typeof tc.id === "string" && tc.id) part.id = tc.id;
          if (tc.args !== undefined) part.arguments = tc.args;
          parts.push(part);
        }
      }
      return { role: "assistant", parts };
    }

    if (type === "human" || type === "user") return { role: "user", parts };
    if (type === "system") return { role: "system", parts };
    if (type === "tool") return { role: "tool", parts };
    // Fallback: honor an explicit .role if present, else "user"
    const role =
      typeof m.role === "string" ? m.role : type ?? "user";
    return { role, parts };
  }
  return { role: "user", parts: [] };
}

export function langchainToInputMessages(messages: unknown[]): string {
  try {
    const result = messages.map((msg) => {
      const { role, parts } = langchainMessageToRoleAndParts(msg);
      return { role, parts };
    });
    return truncateAndSerialize(result);
  } catch {
    return "[]";
  }
}

export function langchainToOutputMessages(result: unknown): string {
  try {
    const { parts } = langchainMessageToRoleAndParts(result);
    const respMeta =
      (result && typeof result === "object"
        ? (result as { response_metadata?: Record<string, unknown> })
            .response_metadata
        : undefined) ?? {};
    const finish =
      (typeof respMeta.finish_reason === "string" && respMeta.finish_reason) ||
      (typeof respMeta.stop_reason === "string" && respMeta.stop_reason) ||
      null;
    const msg: Record<string, unknown> = { role: "assistant", parts };
    if (finish) {
      msg.finish_reason = LANGCHAIN_FINISH_REASON_MAP[finish] ?? finish;
    }
    return truncateAndSerialize([msg]);
  } catch {
    return "[]";
  }
}

/** Last user message parts for parent invoke_agent span propagation. */
export function lastUserMessageParts(messages: unknown[]): Part[] | undefined {
  for (let i = messages.length - 1; i >= 0; i--) {
    const { role, parts } = langchainMessageToRoleAndParts(messages[i]);
    if (role === "user") return parts;
  }
  return undefined;
}

/** Merge a list of LangChain AIMessageChunks into one via .concat(). */
export function mergeChunks(chunks: unknown[]): unknown {
  if (chunks.length === 0) return null;
  let result = chunks[0] as { concat?: (c: unknown) => unknown } | null;
  for (let i = 1; i < chunks.length; i++) {
    if (!result) break;
    try {
      if (typeof result.concat === "function") {
        result = result.concat(chunks[i]) as typeof result;
      }
    } catch {
      break;
    }
  }
  return result;
}
