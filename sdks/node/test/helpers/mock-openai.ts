/**
 * Transport-boundary mock for the OpenAI Responses API — a REAL `OpenAI`
 * client with an injected fake `fetch`. Mocking at `fetch` (the layer directly
 * beneath the class-level patch) means a span asserted in a test is a span a
 * customer gets. Mirrors python's `httpx.MockTransport` approach. No network,
 * no API key leaves the process.
 */
import OpenAI from "openai";

export interface OpenAIUsage {
  input_tokens: number;
  output_tokens: number;
  input_tokens_details?: { cached_tokens?: number; cache_write_tokens?: number };
  output_tokens_details?: { reasoning_tokens?: number };
  total_tokens?: number;
}

/** A minimal, schema-valid OpenAI Responses API JSON payload. */
export function responsesApiBody(opts?: {
  model?: string;
  output?: unknown[];
  usage?: Partial<OpenAIUsage>;
  status?: string;
  incompleteDetails?: { reason?: string } | null;
}): Record<string, unknown> {
  const model = opts?.model ?? "gpt-5.5";
  return {
    id: "resp_abc123",
    object: "response",
    created_at: 1_700_000_000,
    status: opts?.status ?? "completed",
    model,
    output: opts?.output ?? [
      {
        type: "message",
        id: "msg_1",
        status: "completed",
        role: "assistant",
        content: [{ type: "output_text", text: "hi there", annotations: [] }],
      },
    ],
    usage: {
      input_tokens: 100,
      input_tokens_details: { cached_tokens: 40, cache_write_tokens: 0 },
      output_tokens: 10,
      output_tokens_details: { reasoning_tokens: 0 },
      total_tokens: 110,
      ...opts?.usage,
    },
    parallel_tool_calls: true,
    tool_choice: "auto",
    tools: [],
    incomplete_details: opts?.incompleteDetails ?? null,
    instructions: "sys",
    metadata: {},
    temperature: 1.0,
    top_p: 1.0,
  };
}

/**
 * A real OpenAI client whose HTTP layer is a fake fetch returning `body`
 * (or an error envelope for status >= 400). `maxRetries: 0` so error-path
 * tests observe the FIRST failure, not openai's retry loop.
 */
export function makeOpenAIClient(opts?: {
  body?: Record<string, unknown>;
  status?: number;
}): OpenAI {
  const status = opts?.status ?? 200;
  const fakeFetch = async (
    _input: string | URL | Request,
    _init?: RequestInit
  ): Promise<Response> => {
    if (status >= 400) {
      return new Response(JSON.stringify({ error: { message: "boom" } }), {
        status,
        headers: { "content-type": "application/json" },
      });
    }
    return new Response(JSON.stringify(opts?.body ?? responsesApiBody()), {
      status,
      headers: { "content-type": "application/json" },
    });
  };
  return new OpenAI({
    apiKey: "sk-test-not-real",
    // openai's `fetch` option type is structurally the global fetch; the narrow
    // cast covers RequestInfo/RequestInit vs our simplified signature.
    fetch: fakeFetch as unknown as typeof fetch,
    maxRetries: 0,
  });
}
