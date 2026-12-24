// Node's capture core, loaded from the built `.wasm` with a stand-in for the guard runtime: a
// handle table, and host functions that read values the way the record says the runtime must,
// with built-ins saved at startup and no getter, Proxy trap or coercion ever run. Drives a full
// configuration package, binding, captures at enter, return and throw, and checks the drained
// batch with the codec (through the `node_fixtures decode` helper).
//
// Run by `run-node-harness.sh`, which builds the module and the helper and passes their paths:
//   STRUCT_WASM, STRUCT_NODE_FIXTURES
import { test } from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash, getRandomValues } from "node:crypto";
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { types } from "node:util";
import { gzipSync } from "node:zlib";

// Built-ins saved before any app code runs.
const getOwnPropertyDescriptor = Object.getOwnPropertyDescriptor;
const getPrototypeOf = Object.getPrototypeOf;
const setPrototypeOf = Object.setPrototypeOf;
const apply = Reflect.apply;
const mapHas = Map.prototype.has;
const mapGet = Map.prototype.get;
const mapSet = Map.prototype.set;
const mapDelete = Map.prototype.delete;
const mapSize = getOwnPropertyDescriptor(Map.prototype, "size").get;
const { isProxy, isMap, isNativeError, isPromise } = types;
const domExceptionName = getOwnPropertyDescriptor(DOMException.prototype, "name").get;
const hasOwn = Object.hasOwn;
const charCodeAt = String.prototype.charCodeAt;
const stringSlice = String.prototype.slice;
const encode = TextEncoder.prototype.encode;
const isArray = Array.isArray;
const asIntN = BigInt.asIntN;
const dateNow = Date.now;
const hrtime = process.hrtime;
const hrtimeBigint = hrtime.bigint;
const DateClass = Date;
const memoryBuffer = getOwnPropertyDescriptor(WebAssembly.Memory.prototype, "buffer").get;
const decode = TextDecoder.prototype.decode;
const typedArraySet = getPrototypeOf(Uint8Array.prototype).set;
// `length` on a typed array is an accessor on `%TypedArray%.prototype` an app can replace.
const typedArrayLength = getOwnPropertyDescriptor(getPrototypeOf(Uint8Array.prototype), "length").get;
/** A typed array's length through the saved accessor. */
const lengthOf = (array) => apply(typedArrayLength, array, []);
const setUint32 = DataView.prototype.setUint32;
const setBigInt64 = DataView.prototype.setBigInt64;
const parseHex = Number.parseInt;
const min = Math.min;
const toBigInt = BigInt;
const U8 = Uint8Array;
const U32 = Uint32Array;
const View = DataView;
const encoder = new TextEncoder();
const decoder = new TextDecoder();
// The prototypes a list position reads: plain arrays and built-in typed arrays, never a subclass.
const listPrototypes = [Array.prototype, Int8Array.prototype, Uint8Array.prototype, Uint8ClampedArray.prototype,
  Int16Array.prototype, Uint16Array.prototype, Int32Array.prototype, Uint32Array.prototype, Float32Array.prototype,
  Float64Array.prototype, BigInt64Array.prototype, BigUint64Array.prototype];
if (typeof Float16Array === "function") listPrototypes[listPrototypes.length] = Float16Array.prototype;
/** UTF-8 bytes to a string through the saved `decode`. */
const utf8Text = (bytes) => apply(decode, decoder, [bytes]);

const MISSING = 0xffffffff;
const BLOCKED = 0xfffffffe;
const KIND = {
  undefined: 0, null: 1, bool: 2, number: 3, bigint: 4, string: 5, symbol: 6, function: 7,
  object: 8, array: 9, map: 10, error: 11, promise: 12, proxy: 13, other: 14,
};

const wasmPath = process.env.STRUCT_WASM;
const helper = process.env.STRUCT_NODE_FIXTURES;
assert.ok(wasmPath && helper, "set STRUCT_WASM and STRUCT_NODE_FIXTURES (run-node-harness.sh)");

/**
 * The guard runtime's handle table. Handle 0 is always `undefined`. Values live in a `Map` used
 * through its saved methods and freed handles in a null-prototype stack, so no index an app
 * defines on `Array.prototype` or `Object.prototype` is ever read or written.
 */
class Handles {
  constructor() {
    this.clear();
  }
  hold(value) {
    if (value === undefined) return 0;
    let handle;
    if (this.freeCount > 0) {
      this.freeCount -= 1;
      handle = this.free[this.freeCount];
    } else {
      handle = this.next;
      this.next += 1;
    }
    apply(mapSet, this.values, [handle, value]);
    return handle;
  }
  get(handle) {
    return handle === 0 ? undefined : apply(mapGet, this.values, [handle]);
  }
  release(handle) {
    if (handle === 0 || !apply(mapHas, this.values, [handle])) return;
    apply(mapDelete, this.values, [handle]);
    this.free[this.freeCount] = handle;
    this.freeCount += 1;
  }
  live() {
    return apply(mapSize, this.values, []);
  }
  /** Drops every handle: the instance that held them is gone. */
  clear() {
    this.values = new Map();
    this.free = { __proto__: null };
    this.freeCount = 0;
    this.next = 1;
  }
}

function kindOf(value) {
  if (value === undefined) return KIND.undefined;
  if (value === null) return KIND.null;
  switch (typeof value) {
    case "boolean": return KIND.bool;
    case "number": return KIND.number;
    case "bigint": return KIND.bigint;
    case "string": return KIND.string;
    case "symbol": return KIND.symbol;
  }
  if (isProxy(value)) return KIND.proxy;
  if (typeof value === "function") return KIND.function;
  if (isArray(value)) return KIND.array;
  if (isMap(value)) return KIND.map;
  if (isNativeError(value)) return KIND.error;
  if (isPromise(value)) return KIND.promise;
  return KIND.object;
}

/**
 * UTF-8 of `text` cut at `cap` bytes in whole code points, as a null-prototype `{ bytes, status }`
 * read by name: no array iterator an app could replace.
 */
function utf8Within(text, cap) {
  // Built-ins saved at startup only: no string iterator, `codePointAt`, `slice` or `encode` the
  // app could have replaced since.
  const utf8 = (to) => apply(encode, encoder, [apply(stringSlice, text, [0, to])]);
  let end = 0;
  let size = 0;
  while (end < text.length) {
    const unit = apply(charCodeAt, text, [end]);
    const next = end + 1 < text.length ? apply(charCodeAt, text, [end + 1]) : 0;
    const pair = unit >= 0xd800 && unit <= 0xdbff && next >= 0xdc00 && next <= 0xdfff;
    if (!pair && unit >= 0xd800 && unit <= 0xdfff) {
      // A lone surrogate the read reaches, unless its three bytes wouldn't fit.
      if (size + 3 > cap) return { __proto__: null, bytes: utf8(end), status: 1 };
      return { __proto__: null, bytes: null, status: 2 };
    }
    const width = pair ? 4 : unit < 0x80 ? 1 : unit < 0x800 ? 2 : 3;
    if (size + width > cap) return { __proto__: null, bytes: utf8(end), status: 1 };
    size += width;
    end += pair ? 2 : 1;
  }
  return { __proto__: null, bytes: utf8(end), status: 0 };
}

/** Null-prototype results, so nothing a caller reads can reach an inherited getter. */
const BLOCKED_READ = Object.freeze({ __proto__: null, blocked: true });

function ownData(object, key) {
  if (object === null || (typeof object !== "object" && typeof object !== "function")) return null;
  if (isProxy(object)) return BLOCKED_READ;
  const descriptor = getOwnPropertyDescriptor(object, key);
  if (descriptor === undefined) return null;
  // The descriptor's own `value`, never one an installed `Object.prototype` getter supplies.
  if (!hasOwn(descriptor, "value")) return BLOCKED_READ;
  return { __proto__: null, blocked: false, value: descriptor.value };
}

/** Whether a thrown value is an Error by brand: a native Error or a DOMException. */
function isErrorBrand(value) {
  if (isProxy(value)) return false;
  if (isNativeError(value)) return true;
  try {
    apply(domExceptionName, value, []);
    return true;
  } catch {
    return false;
  }
}

/** The constructor's name, read through own data properties only: null when it can't be. */
function constructorName(value) {
  if (isProxy(value)) return null;
  const proto = getPrototypeOf(value);
  if (proto === null || isProxy(proto)) return null;
  const ctor = ownData(proto, "constructor");
  if (!ctor || ctor.blocked || typeof ctor.value !== "function") return null;
  const name = ownData(ctor.value, "name");
  if (!name || name.blocked || typeof name.value !== "string") return null;
  return name.value;
}

async function loadCore(handles, context) {
  // The test's switches (`reads`, `onRead`, `noWall`, `noRandom`, `trace`, `mono`, `wallReads`)
  // are read during capture: with no prototype, a missing one reads as undefined, never through
  // an inherited getter. The object stays the caller's, so a test still sets them on the one it
  // passed.
  setPrototypeOf(context, null);
  let memory;
  // Every intrinsic a host function uses was saved at startup: an app's replacement never runs.
  // Fresh views each time: the memory's buffer is replaced when it grows.
  const buffer = () => apply(memoryBuffer, memory, []);
  const bytesAt = (ptr, len) => new U8(buffer(), ptr, len);
  const view = () => new View(buffer());
  const key = (ptr, len) => utf8Text(bytesAt(ptr, len));
  const writeText = (text, buf, cap, outLen, base) => {
    const within = utf8Within(text, cap);
    const bytes = within.bytes;
    const status = within.status;
    if (status === 2) return 2 + base;
    const size = lengthOf(bytes);
    apply(typedArraySet, bytesAt(buf, size), [bytes]);
    apply(setUint32, view(), [outLen, size, true]);
    return status + base;
  };
  /** 16 hex characters per 8 bytes, written at `at` without `Buffer`. */
  const writeHex = (bytes, at, hex) => {
    for (let i = 0; i < hex.length / 2; i += 1) {
      bytes[at + i] = parseHex(apply(stringSlice, hex, [2 * i, 2 * i + 2]), 16);
    }
  };
  // `error_field` has its own codes: a lone surrogate before the limit is blocked (5), not the
  // `read_string` code 2, which here means `false`.
  const errorText = (text, buf, cap, outLen) => {
    const status = writeText(text, buf, cap, outLen, 0);
    return status === 2 ? 5 : status;
  };
  const imports = {
    struct_host: {
      value_kind: (h) => kindOf(handles.get(h)),
      read_number: (h) => handles.get(h),
      read_bigint_i64: (h, out) => {
        const value = handles.get(h);
        if (asIntN(64, value) !== value) return 0;
        apply(setBigInt64, view(), [out, value, true]);
        return 1;
      },
      read_bool: (h) => (handles.get(h) ? 1 : 0),
      read_string: (h, buf, cap, outLen) => writeText(handles.get(h), buf, cap, outLen, 0),
      own_data_property: (h, ptr, len) => {
        context.reads = (context.reads ?? 0) + 1;
        // A test's stand-in for a host function that misbehaves: calls back in, or throws.
        if (context.onRead) context.onRead();
        const found = ownData(handles.get(h), key(ptr, len));
        if (found === null) return MISSING;
        if (found.blocked) return BLOCKED;
        return handles.hold(found.value);
      },
      map_get_string_key: (h, ptr, len) => {
        const map = handles.get(h);
        const name = key(ptr, len);
        if (!isMap(map) || isProxy(map) || !apply(mapHas, map, [name])) return MISSING;
        return handles.hold(apply(mapGet, map, [name]));
      },
      list_element: (h, index) => {
        context.reads = (context.reads ?? 0) + 1;
        const list = handles.get(h);
        if (list === null || (typeof list !== "object" && typeof list !== "function") || isProxy(list)) return BLOCKED;
        const proto = getPrototypeOf(list);
        let plain = false;
        for (let i = 0; i < listPrototypes.length; i += 1) plain ||= proto === listPrototypes[i];
        if (!plain) return BLOCKED;
        const found = ownData(list, `${index}`);
        if (found === null) return MISSING;
        if (found.blocked) return BLOCKED;
        return handles.hold(found.value);
      },
      error_field: (h, field, buf, cap, outLen) => {
        const thrown = handles.get(h);
        const isObject = thrown !== null && (typeof thrown === "object" || typeof thrown === "function");
        if (field === 0) {
          // An Error's constructor name; any other thrown value's `typeof` name.
          const name = isObject && isErrorBrand(thrown) ? constructorName(thrown) : typeof thrown;
          return name === null ? 5 : errorText(name, buf, cap, outLen);
        }
        if (field === 3) {
          if (!isObject || isProxy(thrown)) return 2;
          try {
            const name = apply(domExceptionName, thrown, []);
            return name === "AbortError" || name === "TimeoutError" ? 3 : 2;
          } catch {
            return 2;
          }
        }
        if (!isObject) return 4;
        const found = ownData(thrown, field === 1 ? "message" : "stack");
        if (found === null) return field === 2 ? 5 : 4;
        if (found.blocked || typeof found.value !== "string") return 5;
        return errorText(found.value, buf, cap, outLen);
      },
      now_wall_ns: () => {
        if (context.noWall) return 0n;
        // `wallReads`, when set, is how many more reads succeed.
        if (context.wallReads !== undefined) {
          if (context.wallReads <= 0) return 0n;
          context.wallReads -= 1;
        }
        return toBigInt(apply(dateNow, DateClass, [])) * 1_000_000n;
      },
      now_mono_ns: () => context.mono ?? apply(hrtimeBigint, hrtime, []),
      trace_context: (out) => {
        if (!context.trace) return 0;
        const bytes = bytesAt(out, 25);
        writeHex(bytes, 0, context.trace.traceId);
        writeHex(bytes, 16, context.trace.spanId);
        bytes[24] = context.trace.flags;
        return 1;
      },
      fill_random: (ptr, len) => {
        if (context.noRandom) return 0;
        for (let at = 0; at < len; at += 65536) {
          getRandomValues(bytesAt(ptr + at, min(65536, len - at)));
        }
        return 1;
      },
      release: (h) => handles.release(h),
    },
  };
  const { instance } = await WebAssembly.instantiate(readFileSync(wasmPath), imports);
  memory = instance.exports.memory;
  const state = { stopped: false };
  const core = instance.exports;
  const pass = (bytes) => {
    const size = lengthOf(bytes);
    const ptr = core.alloc(size);
    apply(typedArraySet, bytesAt(ptr, size), [bytes]);
    return [ptr, size];
  };
  const call = (fn, ...buffers) => {
    const passed = buffers.map((b) => pass(typeof b === "string" ? encoder.encode(b) : b));
    try {
      return fn(...passed.flat());
    } finally {
      for (const [ptr, len] of passed) core.free(ptr, len);
    }
  };
  const read = (fn) => {
    let cap = 4096;
    for (;;) {
      const room = cap;
      const ptr = core.alloc(room);
      try {
        const len = fn(ptr, room);
        if (len >= 0) {
          // A copy made with the saved constructor and `set`: `slice` would consult `Symbol.species`.
          const copy = new U8(len);
          apply(typedArraySet, copy, [bytesAt(ptr, len)]);
          return copy;
        }
        cap = -len;
      } finally {
        core.free(ptr, room);
      }
    }
  };
  const lastError = () => utf8Text(read(core.last_error));
  return {
    core,
    configure: (options) => call(core.configure, JSON.stringify(options)),
    init: (descriptor, payload) => call(core.init, JSON.stringify(descriptor), payload),
    registerModule: (id, sites) => call(core.register_module, id, JSON.stringify(sites)),
    bind: (module) => {
      const cap = 64;
      const ptr = core.alloc(cap * 4);
      try {
        const count = core.bind(module, ptr, cap);
        return Array.from(new Uint32Array(memory.buffer, ptr, count));
      } finally {
        core.free(ptr, cap * 4);
      }
    },
    /**
     * What a guard does around a call: enter, the body, exactly one exit. A core call that throws
     * or traps stops this instance: its handles are dropped, it is never called again, and the
     * app's call runs and returns or throws as written.
     */
    guarded: (planRef, thisValue, args, body) => {
      if (state.stopped) return apply(body, thisValue, args);
      const stop = () => {
        state.stopped = true;
        handles.clear();
      };
      const thisHandle = handles.hold(thisValue);
      const argHandles = args.map((arg) => handles.hold(arg));
      let token = 0;
      try {
        const ptr = core.alloc(argHandles.length * 4);
        apply(typedArraySet, new U32(buffer(), ptr, argHandles.length), [argHandles]);
        token = core.on_enter(planRef, thisHandle, ptr, argHandles.length);
        core.free(ptr, argHandles.length * 4);
      } catch {
        stop();
      }
      const done = (kind, value) => {
        if (state.stopped) return;
        if (token !== 0) {
          const handle = handles.hold(value);
          try {
            core.on_exit(token, kind, handle);
          } catch {
            stop();
            return;
          }
          handles.release(handle);
        }
        handles.release(thisHandle);
        argHandles.forEach((h) => handles.release(h));
      };
      let value;
      try {
        value = apply(body, thisValue, args);
      } catch (error) {
        done(1, error);
        throw error;
      }
      done(0, value);
      return value;
    },
    drain: () => {
      const batch = read(core.drain);
      return lengthOf(batch) ? batch : null;
    },
    health: () => JSON.parse(utf8Text(read(core.health))),
    lastError,
    state,
  };
}

