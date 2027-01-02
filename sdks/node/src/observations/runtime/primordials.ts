/**
 * The Observations runtime's primordials: every built-in it uses after the SDK has loaded, saved
 * when this module first loads, as Node's internal `primordials` are.
 *
 * Capturing a value must never run application code.
 * An app that replaces a built-in method, constructor,
 * iterator, timer or `node:` module export after the SDK loads therefore can't reach the
 * runtime: the runtime calls built-ins only through these saved references (with the saved
 * `Reflect.apply`, never as a method of a value), and `test/observations/primordials.test.ts`
 * fails on any direct use in `src/observations/runtime/`. This is a defence: an app that tampers
 * with built-ins (before or after the SDK loads, or with accessors on built-in prototypes) is out
 * of scope.
 *
 * Promises follow Node's `SafePromise`: every promise the runtime makes or awaits is a
 * `SafePromise`, whose own frozen `constructor`, `Symbol.species`, `then`, `catch` and `finally`
 * mean no `then` or `await` on it consults `Promise.prototype.constructor` or
 * `Promise[Symbol.species]`, which an app can replace after the SDK loads.
 */
import { AsyncLocalStorage } from 'node:async_hooks';
import * as crypto from 'node:crypto';
import { EventEmitter } from 'node:events';
import type { ClientRequest, ClientRequestArgs } from 'node:http';
import * as https from 'node:https';
import * as net from 'node:net';
import { performance } from 'node:perf_hooks';
import { hrtime } from 'node:process';
import { Readable } from 'node:stream';
import * as tls from 'node:tls';
import { TextDecoder, TextEncoder, types } from 'node:util';
import * as zlib from 'node:zlib';

import { httpModule as http } from './node-http.js';

const getOwnPropertyDescriptor = Object.getOwnPropertyDescriptor;
const apply = Reflect.apply;
const charCodeAt = String.prototype.charCodeAt;

function speciesGetter(): ((this: unknown) => unknown) | undefined {
  const descriptor = getOwnPropertyDescriptor(Promise, Symbol.species);
  return descriptor?.get as ((this: unknown) => unknown) | undefined;
}

function domExceptionNameGetter(): ((this: unknown) => unknown) | undefined {
  // An optional capability: a preloaded shim whose lookup throws leaves it undefined, and
  // importing the SDK still works.
  try {
    const holder = globalThis as { DOMException?: { prototype: object } };
    const proto = holder.DOMException?.prototype;
    if (proto === undefined || proto === null) return undefined;
    return getOwnPropertyDescriptor(proto, 'name')?.get as ((this: unknown) => unknown) | undefined;
  } catch {
    return undefined;
  }
}

/**
 * A timer's `unref`, read from one timer made and cleared at load. Contained: a preloaded shim
 * whose lookup throws leaves it undefined, and importing the SDK still works.
 */
function timerUnref(): ((this: unknown) => unknown) | undefined {
  try {
    const handle = setTimeout(() => undefined, 0);
    clearTimeout(handle);
    const unref = (getPrototypeOfSaved(handle) as { unref?: unknown }).unref;
    return typeof unref === 'function' ? (unref as (this: unknown) => unknown) : undefined;
  } catch {
    return undefined;
  }
}

const getPrototypeOfSaved = Object.getPrototypeOf;

/** A getter saved from `target`'s own `key`, or undefined. */
function getterOf(target: object | undefined, key: PropertyKey): ((this: unknown) => unknown) | undefined {
  try {
    return target === undefined ? undefined : (getOwnPropertyDescriptor(target, key)?.get as ((this: unknown) => unknown) | undefined);
  } catch {
    return undefined;
  }
}

const typedArrayPrototype = getPrototypeOfSaved(Uint8Array.prototype) as object;
const utf8Decoder = new TextDecoder('utf-8', { fatal: false });
const PromiseIntrinsic = Promise;
const promisePrototypeIntrinsic = Promise.prototype;

/**
 * The runtime's own promise class. A `then` on one of its instances finds the species through the
 * instance's own frozen `constructor` and the class's own frozen `Symbol.species`, and makes
 * another `SafePromise` with `super`, which reaches the original `Promise` whatever the global
 * now holds. An `await` finds the own frozen `then`.
 */
