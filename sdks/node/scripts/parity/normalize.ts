/**
 * Shared span-normalization logic for the TS side of the parity harness.
 *
 * Mirrors `topology.py`'s `normalize_spans` byte-for-byte (see that file's
 * `_normalize_spans` docstring) so `compare.mjs` can deep-compare the two
 * JSON dumps. Kept in one place (rather than inlined in topology.ts) so a
 * future second TS topology fixture can reuse it without duplication.
 */

/**
 * The cross-SDK signal contract: the attributes Struct's backend reads, which
 * every integration in both SDKs must write. A topology whose two sides use
 * different integrations (Vercel AI SDK vs the Python provider patches) is
 * compared on these keys only; framework-specific extras (AI SDK durations,
 * `gen_ai.tool.type`, request settings) are allowed to differ.
 */
export const CONTRACT_ATTR_KEYS: ReadonlySet<string> = new Set([
  "gen_ai.operation.name",
  "gen_ai.agent.name",
  "gen_ai.conversation.id",
  "gen_ai.provider.name",
  "gen_ai.request.model",
  "gen_ai.response.model",
  "gen_ai.response.id",
  "gen_ai.response.finish_reasons",
  "gen_ai.usage.input_tokens",
  "gen_ai.usage.output_tokens",
  "gen_ai.tool.name",
  "gen_ai.tool.call.id",
]);

/** Content-bearing attribute keys excluded from `attr_keys` — literal message
 * payloads vary in serialization detail between languages (whitespace,
 * float formatting, etc.) and are irrelevant to SHAPE parity. */
const CONTENT_ATTR_KEYS = new Set([
  "gen_ai.input.messages",
  "gen_ai.output.messages",
  "gen_ai.system_instructions",
]);

export interface RawSpan {
  name: string;
  kind: string;
  attributes: Record<string, unknown>;
  parentSpanId: string | undefined;
  spanId: string;
  /** SpanStatusCode name: "UNSET" | "OK" | "ERROR". */
  status: string;
}

export interface NormalizedRecord {
  name_prefix: string;
  op: string;
  kind: string;
  parent_op: string;
  conv_group: number | null;
  attr_keys: string[];
  /** Span status name — asserts the tool_error path stays in lockstep. */
  status: string;
  /** `error.type` attribute (read explicitly — the attr_keys regex
   * deliberately excludes non-gen_ai/struct keys), null when absent. */
  error_type: string | null;
}

function attrKeys(attributes: Record<string, unknown>, keep?: ReadonlySet<string>): string[] {
  return Object.keys(attributes)
    .filter((k) => /^(gen_ai|struct)\./.test(k))
    .filter((k) => !CONTENT_ATTR_KEYS.has(k))
    .filter((k) => keep === undefined || keep.has(k))
    .sort();
}

/**
 * Normalize a flat list of raw spans (already includes parent-span-id
 * linkage) into the canonical, order-independent record shape, sorted by
 * `(op, name_prefix, parent_op, conv_group)`.
 */
export function normalizeSpans(spans: RawSpan[], keep?: ReadonlySet<string>): NormalizedRecord[] {
  const byId = new Map<string, RawSpan>();
  for (const s of spans) byId.set(s.spanId, s);

  const opById = new Map<string, string>();
  for (const s of spans) {
    const op = (s.attributes["gen_ai.operation.name"] as string | undefined) ?? "unknown";
    opById.set(s.spanId, op);
  }

  // conv_group: index of this span's conversation.id in first-seen order
  // across the whole batch (so literal UUIDs don't matter, only grouping).
  const convFirstSeen = new Map<string, number>();
  for (const s of spans) {
    const conv = s.attributes["gen_ai.conversation.id"] as string | undefined;
    if (conv !== undefined && !convFirstSeen.has(conv)) {
      convFirstSeen.set(conv, convFirstSeen.size);
    }
  }

  const records: NormalizedRecord[] = spans.map((s) => {
    const parent = s.parentSpanId ? byId.get(s.parentSpanId) : undefined;
    const parentOp = parent ? opById.get(parent.spanId) ?? "root" : "root";
    const conv = s.attributes["gen_ai.conversation.id"] as string | undefined;
    const convGroup = conv !== undefined ? convFirstSeen.get(conv) ?? null : null;
    return {
      name_prefix: s.name.split(" ")[0],
      op: opById.get(s.spanId) ?? "unknown",
      kind: s.kind,
      parent_op: parentOp,
      conv_group: convGroup,
      attr_keys: attrKeys(s.attributes, keep),
      status: s.status,
      error_type: (s.attributes["error.type"] as string | undefined) ?? null,
    };
  });

  records.sort(compareRecords);
  return records;
}

function compareRecords(a: NormalizedRecord, b: NormalizedRecord): number {
  const keyA = [a.op, a.name_prefix, a.parent_op, String(a.conv_group)];
  const keyB = [b.op, b.name_prefix, b.parent_op, String(b.conv_group)];
  for (let i = 0; i < keyA.length; i++) {
    if (keyA[i] < keyB[i]) return -1;
    if (keyA[i] > keyB[i]) return 1;
  }
  return 0;
}

export function printNormalized(records: NormalizedRecord[]): void {
  process.stdout.write(JSON.stringify(records, null, 2) + "\n");
}
