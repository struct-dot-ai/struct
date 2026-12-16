import { describe, expect, it } from "vitest";

import { contentToParts } from "../../src/integrations/anthropic-content.js";

describe("contentToParts — tool_result is_error flag", () => {
  it("preserves boolean-true is_error on tool_call_response parts", () => {
    const parts = contentToParts([
      {
        type: "tool_result",
        tool_use_id: "t1",
        content: "entity not found",
        is_error: true,
      },
      { type: "tool_result", tool_use_id: "t2", content: "ok" },
    ]);
    expect(parts[0]).toEqual({
      type: "tool_call_response",
      id: "t1",
      response: "entity not found",
      is_error: true,
    });
    expect("is_error" in parts[1]).toBe(false);
  });

  it("treats a hostile is_error getter as absent, retaining the response", () => {
    // A throwing getter must not poison the whole message capture —
    // toInputMessages replaces the entire payload with "[]" on escape.
    const hostile = new Proxy(
      { type: "tool_result", tool_use_id: "t3", content: "kept" },
      {
        get(target, prop, receiver) {
          if (prop === "is_error") throw new Error("hostile getter");
          return Reflect.get(target, prop, receiver);
        },
      }
    );
    const parts = contentToParts([hostile]);
    expect(parts[0].type).toBe("tool_call_response");
    expect(parts[0].response).toBe("kept");
    expect("is_error" in parts[0]).toBe(false);
  });
});