/**
 * A full `struct-config/1` package. `changes` sets an Observation's `enabled`, `stopSerial` and
 * `record` (a replacement definition record, with `token` when it is another definition), by its ID. `scope` is the scope incarnation and
 * `incarnation` every Observation's, which the server keeps apart.
 */
function configPackage(fixtures, { scope = "scope_inc_1", incarnation = "obs_inc_1", changes = {} } = {}) {
  const lines = [];
  for (const { observation, record: original } of fixtures) {
    const change = changes[observation] ?? {};
    const record = change.record ?? original;
    lines.push(JSON.stringify(record));
    lines.push(JSON.stringify({
      kind: "observation",
      observationId: observation,
      incarnation,
      stopSerial: change.stopSerial ?? 0,
      baselineRevision: 7,
      enabled: change.enabled ?? true,
      memberships: [{
        // A membership token names one definition: a new definition takes a new token.
        token: change.token ?? `tok_${observation}`,
        retirementGeneration: 0,
        owner: { kind: "baseline" },
        definitionId: record.artifact.definition_id,
      }],
    }));
  }
  const decoded = Buffer.from(lines.join("\n"));
  const payload = gzipSync(decoded);
  return [{
    format: "struct-config/1",
    scope: { incarnation: scope },
    kind: "full",
    compressedBytes: payload.length,
    decodedBytes: decoded.length,
    payloadSha256: createHash("sha256").update(payload).digest("hex"),
  }, payload];
}

test("the WebAssembly core captures guarded calls and drains batches the codec reads", async () => {
  const work = mkdtempSync(join(tmpdir(), "struct-node-core-"));
  const recordsPath = join(work, "records.json");
  execFileSync(helper, ["records", recordsPath]);
  const fixtures = JSON.parse(readFileSync(recordsPath, "utf8"));

  const handles = new Handles();
  const context = { trace: null };
  const node = await loadCore(handles, context);
  assert.equal(node.configure({ resource: [["service.name", "planner"]] }), 0, node.lastError());

  // A package that fails verification is refused whole.
  const [descriptor, payload] = configPackage(fixtures);
  assert.equal(node.init({ ...descriptor, payloadSha256: "0".repeat(64) }, payload), 1);
  assert.equal(node.lastError(), "hash_mismatch");
  assert.equal(node.init(descriptor, payload), 0, node.lastError());

  const module = node.registerModule("@acme/agent/src/planner.ts", {
    file: "/app/src/planner.js",
    sites: [
      { symbol: "Planner.prototype.run", line: 12, column: 3, params: ["limit", "options"], async: false, kind: "method" },
      { symbol: "helper", line: 30, column: 1, params: [], async: false, kind: "function" },
    ],
    unguarded: [],
  });
  assert.notEqual(module, 0, node.lastError());
  const [runRef, helperRef] = node.bind(module);
  assert.notEqual(runRef, 0);
  assert.equal(helperRef, 0, "a site nothing targets stays dormant");

  const touched = { getter: 0, trap: 0, toString: 0 };
  class Planner {
    constructor(name) {
      this.name = name;
    }
    run(limit, options) {
      if (limit < 0) throw new TypeError("bad plan");
      return { total: 3, big: 2n ** 60n, done: true, note: undefined };
    }
  }
  const planner = new Planner("alpha");
  const options = {
    mode: "fast",
    tags: new Map([["primary", "blue"]]),
    get secret() {
      touched.getter += 1;
      return "never";
    },
    toString() {
      touched.toString += 1;
      return "never";
    },
  };

  context.trace = { traceId: "0af7651916cd43dd8448eb211c80319c", spanId: "b7ad6b7169203331", flags: 1 };
  const value = node.guarded(runRef, planner, [25, options], Planner.prototype.run);
  assert.equal(value.total, 3, "the function runs as written");

  context.trace = null;
  const proxyThis = new Proxy({ name: "spy" }, {
    get() {
      touched.trap += 1;
      return "trap";
    },
    getOwnPropertyDescriptor() {
      touched.trap += 1;
      return undefined;
    },
  });
  assert.throws(() => node.guarded(runRef, proxyThis, [-1.5, undefined], Planner.prototype.run), TypeError);

  const stored = new Error("stored stack");
  Object.defineProperty(stored, "stack", { value: "Error: stored stack\n    at inner (a.js:1:1)\n    at outer (b.js:2:2)" });
  assert.throws(() => node.guarded(runRef, planner, [1], () => { throw stored; }), Error);
  const abort = new DOMException("stopped", "AbortError");
  assert.throws(() => node.guarded(runRef, planner, [1], () => { throw abort; }));
  assert.throws(() => node.guarded(runRef, planner, [1], () => { throw "plain"; }));

  assert.deepEqual(touched, { getter: 0, trap: 0, toString: 0 }, "no app code ran");
  assert.equal(handles.live(), 0, "every handle the core was given back was released");

  const batch = node.drain();
  assert.ok(batch, "a batch is queued");
  assert.equal(node.drain(), null, "the batch left the ring");
  const batchPath = join(work, "batch.bin");
  writeFileSync(batchPath, batch);
  const decoded = JSON.parse(execFileSync(helper, ["decode", batchPath, recordsPath], { encoding: "utf8" }));
  const events = decoded.events.filter((e) => e.observation !== "obs_paired");
  // The pair: its start saves an int limit and passes only when it is positive, so the call with
  // -1.5 starts no invocation; its ends carry the saved limit and the elapsed time.
  const paired = decoded.events.filter((e) => e.observation === "obs_paired");
  assert.deepEqual(paired.map((e) => e.event), [
    "planner.run.finished", "planner.run.aborted", "planner.run.aborted", "planner.run.aborted",
  ]);
  assert.deepEqual(paired[0].fields["planner.limit"], { int: "25" });
  assert.deepEqual(paired[0].fields["planner.total"], { int: "3" });
  assert.ok(BigInt(paired[0].fields["planner.duration_ns"].int) >= 0n);
  assert.deepEqual(paired[1].fields["error.type"], { string: "Error" });
  assert.deepEqual(paired[1].fields["planner.limit"], { int: "1" });
  assert.deepEqual(events.map((e) => e.event), [
    "planner.run.started", "planner.run.result",
    "planner.run.started", "planner.run.failed",
    "planner.run.started", "planner.run.failed",
    "planner.run.started", "planner.run.failed",
    "planner.run.started", "planner.run.failed",
  ]);
  const [started, result, proxyStarted, failed, , storedFailed, , abortFailed, , plainFailed] = events;
  assert.equal(started.observation, "obs_started");
  assert.equal(started.trace_id, "0af7651916cd43dd8448eb211c80319c");
  assert.deepEqual(started.fields, {
    "planner.limit": { int: "25" },
    "planner.ratio": { float: 25 },
    "planner.mode": { string: "fast" },
    "planner.tag": { string: "blue" },
    "planner.owner": { string: "alpha" },
    "planner.secret": { state: "blocked_read" },
  });
  assert.deepEqual(result.fields, {
    "planner.total": { int: "3" },
    "planner.big": { int: "1152921504606846976" },
    "planner.done": { bool: true },
    "planner.note": { state: "missing" },
    "planner.limit": { int: "25" },
  });
  // A Proxy receiver is never read; -1.5 is a float but not an int; `undefined` is missing.
  assert.deepEqual(proxyStarted.fields["planner.owner"], { state: "blocked_read" });
  assert.deepEqual(proxyStarted.fields["planner.limit"], { state: "type_mismatch" });
  assert.deepEqual(proxyStarted.fields["planner.ratio"], { float: -1.5 });
  assert.deepEqual(proxyStarted.fields["planner.mode"], { state: "missing" });
  assert.equal(proxyStarted.trace_id, null);
  assert.deepEqual(failed.fields["error.type"], { string: "TypeError" });
  assert.deepEqual(failed.fields["error.message"], { string: "bad plan" });
  assert.deepEqual(failed.fields["error.cancelled"], { bool: false });
  // Where the engine keeps `stack` as an accessor (current Node), it is never called: blocked.
  // Where it is an own data string, it is read like any other.
  const probe = getOwnPropertyDescriptor(new TypeError("probe"), "stack");
  if (probe === undefined || !("value" in probe)) {
    assert.deepEqual(failed.fields["error.stack"], { state: "blocked_read" });
  } else {
    const stack = failed.fields["error.stack"].string ?? failed.fields["error.stack"].truncated;
    assert.ok(stack.startsWith("TypeError: bad plan"));
  }
  assert.deepEqual(storedFailed.fields["error.stack"], {
    string: "Error: stored stack\n    at inner (a.js:1:1)\n    at outer (b.js:2:2)",
  });
  assert.deepEqual(abortFailed.fields["error.type"], { string: "DOMException" });
  assert.deepEqual(abortFailed.fields["error.cancelled"], { bool: true });
  assert.deepEqual(plainFailed.fields["error.type"], { string: "string" });
  assert.deepEqual(plainFailed.fields["error.message"], { state: "missing" });

  const health = node.health();
  // Ten events, the pair's four, and the spanned pair's five span records.
  assert.equal(health.admitted, 19);
  assert.equal(health.open_spans, 0);
  // At exit the runtime ticks with force: the metric interval is handed over and drained.
  assert.equal(node.core.tick(1), 1);
  const metricsPath = join(work, "metrics.bin");
  writeFileSync(metricsPath, node.drain());
  const points = JSON.parse(execFileSync(helper, ["decode", metricsPath, recordsPath], { encoding: "utf8" })).metrics;
  // One call returned through the spanned pair's return rule.
  assert.deepEqual(points.find((p) => p.metric === "planner.run.calls").value, { sum: "1" });
  assert.equal(health.batches, 1);
  assert.equal(health.open_frames, 0);
  assert.deepEqual(health.selections.map((s) => s.outcome), ["selected", "selected", "selected", "selected", "selected"]);
});

/** A fresh core with every fixture definition, and the module they target registered. */
async function loadedCore(context = { trace: null }) {
  const work = mkdtempSync(join(tmpdir(), "struct-node-core-"));
  const recordsPath = join(work, "records.json");
  execFileSync(helper, ["records", recordsPath]);
  const fixtures = JSON.parse(readFileSync(recordsPath, "utf8"));
  const handles = new Handles();
  const node = await loadCore(handles, context);
  assert.equal(node.configure({ resource: [["service.name", "planner"]] }), 0, node.lastError());
  const [descriptor, payload] = configPackage(fixtures);
  assert.equal(node.init(descriptor, payload), 0, node.lastError());
  const module = node.registerModule("@acme/agent/src/planner.ts", {
    file: "/app/src/planner.js",
    sites: [{ symbol: "Planner.prototype.run", line: 12, column: 3, params: ["limit", "options"], async: false, kind: "method" }],
    unguarded: [],
  });
  const [runRef] = node.bind(module);
  const decode = (batch) => {
    const path = join(work, `batch-${Math.random().toString(16).slice(2)}.bin`);
    writeFileSync(path, batch);
    return JSON.parse(execFileSync(helper, ["decode", path, recordsPath], {
      encoding: "utf8",
      maxBuffer: 1 << 28,
    }));
  };
  return { node, handles, runRef, work, recordsPath, fixtures, context, decode };
}

test("the WebAssembly ring refuses when full, keeps an undersized drain, wraps, and loses or repeats nothing", async () => {
  const { node, handles, runRef, decode } = await loadedCore();
  const run = () => ({ total: 1 });
  // Each call queues a start event numbered by its `limit`, with a 4,000-byte mode string: about
  // 4 KiB a record, so a fill takes about a thousand calls.
  const big = "m".repeat(4000);
  const admitted = [];
  const read = [];
  const memory = [];
  let number = 0;
  for (let cycle = 0; cycle < 6; cycle += 1) {
    const before = node.health().refused.queue_full ?? 0;
    for (;;) {
      const was = node.health().admitted;
      number += 1;
      node.guarded(runRef, {}, [number, { mode: big }], run);
      // Each call admits its start event and its result event, or the ring refuses one.
      if (node.health().admitted >= was + 1 && (node.health().refused.queue_full ?? 0) === before) {
        admitted.push(number);
        continue;
      }
      break;
    }
    assert.ok((node.health().refused.queue_full ?? 0) > before, "the 4 MiB ring fills and refuses");
    // A buffer too small keeps the batch queued: the full drain afterwards still gets it.
    const ptr = node.core.alloc(16);
    assert.ok(node.core.drain(ptr, 16) < 0);
    node.core.free(ptr, 16);
    let batch;
    while ((batch = node.drain())) {
      for (const event of decode(batch).events) {
        if (event.event === "planner.run.started") read.push(Number(event.fields["planner.limit"].int));
      }
    }
    memory.push(node.core.memory.buffer.byteLength);
  }
  // Every start event admitted before each fill's refusal was read back once, in order: none
  // lost, none repeated. The refused call's own start may be in or out; it is never twice.
  const unique = new Set(read);
  assert.equal(unique.size, read.length, "no record read twice");
  for (let i = 1; i < read.length; i += 1) assert.ok(read[i] > read[i - 1], "records in order");
  for (const n of admitted) assert.ok(unique.has(n), `admitted ${n} was read`);
  const health = node.health();
  assert.ok(read.length * 4000 > 2 * 4 * 1024 * 1024, `${read.length} read`);
  assert.equal(health.open_frames, 0);
  assert.equal(health.refused.queue_unprovisioned ?? 0, 0);
  // After the first cycle warmed it up, the module's memory stays where it was.
  assert.deepEqual(memory.slice(2), memory.slice(1, -1));
  assert.equal(handles.live(), 0);
});