class SafePromiseClass<T> extends PromiseIntrinsic<T> {
  constructor(executor: (resolve: (value: T | PromiseLike<T>) => void, reject: (reason?: unknown) => void) => void) {
    super(executor);
  }
}
for (const [target, key, value] of [
  [SafePromiseClass.prototype, 'constructor', SafePromiseClass],
  [SafePromiseClass, Symbol.species, SafePromiseClass],
  [SafePromiseClass.prototype, 'then', Promise.prototype.then],
  [SafePromiseClass.prototype, 'catch', Promise.prototype.catch],
  [SafePromiseClass.prototype, 'finally', Promise.prototype.finally],
] as [object, PropertyKey, unknown][]) {
  Object.defineProperty(target, key, { value, writable: false, enumerable: false, configurable: false });
}
Object.freeze(SafePromiseClass.prototype);
Object.freeze(SafePromiseClass);
const safePromisePrototype = SafePromiseClass.prototype as object;
const setPrototypeOfSaved = Object.setPrototypeOf;

const setIteratorNext = getPrototypeOfSaved(new Set<unknown>().values()).next as (this: unknown) => IteratorResult<unknown>;
const mapIteratorNext = getPrototypeOfSaved(new Map<unknown, unknown>().values()).next as (this: unknown) => IteratorResult<unknown>;

