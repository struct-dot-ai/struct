/**
 * SHAPE SWEEP — every documented OpenAI Responses input-item, content-entry,
 * and output-item type, pinned in ONE place.
 *
 * Why: review rounds kept surfacing one missed union member at a time
 * (typeless EasyInputMessage, file_id images, input_file/input_audio, array
 * function_call_output). This sweep enumerates the FULL unions from openai's
 * own .d.ts — v5.23.2 AND the v6-era additions (verified against the
 * installed openai@6.48.0, `openai-v6/resources/responses/responses.d.ts`:
 * shell_call(+output), apply_patch_call(+output),
 * tool_search_call/tool_search_output, additional_tools,
 * compaction/compaction_trigger, program(+output)) — so a missed member
 * fails here, not in review. Skip pins are exercised END-TO-END: the hostile
 * payloads run through the full serializers and are banned-substring scanned.
 *
 * Unions covered (source lines cited from v5.23.2):
 * - ResponseInputItem (d.ts:1900): EasyInputMessage | Message | ResponseOutputMessage |
 *   FileSearchToolCall | ComputerToolCall | ComputerCallOutput | FunctionWebSearch |
 *   FunctionToolCall | FunctionCallOutput | ReasoningItem | ImageGenerationCall |
 *   CodeInterpreterToolCall | LocalShellCall | LocalShellCallOutput | McpListTools |
 *   McpApprovalRequest | McpApprovalResponse | McpCall | CustomToolCallOutput |
 *   CustomToolCall | ItemReference
 * - ResponseInputContent (d.ts:1843): input_text | input_image | input_file | input_audio
 * - message output content: output_text | refusal
 * - ResponseOutputItem (d.ts:2727): message | file_search_call | function_call |
 *   web_search_call | computer_call | reasoning | image_generation_call |
 *   code_interpreter_call | local_shell_call | mcp_call | mcp_list_tools |
 *   mcp_approval_request | custom_tool_call
 *
 * Invariants asserted for every member:
 *  1. the mapper NEVER throws;
 *  2. banned payload fields (base64 / encrypted blobs) NEVER appear in output;
 *  3. each member's handling is EXPLICIT below — either mapped (with the
 *     identity fields we promise to keep) or deliberately skipped/opaque.
 */
import { describe, expect, it } from "vitest";

import {
  inputItemToEvent,
  messageContentToParts,
  outputItemToChoiceParts,
  toInputMessages,
  toOutputMessages,
} from "../../src/integrations/openai-content.js";

/** Values that must NEVER appear in any emitted telemetry. */
const BANNED = [
  "BANNED_FILE_B64",
  "BANNED_AUDIO_B64",
  "BANNED_ENCRYPTED",
  "encrypted_content",
];

function assertNoBanned(value: unknown): void {
  const s = JSON.stringify(value ?? null);
  for (const b of BANNED) {
    expect(s).not.toContain(b);
  }
}

// ---------------------------------------------------------------------------
// ResponseInputContent — all 4 members + output-side text entries
// ---------------------------------------------------------------------------

const CONTENT_ENTRIES: Array<{ name: string; entry: unknown; expectPart: Record<string, unknown> }> = [
  {
    name: "input_text",
    entry: { type: "input_text", text: "hi" },
    expectPart: { type: "text", content: "hi" },
  },
  {
    name: "input_image (url)",
    entry: { type: "input_image", image_url: "https://x/c.png", detail: "auto" },
    expectPart: { type: "uri", modality: "image", uri: "https://x/c.png" },
  },
  {
    name: "input_image (file_id)",
    entry: { type: "input_image", file_id: "file-1", detail: "auto" },
    expectPart: { type: "file", modality: "image", file_id: "file-1" },
  },
  {
    name: "input_file",
    entry: { type: "input_file", file_id: "file-2", filename: "a.pdf", file_data: "BANNED_FILE_B64" },
    expectPart: { type: "file", file_id: "file-2", filename: "a.pdf" },
  },
  {
    name: "input_audio",
    entry: { type: "input_audio", input_audio: { data: "BANNED_AUDIO_B64", format: "mp3" } },
    expectPart: { type: "audio", modality: "audio", format: "mp3" },
  },
  {
    name: "output_text",
    entry: { type: "output_text", text: "yo", annotations: [] },
    expectPart: { type: "text", content: "yo" },
  },
  {
    name: "refusal",
    entry: { type: "refusal", refusal: "no" },
    expectPart: { type: "text", content: "no" },
  },
];