test("reads run no replaced built-in", async () => {
  const { node, handles, runRef, decode, context } = await loadedCore();
  const counted = { calls: 0 };
  const saved = [
    [String.prototype, "codePointAt"], [String.prototype, "slice"], [String.prototype, "charCodeAt"],
    [String.prototype, Symbol.iterator], [TextEncoder.prototype, "encode"], [Array, "isArray"],
    [BigInt, "asIntN"], [Date, "now"], [process.hrtime, "bigint"], [TextDecoder.prototype, "decode"],
    [getPrototypeOf(Uint8Array.prototype), "set"], [DataView.prototype, "setUint32"],
    [DataView.prototype, "setBigInt64"], [Buffer, "from"], [Number, "parseInt"],
    [Array.prototype, "push"], [Array.prototype, "pop"],
    [Math, "min"], [globalThis, "BigInt"], [globalThis, "Uint8Array"], [globalThis, "Uint32Array"],
    [globalThis, "DataView"], [globalThis, "Date"], [process, "hrtime"],
  ].map(([owner, key]) => [owner, key, owner[key]]);
  // Each replacement counts a call or a construction, then does what the original does.
  const counting = (original) => new Proxy(original, {
    apply(target, self, args) {
      counted.calls += 1;
      return apply(target, self, args);
    },
    construct(target, args, newTarget) {
      counted.calls += 1;
      return Reflect.construct(target, args);
    },
  });
  // Arguments made before any hook: building a `Map` iterates its entries.
  const options = { mode: "tö😀", tags: new Map([["primary", [1]]]) };
  // Two-byte text past the 4,096-byte read limit, and an Error whose stack is stored.
  const long = { mode: "é".repeat(2100) };
  const stored = new Error("bad ü plan");
  Object.defineProperty(stored, "stack", { value: "Error: bad ü plan\n    at run (planner.js:1:1)" });
  for (const [owner, key, original] of saved) owner[key] = counting(original);
  // The array iterator and typed arrays' `Symbol.species`, hooked last and restored first.
  const arrayIterator = Array.prototype[Symbol.iterator];
  Array.prototype[Symbol.iterator] = function () {
    counted.calls += 1;
    return apply(arrayIterator, this, []);
  };
  const species = (Base) => ({
    __proto__: null,
    configurable: true,
    get() {
      counted.calls += 1;
      return Base;
    },
  });
  Object.defineProperty(Uint8Array, Symbol.species, species(Uint8Array));
  Object.defineProperty(Uint32Array, Symbol.species, species(Uint32Array));
  // Typed arrays' `length` accessor, replaced by a counting one.
  const typedArrayProto = getPrototypeOf(Uint8Array.prototype);
  const lengthAccessor = Object.getOwnPropertyDescriptor(typedArrayProto, "length");
  Object.defineProperty(typedArrayProto, "length", {
    __proto__: null,
    configurable: true,
    get() {
      counted.calls += 1;
      return apply(lengthAccessor.get, this, []);
    },
  });
  // The memory's `buffer` accessor, replaced by a counting one.
  const bufferAccessor = Object.getOwnPropertyDescriptor(WebAssembly.Memory.prototype, "buffer");
  Object.defineProperty(WebAssembly.Memory.prototype, "buffer", {
    __proto__: null,
    configurable: true,
    get() {
      counted.calls += 1;
      return apply(bufferAccessor.get, this, []);
    },
  });
  let batch;
  let returned;
  let thrown;
  let returnedLong;
  let thrownStored;
  context.trace = { traceId: "0af7651916cd43dd8448eb211c80319c", spanId: "b7ad6b7169203331", flags: 1 };
  try {
    // The memory grows: every view made after this must come from the new buffer.
    node.core.memory.grow(1);
    returned = node.guarded(runRef, { name: "beta" }, [7, options], () => ({
      total: 2n ** 40n,
      big: 2n ** 70n,
    }));
    try {
      node.guarded(runRef, {}, [8], () => { throw new TypeError("bad plan"); });
    } catch (error) {
      thrown = error;
    }
    returnedLong = node.guarded(runRef, {}, [9, long], () => ({ total: 3 }));
    try {
      node.guarded(runRef, {}, [10], () => { throw stored; });
    } catch (error) {
      thrownStored = error;
    }
    batch = node.drain();
  } finally {
    Object.defineProperty(typedArrayProto, "length", lengthAccessor);
    Array.prototype[Symbol.iterator] = arrayIterator;
    Object.defineProperty(WebAssembly.Memory.prototype, "buffer", bufferAccessor);
    delete Uint8Array[Symbol.species];
    delete Uint32Array[Symbol.species];
    for (let i = 0; i < saved.length; i += 1) saved[i][0][saved[i][1]] = saved[i][2];
  }
  // Enter, return, throw and a drain ran with every replacement in place; none was called.
  assert.equal(counted.calls, 0);
  assert.equal(returned.total, 2n ** 40n);
  assert.ok(thrown instanceof TypeError);
  assert.equal(returnedLong.total, 3);
  assert.equal(thrownStored, stored);
  assert.equal(handles.live(), 0);
  const events = decode(batch).events;
  const started = events.filter((e) => e.event === "planner.run.started");
  assert.deepEqual(started[0].fields["planner.mode"], { string: "tö😀" });
  // 2,048 whole two-byte characters fit in 4,096 bytes.
  assert.deepEqual(started[2].fields["planner.mode"], { truncated: "é".repeat(2048) });
  assert.equal(node.health().open_frames, 0);
  assert.equal(started[0].trace_id, "0af7651916cd43dd8448eb211c80319c");
  const failed = events.filter((e) => e.event === "planner.run.failed");
  assert.equal(failed.length, 2);
  assert.deepEqual(failed[1].fields["error.message"], { string: "bad ü plan" });
  assert.deepEqual(failed[1].fields["error.stack"], { string: "Error: bad ü plan\n    at run (planner.js:1:1)" });
});

test("a lone surrogate in exception text reads as blocked, not as a boolean", async () => {
  const { node, runRef, work, recordsPath } = await loadedCore();
  const error = new Error("bad \ud800 plan");
  assert.throws(() => node.guarded(runRef, {}, [1], () => { throw error; }));
  const path = join(work, "surrogate.bin");
  writeFileSync(path, node.drain());
  const read = JSON.parse(execFileSync(helper, ["decode", path, recordsPath], { encoding: "utf8" }));
  const failed = read.events.find((e) => e.event === "planner.run.failed");
  assert.deepEqual(failed.fields["error.message"], { state: "blocked_read" });
  assert.deepEqual(failed.fields["error.type"], { string: "Error" });
});

test("strings and exception text at the 4,096-byte read limit keep whole code points and lines", async () => {
  const { node, runRef, decode } = await loadedCore();
  const run = () => ({ total: 1 });
  const cases = [
    ["a".repeat(4096), { string: "a".repeat(4096) }],
    ["a".repeat(4095) + "é", { truncated: "a".repeat(4095) }],
    ["a".repeat(4093) + "\ud800", { state: "invalid_string" }],
    ["a".repeat(4094) + "\ud800", { truncated: "a".repeat(4094) }],
  ];
  for (const [mode] of cases) node.guarded(runRef, {}, [1, { mode }], run);
  const message = new Error("b".repeat(4095) + "é");
  const lines = ["Error: deep", ...Array.from({ length: 200 }, (_, i) => `    at frame${i} (f.js:${i}:1)`)];
  Object.defineProperty(message, "stack", { value: lines.join("\n") });
  assert.throws(() => node.guarded(runRef, {}, [1], () => { throw message; }));
  const events = decode(node.drain()).events;
  const started = events.filter((e) => e.event === "planner.run.started");
  cases.forEach(([, expected], i) => assert.deepEqual(started[i].fields["planner.mode"], expected));
  const failed = events.find((e) => e.event === "planner.run.failed");
  assert.deepEqual(failed.fields["error.message"], { truncated: "b".repeat(4095) });
  const kept = failed.fields["error.stack"].truncated;
  assert.ok(kept.length <= 4096 && lines.join("\n").startsWith(kept + "\n"), "whole innermost lines");
});

test("an unavailable clock or random source refuses or retries without losing or reordering batches", async () => {
  const { node, runRef, decode, context } = await loadedCore();
  const run = () => ({ total: 7 });
  // No wall clock: the event is refused, and the function still returns what it returned.
  context.noWall = true;
  assert.equal(node.guarded(runRef, {}, [1], run).total, 7);
  context.noWall = false;
  assert.ok(node.health().refused.snapshot_failed >= 1);
  // No random source at drain: nothing is lost, and the next drain carries the records with no gap
  // in the batch sequence.
  node.guarded(runRef, {}, [2], run);
  context.noRandom = true;
  assert.equal(node.drain(), null);
  context.noRandom = false;
  const first = decode(node.drain());
  assert.ok(first.events.some((e) => e.fields["planner.limit"]?.int === "2"));
  node.guarded(runRef, {}, [3], run);
  const second = decode(node.drain());
  assert.equal(BigInt(second.sequence), BigInt(first.sequence) + 1n);
  // No random source when the ring starts: `configure` fails `no_random_source`.
  const fresh = await loadCore(new Handles(), { trace: null, noRandom: true });
  assert.equal(fresh.configure({ resource: [] }), 1);
  assert.equal(fresh.lastError(), "no_random_source");
});

test("thrown values that aren't Errors are named by typeof, and inherited getters are never reached", async () => {
  const { node, runRef, decode } = await loadedCore();
  const thrown = [{}, [], () => 1, Object.create(null), "text"];
  for (const value of thrown) {
    assert.throws(() => node.guarded(runRef, {}, [1], () => { throw value; }));
  }
  const types = decode(node.drain()).events
    .filter((e) => e.event === "planner.run.failed")
    .map((e) => e.fields["error.type"]);
  assert.deepEqual(types, [
    { string: "object" }, { string: "object" }, { string: "function" }, { string: "object" }, { string: "string" },
  ]);
  // An accessor property, read after `Object.prototype` gains `value` and `blocked` getters.
  let calls = 0;
  const hooks = ["value", "blocked"];
  for (const key of hooks) {
    // A null-prototype descriptor: once `value` is hooked, an ordinary one would inherit it.
    Object.defineProperty(Object.prototype, key, {
      __proto__: null,
      configurable: true,
      get() { calls += 1; return "hooked"; },
    });
  }
  try {
    node.guarded(runRef, {}, [1, { get mode() { calls += 1; return "never"; } }], () => ({ total: 1 }));
  } finally {
    for (const key of hooks) delete Object.prototype[key];
  }
  assert.equal(calls, 0);
  const started = decode(node.drain()).events.find((e) => e.event === "planner.run.started");
  assert.deepEqual(started.fields["planner.mode"], { state: "blocked_read" });
});

test("configuration changes stop open calls and are checked against what was held", async () => {
  const { node, handles, runRef, fixtures, decode, context } = await loadedCore();
  const run = () => ({ total: 5 });
  const results = () => {
    const batch = node.drain();
    return batch ? decode(batch).events.filter((e) => e.event === "planner.run.result") : [];
  };
  // Every Observation is stopped together, so no other one's exit reads the result; `change`
  // varies the result Observation.
  const stopped = (change = {}) => Object.fromEntries(fixtures.map(({ observation }) => [
    observation,
    { enabled: false, stopSerial: 2, ...(observation === "obs_result" ? change : {}) },
  ]));
  const resultRecord = fixtures.find(({ observation }) => observation === "obs_result").record;
  // A call enters; the Observations are disabled with a higher stop serial before it returns.
  const result = { total: 5 };
  const readsBeforeExit = (() => {
    let saved;
    node.guarded(runRef, {}, [1], () => {
      const reads = context.reads ?? 0;
      const [descriptor, payload] = configPackage(fixtures, { changes: stopped() });
      assert.equal(node.init(descriptor, payload), 0, node.lastError());
      saved = reads;
      return result;
    });
    return saved;
  })();
  // The exit read nothing for the stopped Observation, and nothing waits.
  assert.equal(context.reads ?? 0, readsBeforeExit);
  assert.equal(results().length, 0);
  assert.equal(node.health().open_frames, 0);
  assert.equal(handles.live(), 0);
  // The same incarnation can't take the stop serial back.
  let [descriptor, payload] = configPackage(fixtures, { changes: stopped({ enabled: true, stopSerial: 1 }) });
  assert.equal(node.init(descriptor, payload), 1);
  assert.equal(node.lastError(), "stale_response");
  // Nor change a definition under its ID.
  const mutated = structuredClone(resultRecord);
  mutated.artifact.definition.emit.event.name = "planner.run.renamed";
  [descriptor, payload] = configPackage(fixtures, { changes: stopped({ record: mutated }) });
  assert.equal(node.init(descriptor, payload), 1);
  assert.equal(node.lastError(), "immutable_id_mutated");
  // Both refusals left the stop in force.
  node.guarded(runRef, {}, [1], run);
  assert.equal(results().length, 0);
  // A new incarnation resets the stop: the Observation captures again, through the same reference.
  [descriptor, payload] = configPackage(fixtures, { scope: "scope_inc_2", changes: { obs_result: { stopSerial: 1 } } });
  assert.equal(node.init(descriptor, payload), 0, node.lastError());
  node.guarded(runRef, {}, [1], run);
  assert.equal(results().length, 1);
});

test("options are set once, so an open call never meets a changed redaction", async () => {
  const { node, handles, runRef, decode } = await loadedCore();
  let second;
  let reason;
  node.guarded(runRef, {}, [1, { mode: "visible" }], () => {
    second = node.configure({ resource: [["service.name", "planner"]], redact: ["planner.mode"] });
    reason = node.lastError();
    return { total: 1 };
  });
  assert.equal(second, 1);
  assert.equal(reason, "already_configured");
  node.guarded(runRef, {}, [2, { mode: "visible" }], () => ({ total: 2 }));
  // The first options stay in force for both calls; nothing waits.
  const started = decode(node.drain()).events.filter((e) => e.event === "planner.run.started");
  assert.deepEqual(started.map((e) => e.fields["planner.mode"]), [{ string: "visible" }, { string: "visible" }]);
  assert.equal(node.health().open_frames, 0);
  assert.equal(handles.live(), 0);
});

test("a scope change alone stops open calls, and later calls capture under the new scope", async () => {
  const { node, handles, runRef, fixtures, decode, context } = await loadedCore();
  const results = () => {
    const batch = node.drain();
    return batch ? decode(batch).events.filter((e) => e.event === "planner.run.result") : [];
  };
  let readsBeforeExit;
  node.guarded(runRef, {}, [1], () => {
    // Only the scope incarnation changes: every Observation record is as before.
    const [descriptor, payload] = configPackage(fixtures, { scope: "scope_inc_2" });
    assert.equal(node.init(descriptor, payload), 0, node.lastError());
    readsBeforeExit = context.reads ?? 0;
    return { total: 5 };
  });
  assert.equal(context.reads ?? 0, readsBeforeExit, "the stopped exit read nothing");
  assert.equal(results().length, 0);
  assert.ok(node.health().refused.binding_stopped >= 1);
  node.guarded(runRef, {}, [1], () => ({ total: 5 }));
  assert.equal(results().length, 1);
  assert.equal(node.health().open_frames, 0);
  assert.equal(handles.live(), 0);
});

test("a changed encoding under a kept definition is prepared and checked again", async () => {
  const { node, handles, runRef, fixtures, work } = await loadedCore();
  const run = (total) => node.guarded(runRef, {}, [total], () => ({ total }));
  // The same artifact under a second valid encoding: its fields in reverse order, with the ID the
  // codec computes for that document.
  const original = fixtures.find(({ observation }) => observation === "obs_result").record;
  const reordered = structuredClone(original);
  reordered.encodings[0].definition.fields.reverse();
  const encodingPath = join(work, "reordered-encoding.json");
  writeFileSync(encodingPath, JSON.stringify(reordered.encodings[0].definition));
  reordered.encodings[0].id = execFileSync(helper, ["encoding-id", encodingPath], { encoding: "utf8" }).trim();
  assert.notEqual(reordered.encodings[0].id, original.encodings[0].id);
  // Changed contents under the new encoding's ID? No: the reordered document under the first ID.
  const mismatched = structuredClone(reordered);
  mismatched.encodings[0].id = original.encodings[0].id;
  const install = (record) => {
    const [descriptor, payload] = configPackage(fixtures, { changes: { obs_result: { record } } });
    assert.equal(node.init(descriptor, payload), 0, node.lastError());
    return node.health().selections.find((s) => s.observation === "obs_result").unbound;
  };
  // Two results under the first encoding stay queued while the encoding changes.
  run(1);
  run(2);
  assert.equal(install(reordered), null);
  run(3);
  run(4);
  // Changed contents that keep an ID: refused, and nothing captured under it.
  assert.equal(install(mismatched), "encoding_refused");
  run(5);
  // One drain after every change, read with both valid encodings: each result once, in order.
  const recordsPath = join(work, "both-encodings.json");
  writeFileSync(recordsPath, JSON.stringify([...fixtures, { observation: "obs_result", record: reordered }]));
  const totals = [];
  let batch;
  while ((batch = node.drain())) {
    const path = join(work, `encodings-${totals.length}.bin`);
    writeFileSync(path, batch);
    const read = JSON.parse(execFileSync(helper, ["decode", path, recordsPath], { encoding: "utf8", maxBuffer: 1 << 28 }));
    for (const event of read.events) {
      if (event.event === "planner.run.result") totals.push(event.fields["planner.total"]);
    }
  }
  assert.deepEqual(totals, [1, 2, 3, 4].map((n) => ({ int: String(n) })));
  assert.equal(node.health().open_frames, 0);
  assert.equal(handles.live(), 0);
});

test("a host function that calls back in is refused, and one that throws stops the instance", async () => {
  // A nested call while the core is busy fails as `reentrant`; the outer call completes.
  {
    const { node, handles, runRef, decode, context } = await loadedCore();
    let nested;
    context.onRead = () => {
      context.onRead = null;
      nested = [node.core.init(0, 0, 0, 0), node.lastError()];
    };
    assert.equal(node.guarded(runRef, {}, [1, { mode: "fast" }], () => ({ total: 4 })).total, 4);
    assert.deepEqual(nested, [1, "reentrant"]);
    const events = decode(node.drain()).events;
    assert.ok(events.some((e) => e.event === "planner.run.result"));
    assert.equal(node.health().open_frames, 0);
    assert.equal(handles.live(), 0);
  }
  // A host function that throws during the enter, then during the exit: each stops its instance,
  // the app's value or exception passes through, and no handle stays held.
  for (const at of ["enter", "exit"]) {
    const { node, handles, runRef, context } = await loadedCore();
    const failure = () => { throw new Error("host failure"); };
    if (at === "enter") context.onRead = failure;
    const value = node.guarded(runRef, {}, [1, { mode: "fast" }], () => {
      if (at === "exit") context.onRead = failure;
      return { total: 6 };
    });
    assert.equal(value.total, 6);
    assert.equal(node.state.stopped, true, at);
    assert.equal(handles.live(), 0, at);
    // The stopped instance is never called again; the app's calls still run.
    context.onRead = () => assert.fail("a stopped instance was called");
    assert.throws(() => node.guarded(runRef, {}, [2], () => { throw new RangeError("app"); }), RangeError);
    assert.equal(handles.live(), 0, at);
  }
});

