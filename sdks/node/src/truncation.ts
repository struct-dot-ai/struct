export const MAX_CONTENT_SIZE = 128 * 1024;
export const MAX_FIELD_SIZE = 16384;
export const TRUNCATION_MARKER = "… [truncated]";

export function truncateField<T>(value: T, maxLen: number = MAX_FIELD_SIZE): T | string {
  if (typeof value === "string" && value.length > maxLen) {
    return value.slice(0, maxLen) + TRUNCATION_MARKER;
  }
  return value;
}

type Part = Record<string, unknown>;

export function truncateParts(parts: Part[]): Part[] {
  const result: Part[] = [];
  for (const original of parts) {
    const part: Part = { ...original };
    if (typeof part.content === "string") {
      part.content = truncateField(part.content);
    }
    if ("arguments" in part) {
      const arg = part.arguments;
      if (typeof arg === "string") {
        part.arguments = truncateField(arg);
      } else if (arg && typeof arg === "object") {
        const serialized = safeJsonStringify(arg);
        if (serialized.length > MAX_FIELD_SIZE) {
          part.arguments = serialized.slice(0, MAX_FIELD_SIZE) + TRUNCATION_MARKER;
        }
      }
    }
    if ("response" in part) {
      const resp = part.response;
      if (typeof resp === "string") {
        part.response = truncateField(resp);
      } else if (resp && typeof resp === "object") {
        const serialized = safeJsonStringify(resp);
        if (serialized.length > MAX_FIELD_SIZE) {
          part.response = serialized.slice(0, MAX_FIELD_SIZE) + TRUNCATION_MARKER;
        }
      }
    }
    result.push(part);
  }
  return result;
}

export function truncateAndSerialize(obj: unknown, maxSize: number = MAX_CONTENT_SIZE): string {
  let items: unknown[] | undefined;
  let result: string;
  if (Array.isArray(obj)) {
    items = obj.map((item) => {
      if (!item || typeof item !== "object") return item;
      const copy = { ...(item as Record<string, unknown>) };
      if (Array.isArray(copy.parts)) {
        copy.parts = truncateParts(copy.parts as Part[]);
      } else if (typeof copy.content === "string") {
        copy.content = truncateField(copy.content);
      }
      return copy;
    });
    result = safeJsonStringify(items);
  } else {
    result = safeJsonStringify(obj);
  }

  if (result.length > maxSize) {
    // NEVER byte-cut serialized JSON — a cut can land inside a nested object
    // (e.g. a message's parts array) and appending "]" then yields malformed
    // output. Instead: (1) shrink any single entry that alone exceeds the
    // budget by dropping whole PARTS (so one huge multipart message keeps a
    // prefix of its parts rather than vanishing); (2) keep whole top-level
    // entries; (3) append a MESSAGE-SHAPED marker entry. Consumers of
    // gen_ai.{input,output}.messages parse these arrays as {role, parts}
    // messages — a bare marker object without `parts` crashes them, so the
    // marker must itself be a valid message.
    if (items) {
      // Shape-aware marker: gen_ai.{input,output}.messages arrays hold
      // {role, parts} MESSAGES, but gen_ai.system_instructions holds bare
      // {type, content} PARTS — a message-shaped marker among parts corrupts
      // that attribute's shape for consumers. Mirror whichever shape the
      // array actually carries.
      const isMessageArray = items.some(
        (i) => !!i && typeof i === "object" && "role" in (i as object)
      );
      const marker = isMessageArray
        ? (dropped: number) => ({
            role: "system",
            parts: [
              {
                type: "text",
                content: `[struct.truncated: ${dropped} message(s) dropped]`,
              },
            ],
            "struct.truncated": true,
          })
        : (dropped: number) => ({
            type: "text",
            content: `[struct.truncated: ${dropped} item(s) dropped]`,
            "struct.truncated": true,
          });
      const entryBudget = maxSize - MARKER_HEADROOM - 2;
      const shrunk = items.map((i) => shrinkOversizedPartsEntry(i, entryBudget));
      return capWholeEntries(shrunk, maxSize, marker);
    }
    // Oversized non-array payload (rare): drop rather than emit malformed JSON.
    return "[]";
  }

  return result;
}

const MARKER_HEADROOM = 256;

/**
 * If a single {role, parts} entry serializes past `maxSize`, keep a prefix of
 * WHOLE parts that fits and append a text marker part — the entry survives with
 * partial content instead of being dropped wholesale. Entries without a parts
 * array are returned unchanged (capWholeEntries will drop them if oversized).
 */
function shrinkOversizedPartsEntry(item: unknown, maxSize: number): unknown {
  if (!item || typeof item !== "object") return item;
  const serialized = safeJsonStringify(item);
  if (serialized.length <= maxSize) return item;
  const rec = item as Record<string, unknown>;
  if (!Array.isArray(rec.parts)) return item;
  const envelope = serialized.length - safeJsonStringify(rec.parts).length;
  const kept: unknown[] = [];
  let size = envelope + 2;
  for (const p of rec.parts) {
    const ps = safeJsonStringify(p);
    if (size + ps.length + 1 + MARKER_HEADROOM > maxSize) break;
    kept.push(p);
    size += ps.length + 1;
  }
  kept.push({
    type: "text",
    content: `[struct.truncated: ${rec.parts.length - kept.length} part(s) dropped]`,
  });
  return { ...rec, parts: kept, "struct.truncated": true };
}