describe("shape sweep — message content entries (full ResponseInputContent union + output text)", () => {
  for (const c of CONTENT_ENTRIES) {
    it(`${c.name} maps with identity preserved, no banned payloads`, () => {
      const parts = messageContentToParts([c.entry]);
      expect(parts).toEqual([c.expectPart]);
      assertNoBanned(parts);
    });
  }
});

// ---------------------------------------------------------------------------
// ResponseInputItem — all 21 members
// ---------------------------------------------------------------------------

type ItemCase = {
  name: string;
  item: unknown;
  /** "message" = emits a message event; "skip" = deliberately no event. */
  handling: "message" | "skip";
};

const INPUT_ITEMS: ItemCase[] = [
  {
    name: "EasyInputMessage (typeless)",
    item: { role: "user", content: "hi" },
    handling: "message",
  },
  {
    name: "EasyInputMessage (typed)",
    item: { type: "message", role: "user", content: [{ type: "input_text", text: "hi" }] },
    handling: "message",
  },
  {
    name: "Message (item form, developer role)",
    item: { type: "message", role: "developer", content: [{ type: "input_text", text: "rule" }] },
    handling: "message",
  },
  {
    name: "ResponseOutputMessage (persisted assistant turn)",
    item: {
      type: "message",
      role: "assistant",
      id: "msg_1",
      status: "completed",
      content: [{ type: "output_text", text: "prev", annotations: [] }],
    },
    handling: "message",
  },
  {
    name: "function_call",
    item: { type: "function_call", call_id: "c1", name: "f", arguments: "{}" },
    handling: "message", // flattened to assistant.message + tool_call part
  },
  {
    name: "function_call_output (string)",
    item: { type: "function_call_output", call_id: "c1", output: "ok" },
    handling: "message", // tool.message + tool_call_response part
  },
  {
    name: "function_call_output (content array w/ inline file)",
    item: {
      type: "function_call_output",
      call_id: "c1",
      output: [{ type: "input_file", file_id: "file-3", file_data: "BANNED_FILE_B64" }],
    },
    handling: "message",
  },
  {
    name: "reasoning (encrypted)",
    item: { type: "reasoning", id: "rs_1", encrypted_content: "BANNED_ENCRYPTED", summary: [] },
    handling: "skip",
  },
  { name: "file_search_call", item: { type: "file_search_call", id: "fs_1", queries: [], status: "completed" }, handling: "skip" },
  { name: "computer_call", item: { type: "computer_call", id: "cc_1", call_id: "c2", action: { type: "screenshot" }, status: "completed" }, handling: "skip" },
  { name: "computer_call_output", item: { type: "computer_call_output", call_id: "c2", output: { type: "computer_screenshot", image_url: "data:image/png;base64,BANNED_FILE_B64" } }, handling: "skip" },
  { name: "web_search_call", item: { type: "web_search_call", id: "ws_1", status: "completed" }, handling: "skip" },
  { name: "image_generation_call", item: { type: "image_generation_call", id: "ig_1", result: "BANNED_FILE_B64", status: "completed" }, handling: "skip" },
  { name: "code_interpreter_call", item: { type: "code_interpreter_call", id: "ci_1", code: "print(1)", outputs: [], status: "completed" }, handling: "skip" },
  { name: "local_shell_call", item: { type: "local_shell_call", id: "ls_1", call_id: "c3", action: { type: "exec", command: ["ls"] }, status: "completed" }, handling: "skip" },
  { name: "local_shell_call_output", item: { type: "local_shell_call_output", id: "lso_1", output: "files" }, handling: "skip" },
  { name: "mcp_list_tools", item: { type: "mcp_list_tools", id: "ml_1", server_label: "s", tools: [] }, handling: "skip" },
  { name: "mcp_approval_request", item: { type: "mcp_approval_request", id: "ma_1", arguments: "{}", name: "t", server_label: "s" }, handling: "skip" },
  { name: "mcp_approval_response", item: { type: "mcp_approval_response", approval_request_id: "ma_1", approve: true }, handling: "skip" },
  { name: "mcp_call", item: { type: "mcp_call", id: "mc_1", arguments: "{}", name: "t", server_label: "s" }, handling: "skip" },
  { name: "custom_tool_call", item: { type: "custom_tool_call", call_id: "c4", input: "x", name: "ct" }, handling: "message" }, // assistant.message + tool_call (raw input)
  { name: "custom_tool_call_output", item: { type: "custom_tool_call_output", call_id: "c4", output: "y" }, handling: "message" }, // tool.message + tool_call_response
  { name: "custom_tool_call_output (array w/ inline file)", item: { type: "custom_tool_call_output", call_id: "c4", output: [{ type: "input_file", file_id: "file-9", file_data: "BANNED_FILE_B64" }] }, handling: "message" }, // array outputs route through the base64-stripping mapper
  { name: "item_reference", item: { type: "item_reference", id: "msg_1" }, handling: "skip" },
  // ── v6-only members (openai@6.48.0) — builtin/agentic tool machinery: the
  // established policy is NO message event (matches local_shell_call/mcp_*/
  // computer_call), and their payloads are exactly the sensitive fields we
  // must never serialize (shell commands, patches, program code).
  { name: "shell_call (v6)", item: { type: "shell_call", id: "sh_1", call_id: "c5", action: { type: "exec", commands: ["curl BANNED_ENCRYPTED"], timeout_ms: 100 }, status: "completed" }, handling: "skip" },
  { name: "shell_call_output (v6)", item: { type: "shell_call_output", id: "sho_1", call_id: "c5", output: [{ type: "exec_output", stdout: "BANNED_FILE_B64" }] }, handling: "skip" },
  { name: "apply_patch_call (v6)", item: { type: "apply_patch_call", id: "ap_1", call_id: "c6", operation: { type: "update_file", path: "a.ts", diff: "BANNED_ENCRYPTED" }, status: "completed" }, handling: "skip" },
  { name: "apply_patch_call_output (v6)", item: { type: "apply_patch_call_output", id: "apo_1", call_id: "c6", status: "completed", output: "BANNED_FILE_B64" }, handling: "skip" },
  { name: "tool_search_call (v6)", item: { type: "tool_search_call", id: "ts_1", queries: ["q"], status: "completed" }, handling: "skip" },
  { name: "tool_search_output (v6)", item: { type: "tool_search_output", id: "tso_1", tools: [] }, handling: "skip" },
  { name: "additional_tools (v6)", item: { type: "additional_tools", id: "at_1", tools: [] }, handling: "skip" },
  { name: "compaction (v6)", item: { type: "compaction", id: "cp_1", encrypted_content: "BANNED_ENCRYPTED" }, handling: "skip" },
  { name: "compaction_trigger (v6)", item: { type: "compaction_trigger", id: "ct_1" }, handling: "skip" },
  { name: "program (v6)", item: { type: "program", id: "pg_1", code: "BANNED_ENCRYPTED" }, handling: "skip" },
  { name: "program_output (v6)", item: { type: "program_output", id: "pgo_1", output: "BANNED_FILE_B64" }, handling: "skip" },
];