/** Every batch drained now, decoded: events, spans and metric points together. */
function drainAll(node, decode) {
  const out = { events: [], spans: [], metrics: [], sequences: [] };
  let batch;
  while ((batch = node.drain())) {
    const read = decode(batch);
    out.events.push(...read.events);
    out.spans.push(...read.spans);
    out.metrics.push(...read.metrics);
    out.sequences.push(BigInt(read.sequence));
  }
  return out;
}

const SECOND = 1_000_000_000n;

test("metric intervals count from configure, keep a waiting handoff, and survive an undersized drain", async () => {
  // A monotonic clock already hours past zero when the core is configured.
  const context = { trace: null, mono: 7_200n * SECOND };
  const { node, handles, runRef, decode } = await loadedCore(context);
  const call = () => node.guarded(runRef, {}, [3], () => ({ total: 1 }));
  call();
  drainAll(node, decode);
  // An ordinary tick before a whole interval collects nothing.
  context.mono += 59n * SECOND;
  assert.equal(node.core.tick(0), 0);
  assert.equal(drainAll(node, decode).metrics.length, 0);
  // Past the interval, it collects the first call's points.
  context.mono += 2n * SECOND;
  assert.equal(node.core.tick(0), 1);
  // A second interval while the first still waits for `drain`: the handoff keeps the first.
  call();
  context.mono += 61n * SECOND;
  node.core.tick(0);
  // An undersized buffer keeps the batch; the retry gets it with the next sequence number.
  const ptr = node.core.alloc(16);
  assert.ok(node.core.drain(ptr, 16) < 0);
  node.core.free(ptr, 16);
  const first = drainAll(node, decode);
  context.mono += 61n * SECOND;
  node.core.tick(0);
  const second = drainAll(node, decode);
  const calls = [...first.metrics, ...second.metrics].filter((p) => p.metric === "planner.run.calls");
  // Two calls, each counted once across the intervals: no point lost or repeated.
  assert.equal(calls.reduce((sum, p) => sum + Number(p.value.sum), 0), 2, JSON.stringify(calls));
  const sequences = [...first.sequences, ...second.sequences];
  for (let i = 1; i < sequences.length; i += 1) assert.equal(sequences[i], sequences[i - 1] + 1n);
  assert.equal(handles.live(), 0);
});

test("a span open past an hour ends expired once, and its late exit ends nothing again", async () => {
  const context = { trace: null, mono: 1_000n * SECOND };
  const { node, handles, runRef, decode } = await loadedCore(context);
  let expired;
  node.guarded(runRef, {}, [3], () => {
    // While the call is open: an hour and a second pass, and the timer ticks.
    context.mono += 3_601n * SECOND;
    node.core.tick(0);
    expired = drainAll(node, decode).spans;
    return { total: 1 };
  });
  assert.deepEqual(expired.map((span) => span.completion), ["Expired"]);
  // The late exit wrote no second end for it.
  const after = drainAll(node, decode).spans;
  assert.equal(after.length, 0, JSON.stringify(after));
  const health = node.health();
  assert.equal(health.open_spans, 0);
  assert.equal(health.open_frames, 0);
  assert.equal(handles.live(), 0);
});

test("a pair stopped while its span is open writes nothing more, and replace cycles level off", async () => {
  const { node, handles, runRef, fixtures, decode } = await loadedCore();
  const levels = [];
  for (let cycle = 0; cycle < 6; cycle += 1) {
    let during;
    node.guarded(runRef, {}, [3], () => {
      // The spanned pair's Observation is stopped while its span is open, then started again.
      let [descriptor, payload] = configPackage(fixtures, {
        scope: `scope_${cycle}`,
        changes: { obs_spanned: { enabled: false, stopSerial: 2 } },
      });
      assert.equal(node.init(descriptor, payload), 0, node.lastError());
      during = drainAll(node, decode);
      [descriptor, payload] = configPackage(fixtures, { scope: `scope_${cycle}`, changes: { obs_spanned: { stopSerial: 3 } } });
      assert.equal(node.init(descriptor, payload), 0, node.lastError());
      return { total: 1 };
    });
    const after = drainAll(node, decode);
    // Nothing for the stopped pair: no span, before or after its exit.
    assert.equal(during.spans.length + after.spans.length, 0, `cycle ${cycle}`);
    const health = node.health();
    assert.equal(health.open_spans, 0);
    assert.equal(health.open_frames, 0);
    levels.push([health.plans, health.encoding_bytes]);
  }
  // After the first cycles, live plans and encoding bytes stay where they are.
  assert.deepEqual(levels.slice(2), levels.slice(1, -1));
  assert.equal(handles.live(), 0);
});

test("an open pair stopped by an enabled replacement neither expires nor ends", async () => {
  // A higher stop serial, a new Observation incarnation, a new scope: each keeps the pair enabled.
  const changes = [
    { changes: { obs_spanned: { stopSerial: 3 } } },
    { incarnation: "obs_inc_2" },
    { scope: "scope_inc_2" },
  ];
  for (const change of changes) {
    const context = { trace: null, mono: 1_000n * SECOND };
    const { node, handles, runRef, fixtures, decode } = await loadedCore(context);
    const label = JSON.stringify(change);
    let during;
    node.guarded(runRef, {}, [3], () => {
      const [descriptor, payload] = configPackage(fixtures, change);
      assert.equal(node.init(descriptor, payload), 0, `${label}: ${node.lastError()}`);
      // An hour passes with the call still open, and the timer ticks.
      context.mono += 3_601n * SECOND;
      node.core.tick(0);
      during = drainAll(node, decode);
      return { total: 1 };
    });
    const after = drainAll(node, decode);
    assert.equal(during.spans.length + after.spans.length, 0, label);
    let health = node.health();
    assert.equal(health.open_spans, 0, label);
    assert.equal(health.open_frames, 0, label);
    assert.ok(health.refused.binding_stopped >= 1, label);
    // A fresh call under the replacement writes its span.
    node.guarded(runRef, {}, [4], () => ({ total: 2 }));
    assert.equal(drainAll(node, decode).spans.length, 1, label);
    health = node.health();
    assert.equal(health.open_frames, 0, label);
    assert.equal(handles.live(), 0, label);
  }
});

/** A core with only `definitions` (`[{ observation, definition }]`), compiled for Node. */
async function coreWith(definitions, context = { trace: null }) {
  const work = mkdtempSync(join(tmpdir(), "struct-node-core-"));
  const sourcePath = join(work, "definitions.json");
  const recordsPath = join(work, "records.json");
  writeFileSync(sourcePath, JSON.stringify(definitions));
  execFileSync(helper, ["compile", sourcePath, recordsPath]);
  return coreWithRecords(JSON.parse(readFileSync(recordsPath, "utf8")), context, work);
}

/** A core with these compiled records (`[{ observation, record }]`), decoding with them. */
async function coreWithRecords(fixtures, context = { trace: null }, work = mkdtempSync(join(tmpdir(), "struct-node-core-"))) {
  const recordsPath = join(work, "records-in-use.json");
  writeFileSync(recordsPath, JSON.stringify(fixtures));
  const handles = new Handles();
  const node = await loadCore(handles, context);
  assert.equal(node.configure({ resource: [["service.name", "planner"]] }), 0, node.lastError());
  const [descriptor, payload] = configPackage(fixtures);
  assert.equal(node.init(descriptor, payload), 0, node.lastError());
  const module = node.registerModule("@acme/agent/src/planner.ts", {
    file: "/app/src/planner.js",
    sites: [{ symbol: "Planner.prototype.run", line: 12, column: 3, params: ["limit", "options"], async: false, kind: "method" }],
    unguarded: [],
  });
  const [runRef] = node.bind(module);
  const decode = (batch) => {
    const path = join(work, `batch-${Math.random().toString(16).slice(2)}.bin`);
    writeFileSync(path, batch);
    return JSON.parse(execFileSync(helper, ["decode", path, recordsPath], { encoding: "utf8", maxBuffer: 1 << 28 }));
  };
  return { node, handles, runRef, decode, context, fixtures };
}

/**
 * A pair that saves `limit` and two strings at enter, and reports all three at return: only start
 * values a rule reads are saved, so the rule reads every one.
 */
const holding = {
  target: { module: "@acme/agent/src/planner.ts", symbol: "Planner.prototype.run" },
  start: {
    at: { event: "enter" },
    capture: {
      n: { read: "args['limit']", type: "int" },
      a: { read: "args['options']['a']", type: "string" },
      b: { read: "args['options']['b']", type: "string" },
    },
  },
  end: { events: ["return", "unwind"] },
  on: [{
    at: { event: "return" },
    capture: {
      kept: { read: "start['n']", type: "int" },
      ka: { read: "start['a']", type: "string" },
      kb: { read: "start['b']", type: "string" },
    },
    emit: { event: { name: "planner.run.held", severity: "info", attributes: {
      "planner.limit": { field: "kept" }, "planner.a": { field: "ka" }, "planner.b": { field: "kb" },
    } } },
  }],
};

test("paired admission refuses at the byte bound and at the entry bound, with nothing written for a refusal", async () => {
  for (const [label, size] of [["bytes", 4096], ["entries", 1]]) {
    const { node, handles, runRef, decode, context } = await loadedHolding();
    const options = { a: "a".repeat(size), b: "b".repeat(size) };
    let admitted = 0;
    let refusedReads = null;
    let before = 0;
    const held = [];
    // Calls nest until the table refuses one. The reads its enter made: those since its parent's
    // body called it.
    const nest = (depth) => node.guarded(runRef, {}, [depth, options], () => {
      if ((node.health().refused.invocation_limit ?? 0) > 0) {
        refusedReads = (context.reads ?? 0) - before;
        return depth;
      }
      admitted = depth;
      before = context.reads ?? 0;
      nest(depth + 1);
      // The inner call has exited: its end event is drained before the ring fills.
      held.push(...drainAll(node, decode).events.filter((e) => e.event === "planner.run.held"));
      return depth;
    });
    const outer = nest(1);
    assert.equal(outer, 1, label);
    if (label === "bytes") {
      // Reserved, read, then refused at commit for the saved bytes.
      assert.ok(admitted > 1 && admitted < 1000, `${label}: ${admitted}`);
      assert.ok(refusedReads > 0, label);
    } else {
      // Refused at the reservation, before any read.
      assert.equal(admitted, 1000, label);
      assert.equal(refusedReads, 0, label);
    }
    held.push(...drainAll(node, decode).events.filter((e) => e.event === "planner.run.held"));
    // One end per admitted call, each with what its start saved; none for the refused one.
    assert.equal(held.length, admitted, label);
    assert.deepEqual(new Set(held.map((e) => e.fields["planner.limit"].int)).size, admitted, label);
    assert.ok(held.every((e) => e.fields["planner.a"].string?.length === size), label);
    const health = node.health();
    assert.equal(health.refused.invocation_limit, 1, label);
    assert.equal(health.open_frames, 0, label);
    assert.equal(handles.live(), 0, label);
  }

  async function loadedHolding() {
    return coreWith([{ observation: "obs_holding", definition: holding }]);
  }
});

test("numeric accessors an app puts on the prototypes are never reached by the handle table", async () => {
  const { node, handles, runRef, decode } = await loadedCore();
  const options = { mode: "steady" };
  let calls = 0;
  // Counting accessors at the indices an array-backed handle table or free list would use next.
  // Installed last and removed first, by index: once they exist, an array push would hit them.
  const INDICES = 32;
  for (let index = 0; index < INDICES; index += 1) {
    Object.defineProperty(Array.prototype, index, {
      __proto__: null,
      configurable: true,
      get() { calls += 1; return undefined; },
      set(_) { calls += 1; },
    });
  }
  let returned;
  let thrown;
  try {
    returned = node.guarded(runRef, {}, [3, options], () => ({ total: 9 }));
    try {
      node.guarded(runRef, {}, [4, options], () => { throw new RangeError("app"); });
    } catch (error) {
      thrown = error;
    }
  } finally {
    for (let index = 0; index < INDICES; index += 1) delete Array.prototype[index];
  }
  assert.equal(calls, 0);
  assert.equal(returned.total, 9);
  assert.ok(thrown instanceof RangeError);
  const events = decode(node.drain()).events;
  const started = events.find((e) => e.event === "planner.run.started");
  assert.deepEqual(started.fields["planner.mode"], { string: "steady" });
  assert.equal(node.health().open_frames, 0);
  assert.equal(handles.live(), 0);
});

test("an unavailable wall clock stamps nothing: no span, measurement or collection until it returns", async () => {
  const context = { trace: null, mono: 1_000n * SECOND };
  const { node, handles, runRef, decode } = await loadedCore(context);
  // No clock for a whole call: its span start, events and measurements are all refused.
  context.noWall = true;
  assert.equal(node.guarded(runRef, {}, [3], () => ({ total: 1 })).total, 1);
  context.noWall = false;
  // A call with the clock: measured.
  node.guarded(runRef, {}, [4], () => ({ total: 2 }));
  // A forced collection without the clock collects nothing and keeps the measurement.
  context.noWall = true;
  assert.equal(node.core.tick(1), 0);
  const blind = drainAll(node, decode);
  context.noWall = false;
  assert.equal(blind.metrics.length, 0);
  // With the clock back, the one measured call's points drain once; one span, from that call.
  assert.equal(node.core.tick(1), 1);
  const out = drainAll(node, decode);
  const calls = out.metrics.filter((p) => p.metric === "planner.run.calls");
  assert.equal(calls.reduce((sum, p) => sum + Number(p.value.sum), 0), 1, JSON.stringify(calls));
  assert.equal(blind.spans.length + out.spans.length, 1);
  const health = node.health();
  assert.ok(health.refused.snapshot_failed >= 3, JSON.stringify(health.refused));
  assert.equal(health.open_spans, 0);
  assert.equal(health.open_frames, 0);
  assert.equal(handles.live(), 0);
});

/** A metric-only pair: at return, a counter with two attributes. */
const counting = {
  target: { module: "@acme/agent/src/planner.ts", symbol: "Planner.prototype.run" },
  start: { at: { event: "enter" }, capture: { n: { read: "args['limit']", type: "int" } } },
  end: { events: ["return", "unwind"] },
  on: [{
    at: { event: "return" },
    capture: { kept: { read: "start['n']", type: "int" }, total: { read: "result['total']", type: "int" } },
    emit: { metrics: [{ type: "counter", name: "planner.held.calls", unit: "1", value: 1,
      attributes: { "planner.limit": { field: "kept" }, "planner.total": { field: "total" } } }] },
  }],
};

