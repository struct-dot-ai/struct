/**
 * Capture live values without running application code. Skip proxies and read properties
 * through their own descriptors. Read a `Map` entry through the saved
 * `Map.prototype.get`. No getter, trap, `toString`, `valueOf` or `toJSON` ever runs.
 *
 * Every read is compiled once, at bind time, into a chain of small closures, so a capture runs
 * only the steps its definition names. Nothing here is built with `eval` or `new Function`: the
 * definitions come from the server.
 */
import { TextDecoder, TextEncoder } from 'node:util';
import { append, constructorName, hasOwn, isCancellation, saved, slice } from '../primordials.js';

/** Why a definition can't be read or bound: the code its selection or binding reports. */
export class Refusal {
  constructor(readonly code: string) {}
}

/** Why a field holds no value: the field state's wire code, and whether the value is present. */
export class Issue {
  #brand = true;

  static is(value: unknown): value is Issue {
    return value !== null && typeof value === 'object' && #brand in value;
  }

  constructor(
    readonly state: number,
    /** `present` in a condition: true, false, or undefined (unavailable). */
    readonly present: boolean | undefined
  ) {}
}

export const MISSING = new Issue(1, false);
export const NULL = new Issue(2, true);
/** A final value of another type: present. */
export const MISMATCH = new Issue(3, true);
/** A step past a scalar: not present. */
export const MISMATCH_STEP = new Issue(3, false);
export const BLOCKED = new Issue(4, undefined);
export const LIMIT = new Issue(5, true);
export const REDACTED = new Issue(6, undefined);
const INVALID_STRING = new Issue(7, true);

export const STRING_LIMIT = 4096;
export class LongText extends Issue {
  constructor(readonly prefix: string) {
    super(LIMIT.state, true);
  }
}

const encoder = new TextEncoder();
const decoder = new TextDecoder('utf-8', { ignoreBOM: true });

/** Room for the UTF-8 of any text `asString` keeps: at most `STRING_LIMIT` bytes. */
const scratch = new saved.Uint8Array(STRING_LIMIT);
const scratchBuffer = scratch.buffer;

/**
 * A new string with `text`'s content, through UTF-8, so a value never keeps the app's string (or
 * a larger string it is a slice of) alive. Text that fits is encoded into one reused buffer, which
 * saves allocating an array per string.
 */
export function ownText(text: string): string {
  if (text.length <= STRING_LIMIT) {
    const { read, written } = saved.apply(saved.textEncodeInto, encoder, [text, scratch]) as { read: number; written: number };
    if (read === text.length) return scratchText(written);
  }
  const bytes = saved.apply(saved.textEncode, encoder, [text]) as Uint8Array;
  return saved.apply(saved.textDecode, decoder, [bytes]) as string;
}

function scratchText(written: number): string {
  return saved.apply(saved.textDecode, decoder, [new saved.Uint8Array(scratchBuffer, 0, written)]) as string;
}

/**
 * A value the runtime withholds: an async ending it can't read without running app code, or the
 * arguments of a call whose ending waits on a promise. It reads as a Proxy does: `blocked_read`.
 */
export const WITHHELD: object = Object.freeze(Object.create(null) as object);

/** What one read sees: the call's values at one execution point. One scratch per core. */
export interface Scope {
  self: unknown;
  args: readonly unknown[];
  result: unknown;
  raised: unknown;
  /** The pair's start values, by start slot. */
  start: readonly unknown[] | null;
  elapsedNs: number;
  reads?: unknown[];
}

export type Read = (scope: Scope, fields?: unknown[]) => unknown;

/** The value types a capture declares, as the codec numbers them. */
export const INT = 0;
export const FLOAT = 1;
export const BOOL = 2;
export const STRING = 3;

const I64_MIN = -(2n ** 63n);
const I64_MAX = 2n ** 63n - 1n;

