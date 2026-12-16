import { describe, expect, it } from "vitest";
import {
  MAX_FIELD_SIZE,
  serializeToolDefinitions,
  truncateAndSerialize,
  truncateField,
  truncateParts,
  truncateToolDefinition,
  TRUNCATION_MARKER,
} from "../src/truncation.js";

describe("truncateField", () => {
  it("leaves short values unchanged", () => {
    expect(truncateField("hello")).toBe("hello");
  });

  it("truncates strings longer than max_len", () => {
    const long = "x".repeat(20000);
    const result = truncateField(long) as string;
    expect(result.length).toBeLessThan(20000);
    expect(result.endsWith(TRUNCATION_MARKER)).toBe(true);
  });

  it("leaves non-strings unchanged", () => {
    expect(truncateField(42)).toBe(42);
    expect(truncateField({ a: 1 })).toEqual({ a: 1 });
  });
});

describe("truncateParts", () => {
  it("truncates large content field", () => {
    const parts = [{ type: "text", content: "x".repeat(20000) }];
    const result = truncateParts(parts);
    expect((result[0].content as string).length).toBeLessThan(20000);
  });

  it("truncates large arguments object", () => {
    const big = { data: "y".repeat(20000) };
    const parts = [{ type: "tool_call", name: "x", arguments: big }];
    const result = truncateParts(parts);
    expect((result[0].arguments as string).length).toBeLessThanOrEqual(
      MAX_FIELD_SIZE + TRUNCATION_MARKER.length
    );
  });

  it("does not mutate input parts", () => {
    const parts = [{ type: "text", content: "x".repeat(20000) }];
    const before = parts[0].content;
    truncateParts(parts);
    expect(parts[0].content).toBe(before);
  });
});

