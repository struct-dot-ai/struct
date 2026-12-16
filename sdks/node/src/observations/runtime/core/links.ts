import { append, matches, saved, SavedSet, slice } from '../primordials.js';
import { hexBytes, HAS_IS_REMOTE, IS_REMOTE, type Contribution, type SpanLink } from './codec.js';
import { BOOL, FLOAT, INT, Issue, LongText, Refusal, STRING, STRING_LIMIT } from './values.js';

type Field = (name: string) => { index: number; type: number };
type Operand = { type: number; read: (values: unknown[]) => unknown };
type AuthoredContext = {
  traceId: string;
  spanId: string;
  trace: Uint8Array;
  span: Uint8Array;
  flags: number;
  traceState: string;
};
export type ReadContext = (values: unknown[]) => AuthoredContext | null;
export type ReadLink = (values: unknown[]) => SpanLink | null;

function record(raw: unknown): Record<string, unknown> {
  if (raw === null || typeof raw !== 'object' || saved.isArray(raw)) throw new Refusal('invalid_plan');
  return raw as Record<string, unknown>;
}

function operand(raw: unknown, field: Field): Operand {
  if (typeof raw === 'string') return { type: STRING, read: () => raw };
  if (typeof raw === 'boolean') return { type: BOOL, read: () => raw };
  if (typeof raw === 'number' && saved.numberIsFinite(raw)) return { type: saved.numberIsSafeInteger(raw) ? INT : FLOAT, read: () => raw };
  const obj = record(raw);
  if (typeof obj.field !== 'string' || saved.keys(obj).length !== 1) throw new Refusal('invalid_plan');
  const f = field(obj.field);
  return { type: f.type, read: values => values[f.index] };
}

const KEY = /^(?:[a-z][a-z0-9_*/-]{0,255}|[a-z0-9][a-z0-9_*/-]{0,240}@[a-z][a-z0-9_*/-]{0,13})$/;
const VALUE = /^[\x20-\x2b\x2d-\x3c\x3e-\x7e]{1,256}$/;
function validState(value: string): boolean {
  if (value.length === 0) return true;
  const keys = new SavedSet<string>();
  let from = 0;
  for (let end = 0; end <= value.length; end++) {
    if (end < value.length && value[end] !== ',') continue;
    let first = from, last = end;
    while (first < last && (value[first] === ' ' || value[first] === '\t')) first++;
    while (last > first && (value[last - 1] === ' ' || value[last - 1] === '\t')) last--;
    let sep = first;
    while (sep < last && value[sep] !== '=') sep++;
    const key = slice(value, first, sep);
    if (sep === last || keys.size >= 32 || keys.has(key) || !matches(KEY, key) || !matches(VALUE, slice(value, sep + 1, last))) return false;
    keys.add(key);
    from = end + 1;
  }
  return true;
}

function textInfo(text: string, byteLimit: number, charLimit: number): { text: string; bytes: number } | null {
  let i = 0, bytes = 0;
  for (let chars = 0; i < text.length && chars < charLimit; chars++) {
    if (bytes >= byteLimit) break;
    const code = saved.uncurriedCharCodeAt(text, i);
    let width = code < 128 ? 1 : code < 2048 ? 2 : 3;
    if (code >= 0xd800 && code <= 0xdfff) {
      const low = saved.uncurriedCharCodeAt(text, i + 1);
      if (code > 0xdbff || !(low >= 0xdc00 && low <= 0xdfff)) return null;
      width = 4;
    }
    if (bytes + width > byteLimit) break;
    bytes += width;
    i += width === 4 ? 2 : 1;
  }
  return { text: i === text.length ? text : slice(text, 0, i), bytes };
}