test("a changed metric encoding stops an open call, and the replacement measures fresh calls", async () => {
  const work = mkdtempSync(join(tmpdir(), "struct-node-core-"));
  const sourcePath = join(work, "definitions.json");
  const compiledPath = join(work, "compiled.json");
  writeFileSync(sourcePath, JSON.stringify([{ observation: "obs_counting", definition: counting }]));
  execFileSync(helper, ["compile", sourcePath, compiledPath]);
  const [compiled] = JSON.parse(readFileSync(compiledPath, "utf8"));
  // The same artifact under a second valid metric encoding: its fields reversed, its ID computed.
  const changed = structuredClone(compiled.record);
  const metric = changed.encodings.find((item) => item.definition.kind === "metric");
  metric.definition.fields.reverse();
  const encodingPath = join(work, "metric-encoding.json");
  writeFileSync(encodingPath, JSON.stringify(metric.definition));
  metric.id = execFileSync(helper, ["encoding-id", encodingPath], { encoding: "utf8" }).trim();
  const fixtures = [compiled];
  const { node, handles, runRef } = await coreWithRecords(fixtures);
  const call = (limit, body) => node.guarded(runRef, {}, [limit, {}], body ?? (() => ({ total: limit })));
  // Measured under the first encoding.
  call(1);
  // Held open while the package replaces the metric encoding: stopped, not measured.
  call(2, () => {
    const [descriptor, payload] = configPackage(fixtures, { changes: { obs_counting: { record: changed } } });
    assert.equal(node.init(descriptor, payload), 0, node.lastError());
    return { total: 2 };
  });
  // Measured under the replacement.
  call(3);
  assert.equal(node.core.tick(1), 1);
  const recordsPath = join(work, "both.json");
  writeFileSync(recordsPath, JSON.stringify([compiled, { observation: "obs_counting", record: changed }]));
  const points = [];
  let batch;
  let index = 0;
  while ((batch = node.drain())) {
    const path = join(work, `points-${index}.bin`);
    index += 1;
    writeFileSync(path, batch);
    const read = JSON.parse(execFileSync(helper, ["decode", path, recordsPath], { encoding: "utf8" }));
    points.push(...read.metrics.filter((point) => point.metric === "planner.held.calls"));
  }
  // Two points: call 1 under the first encoding, call 3 under the replacement; none for call 2.
  const byCall = (n) => points.filter((p) => p.attributes.every((a) => a.int === String(n)));
  assert.equal(points.length, 2, JSON.stringify(points));
  assert.equal(byCall(1).length, 1, JSON.stringify(points));
  assert.equal(byCall(3).length, 1, JSON.stringify(points));
  assert.equal(byCall(2).length, 0, JSON.stringify(points));
  assert.equal(byCall(1)[0].encoding_id, compiled.record.encodings.find((i) => i.definition.kind === "metric").id);
  assert.equal(byCall(3)[0].encoding_id, metric.id);
  const health = node.health();
  assert.ok(health.refused.binding_stopped >= 1);
  assert.equal(health.open_frames, 0);
  assert.equal(handles.live(), 0);
});

test("the overflow series takes the trigger's clock reading, not a second one", async () => {
  // A counter with one varying attribute: each distinct `limit` is a new series.
  const varying = {
    target: { module: "@acme/agent/src/planner.ts", symbol: "Planner.prototype.run" },
    at: { event: "return" },
    capture: { n: { read: "args['limit']", type: "int" } },
    emit: { metrics: [{ type: "counter", name: "planner.varied", unit: "1", value: 1,
      attributes: { "planner.limit": { field: "n" } } }] },
  };
  const context = { trace: null };
  const { node, handles, runRef, decode } = await coreWith([{ observation: "obs_varied", definition: varying }], context);
  // 32 series fill the table's first capacity; the 33rd falls into the overflow series. For that
  // call only, the clock answers once and fails after.
  for (let n = 1; n <= 33; n += 1) {
    if (n === 33) context.wallReads = 1;
    assert.equal(node.guarded(runRef, {}, [n, {}], () => ({ total: n })).total, n);
  }
  context.wallReads = undefined;
  assert.equal(node.core.tick(1), 1);
  const points = drainAll(node, decode).metrics.filter((p) => p.metric === "planner.varied");
  assert.equal(points.reduce((sum, p) => sum + Number(p.value.sum), 0), 33, JSON.stringify(points));
  const overflow = points.filter((p) => p.overflow);
  assert.equal(overflow.length, 1, JSON.stringify(points));
  assert.notEqual(overflow[0].start_ns, "0");
  assert.ok(points.every((p) => p.start_ns !== "0"));
  assert.equal(node.health().open_frames, 0);
  assert.equal(handles.live(), 0);
});

test("a metric refused while the registry is full and a collection waits registers once slots come free", async () => {
  // 125 definitions of 8 counters: 1,000 instruments, the most the tables hold.
  const eight = (n) => ({
    target: { module: "@acme/agent/src/planner.ts", symbol: "Planner.prototype.run" },
    at: { event: "return" },
    capture: {},
    emit: { metrics: Array.from({ length: 8 }, (_, i) => ({
      type: "counter", name: `c${n}_${i}`, unit: "1", value: 1, attributes: {},
    })) },
  });
  const definitions = Array.from({ length: 125 }, (_, i) => ({ observation: `obs_c${i + 1}`, definition: eight(i + 1) }));
  const work = mkdtempSync(join(tmpdir(), "struct-node-core-"));
  const sourcePath = join(work, "definitions.json");
  writeFileSync(sourcePath, JSON.stringify([
    ...definitions,
    // The replacement for `obs_c1`: a gauge named like one of its counters.
    { observation: "replacement", definition: {
      target: { module: "@acme/agent/src/planner.ts", symbol: "Planner.prototype.run" },
      at: { event: "return" },
      capture: { total: { read: "result['total']", type: "int" } },
      emit: { metrics: [{ type: "gauge", name: "c1_0", unit: "1", value: { field: "total" }, attributes: {} }] },
    } },
  ]));
  const compiledPath = join(work, "compiled.json");
  execFileSync(helper, ["compile", sourcePath, compiledPath]);
  const compiled = JSON.parse(readFileSync(compiledPath, "utf8"));
  const replacement = compiled.pop().record;
  const { node, handles, runRef } = await coreWithRecords(compiled, { trace: null }, work);
  const recordsPath = join(work, "all-records.json");
  writeFileSync(recordsPath, JSON.stringify([...compiled, { observation: "replacement", record: replacement }]));
  const read = (batch, label) => {
    const path = join(work, `${label}-${Math.random().toString(16).slice(2)}.bin`);
    writeFileSync(path, batch);
    return JSON.parse(execFileSync(helper, ["decode", path, recordsPath], { encoding: "utf8", maxBuffer: 1 << 28 }));
  };
  const drained = [];
  const sequences = [];
  const drainNow = (label) => {
    let batch;
    while ((batch = node.drain())) {
      const out = read(batch, label);
      drained.push(...out.metrics);
      sequences.push(BigInt(out.sequence));
    }
  };
  node.guarded(runRef, {}, [1, {}], () => ({ total: 1 }));
  // The interval is collected and left waiting in the handoff.
  assert.equal(node.core.tick(1), 1);
  // `obs_c1` becomes the gauge: its counters retire, and no slot is free while collection waits.
  const [descriptor, payload] = configPackage(compiled, { changes: { obs_c1: { record: replacement, token: "tok_obs_c1_gauge" } } });
  assert.equal(node.init(descriptor, payload), 0, node.lastError());
  const refusedAtSwap = node.health().refused.metric_unregistered ?? 0;
  assert.ok(refusedAtSwap >= 1, "the gauge waits for a slot");
  node.core.tick(1);
  // The waiting interval drains: every counter of the first call, once, each with sum 1.
  drainNow("old");
  const counters = drained.filter((p) => p.value.sum !== undefined);
  const expected = [];
  for (let n = 1; n <= 125; n += 1) for (let i = 0; i < 8; i += 1) expected.push(`c${n}_${i}`);
  assert.deepEqual(counters.map((p) => p.metric).sort(), expected.sort());
  assert.ok(counters.every((p) => p.value.sum === "1"), "each counter's sum is 1");
  // More forced ticks and drains with no new configuration: the gauge registers.
  for (let i = 0; i < 3; i += 1) {
    node.core.tick(1);
    drainNow("tick");
  }
  const settled = node.health().refused.metric_unregistered ?? 0;
  node.guarded(runRef, {}, [2, {}], () => ({ total: 42 }));
  node.core.tick(1);
  drainNow("after");
  const gauge = drained.filter((p) => p.metric === "c1_0" && p.value.gauge !== undefined);
  assert.deepEqual(gauge.map((p) => p.value.gauge), ["42"], JSON.stringify(drained.filter((p) => p.metric === "c1_0")));
  // The second call adds one point for each counter still bound (124 definitions of 8), each once.
  const later = drained.filter((p) => p.value.sum !== undefined).slice(1000);
  assert.equal(later.length, 992);
  assert.equal(new Set(later.map((p) => p.metric)).size, 992);
  assert.ok(!later.some((p) => p.metric.startsWith("c1_")), "none from the replaced definition");
  assert.equal(node.health().refused.metric_unregistered ?? 0, settled, "no refusal once registered");
  for (let i = 1; i < sequences.length; i += 1) assert.equal(sequences[i], sequences[i - 1] + 1n);
  assert.equal(node.health().open_frames, 0);
  assert.equal(handles.live(), 0);
});

test("a span update encoding replaced under an open pair stops it; a fresh call writes both attributes", async () => {
  const pair = {
    target: { module: "@acme/agent/src/planner.ts", symbol: "Planner.prototype.run" },
    start: { at: { event: "enter" }, capture: { limit: { read: "args['limit']", type: "int" } } },
    end: { events: ["return", "unwind"] },
    emit: { span: { name: "planner.run", kind: "internal", parent: "current",
      attributes: { "planner.limit": { field: "limit" } } } },
    on: [{
      at: { event: "return" },
      capture: { total: { read: "result['total']", type: "int" }, kept: { read: "start['limit']", type: "int" } },
      emit: { span_update: { target: "observation", attributes: {
        "planner.total": { field: "total" }, "planner.kept": { field: "kept" } } } },
    }],
  };
  const other = {
    target: { module: "@acme/agent/src/planner.ts", symbol: "Planner.prototype.run" },
    at: { event: "return" },
    capture: { total: { read: "result['total']", type: "int" } },
    emit: { event: { name: "planner.run.other", severity: "info", attributes: { "planner.total": { field: "total" } } } },
  };
  const work = mkdtempSync(join(tmpdir(), "struct-node-core-"));
  const sourcePath = join(work, "definitions.json");
  writeFileSync(sourcePath, JSON.stringify([{ observation: "obs_pair", definition: pair }, { observation: "obs_other", definition: other }]));
  const compiledPath = join(work, "compiled.json");
  execFileSync(helper, ["compile", sourcePath, compiledPath]);
  const [pairRecord, otherRecord] = JSON.parse(readFileSync(compiledPath, "utf8"));
  // Only the update encoding changes: fields reversed, ID computed by the codec.
  const changed = structuredClone(pairRecord.record);
  const creator = changed.artifact.outputs.find((o) => o.action_path.endsWith("/emit/span")).output_id;
  const update = changed.encodings.find((i) => i.definition.kind === "span" && i.output !== creator);
  update.definition.fields.reverse();
  const encodingPath = join(work, "update-encoding.json");
  writeFileSync(encodingPath, JSON.stringify(update.definition));
  update.id = execFileSync(helper, ["encoding-id", encodingPath], { encoding: "utf8" }).trim();
  assert.deepEqual(changed.artifact, pairRecord.record.artifact);
  assert.notEqual(update.id, pairRecord.record.encodings.find((i) => i.output === update.output).id);
  const { node, handles, runRef } = await coreWithRecords([pairRecord], { trace: null }, work);
  const recordsPath = join(work, "every-record.json");
  writeFileSync(recordsPath, JSON.stringify([pairRecord, otherRecord, { observation: "obs_pair", record: changed }]));
  const decodeAll = (label) => {
    const out = { spans: [], events: [] };
    let batch;
    let i = 0;
    while ((batch = node.drain())) {
      const path = join(work, `${label}-${i}.bin`);
      i += 1;
      writeFileSync(path, batch);
      const read = JSON.parse(execFileSync(helper, ["decode", path, recordsPath], { encoding: "utf8" }));
      out.spans.push(...read.spans);
      out.events.push(...read.events);
    }
    return out;
  };
  let during;
  const value = node.guarded(runRef, {}, [7, {}], () => {
    // Same scope, incarnation, revision, stop serial and membership: only the encoding changes.
    let [descriptor, payload] = configPackage([pairRecord], { changes: { obs_pair: { record: changed } } });
    assert.equal(node.init(descriptor, payload), 0, node.lastError());
    // The retired plans are freed, then another binding takes slots.
    during = decodeAll("during");
    [descriptor, payload] = configPackage([{ observation: "obs_pair", record: changed }, otherRecord]);
    assert.equal(node.init(descriptor, payload), 0, node.lastError());
    return { total: 3 };
  });
  assert.equal(value.total, 3);
  const after = decodeAll("after");
  assert.equal(during.spans.length + after.spans.length, 0, JSON.stringify(after.spans));
  let health = node.health();
  assert.ok(health.refused.binding_stopped >= 1);
  assert.equal(health.refused.encode_failed ?? 0, 0);
  assert.equal(health.open_spans, 0);
  assert.equal(health.open_frames, 0);
  // A fresh call: one span whose update carries both attributes.
  node.guarded(runRef, {}, [7, {}], () => ({ total: 3 }));
  const fresh = decodeAll("fresh");
  assert.equal(fresh.spans.length, 1);
  const fields = fresh.spans[0].contributions.find((c) => c.fields["planner.kept"]).fields;
  assert.deepEqual([fields["planner.kept"], fields["planner.total"]], [{ int: "7" }, { int: "3" }]);
  health = node.health();
  assert.equal(health.open_frames, 0);
  assert.equal(handles.live(), 0);
});

test("an explicit parent, an error status and update links reach the span; a malformed parent opens none", async () => {
  const context = (trace, span) => ({ trace_id: trace, span_id: span, trace_flags: 1, remote: true, tracestate: "tenant=demo" });
  const pair = {
    target: { module: "@acme/agent/src/planner.ts", symbol: "Planner.prototype.run" },
    start: {
      at: { event: "enter" },
      capture: {
        trace: { read: "args['options']['trace']", type: "string" },
        span: { read: "args['options']['span']", type: "string" },
      },
    },
    end: { events: ["return", "unwind"] },
    emit: { span: { name: "planner.run", kind: "internal",
      parent: { context: context({ field: "trace" }, { field: "span" }) }, attributes: {} } },
    on: [{
      at: { event: "return" },
      capture: { why: { read: "result['why']", type: "string" } },
      emit: { span_update: { target: "observation",
        status: { code: "error", description: { field: "why" } },
        attributes: {},
        links: [
          { context: context("3".repeat(32), "4".repeat(16)), attributes: { "link.kind": "valid" } },
          { context: context("invalid", "4".repeat(16)) },
        ] } },
    }],
  };
  const { node, handles, runRef, decode } = await coreWith([{ observation: "obs_parented", definition: pair }]);
  const parentTrace = "0af7651916cd43dd8448eb211c80319c";
  const parentSpan = "b7ad6b7169203331";
  const result = node.guarded(runRef, {}, [1, { trace: parentTrace, span: parentSpan }], () => ({ why: "bad plan" }));
  assert.equal(result.why, "bad plan");
  const { spans } = drainAll(node, decode);
  assert.equal(spans.length, 1, JSON.stringify(spans));
  const [span] = spans;
  assert.equal(span.trace_id, parentTrace);
  assert.equal(span.parent_span_id, parentSpan);
  assert.equal(span.trace_state, "tenant=demo");
  assert.deepEqual(span.status, { code: "Error", message: "bad plan" });
  assert.equal(span.links.length, 1);
  assert.equal(span.links[0].trace_id, "3".repeat(32));
  assert.ok(span.links[0].attributes["link.kind"].includes("valid"), JSON.stringify(span.links[0]));
  let health = node.health();
  assert.equal(health.refused.invalid_link, 1);
  assert.equal(health.open_spans, 0);
  assert.equal(health.open_frames, 0);
  // A malformed parent: refused, no span, and the call still ends cleanly.
  node.guarded(runRef, {}, [2, { trace: "not-a-trace", span: parentSpan }], () => ({ why: "x" }));
  assert.equal(drainAll(node, decode).spans.length, 0);
  health = node.health();
  assert.equal(health.refused.invalid_parent, 1);
  assert.equal(health.open_spans, 0);
  assert.equal(health.open_frames, 0);
  assert.equal(handles.live(), 0);
});

test("identical reloads under open calls keep memory level once warm", async () => {
  const { node, handles, runRef, fixtures, decode } = await loadedCore();
  const [descriptor, payload] = configPackage(fixtures);
  // Thirty calls open at once, each reloading the same configuration before it calls the next.
  const nest = (depth) => node.guarded(runRef, {}, [depth, {}], () => {
    assert.equal(node.init(descriptor, payload), 0, node.lastError());
    if (depth < 30) nest(depth + 1);
    return { total: depth };
  });
  const levels = [];
  for (let cycle = 0; cycle < 4; cycle += 1) {
    nest(1);
    drainAll(node, decode);
    const health = node.health();
    assert.equal(health.open_frames, 0);
    levels.push([node.core.memory.buffer.byteLength, health.plans, health.encoding_bytes]);
  }
  // After the first cycles warm it, memory, live plans and encoding bytes stay where they are.
  assert.deepEqual(levels.slice(2), levels.slice(1, -1), JSON.stringify(levels));
  assert.equal(handles.live(), 0);
});