export const saved = Object.freeze({
  apply,
  getOwnPropertyDescriptor,
  getPrototypeOf: Object.getPrototypeOf,
  objectPrototype: Object.prototype,
  keys: Object.keys,
  hasOwnProperty: Object.prototype.hasOwnProperty,
  isArray: Array.isArray,
  isAsyncFunction: types.isAsyncFunction,
  isProxy: types.isProxy,
  isMap: types.isMap,
  isPromise: types.isPromise,
  mapHas: Map.prototype.has,
  mapGet: Map.prototype.get,
  mapSet: Map.prototype.set,
  mapDelete: Map.prototype.delete,
  mapValues: Map.prototype.values,
  mapIteratorNext,
  Map,
  Set,
  setAdd: Set.prototype.add,
  setDelete: Set.prototype.delete,
  setHas: Set.prototype.has,
  setClear: Set.prototype.clear,
  setSize: getOwnPropertyDescriptor(Set.prototype, 'size')?.get as (this: unknown) => number,
  setValues: Set.prototype.values,
  mapEntries: Map.prototype.entries,
  mapSize: getOwnPropertyDescriptor(Map.prototype, 'size')?.get as (this: unknown) => number,
  setIteratorNext,
  Uint32Array,
  setTimeout,
  clearTimeout,
  setInterval,
  clearInterval,
  setImmediate,
  immediateUnref: (() => {
    try {
      const immediate = setImmediate(() => undefined);
      clearImmediate(immediate);
      return immediate.unref;
    } catch {
      return undefined;
    }
  })(),
  asyncContextSnapshot: AsyncLocalStorage.snapshot,
  generatorNext: Object.getPrototypeOf(Object.getPrototypeOf((function* () {})())).next as (this: Generator) => IteratorResult<unknown>,
  timerUnref: timerUnref(),
  defineProperty: Object.defineProperty,
  round: Math.round,
  floor: Math.floor,
  log: Math.log,
  log2: Math.log2,
  charCodeAt,
  uncurriedCharCodeAt: apply(Function.prototype.bind, Function.prototype.call, [charCodeAt]) as (text: string, index: number) => number,
  fromCharCode: String.fromCharCode,
  BigInt,
  arrayShift: Array.prototype.shift,
  /** The original `Promise`, for identity checks only: the runtime makes promises with `SafePromise`. */
  Promise: PromiseIntrinsic,
  promisePrototype: promisePrototypeIntrinsic,
  SafePromise: SafePromiseClass as PromiseConstructor,
  promiseThen: Promise.prototype.then,
  promiseSpecies: speciesGetter(),
  domExceptionName: domExceptionNameGetter(),
  dateNow: Date.now,
  // Byte views made with these constructors and methods consult no species and run nothing the
  // app can replace after the SDK loads.
  Uint8Array,
  Float64Array,
  typedArraySet: (Object.getPrototypeOf(Uint8Array.prototype) as { set: (array: ArrayLike<number>, offset?: number) => void }).set,
  // Unlike the constructors above, subarray consults constructor/Symbol.species; built-in tampering is unsupported.
  typedArraySubarray: (Object.getPrototypeOf(Uint8Array.prototype) as { subarray: (begin?: number, end?: number) => Uint8Array }).subarray,
  textDecode: TextDecoder.prototype.decode,
  textEncode: TextEncoder.prototype.encode,
  textEncodeInto: TextEncoder.prototype.encodeInto,
  max: (a: number, b: number): number => (a > b ? a : b),
  min: (a: number, b: number): number => (a < b ? a : b),
  // Values and text.
  Number,
  numberIsFinite: Number.isFinite,
  numberIsSafeInteger: Number.isSafeInteger,
  parseJson: JSON.parse,
  regexpExec: RegExp.prototype.exec,
  stringSlice: String.prototype.slice,
  /** Node 20 and later; undefined on Node 18. */
  stringIsWellFormed: (String.prototype as { isWellFormed?: (this: string) => boolean }).isWellFormed,
  stringTrim: String.prototype.trim,
  stringToLowerCase: String.prototype.toLowerCase,
  encodeURIComponent,
  dateParse: Date.parse,
  mathRandom: Math.random,
  promiseResolve: Promise.resolve,
  weakRefDeref: (globalThis as { WeakRef?: { prototype: { deref: unknown } } }).WeakRef?.prototype.deref as ((this: unknown) => unknown) | undefined,
  // Byte views: a typed array's `length` is a prototype getter.
  typedArrayLength: getterOf(typedArrayPrototype, 'length') as (this: unknown) => number,
  utf8Decoder,
  // Clocks and randomness.
  performanceNow: performance.now,
  performance,
  /** Monotonic nanoseconds: the cheapest monotonic read Node has, with no receiver to check. */
  hrtimeBigint: hrtime.bigint,
  randomFillSync: crypto.randomFillSync,
  randomBytes: crypto.randomBytes,
  // `node:` exports, read live by CommonJS and synced into ES module bindings.
  gzip: zlib.gzip,
  gunzip: zlib.gunzip,
  gunzipSync: zlib.gunzipSync,
  createHash: crypto.createHash,
  hashUpdate: crypto.Hash.prototype.update,
  hashDigest: crypto.Hash.prototype.digest,
  bufferFrom: Buffer.from,
  bufferConcat: Buffer.concat,
  bufferSubarray: Buffer.prototype.subarray,
  bufferIndexOf: Buffer.prototype.indexOf,
  bufferToString: Buffer.prototype.toString,
  // HTTP, sockets and cancellation.
  HttpAgent: http.Agent,
  HttpsAgent: https.Agent,
  releaseAgent: http.Agent.prototype.destroy,
  enqueueRequest: (http.Agent.prototype as unknown as { addRequest: (request: ClientRequest, options: ClientRequestArgs) => void }).addRequest,
  setHeader: http.ClientRequest.prototype.setHeader,
  setRequestTimeout: http.ClientRequest.prototype.setTimeout,
  setSocketTimeout: net.Socket.prototype.setTimeout,
  destroySocket: net.Socket.prototype.destroy,
  off: EventEmitter.prototype.removeListener,
  tlsConnect: tls.connect,
  tcpConnect: net.connect,
  Socket: net.Socket,
  isIP: net.isIP,
  BlockList: net.BlockList,
  blockAddress: net.BlockList.prototype.addAddress,
  blockRange: net.BlockList.prototype.addRange,
  blockSubnet: net.BlockList.prototype.addSubnet,
  blocked: net.BlockList.prototype.check,
  process,
  nextTick: process.nextTick,
  Error,
  decodeURIComponent,
  urlOrigin: getterOf(URL.prototype, 'origin') as (this: unknown) => string,
  httpRequest: http.request,
  httpsRequest: https.request,
  clientRequestEnd: http.ClientRequest.prototype.end,
  clientRequestDestroy: http.ClientRequest.prototype.destroy,
  incomingMessageDestroy: http.IncomingMessage.prototype.destroy,
  incomingMessageHeaders: getterOf(http.IncomingMessage.prototype, 'headers') as (this: unknown) => unknown,
  emitterOn: EventEmitter.prototype.on,
  // Starts a response's flow without the live `resume` that `Readable.prototype.on('data')` calls.
  readableResume: Readable.prototype.resume,
  socketUnref: net.Socket.prototype.unref,
  URL,
  urlProtocol: getterOf(URL.prototype, 'protocol') as (this: unknown) => string,
  urlHostname: getterOf(URL.prototype, 'hostname') as (this: unknown) => string,
  urlPort: getterOf(URL.prototype, 'port') as (this: unknown) => string,
  urlPathname: getterOf(URL.prototype, 'pathname') as (this: unknown) => string,
  urlSearch: getterOf(URL.prototype, 'search') as (this: unknown) => string,
  urlUsername: getterOf(URL.prototype, 'username') as (this: unknown) => string,
  urlPassword: getterOf(URL.prototype, 'password') as (this: unknown) => string,
  AbortController,
  abortControllerAbort: AbortController.prototype.abort,
  abortControllerSignal: getterOf(AbortController.prototype, 'signal') as (this: unknown) => AbortSignal,
  abortSignalAborted: getterOf(AbortSignal.prototype, 'aborted') as (this: unknown) => boolean,
  addEventListener: EventTarget.prototype.addEventListener as (this: unknown, ...args: unknown[]) => void,
});

