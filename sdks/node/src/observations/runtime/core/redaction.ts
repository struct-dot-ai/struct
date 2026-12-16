import { append, lowerCase, matches, ownData, saved, trim } from '../primordials.js';

const PRINTABLE_NAME = /^[\x21-\x7e]{1,256}$/;
const UNSUPPORTED_PATTERN = /[\[\]\\]/;
const MAX_PATTERNS = 32;
const MAX_PATTERN_LENGTH = 128;

export type Redaction = readonly string[] | null;

export function snapshotRedaction(input: unknown): Redaction | undefined {
  if (input === undefined) return undefined;
  if (typeof input !== 'object' || input === null || saved.isProxy(input) || !saved.isArray(input)) return null;
  if (input.length === 0) return undefined;
  if (input.length > MAX_PATTERNS) return null;
  const out: string[] = [];
  for (let i = 0; i < input.length; i++) {
    const field = ownData(input, '' + i);
    if (!field.found || field.blocked || typeof field.value !== 'string' || field.value.length > MAX_PATTERN_LENGTH) return null;
    const text = trim(field.value);
    if (!matches(PRINTABLE_NAME, text) || matches(UNSUPPORTED_PATTERN, text)) return null;
    append(out, lowerCase(text));
  }
  return out;
}

export function matchesRedaction(patterns: readonly string[], name: string): boolean | null {
  if (!matches(PRINTABLE_NAME, name)) return null;
  const key = lowerCase(name);
  for (let i = 0; i < patterns.length; i++) {
    const pattern = patterns[i];
    let k = 0, p = 0, star = -1, repeat = 0;
    while (k < key.length) {
      if (pattern[p] === '*') {
        star = p++;
        repeat = k;
      } else if (pattern[p] === '?' || pattern[p] === key[k]) {
        p++;
        k++;
      } else if (star !== -1) {
        p = star + 1;
        k = ++repeat;
      } else break;
    }
    if (k !== key.length) continue;
    while (pattern[p] === '*') p++;
    if (p === pattern.length) return true;
  }
  return false;
}