describe("shape sweep — input items (full ResponseInputItem union)", () => {
  for (const c of INPUT_ITEMS) {
    it(`${c.name}: ${c.handling === "message" ? "emits a message event" : "deliberately skipped"}, never throws, no banned payloads`, () => {
      const mapped = inputItemToEvent(c.item);
      if (c.handling === "message") {
        expect(mapped).not.toBeNull();
        const [eventName, role, parts] = mapped!;
        // KNOWN event names only — Struct renders exactly these; a nonstandard
        // name (e.g. gen_ai.developer.message) would silently never display.
        expect([
          "gen_ai.user.message",
          "gen_ai.assistant.message",
          "gen_ai.system.message",
          "gen_ai.tool.message",
        ]).toContain(eventName);
        expect(typeof role).toBe("string");
        expect(parts.length).toBeGreaterThan(0);
        assertNoBanned(parts);
      } else {
        expect(mapped).toBeNull();
        // Exercise the full serializer path so the fixture's hostile payloads
        // are actually scanned (not inert): a skipped item must serialize to
        // an EMPTY messages array with zero banned substrings.
        const serialized = toInputMessages([c.item]);
        expect(serialized).toBe("[]");
        for (const b of BANNED) {
          expect(serialized).not.toContain(b);
        }
      }
    });
  }
});

// ---------------------------------------------------------------------------
// ResponseOutputItem — all 13 members through the choice mapper
// ---------------------------------------------------------------------------