/** `re` matches `text`, through the saved `RegExp.prototype.exec`. */
export function matches(re: RegExp, text: string): boolean {
  return saved.apply(saved.regexpExec, re, [text]) !== null;
}

/** `re`'s match of `text`, or null, through the saved `exec`. */
export function execRegExp(re: RegExp, text: string): RegExpExecArray | null {
  return saved.apply(saved.regexpExec, re, [text]) as RegExpExecArray | null;
}

/** `text.slice(start, end)`. */
export function slice(text: string, start: number, end?: number): string {
  return saved.apply(saved.stringSlice, text, end === undefined ? [start] : [start, end]) as string;
}

/** `text.trim()`. */
export function trim(text: string): string {
  return saved.apply(saved.stringTrim, text, []) as string;
}

/** `text.toLowerCase()`. */
export function lowerCase(text: string): string {
  return saved.apply(saved.stringToLowerCase, text, []) as string;
}

/** Whether `text` starts with `prefix`, compared by code unit. */
export function startsWith(text: string, prefix: string): boolean {
  if (prefix.length > text.length) return false;
  for (let i = 0; i < prefix.length; i++) {
    if (saved.apply(saved.charCodeAt, text, [i]) !== saved.apply(saved.charCodeAt, prefix, [i])) return false;
  }
  return true;
}

/** `text` without trailing `/` characters. */
export function trimTrailingSlashes(text: string): string {
  let end = text.length;
  while (end > 0 && saved.apply(saved.charCodeAt, text, [end - 1]) === 47) end--;
  return end === text.length ? text : slice(text, 0, end);
}

/** A typed array's element count, through the saved getter. */
export function viewLength(view: Uint8Array | Uint32Array): number {
  return saved.apply(saved.typedArrayLength, view, []) as number;
}

export function byteLength(view: Uint8Array): number {
  return viewLength(view);
}

/** UTF-8 bytes as text (replacement characters for invalid sequences). */
export function utf8(bytes: Uint8Array): string {
  return saved.apply(saved.textDecode, saved.utf8Decoder, [bytes]) as string;
}

/** Lowercase hexadecimal of `bytes`. */
export function hex(bytes: Uint8Array): string {
  const digits = '0123456789abcdef';
  let out = '';
  const length = byteLength(bytes);
  for (let i = 0; i < length; i++) {
    out += slice(digits, bytes[i] >> 4, (bytes[i] >> 4) + 1) + slice(digits, bytes[i] & 15, (bytes[i] & 15) + 1);
  }
  return out;
}

/**
 * `promise` as a `SafePromise`, for `await` and `chain`. A promise the runtime itself got from an
 * `async` function or a built-in has the original prototype: it is moved to the `SafePromise`
 * prototype (nothing else holds it, and moving it reads nothing). Any other value is adopted
 * through the saved `Promise.resolve`.
 */
export function safe<T>(promise: Promise<T>): Promise<T> {
  if (saved.isPromise(promise)) {
    const proto = getPrototypeOfSaved(promise) as object | null;
    if (proto === safePromisePrototype) return promise;
    if (proto === promisePrototypeIntrinsic) {
      setPrototypeOfSaved(promise, safePromisePrototype);
      return promise;
    }
  }
  return saved.apply(saved.promiseResolve, SafePromiseClass, [promise]) as Promise<T>;
}

/**
 * `promise.then(onFulfilled, onRejected)` through the saved `then`, on `promise` made safe, so the
 * result is a `SafePromise` too. (Not exported as `then`: a module namespace with a `then` export
 * would itself be a thenable.)
 */