test("metric diagnostics reach the trailer under each instrument's encoding", async () => {
  const target = { module: "@acme/agent/src/planner.ts", symbol: "Planner.prototype.run" };
  const amount = {
    target, at: { event: "return" },
    capture: { amount: { read: "result['amount']", type: "int" } },
    emit: { metrics: [{ type: "counter", name: "planner.amount", unit: "1", value: { field: "amount" }, attributes: {} }] },
  };
  const labelled = {
    target, at: { event: "return" },
    capture: { n: { read: "args['limit']", type: "int" } },
    emit: { metrics: [{ type: "counter", name: "planner.labelled", unit: "1", value: 1,
      attributes: { "planner.limit": { field: "n" } } }] },
  };
  const { node, handles, runRef, decode, context } = await coreWith([
    { observation: "obs_amount", definition: amount },
    { observation: "obs_labelled", definition: labelled },
  ]);
  void context;
  const call = (limit, result) => node.guarded(runRef, {}, [limit, {}], () => result);
  // Invalid amounts: missing, mistyped, negative. Then two that overflow a 64-bit sum.
  assert.deepEqual(call(1, {}), {});
  assert.equal(call(2, { amount: "x" }).amount, "x");
  call(3, { amount: -1 });
  call(4, { amount: 2n ** 62n });
  call(5, { amount: 2n ** 62n });
  // 33 distinct labels before any growth: the 33rd falls past the table's first capacity.
  for (let n = 10; n < 43; n += 1) call(n, { amount: 1 });
  // Collect, then ten more collections with no measurement: the remembered labels go idle.
  const counters = new Map();
  const drainCounters = () => {
    let batch;
    while ((batch = node.drain())) {
      const read = decode(batch);
      for (const counter of read.counters) {
        const key = `${counter.encoding_id}:${counter.reason}`;
        // Cumulative: a reader keeps the largest.
        counters.set(key, Math.max(counters.get(key) ?? 0, counter.count));
      }
      assert.ok(read.metrics.every((p) => p.metric !== "planner.amount" || BigInt(p.value.sum ?? "0") >= 0n));
    }
  };
  for (let i = 0; i < 12; i += 1) {
    node.core.tick(1);
    drainCounters();
  }
  // An undersized drain retried changes nothing: counts are cumulative, read as the largest.
  node.guarded(runRef, {}, [1, {}], () => ({ amount: -1 }));
  node.core.tick(1);
  const ptr = node.core.alloc(16);
  assert.ok(node.core.drain(ptr, 16) < 0);
  node.core.free(ptr, 16);
  drainCounters();
  const byReason = (reason) => [...counters].filter(([key]) => key.endsWith(`:${reason}`));
  const amountId = (reason) => byReason(reason).map(([key, count]) => [key.split(":")[0], count]);
  // Four invalid amounts in all (missing, mistyped, negative, negative), under one encoding.
  const invalid = amountId("invalid_measurement");
  assert.equal(invalid.length, 1, JSON.stringify([...counters]));
  assert.equal(invalid[0][1], 4);
  assert.ok(byReason("integer_overflow").some(([, count]) => count >= 1), JSON.stringify([...counters]));
  assert.ok(amountId("integer_overflow").every(([id]) => id === invalid[0][0]), JSON.stringify([...counters]));
  assert.ok(byReason("series_unprovisioned").concat(byReason("series_limit")).some(([, count]) => count >= 1));
  assert.ok(byReason("series_evicted").some(([, count]) => count >= 1), JSON.stringify([...counters]));
  // The capacity overflow sits under the labelled instrument, not the amount one; both go idle.
  const notAmount = ([key]) => key.split(":")[0] !== invalid[0][0];
  assert.ok(byReason("series_unprovisioned").concat(byReason("series_limit")).every(notAmount), JSON.stringify([...counters]));
  assert.ok(byReason("series_evicted").some(notAmount), JSON.stringify([...counters]));
  assert.equal(node.health().open_frames, 0);
  assert.equal(handles.live(), 0);
});

test("identical reloads with large span encodings and open calls keep one copy of each encoding", async () => {
  const target = { module: "@acme/agent/src/planner.ts", symbol: "Planner.prototype.run" };
  // Pairs whose gate is false (the limit is never negative), each span with seven 4,000-character
  // literal attributes, and one small pair whose gate passes.
  const big = (n) => ({
    target,
    start: { at: { event: "enter" }, capture: { limit: { read: "args['limit']", type: "int" } },
      when: { lt: [{ field: "limit" }, 0] } },
    end: { events: ["return", "unwind"] },
    emit: { span: { name: `planner.big${n}`, kind: "internal", parent: "current",
      attributes: Object.fromEntries(Array.from({ length: 7 }, (_, i) => [`big.${i}`, String(i).repeat(4000)])) } },
  });
  const small = {
    target,
    start: { at: { event: "enter" }, capture: { limit: { read: "args['limit']", type: "int" } } },
    end: { events: ["return", "unwind"] },
    emit: { span: { name: "planner.small", kind: "internal", parent: "current", attributes: { "planner.limit": { field: "limit" } } } },
  };
  const definitions = [
    ...Array.from({ length: 200 }, (_, n) => ({ observation: `obs_big${n}`, definition: big(n) })),
    { observation: "obs_small", definition: small },
  ];
  const { node, handles, runRef, fixtures } = await coreWith(definitions);
  const encodingBytes = node.health().encoding_bytes;
  assert.ok(encodingBytes > 5 * 1024 * 1024, `${encodingBytes} encoding bytes`);
  const [descriptor, payload] = configPackage(fixtures);
  // Calls open one inside another, each reloading the same package first.
  const growth = [];
  const heldWhileOpen = [];
  const nest = (depth, limit) => node.guarded(runRef, {}, [depth, {}], () => {
    assert.equal(node.init(descriptor, payload), 0, node.lastError());
    if (depth === 1 || depth === limit) growth.push(node.core.memory.buffer.byteLength);
    if (depth === limit) heldWhileOpen.push(node.health().encoding_bytes);
    if (depth < limit) nest(depth + 1, limit);
    return { total: depth };
  });
  const levels = [];
  for (let cycle = 0; cycle < 3; cycle += 1) {
    growth.length = 0;
    nest(1, 20);
    assert.equal(node.health().open_frames, 0);
    levels.push([growth[1] - growth[0], node.core.memory.buffer.byteLength]);
    while (node.drain()) { /* each call's small span */ }
  }
  // One copy of each encoding: with twenty reloads open at once, the encodings held are exactly
  // what the first load admitted.
  assert.deepEqual(heldWhileOpen, [encodingBytes, encodingBytes, encodingBytes]);
  // Twenty snapshots of 5 MiB of span encodings would be 100 MiB; shared, the first cycle's
  // warm-up is most of what grows, and later cycles grow by allocator noise only (4.4 MiB seen).
  assert.ok(levels[0][0] < 64 * 1024 * 1024, JSON.stringify(levels));
  assert.ok(levels.slice(1).every(([grown]) => grown <= 16 * 1024 * 1024), JSON.stringify(levels));
  // Once warm, memory stays level apart from allocator noise; a duplicated set of the encodings
  // would add about 100 MiB.
  assert.ok(levels[2][1] - levels[1][1] <= 16 * 1024 * 1024, JSON.stringify(levels));
  assert.equal(handles.live(), 0);
});

test("a stopped pair releases its admission at once, so fresh pairs capture while old calls stay open", async () => {
  for (const [label, size] of [["entries", 1], ["bytes", 4096]]) {
    const { node, handles, runRef, decode, fixtures } = await coreWith([{ observation: "obs_holding", definition: holding }]);
    const options = { a: "a".repeat(size), b: "b".repeat(size) };
    const held = [];
    let fresh;
    // Calls nest until the table refuses one; inside that one the Observation is stopped and
    // started again (a higher stop serial), and a fresh call is made with every old call open.
    const nest = (depth) => node.guarded(runRef, {}, [depth, options], () => {
      if ((node.health().refused.invocation_limit ?? 0) > 0 && fresh === undefined) {
        const [descriptor, payload] = configPackage(fixtures, { changes: { obs_holding: { stopSerial: 1 } } });
        assert.equal(node.init(descriptor, payload), 0, node.lastError());
        fresh = node.guarded(runRef, {}, [5000, options], () => ({ total: 5000 }));
        held.push(...drainAll(node, decode).events.filter((e) => e.event === "planner.run.held"));
        return depth;
      }
      nest(depth + 1);
      return depth;
    });
    nest(1);
    held.push(...drainAll(node, decode).events.filter((e) => e.event === "planner.run.held"));
    // Only the fresh call's end: none from the stopped calls, nothing twice.
    assert.deepEqual(held.map((e) => e.fields["planner.limit"]), [{ int: "5000" }], label);
    const health = node.health();
    assert.equal(health.refused.invocation_limit, 1, label);
    assert.equal(health.open_frames, 0, label);
    assert.equal(health.open_spans, 0, label);
    assert.equal(handles.live(), 0, label);
  }
});

test("a refused span creator still refuses its sibling start update, and the call ends cleanly", async () => {
  const pair = {
    target: { module: "@acme/agent/src/planner.ts", symbol: "Planner.prototype.run" },
    start: {
      at: { event: "enter" },
      capture: { trace: { read: "args['options']['trace']", type: "string" } },
    },
    end: { events: ["return", "unwind"] },
    emit: {
      span: { name: "planner.run", kind: "internal",
        parent: { context: { trace_id: { field: "trace" }, span_id: "b7ad6b7169203331", trace_flags: 1, remote: true, tracestate: "" } },
        attributes: {} },
      span_update: { target: "observation", attributes: { "planner.kind": "node" } },
    },
  };
  const { node, handles, runRef, decode } = await coreWith([{ observation: "obs_parented", definition: pair }]);
  assert.equal(node.guarded(runRef, {}, [1, { trace: "not-a-trace" }], () => ({ total: 4 })).total, 4);
  assert.equal(drainAll(node, decode).spans.length, 0);
  const health = node.health();
  assert.equal(health.refused.invalid_parent, 1);
  assert.equal(health.refused.no_open_span, 1);
  assert.equal(health.open_spans, 0);
  assert.equal(health.open_frames, 0);
  assert.equal(handles.live(), 0);
});

test("without a clock, a call's measurements are skipped but its invalid amounts are still counted", async () => {
  const target = { module: "@acme/agent/src/planner.ts", symbol: "Planner.prototype.run" };
  const counters = {
    target, at: { event: "return" },
    capture: { amount: { read: "result['amount']", type: "int" } },
    emit: { metrics: [
      { type: "counter", name: "planner.literal", unit: "1", value: 1, attributes: {} },
      { type: "counter", name: "planner.captured", unit: "1", value: { field: "amount" }, attributes: {} },
    ] },
  };
  const context = { trace: null };
  const { node, handles, runRef, decode } = await coreWith([{ observation: "obs_counters", definition: counters }], context);
  // No clock, and no amount: the literal counter is skipped, the missing amount still counted.
  context.noWall = true;
  assert.deepEqual(node.guarded(runRef, {}, [1, {}], () => ({})), {});
  context.noWall = false;
  node.guarded(runRef, {}, [2, {}], () => ({ amount: 5 }));
  assert.equal(node.core.tick(1), 1);
  const out = { metrics: [], counters: [] };
  let batch;
  while ((batch = node.drain())) {
    const read = decode(batch);
    out.metrics.push(...read.metrics);
    out.counters.push(...read.counters);
  }
  const sums = Object.fromEntries(out.metrics.map((p) => [p.metric, p.value.sum]));
  assert.deepEqual(sums, { "planner.literal": "1", "planner.captured": "5" });
  const invalid = out.counters.filter((c) => c.reason === "invalid_measurement");
  assert.equal(new Set(invalid.map((c) => c.encoding_id)).size, 1);
  assert.equal(Math.max(...invalid.map((c) => c.count)), 1);
  const captured = out.metrics.find((p) => p.metric === "planner.captured");
  assert.equal(invalid[0].encoding_id, captured.encoding_id);
  assert.ok(node.health().refused.snapshot_failed >= 1);
  assert.equal(node.health().open_frames, 0);
  assert.equal(handles.live(), 0);
});

test("a skipped collection is counted once in health and the trailer", async () => {
  const context = { trace: null, mono: 1_000n * SECOND };
  const { node, handles, runRef, decode } = await loadedCore(context);
  node.guarded(runRef, {}, [3], () => ({ total: 1 }));
  // Collected and left waiting; a second collection finds the handoff occupied.
  assert.equal(node.core.tick(1), 1);
  node.core.tick(1);
  assert.equal(node.health().refused.metric_collection_skipped, 1);
  const first = [];
  const reasons = [];
  let batch;
  while ((batch = node.drain())) {
    const read = decode(batch);
    first.push(...read.metrics);
    reasons.push(read.reasons.metric_collection_skipped);
  }
  assert.ok(reasons.length > 0 && reasons.every((count) => count === 1), JSON.stringify(reasons));
  // Collection resumes: the waiting measurement drains once, and the total stays at one.
  node.guarded(runRef, {}, [4], () => ({ total: 1 }));
  assert.equal(node.core.tick(1), 1);
  const second = drainAll(node, decode).metrics;
  assert.equal(node.health().refused.metric_collection_skipped, 1);
  const calls = [...first, ...second].filter((p) => p.metric === "planner.run.calls");
  assert.equal(calls.reduce((sum, p) => sum + Number(p.value.sum), 0), 2);
  assert.equal(node.health().open_frames, 0);
  assert.equal(handles.live(), 0);
});

test("past 2,000 metric encodings the diagnostics stay bounded, and a returning one counts in a new epoch", async () => {
  const target = { module: "@acme/agent/src/planner.ts", symbol: "Planner.prototype.run" };
  const amount = (n) => ({
    target, at: { event: "return" },
    capture: { amount: { read: "result['amount']", type: "int" } },
    emit: { metrics: [{ type: "counter", name: `planner.amount${n}`, unit: "1", value: { field: "amount" }, attributes: {} }] },
  });
  const stable = {
    target, at: { event: "return" }, capture: {},
    emit: { metrics: [{ type: "counter", name: "planner.stable", unit: "1", value: 1, attributes: {} }] },
  };
  const COUNT = 2010;
  const work = mkdtempSync(join(tmpdir(), "struct-node-core-"));
  const sourcePath = join(work, "definitions.json");
  writeFileSync(sourcePath, JSON.stringify([
    { observation: "obs_stable", definition: stable },
    ...Array.from({ length: COUNT }, (_, n) => ({ observation: "obs_amount", definition: amount(n) })),
  ]));
  const compiledPath = join(work, "compiled.json");
  execFileSync(helper, ["compile", sourcePath, compiledPath], { maxBuffer: 1 << 28 });
  const [stableRecord, ...amounts] = JSON.parse(readFileSync(compiledPath, "utf8"));
  const { node, handles, runRef } = await coreWithRecords([stableRecord, amounts[0]], { trace: null }, work);
  const install = (n) => {
    const record = { observation: "obs_amount", record: amounts[n].record };
    const [descriptor, payload] = configPackage([stableRecord, record], { changes: { obs_amount: { token: `tok_amount_${n}` } } });
    assert.equal(node.init(descriptor, payload), 0, node.lastError());
  };
  // Each encoding in turn: an invalid amount and a valid one, collected and fully drained.
  const cycle = (n) => {
    install(n);
    node.guarded(runRef, {}, [1, {}], () => ({}));
    node.guarded(runRef, {}, [2, {}], () => ({ amount: 1 }));
    node.core.tick(1);
    while (node.drain()) { /* delivered */ }
  };
  // Cycle 0 is decoded: the first encoding's original epoch, to compare with its returning one.
  const decodeWith = (records, label) => {
    const path = join(work, `${label}.json`);
    writeFileSync(path, JSON.stringify(records));
    return (batch, n) => {
      const file = join(work, `${label}-${n}.bin`);
      writeFileSync(file, batch);
      return JSON.parse(execFileSync(helper, ["decode", file, path], { encoding: "utf8" }));
    };
  };
  const largest = new Map();
  const keep = (read) => {
    for (const c of read.counters) {
      const key = `${c.encoding_id}|${c.reason}|${c.epoch}`;
      largest.set(key, Math.max(largest.get(key) ?? 0, c.count));
    }
  };
  {
    install(0);
    node.guarded(runRef, {}, [1, {}], () => ({}));
    node.guarded(runRef, {}, [2, {}], () => ({ amount: 1 }));
    node.core.tick(1);
    const decodeFirst = decodeWith([stableRecord, amounts[0]], "first");
    let batch;
    let n = 0;
    while ((batch = node.drain())) keep(decodeFirst(batch, n++));
  }
  const first = amounts[0].record.encodings[0].id;
  const epochsOf = () => [...largest].filter(([key]) => key.startsWith(`${first}|invalid_measurement|`));
  assert.equal(epochsOf().length, 1, JSON.stringify([...largest]));
  const originalEpoch = epochsOf()[0][0];
  const probes = [];
  for (let n = 1; n < COUNT; n += 1) {
    cycle(n);
    if (n === 1000 || n === 1500 || n === COUNT - 1) {
      probes.push([n, node.health().metric_counter_encodings, node.core.memory.buffer.byteLength]);
    }
  }
  // Never more than 2,000 diagnostic encodings are kept; memory levels off.
  assert.ok(probes.every(([, kept]) => kept <= 2000), JSON.stringify(probes));
  assert.equal(probes[2][1], 2000, JSON.stringify(probes));
  assert.ok(probes[2][2] - probes[1][2] <= 2 * 1024 * 1024, JSON.stringify(probes));
  // The first encoding was dropped long ago; it comes back with a new failure, and the drain is
  // first tried with too small a buffer.
  install(0);
  node.guarded(runRef, {}, [1, {}], () => ({}));
  node.guarded(runRef, {}, [2, {}], () => ({ amount: 3 }));
  node.core.tick(1);
  const ptr = node.core.alloc(16);
  assert.ok(node.core.drain(ptr, 16) < 0);
  node.core.free(ptr, 16);
  const decodeReturning = decodeWith([stableRecord, amounts[0]], "returning");
  const points = [];
  const sequences = [];
  let batch;
  let i = 0;
  while ((batch = node.drain())) {
    const read = decodeReturning(batch, i++);
    sequences.push(BigInt(read.sequence));
    points.push(...read.metrics);
    keep(read);
  }
  // Two epochs for it now, the original and a new one, each counting one failure: deduplicated
  // by (encoding, reason, epoch) and summed, its two failures, each once.
  const both = epochsOf();
  assert.equal(both.length, 2, JSON.stringify(both));
  assert.ok(both.some(([key]) => key !== originalEpoch));
  assert.equal(both.reduce((sum, [, count]) => sum + count, 0), 2);
  assert.deepEqual(points.filter((p) => p.metric === "planner.amount0").map((p) => p.value.sum), ["3"]);
  assert.ok(points.some((p) => p.metric === "planner.stable"));
  for (let j = 1; j < sequences.length; j += 1) assert.equal(sequences[j], sequences[j - 1] + 1n);
  assert.equal(node.health().open_frames, 0);
  assert.equal(handles.live(), 0);
});