const OUTPUT_ITEMS: Array<{ name: string; item: unknown; expectParts: "some" | "none" }> = [
  {
    name: "message",
    item: { type: "message", role: "assistant", id: "m1", status: "completed", content: [{ type: "output_text", text: "hi", annotations: [] }] },
    expectParts: "some",
  },
  { name: "function_call", item: { type: "function_call", call_id: "c1", name: "f", arguments: "{}" }, expectParts: "some" },
  { name: "reasoning (encrypted)", item: { type: "reasoning", id: "r1", encrypted_content: "BANNED_ENCRYPTED", summary: [] }, expectParts: "none" },
  { name: "file_search_call", item: { type: "file_search_call", id: "f1", queries: [], status: "completed" }, expectParts: "none" },
  { name: "web_search_call", item: { type: "web_search_call", id: "w1", status: "completed" }, expectParts: "none" },
  { name: "computer_call", item: { type: "computer_call", id: "c1", call_id: "cc", action: { type: "screenshot" }, status: "completed" }, expectParts: "none" },
  { name: "image_generation_call", item: { type: "image_generation_call", id: "i1", result: "BANNED_FILE_B64", status: "completed" }, expectParts: "none" },
  { name: "code_interpreter_call", item: { type: "code_interpreter_call", id: "ci1", code: "x", outputs: [], status: "completed" }, expectParts: "none" },
  { name: "local_shell_call", item: { type: "local_shell_call", id: "l1", call_id: "c", action: { type: "exec", command: ["ls"] }, status: "completed" }, expectParts: "none" },
  { name: "mcp_call", item: { type: "mcp_call", id: "m1", arguments: "{}", name: "t", server_label: "s" }, expectParts: "none" },
  { name: "mcp_list_tools", item: { type: "mcp_list_tools", id: "ml1", server_label: "s", tools: [] }, expectParts: "none" },
  { name: "mcp_approval_request", item: { type: "mcp_approval_request", id: "ma1", arguments: "{}", name: "t", server_label: "s" }, expectParts: "none" },
  { name: "custom_tool_call", item: { type: "custom_tool_call", call_id: "c4", input: "x", name: "ct" }, expectParts: "some" },
  // v6 output tool RESULTS — captured as tool_call_response (array base64-stripped).
  { name: "function_call_output (v6, output)", item: { type: "function_call_output", call_id: "c5", output: [{ type: "input_file", file_id: "f1", file_data: "BANNED_FILE_B64" }] }, expectParts: "some" },
  { name: "custom_tool_call_output (v6, output)", item: { type: "custom_tool_call_output", call_id: "c6", output: "42 rows" }, expectParts: "some" },
  { name: "computer_call_output (v6, output)", item: { type: "computer_call_output", call_id: "c7", output: { type: "computer_screenshot", image_url: "data:image/png;base64,BANNED_FILE_B64" } }, expectParts: "none" },
  // ── v6-era output members — same explicit-skip policy as the input pins.
  { name: "shell_call (v6, output)", item: { type: "shell_call", id: "sh_1", call_id: "c5", action: { type: "exec", commands: ["curl BANNED_ENCRYPTED"] }, status: "completed" }, expectParts: "none" },
  { name: "shell_call_output (v6, output)", item: { type: "shell_call_output", id: "sho_1", call_id: "c5", output: [{ type: "exec_output", stdout: "BANNED_FILE_B64" }] }, expectParts: "none" },
  { name: "apply_patch_call (v6, output)", item: { type: "apply_patch_call", id: "ap_1", call_id: "c6", operation: { type: "update_file", path: "a.ts", diff: "BANNED_ENCRYPTED" }, status: "completed" }, expectParts: "none" },
  { name: "apply_patch_call_output (v6, output)", item: { type: "apply_patch_call_output", id: "apo_1", call_id: "c6", status: "completed", output: "BANNED_FILE_B64" }, expectParts: "none" },
  { name: "tool_search_call (v6, output)", item: { type: "tool_search_call", id: "ts_1", queries: ["q"], status: "completed" }, expectParts: "none" },
  { name: "tool_search_output (v6, output)", item: { type: "tool_search_output", id: "tso_1", tools: [] }, expectParts: "none" },
  { name: "compaction (v6, output)", item: { type: "compaction", id: "cp_1", encrypted_content: "BANNED_ENCRYPTED" }, expectParts: "none" },
  { name: "program (v6, output)", item: { type: "program", id: "pg_1", code: "BANNED_ENCRYPTED" }, expectParts: "none" },
  { name: "program_output (v6, output)", item: { type: "program_output", id: "pgo_1", output: "BANNED_FILE_B64" }, expectParts: "none" },
];

describe("shape sweep — output items (full ResponseOutputItem union)", () => {
  for (const c of OUTPUT_ITEMS) {
    it(`${c.name}: ${c.expectParts === "some" ? "contributes choice parts" : "deliberately contributes none"}, never throws, no banned payloads`, () => {
      const parts = outputItemToChoiceParts(c.item);
      if (c.expectParts === "some") {
        expect(parts.length).toBeGreaterThan(0);
      } else {
        expect(parts).toEqual([]);
        // End-to-end: the serialized output-messages payload must carry no
        // banned substrings for skipped members.
        const serialized = toOutputMessages([c.item], "completed");
        for (const b of BANNED) {
          expect(serialized).not.toContain(b);
        }
      }
      assertNoBanned(parts);
    });
  }
});