export function chain<T, R>(promise: Promise<T>, onFulfilled?: (value: T) => R | PromiseLike<R>, onRejected?: (reason: unknown) => R | PromiseLike<R>): Promise<R> {
  return saved.apply(saved.promiseThen, safe(promise), [onFulfilled, onRejected]) as Promise<R>;
}

/** A `SafePromise` already resolved with `value`, from the saved `Promise.resolve`. */
export function resolved<T>(value: T): Promise<T> {
  return saved.apply(saved.promiseResolve, SafePromiseClass, [value]) as Promise<T>;
}

/** Defines an own data property through the saved `Object.defineProperty`. */
export function defineValue(target: object, key: PropertyKey, value: unknown, options: { writable?: boolean; enumerable?: boolean; configurable?: boolean } = {}): void {
  saved.defineProperty(target, key, {
    __proto__: null,
    value,
    writable: options.writable ?? true,
    enumerable: options.enumerable ?? false,
    configurable: options.configurable ?? true,
  } as PropertyDescriptor);
}

/** `emitter.on(event, listener)` through the saved `EventEmitter.prototype.on`. */
export function on(emitter: object, event: string, listener: (...args: never[]) => void): void {
  saved.apply(saved.emitterOn, emitter, [event, listener]);
}

const JSON_ESCAPES = { __proto__: null, 8: '\\b', 9: '\\t', 10: '\\n', 12: '\\f', 13: '\\r', 34: '\\"', 92: '\\\\' } as unknown as Record<number, string | undefined>;

function jsonString(text: string): string {
  const digits = '0123456789abcdef';
  let out = '"';
  for (let i = 0; i < text.length; i++) {
    const c = saved.apply(saved.charCodeAt, text, [i]) as number;
    const escape = JSON_ESCAPES[c];
    if (escape !== undefined) {
      out += escape;
      continue;
    }
    let lone = false;
    if (c >= 0xd800 && c <= 0xdbff) {
      const next = i + 1 < text.length ? (saved.apply(saved.charCodeAt, text, [i + 1]) as number) : 0;
      lone = !(next >= 0xdc00 && next <= 0xdfff);
      if (!lone) {
        out += slice(text, i, i + 2);
        i++;
        continue;
      }
    } else if (c >= 0xdc00 && c <= 0xdfff) {
      lone = true;
    }
    if (c < 0x20 || lone) {
      out += '\\u' + slice(digits, (c >> 12) & 15, ((c >> 12) & 15) + 1) + slice(digits, (c >> 8) & 15, ((c >> 8) & 15) + 1) + slice(digits, (c >> 4) & 15, ((c >> 4) & 15) + 1) + slice(digits, c & 15, (c & 15) + 1);
    } else {
      out += slice(text, i, i + 1);
    }
  }
  return out + '"';
}

/**
 * JSON for the runtime's own plain data (registration metadata, descriptors, core options), as
 * `JSON.stringify` writes it but without running anything an app can reach: no `toJSON` (an
 * inherited one an app added is never called), own enumerable string keys through the saved
 * `Object.keys`, arrays by index. `undefined` and functions are skipped in objects and written as
 * `null` in arrays; numbers that aren't finite are `null`.
 */
export function toJson(value: unknown): string {
  if (value === null) return 'null';
  switch (typeof value) {
    case 'string':
      return jsonString(value);
    case 'number':
      return saved.apply(saved.numberIsFinite, undefined, [value]) ? `${value}` : 'null';
    case 'boolean':
      return value ? 'true' : 'false';
    case 'object':
      break;
    default:
      return 'null';
  }
  if (saved.isArray(value)) {
    let out = '[';
    for (let i = 0; i < value.length; i++) {
      const item = value[i];
      out += (i > 0 ? ',' : '') + (item === undefined || typeof item === 'function' ? 'null' : toJson(item));
    }
    return out + ']';
  }
  const keys = saved.keys(value as object);
  let out = '{';
  let first = true;
  for (let i = 0; i < keys.length; i++) {
    const item = (value as Record<string, unknown>)[keys[i]];
    if (item === undefined || typeof item === 'function' || typeof item === 'symbol') continue;
    out += (first ? '' : ',') + jsonString(keys[i]) + ':' + toJson(item);
    first = false;
  }
  return out + '}';
}

/** A Set's items, in order, through the saved `values` and iterator `next`: no app code runs. */
export function setItems<T>(set: Set<T>): T[] {
  const iterator = saved.apply(saved.setValues, set, []);
  const out: T[] = [];
  for (;;) {
    const step = saved.apply(saved.setIteratorNext, iterator, []) as IteratorResult<T>;
    if (step.done) return out;
    append(out, step.value);
  }
}