export function compileContext(raw: unknown, field: Field): { read: ReadContext; constant: boolean } {
  const ctx = record(raw);
  const traceId = operand(ctx.trace_id, field), spanId = operand(ctx.span_id, field), flags = operand(ctx.trace_flags, field);
  const state = ctx.tracestate === undefined ? null : operand(ctx.tracestate, field);
  const capturedState = typeof ctx.tracestate === 'object';
  const remote = HAS_IS_REMOTE | (ctx.remote === true ? IS_REMOTE : 0);
  const read: ReadContext = values => {
    const traceText = traceId.read(values), spanText = spanId.read(values);
    const trace = hexBytes(traceText, 16), span = hexBytes(spanText, 8);
    const bits = flags.read(values), foundState = state === null ? '' : state.read(values);
    const stateValue = foundState instanceof LongText ? foundState.prefix : foundState;
    if (trace === null || span === null || flags.type !== INT ||
        (typeof bits !== 'bigint' && (typeof bits !== 'number' || !saved.numberIsSafeInteger(bits))) || bits < 0 || bits > 255 ||
        typeof stateValue !== 'string') return null;
    if (!validState(stateValue)) return null;
    return { traceId: traceText as string, spanId: spanText as string, trace, span,
      flags: saved.Number(bits) | remote, traceState: stateValue.length > 512 ? '' : stateValue };
  };
  const constant = typeof ctx.trace_id !== 'object' && typeof ctx.span_id !== 'object' && typeof ctx.trace_flags !== 'object' && !capturedState;
  if (!constant) return { read, constant };
  const fixed = read([]);
  return { read: () => fixed, constant };
}

export function compileLinks(raw: unknown, field: Field, checkAttribute?: (key: string) => void): ReadLink[] | null {
  if (raw === undefined) return null;
  if (!saved.isArray(raw) || raw.length > 4) throw new Refusal('invalid_plan');
  if (raw.length === 0) return null;
  const plans: ReadLink[] = [];
  for (let i = 0; i < raw.length; i++) {
    const link = record(raw[i]);
    const context = compileContext(link.context, field);
    let constant = context.constant;
    const attrs = link.attributes === undefined ? {} : record(link.attributes);
    const keys = saved.keys(attrs);
    if (keys.length > 128) throw new Refusal('invalid_plan');
    const attributes: { key: string; bytes: number; value: Operand; captured: boolean }[] = [];
    for (let a = 0; a < keys.length; a++) {
      const key = keys[a], info = textInfo(key, Infinity, 4096);
      checkAttribute?.(key);
      if (info === null || info.text !== key) throw new Refusal('invalid_plan');
      append(attributes, { key, bytes: info.bytes, value: operand(attrs[key], field), captured: typeof attrs[key] === 'object' });
      if (typeof attrs[key] === 'object') constant = false;
    }
    const read: ReadLink = values => {
      const foundContext = context.read(values);
      if (foundContext === null) return null;
      const { trace, span, flags, traceState } = foundContext;
      const found: SpanLink = { traceId: trace, spanId: span, flags, traceState, attributes: [], bytes: 40 + traceState.length };
      for (let a = 0; a < attributes.length; a++) {
        const attr = attributes[a], read = attr.value.read(values);
        const value = read instanceof LongText ? read.prefix : read;
        if (value instanceof Issue) continue;
        let text = value, bytes = attr.value.type === BOOL ? 1 : 8;
        if (typeof value === 'string') {
          const info = textInfo(value, attr.captured ? STRING_LIMIT : Infinity, 4096);
          if (info === null) continue;
          text = info.text;
          bytes = info.bytes;
        }
        found.bytes += 8 + attr.bytes + bytes;
        if (found.bytes > 65536) break;
        append(found.attributes, { key: attr.key, type: attr.value.type, value: text });
      }
      return found;
    };
    if (constant) {
      const fixed = read([]);
      append(plans, () => fixed);
    } else append(plans, read);
  }
  return plans;
}

export function contributionBytes(contribution: Contribution): number {
  return 28 + fieldBytes(contribution.values);
}

export function fieldBytes(values: readonly unknown[]): number {
  let bytes = 0;
  for (let i = 0; i < values.length; i++) {
    const value = values[i];
    const v = value instanceof LongText ? value.prefix : value;
    if (typeof v === 'string') {
      const info = textInfo(v, STRING_LIMIT, Infinity);
      bytes += info === null ? 12 : 12 + info.bytes;
    } else bytes += 12;
  }
  return bytes;
}

export function statusBytes(message: string): number {
  return textInfo(message, Infinity, 4096)?.bytes ?? 0;
}
