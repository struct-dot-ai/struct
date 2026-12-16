import { describe, expect, it } from "vitest";

import {
  deriveFinishReason,
  inputItemToEvent,
  isTerminalResponse,
  iterFunctionCalls,
  lastUserParts,
  mapChoiceFinishReason,
  messageContentToParts,
  normalizeInput,
  outputItemToChoiceParts,
  toInputMessages,
  toOutputMessages,
  toSystemInstructions,
} from "../../src/integrations/openai-content.js";

describe("openai-content MAPPER", () => {
  it("message content: input_text/output_text/refusal → text parts", () => {
    expect(
      messageContentToParts([
        { type: "input_text", text: "hi" },
        { type: "output_text", text: "yo" },
        { type: "refusal", refusal: "no" },
      ])
    ).toEqual([
      { type: "text", content: "hi" },
      { type: "text", content: "yo" },
      { type: "text", content: "no" },
    ]);
    expect(messageContentToParts("bare")).toEqual([{ type: "text", content: "bare" }]);
    expect(messageContentToParts(null)).toEqual([]);
  });

  it("input_image data-URL → truncated blob part; http URL → uri part; no base64 leak", () => {
    const big = "A".repeat(400);
    const [blob] = messageContentToParts([
      { type: "input_image", image_url: `data:image/png;base64,${big}` },
    ]);
    expect(blob).toEqual({
      type: "blob",
      modality: "image",
      content: "A".repeat(256) + "...",
      mime_type: "image/png",
    });
    expect("base64" in blob).toBe(false);
    expect(
      messageContentToParts([{ type: "input_image", image_url: "https://x/cat.png" }])
    ).toEqual([{ type: "uri", modality: "image", uri: "https://x/cat.png" }]);
  });

  it("input_image with file_id (no image_url) → file part preserving identity (no empty uri)", () => {
    expect(
      messageContentToParts([{ type: "input_image", file_id: "file-abc123" }])
    ).toEqual([{ type: "file", modality: "image", file_id: "file-abc123" }]);
  });

  it("input_file preserves file_id/filename/url, never the base64 file_data", () => {
    expect(
      messageContentToParts([
        { type: "input_file", file_id: "file-1", filename: "doc.pdf", file_data: "BASE64DATA" },
      ])
    ).toEqual([{ type: "file", file_id: "file-1", filename: "doc.pdf" }]);
    const parts = messageContentToParts([
      { type: "input_file", file_data: "SECRET_B64", filename: "x.pdf", file_url: "https://x/x.pdf" },
    ]);
    expect(parts).toEqual([{ type: "file", filename: "x.pdf", uri: "https://x/x.pdf" }]);
    expect(JSON.stringify(parts)).not.toContain("SECRET_B64");
  });

  it("input_audio preserves format, never the base64 audio data", () => {
    const parts = messageContentToParts([
      { type: "input_audio", input_audio: { format: "wav", data: "AAAA_B64_AUDIO" } },
    ]);
    expect(parts).toEqual([{ type: "audio", modality: "audio", format: "wav" }]);
    expect(JSON.stringify(parts)).not.toContain("AAAA_B64_AUDIO");
  });

  it("isTerminalResponse: terminal statuses true; background statuses false; no status → true", () => {
    expect(isTerminalResponse({ status: "completed" })).toBe(true);
    expect(
      isTerminalResponse({ status: "incomplete", incomplete_details: { reason: "x" } })
    ).toBe(true);
    expect(isTerminalResponse({ status: "failed" })).toBe(true);
    expect(isTerminalResponse({ status: "cancelled" })).toBe(true);
    expect(isTerminalResponse({ status: "in_progress" })).toBe(false);
    expect(isTerminalResponse({ status: "queued" })).toBe(false);
    expect(isTerminalResponse({})).toBe(true); // no status → don't drop telemetry
  });

  it("input message item → [eventName, role, parts]", () => {
    expect(
      inputItemToEvent({
        type: "message",
        role: "user",
        content: [{ type: "input_text", text: "q" }],
      })
    ).toEqual(["gen_ai.user.message", "user", [{ type: "text", content: "q" }]]);
  });

  it("function_call input item → assistant.message with tool_call part (args json-parsed)", () => {
    expect(
      inputItemToEvent({
        type: "function_call",
        call_id: "call_abc",
        name: "get_weather",
        arguments: '{"city":"SF"}',
      })
    ).toEqual([
      "gen_ai.assistant.message",
      "assistant",
      [{ type: "tool_call", name: "get_weather", id: "call_abc", arguments: { city: "SF" } }],
    ]);
  });

  it("function_call_output input item → tool.message with tool_call_response part", () => {
    expect(
      inputItemToEvent({ type: "function_call_output", call_id: "call_abc", output: "sunny" })
    ).toEqual([
      "gen_ai.tool.message",
      "tool",
      [{ type: "tool_call_response", id: "call_abc", response: "sunny" }],
    ]);
  });

  it("function_call_output with an ARRAY output maps items through the safe content mapper (no base64 leak)", () => {
    const mapped = inputItemToEvent({
      type: "function_call_output",
      call_id: "call_abc",
      output: [
        { type: "output_text", text: "here is the file" },
        { type: "input_file", file_id: "file-9", filename: "r.pdf", file_data: "SECRET_B64" },
      ],
    })!;
    const [, , parts] = mapped;
    expect(parts).toEqual([
      {
        type: "tool_call_response",
        id: "call_abc",
        response: [
          { type: "text", content: "here is the file" },
          { type: "file", file_id: "file-9", filename: "r.pdf" },
        ],
      },
    ]);
    expect(JSON.stringify(parts)).not.toContain("SECRET_B64");
  });

  it("reasoning / unknown input items → null (no event, no encrypted content)", () => {
    expect(
      inputItemToEvent({ type: "reasoning", encrypted_content: "SECRET", summary: [] })
    ).toBeNull();
  });

  it("function_call with empty arguments → tool_call with arguments: {}", () => {
    expect(
      inputItemToEvent({
        type: "function_call",
        call_id: "c1",
        name: "f",
        arguments: "",
      })
    ).toEqual([
      "gen_ai.assistant.message",
      "assistant",
      [{ type: "tool_call", name: "f", id: "c1", arguments: {} }],
    ]);
  });

  it("function_call with malformed JSON arguments → tool_call keeps raw string", () => {
    expect(
      inputItemToEvent({
        type: "function_call",
        call_id: "c1",
        name: "f",
        arguments: "{not json",
      })
    ).toEqual([
      "gen_ai.assistant.message",
      "assistant",
      [{ type: "tool_call", name: "f", id: "c1", arguments: "{not json" }],
    ]);
  });

  it("outputItemToChoiceParts with malformed function_call args → tool_call keeps raw string", () => {
    expect(
      outputItemToChoiceParts({
        type: "function_call",
        call_id: "c2",
        name: "s",
        arguments: "{bad",
      })
    ).toEqual([{ type: "tool_call", name: "s", id: "c2", arguments: "{bad" }]);
  });

  it("compaction / unknown input items → null", () => {
    expect(inputItemToEvent({ type: "compaction" })).toBeNull();
    expect(inputItemToEvent({ type: "some_unknown_type" })).toBeNull();
  });

  it("output items → choice parts (message text + function_call tool_call)", () => {
    expect(
      outputItemToChoiceParts({
        type: "message",
        role: "assistant",
        content: [{ type: "output_text", text: "hi there" }],
      })
    ).toEqual([{ type: "text", content: "hi there" }]);
    expect(
      outputItemToChoiceParts({
        type: "function_call",
        call_id: "call_x",
        name: "search",
        arguments: '{"q":"otel"}',
      })
    ).toEqual([{ type: "tool_call", name: "search", id: "call_x", arguments: { q: "otel" } }]);
    expect(outputItemToChoiceParts({ type: "reasoning", encrypted_content: "SECRET" })).toEqual([]);
  });

  it("normalizeInput: bare string → one user message; array passthrough; else []", () => {
    expect(normalizeInput("hey")).toEqual([
      { type: "message", role: "user", content: [{ type: "input_text", text: "hey" }] },
    ]);
    expect(normalizeInput([{ a: 1 }])).toEqual([{ a: 1 }]);
    expect(normalizeInput(42)).toEqual([]);
  });

  it("lastUserParts returns the LAST user message's parts", () => {
    expect(
      lastUserParts([
        { type: "message", role: "user", content: [{ type: "input_text", text: "first" }] },
        { type: "message", role: "user", content: [{ type: "input_text", text: "last" }] },
      ])
    ).toEqual([{ type: "text", content: "last" }]);
  });

  it("typeless EasyInputMessage ({role,content}, no type) is captured as a message", () => {
    // OpenAI's EasyInputMessage makes `type` optional — must not be dropped.
    expect(inputItemToEvent({ role: "user", content: "hi" })).toEqual([
      "gen_ai.user.message",
      "user",
      [{ type: "text", content: "hi" }],
    ]);
    expect(
      inputItemToEvent({
        role: "assistant",
        content: [{ type: "output_text", text: "yo" }],
      })
    ).toEqual(["gen_ai.assistant.message", "assistant", [{ type: "text", content: "yo" }]]);
  });

  it("typeless object WITHOUT a role is not a message (returns null)", () => {
    expect(inputItemToEvent({ foo: "bar" })).toBeNull();
  });

  it("developer role maps to the KNOWN gen_ai.system.message event, payload keeps role fidelity", () => {
    // OpenAI 'developer' ≈ system-level instructions; Struct renders only the
    // known user/assistant/system/tool event names, so a nonstandard
    // gen_ai.developer.message would never display.
    expect(
      inputItemToEvent({
        type: "message",
        role: "developer",
        content: [{ type: "input_text", text: "follow the rules" }],
      })
    ).toEqual([
      "gen_ai.system.message",
      "developer", // payload role preserved for fidelity
      [{ type: "text", content: "follow the rules" }],
    ]);
  });

  it("lastUserParts finds a typeless user message", () => {
    expect(
      lastUserParts([
        { role: "user", content: "hello" },
        { role: "assistant", content: "hi" },
      ])
    ).toEqual([{ type: "text", content: "hello" }]);
  });

  it("toInputMessages serializes typeless messages (not [])", () => {
    expect(JSON.parse(toInputMessages([{ role: "user", content: "hey" }]))).toEqual([
      { role: "user", parts: [{ type: "text", content: "hey" }] },
    ]);
  });

  it("iterFunctionCalls yields [name, call_id] (call_id, not item id)", () => {
    expect(
      iterFunctionCalls([
        { type: "function_call", id: "fc_1", call_id: "call_123", name: "get_weather" },
        { type: "message", content: [] },
      ])
    ).toEqual([["get_weather", "call_123"]]);
  });

  it("custom_tool_call → assistant tool_call part with RAW string input (never JSON.parsed)", () => {
    expect(
      inputItemToEvent({
        type: "custom_tool_call",
        call_id: "call_c1",
        name: "run_query",
        input: 'SELECT * FROM t WHERE x = "y"', // freeform, not JSON
      })
    ).toEqual([
      "gen_ai.assistant.message",
      "assistant",
      [{ type: "tool_call", name: "run_query", id: "call_c1", arguments: 'SELECT * FROM t WHERE x = "y"' }],
    ]);
    expect(
      outputItemToChoiceParts({
        type: "custom_tool_call",
        call_id: "call_c2",
        name: "run_query",
        input: "raw text",
      })
    ).toEqual([{ type: "tool_call", name: "run_query", id: "call_c2", arguments: "raw text" }]);
  });

  it("output function_call_output / custom_tool_call_output → tool_call_response choice parts (array base64-stripped)", () => {
    // v6 ResponseOutputItem includes these — they carry legitimate tool results.
    expect(
      outputItemToChoiceParts({ type: "function_call_output", call_id: "c1", output: "sunny" })
    ).toEqual([{ type: "tool_call_response", id: "c1", response: "sunny" }]);
    expect(
      outputItemToChoiceParts({ type: "custom_tool_call_output", call_id: "c2", output: "42 rows" })
    ).toEqual([{ type: "tool_call_response", id: "c2", response: "42 rows" }]);
    const arr = outputItemToChoiceParts({
      type: "function_call_output",
      call_id: "c3",
      output: [{ type: "input_file", file_id: "f1", file_data: "BANNED_B64" }],
    });
    expect(arr).toEqual([
      { type: "tool_call_response", id: "c3", response: [{ type: "file", file_id: "f1" }] },
    ]);
    expect(JSON.stringify(arr)).not.toContain("BANNED_B64");
  });

  it("output agentic *_output items (computer/shell/apply_patch) stay privacy-skipped", () => {
    expect(
      outputItemToChoiceParts({ type: "computer_call_output", call_id: "c", output: { image_url: "data:image/png;base64,BANNED_B64" } })
    ).toEqual([]);
    expect(
      outputItemToChoiceParts({ type: "shell_call_output", output: [{ type: "exec_output", stdout: "BANNED_B64" }] })
    ).toEqual([]);
    expect(
      outputItemToChoiceParts({ type: "apply_patch_call_output", output: "BANNED_B64" })
    ).toEqual([]);
  });

  it("custom_tool_call_output → tool.message with tool_call_response part", () => {
    expect(
      inputItemToEvent({ type: "custom_tool_call_output", call_id: "call_c1", output: "42 rows" })
    ).toEqual([
      "gen_ai.tool.message",
      "tool",
      [{ type: "tool_call_response", id: "call_c1", response: "42 rows" }],
    ]);
  });

  it("iterFunctionCalls includes custom_tool_call pairs for @struct.tool linkage", () => {
    expect(
      iterFunctionCalls([
        { type: "function_call", call_id: "call_f", name: "f" },
        { type: "custom_tool_call", call_id: "call_c", name: "run_query", input: "raw" },
      ])
    ).toEqual([
      ["f", "call_f"],
      ["run_query", "call_c"],
    ]);
  });

  it("finish reason: derive raw status; map to spec", () => {
    expect(deriveFinishReason({ status: "completed", incomplete_details: null })).toBe("completed");
    expect(deriveFinishReason({ incomplete_details: { reason: "max_output_tokens" } })).toBe(
      "incomplete:max_output_tokens"
    );
    expect(mapChoiceFinishReason("completed")).toBe("stop");
    expect(mapChoiceFinishReason("incomplete:max_output_tokens")).toBe("length");
    // content_filter is a documented incomplete reason with its own spec value.
    expect(mapChoiceFinishReason("incomplete:content_filter")).toBe("content_filter");
    // Unknown future incomplete reasons fall back to length, not content_filter.
    expect(mapChoiceFinishReason("incomplete:some_future_reason")).toBe("length");
    expect(mapChoiceFinishReason("incomplete")).toBe("length");
    expect(mapChoiceFinishReason(undefined)).toBe("stop");
  });

  it("span-content serializers produce spec JSON", () => {
    expect(
      JSON.parse(
        toInputMessages([
          { type: "message", role: "user", content: [{ type: "input_text", text: "hello there" }] },
        ])
      )
    ).toEqual([{ role: "user", parts: [{ type: "text", content: "hello there" }] }]);
    expect(JSON.parse(toSystemInstructions("sys prompt"))).toEqual([
      { type: "text", content: "sys prompt" },
    ]);
    const out = JSON.parse(
      toOutputMessages(
        [{ type: "message", role: "assistant", content: [{ type: "output_text", text: "hi there" }] }],
        "completed"
      )
    );
    expect(out[0].role).toBe("assistant");
    expect(out[0].finish_reason).toBe("stop");
    expect(out[0].parts).toEqual([{ type: "text", content: "hi there" }]);
  });
});