/**
 * Writes `list[index]` as an own data property through the saved `Object.defineProperty`, with a
 * null-prototype descriptor: a setter an app put on `Array.prototype` (or a `get` it put on
 * `Object.prototype`) never runs, as an array literal's elements never run one.
 */
export function put<T>(list: T[], index: number, value: T): void {
  saved.defineProperty(list, index, { __proto__: null, value, writable: true, enumerable: true, configurable: true } as PropertyDescriptor);
}

/** The JSON text of an array of `length` nulls, by length; kept for lengths up to 1024. */
const blankTexts = { __proto__: null } as unknown as Record<number, string>;

/**
 * A new array of `length` own `null` elements, parsed by the saved `JSON.parse`, which defines each
 * element as an array literal does. Because every index is already an own data property, writing
 * `list[i] = value` for `i < length` runs no accessor on `Array.prototype` or `Object.prototype`,
 * exactly as `put` does, at a small fraction of its cost: fill per-call arrays this way.
 */
export function blank(length: number): unknown[] {
  if (length <= 0) return [];
  let text = blankTexts[length];
  if (text === undefined) {
    text = '[null';
    for (let i = 1; i < length; i++) text += ',null';
    text += ']';
    if (length <= 1024) blankTexts[length] = text;
  }
  return saved.parseJson(text) as unknown[];
}

/** `put` at the end. */
export function append<T>(list: T[], value: T): void {
  put(list, list.length, value);
}

/**
 * A Set used through the saved `Set` methods, its `size` getter and its iterator only: adding,
 * removing, counting and walking its items run nothing an app can replace.
 */
export class SavedSet<T> {
  private readonly set = new saved.Set<T>();

  add(value: T): void {
    saved.apply(saved.setAdd, this.set, [value]);
  }

  delete(value: T): boolean {
    return saved.apply(saved.setDelete, this.set, [value]) as boolean;
  }

  has(value: T): boolean {
    return saved.apply(saved.setHas, this.set, [value]) as boolean;
  }

  clear(): void {
    saved.apply(saved.setClear, this.set, []);
  }

  get size(): number {
    return saved.apply(saved.setSize, this.set, []) as number;
  }

  /** A copy of the items, in insertion order. */
  items(): T[] {
    return setItems(this.set);
  }
}

/** A Map's entries, in order, through the saved `entries` and iterator `next`. */
export function mapEntryList<K, V>(map: Map<K, V>): [K, V][] {
  const iterator = saved.apply(saved.mapEntries, map, []);
  const out: [K, V][] = [];
  for (;;) {
    const step = saved.apply(saved.mapIteratorNext, iterator, []) as IteratorResult<[K, V]>;
    if (step.done) return out;
    append(out, step.value);
  }
}

/** Index of `value` in `list`, by identity, with a plain loop. */
export function indexOfItem<T>(list: readonly T[], value: T): number {
  for (let i = 0; i < list.length; i++) if (list[i] === value) return i;
  return -1;
}

/** Removes the item at `index` by shifting the rest down: no `splice`. */
export function removeAt<T>(list: T[], index: number): void {
  for (let i = index; i < list.length - 1; i++) list[i] = list[i + 1];
  list.length = list.length - 1;
}

/** A Map's values, in order, through the saved `values` and iterator `next`. */
export function mapValueList<V>(map: Map<unknown, V>): V[] {
  const iterator = saved.apply(saved.mapValues, map, []);
  const out: V[] = [];
  for (;;) {
    const step = saved.apply(saved.mapIteratorNext, iterator, []) as IteratorResult<V>;
    if (step.done) return out;
    append(out, step.value);
  }
}

/**
 * A timer made with the saved `setTimeout` (or `setInterval`), `unref`'d through the saved method
 * when asked: an app that replaces the timer functions or `unref` later can't make the runtime's
 * scheduling throw.
 */
export function startTimer(callback: () => void, ms: number, options: { repeat?: boolean; unref?: boolean } = {}): NodeJS.Timeout {
  const handle = saved.apply(options.repeat ? saved.setInterval : saved.setTimeout, globalThis, [callback, ms]) as NodeJS.Timeout;
  if (options.unref === false) return handle;
  try {
    if (saved.timerUnref !== undefined) saved.apply(saved.timerUnref, handle, []);
    else (handle as { unref(): unknown }).unref();
  } catch {
    // No working `unref`: the timer isn't kept, so it can never hold the process open.
    saved.apply(options.repeat ? saved.clearInterval : saved.clearTimeout, globalThis, [handle]);
  }
  return handle;
}

