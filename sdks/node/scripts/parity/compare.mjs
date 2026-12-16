#!/usr/bin/env node
/**
 * compare.mjs — deep-compares the normalized span-shape JSON produced by
 * topology.ts and topology.py. Exits 1 (and prints a readable diff) on any
 * mismatch, 0 when the two SDKs agree.
 *
 * Usage: node compare.mjs <ts-json-path> <py-json-path>
 *
 * Per-key normalizations (documented individually, no blanket filters) live
 * in NORMALIZATIONS below. Each one exists because of a confirmed BENIGN
 * difference between the two SDKs — never to paper over a real emission bug.
 * Each entry documents its own reasoning inline; there is no external doc to
 * cross-reference.
 */
import { readFileSync } from "node:fs";

/**
 * Each normalization is a pure function `(record, side) => record` applied to
 * every record of both `ts` and `py` arrays before comparison. `side` is
 * `"ts"` or `"py"` so a normalization can be one-sided when only one language
 * needs adjusting.
 *
 * Currently empty: the canonical topology in this harness produces
 * byte-identical normalized records on both sides with zero adjustments.
 * Kept as an explicit, documented list (rather than removed) so the next
 * topology addition that DOES need one has an obvious place to add it.
 */
const NORMALIZATIONS = [
  // (none needed yet — add a { fn } entry here, with an inline comment
  // explaining the confirmed benign TS/Python difference, when one arises)
];

function applyNormalizations(records, side) {
  return records.map((r) => {
    let rec = { ...r, attr_keys: [...r.attr_keys] };
    for (const { fn } of NORMALIZATIONS) {
      rec = fn(rec, side);
    }
    return rec;
  });
}

/**
 * Sort key used to group records for comparison: `(op, name_prefix,
 * parent_op, conv_group)`. Multiple DISTINCT records can legitimately share
 * this key — e.g. two sibling `execute_tool search` spans under the same
 * parent in the same conversation group, or a tool span with differing
 * `attr_keys` from a chat span that also happens to match on the primary
 * key's coarse fields. That's expected: the primary key groups records into
 * "should correspond to each other" buckets, it doesn't uniquely identify a
 * record.
 */
function sortKey(r) {
  return [r.op, r.name_prefix, r.parent_op, String(r.conv_group)];
}

function compareSortKeys(a, b) {
  const keyA = sortKey(a);
  const keyB = sortKey(b);
  for (let i = 0; i < keyA.length; i++) {
    if (keyA[i] < keyB[i]) return -1;
    if (keyA[i] > keyB[i]) return 1;
  }
  return 0;
}

/**
 * canonicalSort orders records by the primary key above, but within each
 * group of records that TIE on that key, order must not depend on which
 * side's underlying array happened to visit them first — TS and Python
 * iterate their span trees independently and can legitimately emit
 * same-primary-key siblings (e.g. two identical-shaped parallel tool calls)
 * in different internal orders without that being a real divergence.
 *
 * So equal-primary-key groups are sorted by their full serialized content
 * (a deterministic tertiary key covering every remaining field, including
 * `kind` and `attr_keys`) instead of comparing positionally. This is
 * equivalent to a multiset comparison: two groups compare equal here iff
 * they contain the same records with the same multiplicities, regardless of
 * input order — benign reordering within a tied group can no longer produce
 * a false MISMATCH.
 */
function canonicalSort(records) {
  return [...records].sort((a, b) => {
    const primary = compareSortKeys(a, b);
    if (primary !== 0) return primary;
    const aStr = JSON.stringify(a);
    const bStr = JSON.stringify(b);
    if (aStr < bStr) return -1;
    if (aStr > bStr) return 1;
    return 0;
  });
}

function loadJsonArray(path) {
  const raw = readFileSync(path, "utf8");
  const parsed = JSON.parse(raw);
  if (!Array.isArray(parsed)) {
    throw new Error(`Expected a JSON array in ${path}, got ${typeof parsed}`);
  }
  return parsed;
}

function main() {
  const [, , tsPath, pyPath] = process.argv;
  if (!tsPath || !pyPath) {
    console.error("Usage: node compare.mjs <ts-json-path> <py-json-path>");
    process.exit(1);
  }

  const tsRaw = loadJsonArray(tsPath);
  const pyRaw = loadJsonArray(pyPath);

  const tsRecords = canonicalSort(applyNormalizations(tsRaw, "ts"));
  const pyRecords = canonicalSort(applyNormalizations(pyRaw, "py"));

  const tsJson = JSON.stringify(tsRecords, null, 2);
  const pyJson = JSON.stringify(pyRecords, null, 2);

  if (tsJson === pyJson) {
    console.log(
      `PASS: TS and Python emit identical normalized span shapes (${tsRecords.length} records).`
    );
    process.exit(0);
  }

  console.error("MISMATCH: TS and Python normalized span shapes differ.\n");

  if (tsRecords.length !== pyRecords.length) {
    console.error(
      `Record count differs: TS=${tsRecords.length} PY=${pyRecords.length}\n`
    );
  }

  const max = Math.max(tsRecords.length, pyRecords.length);
  for (let i = 0; i < max; i++) {
    const a = tsRecords[i];
    const b = pyRecords[i];
    const aStr = a ? JSON.stringify(a) : "<missing>";
    const bStr = b ? JSON.stringify(b) : "<missing>";
    if (aStr !== bStr) {
      console.error(`--- record[${i}] ---`);
      console.error(`TS: ${aStr}`);
      console.error(`PY: ${bStr}`);
      console.error("");
    }
  }

  console.error("Full TS JSON:");
  console.error(tsJson);
  console.error("\nFull Python JSON:");
  console.error(pyJson);

  process.exit(1);
}

main();