/** An own data property, or a Map's string-keyed entry for a keyed step. Never runs app code. */
function step(value: unknown, name: string, keyed: boolean): unknown {
  if (value === null) return MISSING;
  if (Issue.is(value)) return value;
  const type = typeof value;
  if (type !== 'object' && type !== 'function') return value === undefined ? MISSING : MISMATCH_STEP;
  if (value === WITHHELD || saved.isProxy(value)) return BLOCKED;
  if (keyed && saved.isMap(value)) {
    if (!saved.apply(saved.mapHas, value, [name])) return MISSING;
    const entry = saved.apply(saved.mapGet, value, [name]);
    return entry === undefined ? MISSING : entry;
  }
  let descriptor: PropertyDescriptor | undefined;
  try {
    descriptor = saved.getOwnPropertyDescriptor(value as object, name);
  } catch {
    return BLOCKED;
  }
  if (descriptor === undefined) return MISSING;
  // `hasOwn`, not `in`: an app's `Object.prototype.value` must not make an accessor look like data.
  if (!hasOwn(descriptor, 'value')) return BLOCKED;
  const found = descriptor.value as unknown;
  return found === undefined ? MISSING : found;
}

function isList(value: object): boolean {
  const proto = saved.getPrototypeOf(value) as object | null;
  const lists = saved.listPrototypes;
  for (let i = 0; i < lists.length; i++) if (proto === lists[i]) return true;
  return false;
}

/**
 * A list position: an own data element of a plain array or built-in typed array. A hole, a
 * position past the end or a detached buffer reads as missing; any other object as blocked.
 */
function position(value: unknown, at: string): unknown {
  if (value === null) return MISSING;
  if (Issue.is(value)) return value;
  const type = typeof value;
  if (type !== 'object' && type !== 'function') return value === undefined ? MISSING : MISMATCH_STEP;
  if (value === WITHHELD || saved.isProxy(value) || !isList(value as object)) return BLOCKED;
  let descriptor: PropertyDescriptor | undefined;
  try {
    descriptor = saved.getOwnPropertyDescriptor(value as object, at);
  } catch {
    return BLOCKED;
  }
  if (descriptor === undefined) return MISSING;
  if (!hasOwn(descriptor, 'value')) return BLOCKED;
  const found = descriptor.value as unknown;
  return found === undefined ? MISSING : found;
}

/** A root's value: `undefined` reads as missing, a Proxy or withheld value as blocked. */
function rooted(value: unknown): unknown {
  if (value === undefined) return MISSING;
  if (value === WITHHELD) return BLOCKED;
  if (value !== null && (typeof value === 'object' || typeof value === 'function') && saved.isProxy(value)) return BLOCKED;
  return value;
}

export type Root =
  | { kind: 'arg'; index: number }
  | { kind: 'this' }
  | { kind: 'absent' }
  | { kind: 'result' }
  | { kind: 'start'; slot: number }
  | { kind: 'duration_s' }
  | { kind: 'duration_ns' }
  | { kind: 'exception'; field: 'type' | 'message' | 'stacktrace' | 'is_cancellation' };

function rootRead(root: Root): Read {
  switch (root.kind) {
    case 'arg': {
      const index = root.index;
      return (scope) => rooted(index < scope.args.length ? scope.args[index] : undefined);
    }
    case 'this':
      return (scope) => rooted(scope.self);
    case 'absent':
      return () => MISSING;
    case 'result':
      return (scope) => rooted(scope.result);
    case 'start': {
      const slot = root.slot;
      return (scope) => (scope.start === null || slot >= scope.start.length ? MISSING : scope.start[slot]);
    }
    case 'duration_s':
      return (scope) => scope.elapsedNs / 1e9;
    case 'duration_ns':
      return (scope) => saved.round(scope.elapsedNs);
    case 'exception':
      return exceptionRead(root.field);
  }
}

function exceptionRead(field: 'type' | 'message' | 'stacktrace' | 'is_cancellation'): Read {
  return (scope) => {
    const thrown = scope.raised;
    if (thrown === WITHHELD) return BLOCKED;
    const isObject = thrown !== null && (typeof thrown === 'object' || typeof thrown === 'function');
    if (field === 'is_cancellation') return isCancellation(thrown);
    if (field === 'type') {
      if (!isObject) return typeof thrown;
      const name = constructorName(thrown as object);
      return name === null ? BLOCKED : name;
    }
    if (!isObject) return MISSING;
    // V8 keeps `stack` as an accessor on current Node: never called, so blocked.
    const found = step(thrown, field === 'message' ? 'message' : 'stack', false);
    if (found === MISSING) return field === 'stacktrace' ? BLOCKED : MISSING;
    return typeof found === 'string' || Issue.is(found) ? found : BLOCKED;
  };
}