/** Runs `callback` on the next pass of the event loop, without holding the process open for it. */
export function onNextPass(callback: () => void): void {
  if (saved.immediateUnref === undefined) startTimer(callback, 0);
  else saved.apply(saved.immediateUnref, saved.setImmediate(callback), []);
}

/** Runs what it is given in the async context of this call, so nothing started there inherits the caller's. */
export function keepAsyncContext(): (callback: () => void) => void {
  return saved.apply(saved.asyncContextSnapshot, AsyncLocalStorage, []) as (callback: () => void) => void;
}

/** Clears a timer made by `startTimer`, through the saved functions. */
export function stopTimer(handle: NodeJS.Timeout | undefined, repeat = false): void {
  if (handle === undefined) return;
  saved.apply(repeat ? saved.clearInterval : saved.clearTimeout, globalThis, [handle]);
}

/** A copy of `length` bytes of `buffer` at `offset`, through saved built-ins only. */
export function copyBytes(buffer: ArrayBuffer, offset: number, length: number): Uint8Array {
  const out = new saved.Uint8Array(length);
  saved.apply(saved.typedArraySet, out, [new saved.Uint8Array(buffer, offset, length)]);
  return out;
}

/** Whether `object` has an own property `key`, through the saved built-in. */
export function hasOwn(object: object, key: PropertyKey): boolean {
  return saved.apply(saved.hasOwnProperty, object, [key]) as boolean;
}

export function isObjectLike(value: unknown): value is object {
  return value !== null && (typeof value === 'object' || typeof value === 'function');
}

/** What an own property holds, read only through its descriptor: never a getter or a trap. */
export type OwnRead = { found: false } | { found: true; blocked: true } | { found: true; blocked: false; value: unknown };

const NOT_FOUND: OwnRead = Object.freeze({ found: false });
const BLOCKED: OwnRead = Object.freeze({ found: true, blocked: true });

/**
 * An own data property of `object`. A Proxy, an accessor, or an object whose descriptor read
 * throws (a module namespace binding still in its temporal dead zone) is blocked. A private
 * `#field` is never an own property, so it is not found.
 */
export function ownData(object: unknown, key: PropertyKey): OwnRead {
  if (!isObjectLike(object)) return NOT_FOUND;
  if (saved.isProxy(object)) return BLOCKED;
  let descriptor: PropertyDescriptor | undefined;
  try {
    descriptor = saved.getOwnPropertyDescriptor(object, key);
  } catch {
    return BLOCKED;
  }
  if (descriptor === undefined) return NOT_FOUND;
  // `hasOwn`, not `in`: an app's `Object.prototype.value` must not make an accessor look like data.
  if (!hasOwn(descriptor, 'value')) return BLOCKED;
  return { found: true, blocked: false, value: descriptor.value };
}

/** The prototype of a non-Proxy object, or `undefined` when it can't be read without app code. */
export function prototypeOf(object: object): object | null | undefined {
  if (saved.isProxy(object)) return undefined;
  try {
    return saved.getPrototypeOf(object) as object | null;
  } catch {
    return undefined;
  }
}

/** The name of `value`'s constructor, through own data properties only; null when it can't be. */
export function constructorName(value: object): string | null {
  const proto = prototypeOf(value);
  if (proto === undefined || proto === null) return null;
  const ctor = ownData(proto, 'constructor');
  if (!ctor.found || ctor.blocked || typeof ctor.value !== 'function') return null;
  const name = ownData(ctor.value, 'name');
  if (!name.found || name.blocked || typeof name.value !== 'string') return null;
  return name.value;
}

/** Whether `value` is a `DOMException` named `AbortError` or `TimeoutError`, by brand. */
export function isCancellation(value: unknown): boolean {
  const getter = saved.domExceptionName;
  if (getter === undefined || !isObjectLike(value) || saved.isProxy(value)) return false;
  try {
    // The built-in getter checks the brand and throws for anything else; it runs no app code.
    const name = saved.apply(getter, value, []);
    return name === 'AbortError' || name === 'TimeoutError';
  } catch {
    return false;
  }
}