test("the harness's switches never read an inherited getter, and a set switch still works", async () => {
  const { node, handles, runRef, decode, context } = await loadedCore();
  const names = ["reads", "onRead", "noWall", "noRandom", "trace", "mono", "wallReads"];
  const counted = { calls: 0 };
  const saved = names.map((name) => [name, getOwnPropertyDescriptor(Object.prototype, name)]);
  for (const name of names) {
    Object.defineProperty(Object.prototype, name, {
      __proto__: null,
      configurable: true,
      get() {
        counted.calls += 1;
        return undefined;
      },
    });
  }
  let batch;
  let thrown;
  let hooked = 0;
  try {
    node.guarded(runRef, {}, [1, { mode: "plain" }], () => ({ total: 1 }));
    // An explicitly set fault hook still runs.
    context.onRead = () => {
      hooked += 1;
      context.onRead = null;
    };
    node.guarded(runRef, {}, [2, { mode: "hooked" }], () => ({ total: 2 }));
    batch = node.drain();
  } catch (error) {
    thrown = error;
  } finally {
    for (const [name, descriptor] of saved) {
      if (descriptor) Object.defineProperty(Object.prototype, name, descriptor);
      else delete Object.prototype[name];
    }
  }
  assert.equal(thrown, undefined);
  assert.equal(counted.calls, 0, "no inherited switch was read");
  assert.equal(getPrototypeOf(context), null);
  assert.equal(hooked, 1, "the set hook ran once");
  assert.equal(context.onRead, null);
  assert.ok(context.reads >= 2);
  const started = decode(batch).events.filter((e) => e.event === "planner.run.started");
  assert.deepEqual(started.map((e) => e.fields["planner.limit"]), [{ int: "1" }, { int: "2" }]);
  assert.deepEqual(started[0].fields["planner.mode"], { string: "plain" });
  assert.equal(node.health().open_frames, 0);
  assert.equal(handles.live(), 0);
});

test("span updates refused at the record and storage bounds leave what was accepted", async () => {
  const target = { module: "@acme/agent/src/planner.ts", symbol: "Planner.prototype.run" };
  const link = { context: { trace_id: "3".repeat(32), span_id: "4".repeat(16), trace_flags: 1, remote: true, tracestate: "" } };
  const pair = (name, creatorFields, updateFields) => ({
    target,
    start: { at: { event: "enter" }, capture: { big: { read: "args['options']['big']", type: "string" } } },
    end: { events: ["return", "unwind"] },
    emit: { span: { name, kind: "internal", parent: "root",
      attributes: Object.fromEntries(Array.from({ length: creatorFields }, (_, i) => [`start.${i}`, { field: "big" }])) } },
    on: [{
      at: { event: "return" },
      capture: { kept: { read: "start['big']", type: "string" } },
      emit: {
        span_update: { target: "observation", status: { code: "error", description: "refused?" },
          attributes: Object.fromEntries(Array.from({ length: updateFields }, (_, i) => [`end.${i}`, { field: "kept" }])),
          links: [link] },
        event: { name: "planner.run.sibling", severity: "info", attributes: {} },
        metrics: [{ type: "counter", name: "planner.sibling", unit: "1", value: 1, attributes: {} }],
      },
    }],
  });
  const big = "b".repeat(4096);
  // The record bound: one accepted creator attribute, then an update of 17 that can't fit 64 KiB.
  {
    const { node, handles, runRef, decode } = await coreWith([{ observation: "obs_record", definition: pair("planner.record", 1, 17) }]);
    assert.equal(node.guarded(runRef, {}, [1, { big }], () => ({ total: 1 })).total, 1);
    node.core.tick(1);
    const out = drainAll(node, decode);
    assert.equal(out.spans.length, 1);
    const [span] = out.spans;
    assert.equal(span.contributions.length, 1, "only the creator's contribution");
    assert.equal(span.status.code, "Unset");
    assert.equal(span.links.length, 0);
    assert.equal(out.events.filter((e) => e.event === "planner.run.sibling").length, 1);
    assert.ok(out.metrics.some((p) => p.metric === "planner.sibling"));
    const health = node.health();
    assert.equal(health.refused.record_too_large, 1);
    assert.equal(health.open_spans, 0);
    assert.equal(health.open_frames, 0);
    assert.equal(handles.live(), 0);
  }
  // The storage bound: spans of fourteen 4,096-byte attributes (about 57 KiB each, under the
  // record bound) open one inside another until the 8 MiB storage can't take another start. The
  // refused start writes no span; its call's sibling outputs still go; every other span ends
  // with its update's status and link.
  {
    const { node, handles, runRef, decode } = await coreWith([{ observation: "obs_storage", definition: pair("planner.storage", 14, 0) }]);
    let depth = 0;
    const out = { spans: [], events: [], metrics: [] };
    // Drained as the calls end, so the ring never fills with the large spans.
    const collect = () => {
      let batch;
      while ((batch = node.drain())) {
        const read = decode(batch);
        out.spans.push(...read.spans);
        out.events.push(...read.events);
        out.metrics.push(...read.metrics);
      }
    };
    const refusedStarts = () => node.health().refused.span_limit ?? 0;
    const nest = (n) => node.guarded(runRef, {}, [n, { big }], () => {
      depth = n;
      if (refusedStarts() === 0 && n < 400) {
        nest(n + 1);
        collect();
      }
      return { total: n };
    });
    nest(1);
    const health = node.health();
    assert.ok(depth > 100 && depth < 400, JSON.stringify({ depth, refused: health.refused }));
    assert.equal(refusedStarts(), 1, JSON.stringify(health.refused));
    node.core.tick(1);
    collect();
    assert.equal(health.refused.queue_full ?? 0, 0);
    assert.equal(out.spans.length, depth - 1);
    assert.ok(out.spans.every((span) => span.status.code === "Error" && span.links.length === 1));
    assert.equal(out.metrics.filter((p) => p.metric === "planner.sibling").reduce((sum, p) => sum + Number(p.value.sum), 0), depth);
    // The refused start's call has no span to update: its update counts `no_open_span`.
    assert.equal(health.refused.no_open_span ?? node.health().refused.no_open_span, 1);
    assert.equal(node.health().open_spans, 0);
    assert.equal(node.health().open_frames, 0);
    assert.equal(handles.live(), 0);
  }
});

test("an update past the remaining span storage is refused, keeping what the span already had", async () => {
  const run = { module: "@acme/agent/src/planner.ts", symbol: "Planner.prototype.run" };
  const fill = { module: "@acme/agent/src/planner.ts", symbol: "Planner.prototype.fill" };
  const link = (span) => ({ context: { trace_id: "3".repeat(32), span_id: span, trace_flags: 1, remote: true, tracestate: "" } });
  // The small span: one accepted attribute, and at its start an OK status and a link. Its return
  // update has fifteen 4,096-byte attributes (under the 64 KiB record bound), an Error status, a
  // second link, and sibling event and metric outputs.
  const small = {
    target: run,
    start: { at: { event: "enter" }, capture: { big: { read: "args['options']['big']", type: "string" } } },
    end: { events: ["return", "unwind"] },
    emit: {
      span: { name: "planner.small", kind: "internal", parent: "root", attributes: { "small.kind": "small" } },
      span_update: { target: "observation", status: { code: "ok" }, attributes: {}, links: [link("4".repeat(16))] },
    },
    on: [{
      at: { event: "return" },
      capture: { kept: { read: "start['big']", type: "string" } },
      emit: {
        span_update: { target: "observation", status: { code: "error", description: "late" },
          attributes: Object.fromEntries(Array.from({ length: 15 }, (_, i) => [`end.${i}`, { field: "kept" }])),
          links: [link("5".repeat(16))] },
        event: { name: "planner.small.sibling", severity: "info", attributes: {} },
        metrics: [{ type: "counter", name: "planner.small.sibling", unit: "1", value: 1, attributes: {} }],
      },
    }],
  };
  // Fillers: spans of fourteen 4,096-byte attributes, held open.
  const filler = {
    target: fill,
    start: { at: { event: "enter" }, capture: { big: { read: "args['options']['big']", type: "string" } } },
    end: { events: ["return", "unwind"] },
    emit: { span: { name: "planner.fill", kind: "internal", parent: "root",
      attributes: Object.fromEntries(Array.from({ length: 14 }, (_, i) => [`fill.${i}`, { field: "big" }])) } },
  };
  const work = mkdtempSync(join(tmpdir(), "struct-node-core-"));
  const sourcePath = join(work, "definitions.json");
  writeFileSync(sourcePath, JSON.stringify([{ observation: "obs_small", definition: small }, { observation: "obs_fill", definition: filler }]));
  const recordsPath = join(work, "records.json");
  execFileSync(helper, ["compile", sourcePath, recordsPath]);
  const fixtures = JSON.parse(readFileSync(recordsPath, "utf8"));
  const handles = new Handles();
  const node = await loadCore(handles, { trace: null });
  assert.equal(node.configure({ resource: [["service.name", "planner"]] }), 0, node.lastError());
  const [descriptor, payload] = configPackage(fixtures);
  assert.equal(node.init(descriptor, payload), 0, node.lastError());
  const module = node.registerModule("@acme/agent/src/planner.ts", {
    file: "/app/src/planner.js",
    sites: [
      { symbol: "Planner.prototype.run", line: 12, column: 3, params: ["limit", "options"], async: false, kind: "method" },
      { symbol: "Planner.prototype.fill", line: 30, column: 3, params: ["limit", "options"], async: false, kind: "method" },
    ],
    unguarded: [],
  });
  const [runRef, fillRef] = node.bind(module);
  const decode = (batch) => {
    const path = join(work, `batch-${Math.random().toString(16).slice(2)}.bin`);
    writeFileSync(path, batch);
    return JSON.parse(execFileSync(helper, ["decode", path, recordsPath], { encoding: "utf8", maxBuffer: 1 << 28 }));
  };
  const out = { spans: [], events: [], metrics: [] };
  const collect = () => {
    let batch;
    while ((batch = node.drain())) {
      const read = decode(batch);
      out.spans.push(...read.spans);
      out.events.push(...read.events);
      out.metrics.push(...read.metrics);
    }
  };
  const big = "b".repeat(4096);
  // The small call enters through the exports directly, so it can exit while fillers stay open.
  const enter = (planRef, args) => {
    const argHandles = args.map((arg) => handles.hold(arg));
    const ptr = node.core.alloc(argHandles.length * 4);
    new Uint32Array(node.core.memory.buffer, ptr, argHandles.length).set(argHandles);
    const token = node.core.on_enter(planRef, 0, ptr, argHandles.length);
    node.core.free(ptr, argHandles.length * 4);
    return { token, argHandles };
  };
  const exit = ({ token, argHandles }, value) => {
    const handle = handles.hold(value);
    node.core.on_exit(token, 0, handle);
    handles.release(handle);
    argHandles.forEach((h) => handles.release(h));
  };
  const smallCall = enter(runRef, [1, { big }]);
  assert.notEqual(smallCall.token, 0);
  let fillers = 0;
  const nest = (n) => node.guarded(fillRef, {}, [n, { big }], () => {
    if ((node.health().refused.span_limit ?? 0) === 0 && n < 400) {
      fillers = n;
      nest(n + 1);
      collect();
      return { total: n };
    }
    // Storage can't take another filler: the small call ends now, with every filler open.
    exit(smallCall, { total: 1 });
    collect();
    return { total: n };
  });
  nest(1);
  collect();
  let health = node.health();
  assert.ok(fillers > 100, JSON.stringify({ fillers, refused: health.refused }));
  assert.equal(health.refused.span_storage_full, 1, JSON.stringify(health.refused));
  assert.equal(health.refused.record_too_large ?? 0, 0);
  // Fillers carry no link; the small span has its start's link.
  const smallSpan = out.spans.find((span) => span.links.length > 0);
  assert.ok(smallSpan, JSON.stringify(out.spans.length));
  // What it had stays: its creator's attribute, the OK status and the first link; the refused
  // update's attributes, Error status and second link don't.
  assert.equal(smallSpan.status.code, "Ok");
  assert.equal(smallSpan.links.length, 1);
  assert.ok(!smallSpan.contributions.some((c) => c.fields["end.0"]));
  assert.equal(out.events.filter((e) => e.event === "planner.small.sibling").length, 1);
  node.core.tick(1);
  collect();
  assert.ok(out.metrics.some((p) => p.metric === "planner.small.sibling"));
  // With the fillers gone, a fresh small call's update is accepted.
  node.guarded(runRef, {}, [2, { big }], () => ({ total: 2 }));
  collect();
  const fresh = out.spans.filter((span) => span.contributions.some((c) => c.fields["end.0"]) && span !== smallSpan);
  assert.equal(fresh.length, 1);
  // Its update's attributes and second link are added; its status stays Ok, which OpenTelemetry
  // never lets a later Error replace.
  assert.equal(fresh[0].status.code, "Ok");
  assert.equal(fresh[0].links.length, 2);
  health = node.health();
  assert.equal(health.refused.span_storage_full, 1);
  assert.equal(health.open_spans, 0);
  assert.equal(health.open_frames, 0);
  assert.equal(handles.live(), 0);
});