describe("truncateAndSerialize", () => {
  it("produces valid JSON for simple arrays", () => {
    const data = [{ role: "user", parts: [{ type: "text", content: "hello" }] }];
    const result = truncateAndSerialize(data);
    const parsed = JSON.parse(result);
    expect(parsed[0].role).toBe("user");
  });

  it("handles empty arrays", () => {
    expect(truncateAndSerialize([])).toBe("[]");
  });

  it("closes JSON correctly when exceeding max_size", () => {
    const huge = [{ role: "user", parts: [{ type: "text", content: "z".repeat(200_000) }] }];
    const result = truncateAndSerialize(huge);
    expect(result.length).toBeLessThanOrEqual(128 * 1024);
    // Should still parse as valid JSON (array of objects or empty)
    expect(() => JSON.parse(result)).not.toThrow();
  });

  it("large MULTIPART payload (many parts each under the field cap) stays VALID JSON", () => {
    // 12 parts × ~15KB each: per-field truncation shrinks nothing (each part is
    // under MAX_FIELD_SIZE), the serialized message is ~180KB > MAX_CONTENT_SIZE,
    // and a byte-cut would land INSIDE the parts array — closing `]` after a
    // part's `}` leaves the message object + outer array unclosed → invalid.
    const huge = [
      {
        role: "user",
        parts: Array.from({ length: 12 }, () => ({
          type: "text",
          content: "z".repeat(15_000),
        })),
      },
    ];
    const result = truncateAndSerialize(huge);
    expect(result.length).toBeLessThanOrEqual(128 * 1024);
    expect(() => JSON.parse(result)).not.toThrow();
    // NOT vacuous: content must SURVIVE (a prefix of whole parts + marker part),
    // and every entry must be a viewer-safe {role, parts} message.
    const parsed = JSON.parse(result) as Array<Record<string, unknown>>;
    expect(parsed.length).toBeGreaterThan(0);
    for (const m of parsed) {
      expect(typeof m.role).toBe("string");
      expect(Array.isArray(m.parts)).toBe(true);
    }
    const firstParts = parsed[0].parts as Array<Record<string, unknown>>;
    expect(firstParts.length).toBeGreaterThan(1); // kept parts + marker part
    expect(firstParts[0]).toEqual({ type: "text", content: "z".repeat(15_000) });
    expect(
      (firstParts.at(-1)!.content as string).includes("struct.truncated")
    ).toBe(true);
  });

  it("many medium messages over the cap: whole messages kept + truncation marker, valid JSON", () => {
    // 5 messages × ~30KB → ~150KB. Whole-entry truncation keeps complete
    // messages and appends a marker entry; never a mid-object slice.
    const msgs = Array.from({ length: 5 }, (_, i) => ({
      role: "user",
      parts: [
        { type: "text", content: `${i}:` + "z".repeat(15_000) },
        { type: "text", content: "y".repeat(15_000) },
      ],
    }));
    const result = truncateAndSerialize(msgs);
    expect(() => JSON.parse(result)).not.toThrow();
    const parsed = JSON.parse(result) as Array<Record<string, unknown>>;
    expect(result.length).toBeLessThanOrEqual(128 * 1024);
    expect(parsed.some((m) => m["struct.truncated"] === true)).toBe(true);
    // EVERY entry — including the marker — is a viewer-safe {role, parts}
    // message (a bare marker object crashes message-list consumers).
    for (const m of parsed) {
      expect(typeof m.role).toBe("string");
      expect(Array.isArray(m.parts)).toBe(true);
      if (!m["struct.truncated"]) {
        expect(m.role).toBe("user"); // every kept entry is a COMPLETE message
      }
    }
  });

  it("overflowing PARTS array (system_instructions shape) gets a PART-shaped marker, never {role, parts}", () => {
    // toSystemInstructions passes a Part[] ({type, content} entries) — a
    // message-shaped marker among parts corrupts gen_ai.system_instructions.
    const parts = Array.from({ length: 12 }, () => ({
      type: "text",
      content: "s".repeat(15_000),
    }));
    const result = truncateAndSerialize(parts);
    expect(() => JSON.parse(result)).not.toThrow();
    const parsed = JSON.parse(result) as Array<Record<string, unknown>>;
    expect(result.length).toBeLessThanOrEqual(128 * 1024);
    expect(parsed.length).toBeGreaterThan(0);
    expect(parsed.some((p) => p["struct.truncated"] === true)).toBe(true);
    for (const p of parsed) {
      expect(typeof p.type).toBe("string"); // every entry is part-shaped
      expect("role" in p).toBe(false); // NO message-shaped entries in a parts array
    }
  });

  it("part-drop marker reports the EXACT dropped count (kept real parts + reported dropped == total)", () => {
    const TOTAL = 20;
    const msg = {
      role: "user",
      parts: Array.from({ length: TOTAL }, (_, i) => ({ type: "text", content: `${i}:` + "x".repeat(10_000) })),
    };
    const parsed = JSON.parse(truncateAndSerialize([msg])) as Array<Record<string, unknown>>;
    // The single oversized message is shrunk in place (not dropped wholesale).
    const shrunk = parsed.find((m) => m["struct.truncated"] === true)!;
    const parts = shrunk.parts as Array<Record<string, unknown>>;
    const markerPart = parts[parts.length - 1];
    const keptRealParts = parts.length - 1; // last is the marker part
    const dropped = Number(/(\d+) part\(s\) dropped/.exec(markerPart.content as string)![1]);
    // The invariant that catches an off-by-one either direction:
    expect(keptRealParts + dropped).toBe(TOTAL);
  });

  it("honors a small maxSize even when no entry fits (marker shrinks or drops to [])", () => {
    const msgs = [{ role: "user", parts: [{ type: "text", content: "x".repeat(1000) }] }];
    const result = truncateAndSerialize(msgs, 60);
    expect(result.length).toBeLessThanOrEqual(60);
    expect(() => JSON.parse(result)).not.toThrow();
  });

  it("undefined entries never throw or bypass the cap", () => {
    const big = {
      role: "user",
      parts: Array.from({ length: 12 }, () => ({ type: "text", content: "z".repeat(15_000) })),
    };
    const result = truncateAndSerialize([big, undefined, big]);
    expect(() => JSON.parse(result)).not.toThrow();
    expect(result.length).toBeLessThanOrEqual(128 * 1024);

    const tools = Array.from({ length: 12 }, (_, i) => ({
      type: "function",
      name: `t${i}`,
      description: "d".repeat(15_000),
    }));
    const toolsOut = serializeToolDefinitions([undefined, ...tools]);
    expect(() => JSON.parse(toolsOut)).not.toThrow();
    expect(toolsOut.length).toBeLessThanOrEqual(128 * 1024); // cap NOT bypassed via the catch
  });

  it("hostile array (throwing .map override) degrades to [] — never the original oversized payload", () => {
    const tools = Array.from({ length: 12 }, (_, i) => ({
      type: "function",
      name: `t${i}`,
      description: "d".repeat(15_000),
    }));
    Object.defineProperty(tools, "map", {
      value: () => {
        throw new Error("hostile map");
      },
    });
    const out = serializeToolDefinitions(tools);
    // Terminal non-host-controlled fallback: the size guarantee must hold even
    // when serialization of the host object itself is hostile.
    expect(out).toBe("[]");
  });
});