/**
 * Serialize `items` keeping as many WHOLE top-level entries as fit in
 * `maxSize`, appending `marker(droppedCount)` as a final entry when any were
 * dropped. Output is always parseable — the guarantee byte-cutting can't give.
 */
function capWholeEntries(
  items: unknown[],
  maxSize: number,
  marker: (dropped: number) => unknown
): string {
  // Reserve the ACTUAL worst-case marker size (dropped = items.length has the
  // most digits), not a fixed guess — a fixed reserve can't honor small
  // maxSize values.
  const reserve = safeJsonStringify(marker(items.length)).length + 1;
  const kept: unknown[] = [];
  let size = 2; // "[]"
  for (const item of items) {
    const entry = safeJsonStringify(item);
    if (size + entry.length + 1 + reserve > maxSize) break;
    kept.push(item);
    size += entry.length + 1;
  }
  const dropped = items.length - kept.length;
  if (dropped > 0) {
    const markerEntry = marker(dropped);
    if (
      kept.length === 0 &&
      safeJsonStringify([markerEntry]).length > maxSize
    ) {
      return "[]"; // even the marker alone exceeds the caller's budget
    }
    kept.push(markerEntry);
  }
  return safeJsonStringify(kept);
}

export function safeJsonStringify(obj: unknown): string {
  try {
    // JSON.stringify returns the VALUE undefined (not a string) for
    // undefined/functions/symbols — normalize to valid JSON so callers can
    // safely read `.length` / embed the result.
    return JSON.stringify(obj, defaultReplacer) ?? "null";
  } catch {
    return JSON.stringify(String(obj));
  }
}

/**
 * Bound the large string/schema fields of a SINGLE tool definition so one
 * oversized tool can't push the whole `gen_ai.tool.definitions` payload past
 * the content cap and trigger `truncateAndSerialize`'s `[]` fallback (which
 * would erase ALL tool telemetry). Tool definitions have no `parts`/`content`
 * fields, so the array-level truncation doesn't reach them — this does.
 *
 * Returns the tool UNCHANGED (same reference) when nothing is oversized, so
 * normal-sized tools serialize byte-identically (no behavior change). Covers
 * each schema key (`parameters` for OpenAI, `input_schema` for Anthropic,
 * `inputSchema` for the Vercel AI SDK) plus `description`.
 */
export function truncateToolDefinition(tool: unknown): unknown {
  if (!tool || typeof tool !== "object") return tool;
  const src = tool as Record<string, unknown>;
  let copy: Record<string, unknown> | undefined;
  const mutable = (): Record<string, unknown> => (copy ??= { ...src });

  if (typeof src.description === "string" && src.description.length > MAX_FIELD_SIZE) {
    mutable().description = src.description.slice(0, MAX_FIELD_SIZE) + TRUNCATION_MARKER;
  }
  for (const key of ["parameters", "input_schema", "inputSchema"]) {
    const value = src[key];
    if (value && typeof value === "object") {
      const serialized = safeJsonStringify(value);
      if (serialized.length > MAX_FIELD_SIZE) {
        // Keep the schema field a valid OBJECT. Slicing the serialized JSON to a
        // string would parse at the outer payload level but leave the schema
        // non-traversable and violating both providers' tool contract. A
        // sentinel object signals truncation + the original size instead.
        mutable()[key] = {
          "struct.truncated": true,
          original_bytes: serialized.length,
        };
      }
    }
  }
  return copy ?? tool;
}

/**
 * Serialize a provider's tool-definitions to bounded, ALWAYS-valid JSON for the
 * `gen_ai.tool.definitions` attribute. Two levels of bounding:
 *
 *  1. per-tool: each tool's oversized description/schema is capped
 *     (`truncateToolDefinition`);
 *  2. per-array: many tools can each fit under `MAX_FIELD_SIZE` yet together
 *     exceed `MAX_CONTENT_SIZE`. Rather than let `truncateAndSerialize` byte-cut
 *     the array (which can slice inside a nested schema and append `]` →
 *     malformed JSON), keep as many WHOLE tool entries as fit and append a
 *     truncation-marker entry. Output is guaranteed parseable.
 *
 * Non-arrays fall back to `truncateAndSerialize`. Never throws (the whole thing
 * degrades to a best-effort string).
 */
export function serializeToolDefinitions(obj: unknown): string {
  try {
    if (!Array.isArray(obj)) return truncateAndSerialize(obj);
    const bounded = obj.map(truncateToolDefinition);
    const serialized = safeJsonStringify(bounded);
    if (serialized.length <= MAX_CONTENT_SIZE) return serialized;

    // Overflow: keep whole tool entries + a marker (shared core with
    // truncateAndSerialize — never a mid-object byte slice).
    return capWholeEntries(bounded, MAX_CONTENT_SIZE, (dropped) => ({
      "struct.truncated": true,
      dropped_tools: dropped,
    }));
  } catch {
    // Terminal, NON-host-controlled fallback. Re-serializing `obj` here could
    // return the original oversized payload (size guarantee violated) or throw
    // again via hostile toString/map overrides — degrade to an empty array.
    return "[]";
  }
}

function defaultReplacer(_key: string, value: unknown): unknown {
  if (typeof value === "bigint") return value.toString();
  if (value instanceof Error) return `${value.name}: ${value.message}`;
  if (value instanceof Map) return Object.fromEntries(value.entries());
  if (value instanceof Set) return Array.from(value);
  return value;
}