test("a bracket redaction pattern refuses metric and event offers alike, while valid metadata patterns keep separate metrics bound", async () => {
  const target = { module: "@acme/agent/src/planner.ts", symbol: "Planner.prototype.run" };
  const dynamicMetric = {
    target, at: { event: "return" },
    capture: { secret: { read: "result['secret']", type: "string" } },
    emit: { metrics: [{ type: "counter", name: "planner.dynamic", unit: "1", value: 1, attributes: { secret1: { field: "secret" } } }] },
  };
  const staticMetric = {
    target, at: { event: "return" }, capture: {},
    emit: { metrics: [{ type: "counter", name: "planner.static", unit: "1", value: 1, attributes: { secret1: "static-secret1-value" } }] },
  };
  const event = {
    target, at: { event: "return" },
    capture: { total: { read: "result['total']", type: "int" } },
    emit: { event: { name: "planner.run.result", severity: "info", attributes: { "planner.total": { field: "total" } } } },
  };
  const work = mkdtempSync(join(tmpdir(), "struct-node-core-"));
  const sourcePath = join(work, "definitions.json");
  writeFileSync(
    sourcePath,
    JSON.stringify([
      { observation: "obs_dynamic", definition: dynamicMetric },
      { observation: "obs_static", definition: staticMetric },
      { observation: "obs_event", definition: event },
    ]),
  );
  const recordsPath = join(work, "records.json");
  execFileSync(helper, ["compile", sourcePath, recordsPath]);
  const fixtures = JSON.parse(readFileSync(recordsPath, "utf8"));
  const [descriptor, payload] = configPackage(fixtures);

  // 1. Unsupported bracket pattern refuses dynamic metrics, static metrics, and events alike.
  {
    const handles = new Handles();
    const node = await loadCore(handles, { trace: null });
    assert.equal(node.configure({ resource: [["service.name", "planner"]], redact: ["secret[0-9]"] }), 0, node.lastError());
    assert.equal(node.init(descriptor, payload), 0, node.lastError());
    const module = node.registerModule("@acme/agent/src/planner.ts", {
      file: "/app/src/planner.js",
      sites: [{ symbol: "Planner.prototype.run", line: 12, column: 3, params: ["limit", "options"], async: false, kind: "method" }],
      unguarded: [],
    });
    const [runRef] = node.bind(module);
    assert.equal(runRef, 0, "no offer binds under an unsupported bracket pattern");
    const selections = Object.fromEntries(node.health().selections.map((s) => [s.observation, s.unbound]));
    assert.deepEqual(selections, {
      obs_dynamic: "layout_refused",
      obs_static: "layout_refused",
      obs_event: "layout_refused",
    });
    node.core.tick(1);
    assert.equal(node.drain(), null);
    assert.equal(node.health().open_frames, 0);
    assert.equal(handles.live(), 0);
  }

  // 2. Valid metadata-only pattern (`code.*`) refuses the event offer but keeps separate metric offers bound.
  {
    const handles = new Handles();
    const node = await loadCore(handles, { trace: null });
    assert.equal(node.configure({ resource: [["service.name", "planner"]], redact: ["code.*"] }), 0, node.lastError());
    assert.equal(node.init(descriptor, payload), 0, node.lastError());
    const module = node.registerModule("@acme/agent/src/planner.ts", {
      file: "/app/src/planner.js",
      sites: [{ symbol: "Planner.prototype.run", line: 12, column: 3, params: ["limit", "options"], async: false, kind: "method" }],
      unguarded: [],
    });
    const [runRef] = node.bind(module);
    assert.notEqual(runRef, 0, "the metric offers bind under a valid metadata-only pattern");
    const selections = Object.fromEntries(node.health().selections.map((s) => [s.observation, s.unbound]));
    assert.deepEqual(selections, {
      obs_dynamic: null,
      obs_static: null,
      obs_event: "encoding_refused",
    });
    assert.equal(node.guarded(runRef, {}, [1, {}], () => ({ total: 1, secret: "allowed-secret" })).total, 1);
    assert.equal(node.core.tick(1), 1);
    const points = [];
    const events = [];
    let batch;
    let i = 0;
    while ((batch = node.drain())) {
      const path = join(work, `batch-meta-${i++}.bin`);
      writeFileSync(path, batch);
      const read = JSON.parse(execFileSync(helper, ["decode", path, recordsPath], { encoding: "utf8" }));
      points.push(...read.metrics);
      events.push(...read.events);
    }
    assert.deepEqual(
      points.map((p) => [p.metric, p.value.sum]).sort(),
      [["planner.dynamic", "1"], ["planner.static", "1"]],
    );
    assert.equal(events.length, 0);
    assert.equal(node.health().open_frames, 0);
    assert.equal(handles.live(), 0);
  }
});

test("definitions loaded before configure() re-lower with the redaction policy for point and paired metrics", async () => {
  const target = { module: "@acme/agent/src/planner.ts", symbol: "Planner.prototype.run" };
  const pointMetric = {
    target, at: { event: "enter" },
    capture: {
      secret: { read: "args['options']['secret']", type: "string" },
      route: { read: "args['options']['route']", type: "string" },
    },
    emit: {
      metrics: [{
        type: "counter", name: "planner.inv.point", unit: "1", value: 1,
        attributes: { password: { field: "secret" }, route: { field: "route" } },
      }],
    },
  };
  const pairedMetric = {
    target,
    start: {
      at: { event: "enter" },
      capture: {
        secret: { read: "args['options']['secret']", type: "string" },
        route: { read: "args['options']['route']", type: "string" },
      },
    },
    end: { events: ["return", "unwind"] },
    on: [{
      at: { event: "return" },
      capture: {
        saved_secret: { read: "start['secret']", type: "string" },
        saved_route: { read: "start['route']", type: "string" },
      },
      emit: {
        metrics: [{
          type: "counter", name: "planner.inv.paired", unit: "1", value: 1,
          attributes: { password: { field: "saved_secret" }, route: { field: "saved_route" } },
        }],
      },
    }],
  };
  const work = mkdtempSync(join(tmpdir(), "struct-node-core-"));
  const sourcePath = join(work, "definitions.json");
  writeFileSync(
    sourcePath,
    JSON.stringify([
      { observation: "obs_point", definition: pointMetric },
      { observation: "obs_paired", definition: pairedMetric },
    ]),
  );
  const recordsPath = join(work, "records.json");
  execFileSync(helper, ["compile", sourcePath, recordsPath]);
  const fixtures = JSON.parse(readFileSync(recordsPath, "utf8"));
  const [descriptor, payload] = configPackage(fixtures);

  const handles = new Handles();
  const node = await loadCore(handles, { trace: null });
  // Inverse order: init() loads definitions BEFORE configure() supplies redaction patterns.
  assert.equal(node.init(descriptor, payload), 0, node.lastError());
  assert.equal(node.configure({ resource: [["service.name", "planner"]], redact: ["password"] }), 0, node.lastError());
  const module = node.registerModule("@acme/agent/src/planner.ts", {
    file: "/app/src/planner.js",
    sites: [{ symbol: "Planner.prototype.run", line: 12, column: 3, params: ["limit", "options"], async: false, kind: "method" }],
    unguarded: [],
  });
  const [runRef] = node.bind(module);
  assert.notEqual(runRef, 0);

  // Distinct secrets + missing secret with matching route, plus a second route.
  node.guarded(runRef, {}, [1, { secret: "inv-secret-1", route: "/pay" }], () => 1);
  node.guarded(runRef, {}, [2, { secret: "inv-secret-2", route: "/pay" }], () => 2);
  node.guarded(runRef, {}, [3, { route: "/pay" }], () => 3);
  node.guarded(runRef, {}, [4, { secret: "inv-secret-3", route: "/refund" }], () => 4);

  assert.equal(node.core.tick(1), 1);
  const points = [];
  const rawBytes = [];
  let batch;
  let i = 0;
  while ((batch = node.drain())) {
    rawBytes.push(Buffer.from(batch));
    const path = join(work, `batch-inv-${i++}.bin`);
    writeFileSync(path, batch);
    const read = JSON.parse(execFileSync(helper, ["decode", path, recordsPath], { encoding: "utf8" }));
    points.push(...read.metrics);
  }
  const wire = Buffer.concat(rawBytes);
  for (const s of ["inv-secret-1", "inv-secret-2", "inv-secret-3"]) {
    assert.equal(wire.includes(Buffer.from(s)), false, `secret ${s} must not appear on wire`);
  }
  for (const metricName of ["planner.inv.point", "planner.inv.paired"]) {
    const got = points
      .filter((p) => p.metric === metricName)
      .map((p) => ({ sum: p.value.sum, attrs: p.attributes }))
      .sort((a, b) => a.attrs[1].string.localeCompare(b.attrs[1].string));
    assert.deepEqual(got, [
      { sum: "3", attrs: [{ state: "redacted" }, { string: "/pay" }] },
      { sum: "1", attrs: [{ state: "redacted" }, { string: "/refund" }] },
    ]);
  }
  assert.equal(node.health().open_frames, 0);
  assert.equal(handles.live(), 0);
});

test("2,000 Observations sharing one definition hold one binding's records at a time", async () => {
  const work = mkdtempSync(join(tmpdir(), "struct-node-core-"));
  const recordsPath = join(work, "records.json");
  execFileSync(helper, ["records", recordsPath]);
  const started = JSON.parse(readFileSync(recordsPath, "utf8")).find((f) => f.observation === "obs_started");
  // One definition record, then 2,000 baseline Observations whose memberships name it.
  const count = 2000;
  const lines = [JSON.stringify(started.record)];
  for (let i = 0; i < count; i += 1) {
    lines.push(JSON.stringify({
      kind: "observation",
      observationId: `obs_many_${i}`,
      incarnation: "obs_inc_1",
      stopSerial: 0,
      baselineRevision: 7,
      enabled: true,
      memberships: [{
        token: `tok_many_${i}`,
        retirementGeneration: 0,
        owner: { kind: "baseline" },
        definitionId: started.record.artifact.definition_id,
      }],
    }));
  }
  const decoded = Buffer.from(lines.join("\n"));
  const payload = gzipSync(decoded);
  const descriptor = {
    format: "struct-config/1",
    scope: { incarnation: "scope_inc_1" },
    kind: "full",
    compressedBytes: payload.length,
    decodedBytes: decoded.length,
    payloadSha256: createHash("sha256").update(payload).digest("hex"),
  };
  const handles = new Handles();
  const node = await loadCore(handles, { trace: null });
  assert.equal(node.configure({ resource: [["service.name", "planner"]] }), 0, node.lastError());
  assert.equal(node.init(descriptor, payload), 0, node.lastError());
  const [runRef] = node.bind(node.registerModule("@acme/agent/src/planner.ts", {
    file: "/app/src/planner.js",
    sites: [{ symbol: "Planner.prototype.run", line: 12, column: 3, params: ["limit", "options"], async: false, kind: "method" }],
    unguarded: [],
  }));
  assert.notEqual(runRef, 0);
  const read = () => {
    const events = [];
    let batch;
    let i = 0;
    while ((batch = node.drain())) {
      const path = join(work, `batch-${i++}.bin`);
      writeFileSync(path, batch);
      const out = JSON.parse(execFileSync(helper, ["decode", path, recordsPath], {
        encoding: "utf8",
        maxBuffer: 1 << 28,
      }));
      events.push(...out.events);
    }
    return events;
  };
  const run = () => ({ total: 1 });
  const bytes = () => node.core.memory.buffer.byteLength;
  const refusedFull = () => node.health().refused.queue_full ?? 0;

  // A small-binding control: every Observation's record fits; the ring and batches are warmed.
  node.guarded(runRef, {}, [1, { mode: "s" }], run);
  assert.equal(refusedFull(), 0);
  const control = read();
  assert.equal(control.length, count);
  assert.equal(new Set(control.map((e) => e.observation)).size, count, "each Observation once");
  const settled = bytes();

  // An empty ring, then a full one: each Observation captures a 4,000-byte string.
  const big = "m".repeat(4000);
  const admittedBefore = node.health().admitted;
  node.guarded(runRef, {}, [2, { mode: big }], run);
  const firstAdmitted = node.health().admitted - admittedBefore;
  const firstRefused = refusedFull();
  assert.ok(firstAdmitted > 0 && firstAdmitted < count, `${firstAdmitted} admitted into an empty ring`);
  assert.equal(firstAdmitted + firstRefused, count);
  node.guarded(runRef, {}, [3, { mode: big }], run);
  assert.equal(node.health().admitted - admittedBefore, firstAdmitted, "a full ring admits nothing");
  assert.equal(refusedFull(), firstRefused + count);
  // Two thousand 4,000-byte records held together would be about 8 MiB; one binding's is 4 KB.
  const grown = bytes() - settled;
  assert.ok(grown <= 1024 * 1024, `memory grew ${grown} bytes while capturing`);

  // Every admitted record is read back once, in order, whole.
  const events = read();
  assert.equal(events.length, firstAdmitted);
  assert.equal(new Set(events.map((e) => e.observation)).size, firstAdmitted, "none read twice");
  for (const event of events) {
    assert.deepEqual(event.fields["planner.limit"], { int: "2" });
    assert.deepEqual(event.fields["planner.mode"], { string: big });
  }
  const order = control.map((e) => e.observation);
  const at = events.map((e) => order.indexOf(e.observation));
  for (let i = 1; i < at.length; i += 1) assert.ok(at[i] > at[i - 1], "binding order kept");

  // After the drain the control fits again, and nothing is left open.
  node.guarded(runRef, {}, [4, { mode: "s" }], run);
  assert.equal(refusedFull(), firstRefused + count);
  assert.equal(read().length, count);
  assert.ok(bytes() - settled <= 1024 * 1024, "memory settles after the drain");
  assert.equal(node.health().open_frames, 0);
  assert.equal(handles.live(), 0);
});

test("a list position reads an own element of a plain array or typed array and blocks anything else", async () => {
  const work = mkdtempSync(join(tmpdir(), "struct-node-core-"));
  const definitionsPath = join(work, "definitions.json");
  const recordsPath = join(work, "records.json");
  const read = (path) => ({ read: path, type: "int" });
  const fields = { first: read("result[0].id"), hole: read("result[1]"), getter: read("result[2]"), past: read("result[9]"),
    typed: read("args['options'][1]"), sub: read("args['limit'][0]") };
  const attributes = {};
  for (const name of Object.keys(fields)) attributes[name] = { field: name };
  writeFileSync(definitionsPath, JSON.stringify([{ observation: "obs_positions", definition: {
    target: { module: "@acme/agent/src/planner.ts", symbol: "Planner.prototype.run" },
    at: { event: "return" },
    capture: fields,
    emit: { event: { name: "planner.run.positions", severity: "info", attributes } },
  } }]));
  execFileSync(helper, ["compile", definitionsPath, recordsPath]);
  const fixtures = JSON.parse(readFileSync(recordsPath, "utf8"));
  assert.deepEqual(fixtures[0].record.artifact.requirements.capabilities, ["read:index-step"]);

  const handles = new Handles();
  const context = { trace: null };
  const node = await loadCore(handles, context);
  assert.equal(node.configure({ resource: [["service.name", "planner"]] }), 0, node.lastError());
  const [descriptor, payload] = configPackage(fixtures);
  assert.equal(node.init(descriptor, payload), 0, node.lastError());
  const module = node.registerModule("@acme/agent/src/planner.ts", {
    file: "/app/src/planner.js",
    sites: [{ symbol: "Planner.prototype.run", line: 12, column: 3, params: ["limit", "options"], async: false, kind: "method" }],
    unguarded: [],
  });
  const [runRef] = node.bind(module);
  assert.notEqual(runRef, 0, JSON.stringify(node.health()));

  const touched = { getter: 0 };
  const result = [{ id: 42 }, , 0];
  Object.defineProperty(result, "2", { get() { touched.getter += 1; return 7; } });
  class Rows extends Array {}
  // A subclass, a Map and a plain object are blocked; a typed array reads its elements.
  node.guarded(runRef, {}, [Rows.from([8]), new Int32Array([5, 6])], () => result);
  node.guarded(runRef, {}, [new Map([[0, 8]]), { 1: 6 }], () => new Uint8Array([9]));
  assert.deepEqual(touched, { getter: 0 }, "no app code ran");
  assert.equal(handles.live(), 0);

  const batchPath = join(work, "batch.bin");
  writeFileSync(batchPath, node.drain());
  const decoded = JSON.parse(execFileSync(helper, ["decode", batchPath, recordsPath], { encoding: "utf8" }));
  const [first, second] = decoded.events.map((e) => e.fields);
  assert.deepEqual(first, {
    first: { int: "42" }, hole: { state: "missing" }, getter: { state: "blocked_read" }, past: { state: "missing" },
    typed: { int: "6" }, sub: { state: "blocked_read" },
  });
  assert.deepEqual(second.first, { state: "type_mismatch" });
  assert.deepEqual(second.past, { state: "missing" });
  assert.deepEqual(second.typed, { state: "blocked_read" });
  assert.deepEqual(second.sub, { state: "blocked_read" });
});