/** One step of a read path: a name (`keyed` also reads a Map's entry) or a list position. */
export type PathStep = { name: string; keyed: boolean; index?: false } | { index: true; at: number };

/** A read path: its root, then each step (`key` reads a Map entry too, `stored` never does). */
export function compilePath(root: Root, steps: readonly PathStep[]): Read {
  let read = rootRead(root);
  for (let i = 0; i < steps.length; i++) {
    const previous = read;
    const next = steps[i];
    if (next.index === true) {
      const at = `${next.at}`;
      read = (scope) => position(previous(scope), at);
    } else {
      const name = next.name;
      const keyed = next.keyed;
      read = (scope) => step(previous(scope), name, keyed);
    }
  }
  return read;
}

/** A read checked against its declared type: the typed value, or an `Issue`. */
export function typed(read: Read, type: number): Read {
  switch (type) {
    case INT:
      return (scope) => asInt(read(scope));
    case FLOAT:
      return (scope) => asFloat(read(scope));
    case BOOL:
      return (scope) => asBool(read(scope));
    default:
      return (scope) => asString(read(scope));
  }
}

export function asInt(value: unknown): unknown {
  if (typeof value === 'number') return saved.numberIsSafeInteger(value) ? value : MISMATCH;
  if (typeof value === 'bigint') return value < I64_MIN || value > I64_MAX ? LIMIT : value;
  return settle(value);
}

export function asFloat(value: unknown): unknown {
  if (typeof value === 'number') return saved.numberIsFinite(value) ? value : MISMATCH;
  return settle(value);
}

export function asBool(value: unknown): unknown {
  return typeof value === 'boolean' ? value : settle(value);
}

export function asString(value: unknown): unknown {
  if (typeof value !== 'string') return settle(value);
  if (value.length <= STRING_LIMIT && saved.stringIsWellFormed !== undefined && saved.apply(saved.stringIsWellFormed, value, []) === true) {
    // At most `STRING_LIMIT` units, so checking the whole text stays within a small multiple of
    // the kept prefix. No lone surrogate: encoding into `STRING_LIMIT` bytes stops where the scan
    // below would, and decoding those bytes makes the copy. Longer text takes the scan, which
    // stops at the prefix.
    const { read, written } = saved.apply(saved.textEncodeInto, encoder, [value, scratch]) as { read: number; written: number };
    return read === value.length ? scratchText(written) : new LongText(scratchText(written));
  }
  let at = 0, bytes = 0;
  while (at < value.length) {
    const code = saved.uncurriedCharCodeAt(value, at);
    let width = code < 0x80 ? 1 : code < 0x800 ? 2 : 3;
    if (code >= 0xd800 && code <= 0xdfff) {
      const low = saved.uncurriedCharCodeAt(value, at + 1);
      if (code < 0xdc00 && low >= 0xdc00 && low <= 0xdfff) width = 4;
      else if (bytes + width <= STRING_LIMIT) return INVALID_STRING;
    }
    if (bytes + width > STRING_LIMIT) break;
    bytes += width;
    at += width === 4 ? 2 : 1;
  }
  return at === value.length ? ownText(value) : new LongText(ownText(slice(value, 0, at)));
}

function settle(value: unknown): Issue {
  if (Issue.is(value)) return value;
  return value === null ? NULL : MISMATCH;
}

/** A condition's answer, or the issue that made it unavailable. */
export type Condition = (fields: unknown[], scope: Scope) => boolean | Issue;
export type Operand = (fields: unknown[], scope: Scope) => unknown;