describe("truncateToolDefinition", () => {
  it("returns a normal-sized tool UNCHANGED (same reference — byte-identical output)", () => {
    const tool = {
      type: "function",
      name: "get_weather",
      description: "Get the weather",
      parameters: { type: "object", properties: { city: { type: "string" } } },
    };
    expect(truncateToolDefinition(tool)).toBe(tool);
  });

  it("truncates an oversized description", () => {
    const tool = { type: "function", name: "f", description: "d".repeat(MAX_FIELD_SIZE + 5000) };
    const out = truncateToolDefinition(tool) as Record<string, unknown>;
    expect(out).not.toBe(tool); // copied, not mutated
    expect((out.description as string).endsWith(TRUNCATION_MARKER)).toBe(true);
    expect((out.description as string).length).toBe(MAX_FIELD_SIZE + TRUNCATION_MARKER.length);
    expect(out.name).toBe("f"); // entry preserved
  });

  it("replaces an oversized parameters/input_schema with a valid sentinel OBJECT (not a mid-JSON string)", () => {
    // The schema field's contract is "an object" — a sliced JSON string would
    // parse at the outer level but no longer be a traversable schema. Keep it an
    // object sentinel that signals truncation + the original size.
    const big = { blob: "x".repeat(MAX_FIELD_SIZE + 5000) };
    const oai = truncateToolDefinition({ name: "f", parameters: big }) as Record<string, unknown>;
    expect(typeof oai.parameters).toBe("object");
    expect(oai.parameters).toMatchObject({ "struct.truncated": true });
    expect(typeof (oai.parameters as Record<string, unknown>)["original_bytes"]).toBe("number");
    expect(oai.name).toBe("f"); // entry preserved

    const anth = truncateToolDefinition({ name: "g", input_schema: big }) as Record<string, unknown>;
    expect(typeof anth.input_schema).toBe("object");
    expect(anth.input_schema).toMatchObject({ "struct.truncated": true });
  });

  it("the sentinel-replaced schema is still traversable valid JSON end-to-end", () => {
    const big = { blob: "x".repeat(MAX_FIELD_SIZE + 5000) };
    const serialized = truncateAndSerialize([truncateToolDefinition({ name: "f", parameters: big })]);
    const parsed = JSON.parse(serialized);
    expect(parsed[0].parameters["struct.truncated"]).toBe(true); // object, traversable
  });

  it("an oversized tool no longer erases all tool telemetry to [] (the bug)", () => {
    // A single tool whose serialized form exceeds the 128 KB content cap.
    const tools = [
      { type: "function", name: "huge_tool", description: "d".repeat(200_000) },
      { type: "function", name: "small_tool", description: "ok" },
    ];
    const serialized = truncateAndSerialize(tools.map(truncateToolDefinition));
    expect(serialized).not.toBe("[]");
    const parsed = JSON.parse(serialized);
    expect(Array.isArray(parsed)).toBe(true);
    // The tool entry survives (names retained), not wiped.
    expect(serialized).toContain("huge_tool");
  });
});

describe("serializeToolDefinitions", () => {
  it("small tool arrays serialize byte-identically to truncateAndSerialize", () => {
    const tools = [
      { type: "function", name: "a", description: "x", parameters: { type: "object" } },
      { type: "function", name: "b", description: "y", parameters: { type: "object" } },
    ];
    expect(serializeToolDefinitions(tools)).toBe(truncateAndSerialize(tools));
  });

  it("a tool array that overflows MAX_CONTENT_SIZE stays VALID JSON (whole entries, never a mid-object slice)", () => {
    // 12 tools each ~15KB (< MAX_FIELD_SIZE, so no per-field truncation) → ~180KB,
    // over the 128KB content cap. The old byte-slice path could cut mid-object.
    const tools = Array.from({ length: 12 }, (_, i) => ({
      type: "function",
      name: `tool_${i}`,
      description: "d".repeat(15000),
      parameters: { type: "object", properties: {} },
    }));
    const out = serializeToolDefinitions(tools);

    expect(() => JSON.parse(out)).not.toThrow(); // the whole point: valid JSON
    const parsed = JSON.parse(out) as Array<Record<string, unknown>>;
    expect(Array.isArray(parsed)).toBe(true);
    expect(out.length).toBeLessThanOrEqual(128 * 1024);
    // Some whole tools kept + a truncation-marker entry (not all 12 fit).
    expect(parsed.length).toBeLessThan(tools.length + 1);
    expect(parsed.some((t) => t["struct.truncated"] === true)).toBe(true);
    // Every kept non-marker entry is a COMPLETE tool (has its name).
    for (const t of parsed) {
      if (t["struct.truncated"]) continue;
      expect(typeof t.name).toBe("string");
    }
  });
});