/** Exact numeric comparison of a Number and a BigInt, and of two of either. */
function compare(left: unknown, right: unknown): number | undefined {
  if (typeof left === 'string' && typeof right === 'string') return left < right ? -1 : left > right ? 1 : 0;
  if (typeof left === 'boolean' && typeof right === 'boolean') return left === right ? 0 : left ? 1 : -1;
  const lnum = typeof left === 'number' || typeof left === 'bigint';
  const rnum = typeof right === 'number' || typeof right === 'bigint';
  if (!lnum || !rnum) return undefined;
  // Mixed Number and BigInt comparisons are exact in JavaScript.
  return (left as number) < (right as number) ? -1 : (left as number) > (right as number) ? 1 : 0;
}

export function compileCondition(
  node: unknown, field: (name: string) => Operand, path: (node: unknown) => Read, depth = 1
): Condition {
  if (depth > 16) throw new Refusal('invalid_plan');
  if (node === null || typeof node !== 'object' || saved.isArray(node)) throw new Refusal('invalid_plan');
  const keys = saved.keys(node);
  if (keys.length !== 1) throw new Refusal('invalid_plan');
  const op = keys[0];
  const value = (node as Record<string, unknown>)[op];
  if (op === 'not') {
    const inner = compileCondition(value, field, path, depth + 1);
    return (fields, scope) => {
      const answer = inner(fields, scope);
      return typeof answer === 'boolean' ? !answer : answer;
    };
  }
  if (op === 'and' || op === 'or') {
    if (!saved.isArray(value)) throw new Refusal('invalid_plan');
    const items: Condition[] = [];
    for (let i = 0; i < value.length; i++) append(items, compileCondition(value[i], field, path, depth + 1));
    const all = op === 'and';
    return (fields, scope) => {
      for (let i = 0; i < items.length; i++) {
        const answer = items[i](fields, scope);
        if (answer !== all) return answer;
      }
      return all;
    };
  }
  if (op === 'present' || op === 'is_null') {
    if (value === null || typeof value !== 'object' || saved.isArray(value)) throw new Refusal('invalid_plan');
    const source = value as Record<string, unknown>;
    let read: Operand;
    if (hasOwn(source, 'field') && typeof source.field === 'string') read = field(source.field);
    else if (hasOwn(source, 'path')) {
      const raw = path(source.path);
      read = (_, scope) => rooted(raw(scope));
    } else throw new Refusal('invalid_plan');
    return (fields, scope) => {
      const found = read(fields, scope);
      if (!Issue.is(found)) return op === 'present' || found === null;
      if (op === 'present') return found.present ?? found;
      return found.present ? found === NULL : found;
    };
  }
  if (!saved.isArray(value) || value.length !== 2) throw new Refusal('invalid_plan');
  const left = operand(value[0], field);
  const right = operand(value[1], field);
  const test = comparison(op);
  const equality = op === 'eq' || op === 'ne';
  return (fields, scope) => {
    const a = left(fields, scope);
    if (equality && a instanceof LongText) {
      return typeof right(fields, scope) === 'string' ? op === 'ne' : a;
    }
    if (Issue.is(a)) return a;
    const b = right(fields, scope);
    if (equality && typeof a === 'string' && b instanceof LongText) return op === 'ne';
    if (Issue.is(b)) return b;
    const order = compare(a, b);
    if (order === undefined) return op === 'eq' ? false : op === 'ne' ? true : MISMATCH;
    return test(order);
  };
}

function operand(value: unknown, lookup: (name: string) => Operand): Operand {
  if (value !== null && typeof value === 'object' && !saved.isArray(value)) {
    const field = (value as { field?: unknown }).field;
    if (typeof field !== 'string') throw new Refusal('invalid_plan');
    return lookup(field);
  }
  return () => value;
}

function comparison(op: string): (order: number) => boolean {
  switch (op) {
    case 'eq':
      return (order) => order === 0;
    case 'ne':
      return (order) => order !== 0;
    case 'gt':
      return (order) => order > 0;
    case 'ge':
      return (order) => order >= 0;
    case 'lt':
      return (order) => order < 0;
    case 'le':
      return (order) => order <= 0;
    default:
      throw new Refusal('invalid_plan');
  }
}
