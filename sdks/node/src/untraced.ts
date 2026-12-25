/**
 * Runs one of Struct's own network sends where the app's dd-trace doesn't trace it.
 *
 * OpenTelemetry instrumentation skips a request made under `suppressTracing`, and Struct's
 * exports and Observations requests already run that way. dd-trace ignores it: it recorded a
 * client span for each of Struct's export requests, often inside an unrelated request's trace, and
 * injected its trace headers into them. dd-trace gives libraries no public way to opt out. Its own
 * agent requests run inside its `legacy` store set to `{ noop: true }`, which every dd-trace
 * plugin skips (dd-trace 6.25.0: `packages/dd-trace/src/exporters/common/request.js`,
 * `packages/dd-trace/src/plugins/plugin.js`). `untraced` runs a send the same way in each copy of
 * dd-trace the app has already loaded, found in `require.cache` when the send starts, so a
 * dd-trace loaded after Struct counts too. It never loads dd-trace. A copy whose store isn't where
 * dd-trace 6.25.0 keeps it is left out: the send runs as before, and one debug line says so.
 *
 * Only the send and what it starts run in the store: the caller's own work, before and after, is
 * traced as usual.
 *
 * `insideDdTraceNoop` is the mirror: it tells the plain Node preload's HTTP and undici
 * instrumentations that a request is one of dd-trace's own (its agent uploads, telemetry, remote
 * configuration), made inside that same store, so Struct records no span for it.
 */
import { createRequire } from "node:module";

import { safeConsole as console, startOwnWork } from "./own-work.js";

/** What `untraced` and `insideDdTraceNoop` need of dd-trace's `storage("legacy")`, an `AsyncLocalStorage`. */
interface NoopStore {
  run<R>(store: { noop: true }, fn: () => R): R;
  /** dd-trace's own check reads this handle (6.25.0 to 6.27.0: `legacyStorage.getHandle()?.noop`). */
  getHandle?(): { noop?: unknown } | undefined;
  getStore?(): { noop?: unknown } | undefined;
}

/** A file inside an installed dd-trace package (its root captured), and that package's store module. */
const DD_TRACE_FILE = /^(.*[\\/]node_modules[\\/]dd-trace[\\/])/;
const STORE_MODULE = /[\\/]node_modules[\\/]dd-trace[\\/]packages[\\/]datadog-core[\\/]index\.js$/;

/** Built-ins saved at load, so an app that replaces one later can't run inside a send. */
const keys = Object.keys;
const apply = Reflect.apply;
const exec = RegExp.prototype.exec;
const LOG_ENABLED = process.env.STRUCT_SDK_LOG === "1";

let moduleCache: Record<string, { exports?: unknown } | undefined> | undefined;
/** The stores found by the last scan, and the module count it scanned. */
let stores: readonly NoopStore[] = [];
let scannedModules = -1;
let reported = false;

/** Where `log` goes by default: the SDK's internal logger's debug level. */
function defaultDebug(message: string): void {
  if (LOG_ENABLED) console.debug(`[struct-sdk] ${message}`);
}

/** `storage("legacy")` of one dd-trace copy's store module, if it has the shape 6.25.0 has. */
function noopStore(exports: unknown): NoopStore | undefined {
  try {
    const storage = (exports as { storage?: unknown } | null | undefined)?.storage;
    if (typeof storage !== "function") return undefined;
    const store = storage("legacy") as Partial<NoopStore> | null | undefined;
    return typeof store?.run === "function" ? (store as NoopStore) : undefined;
  } catch {
    return undefined;
  }
}

/**
 * The stores of every dd-trace copy loaded now. Scans `require.cache` again only when its
 * module count has changed since the last scan.
 */
function loadedStores(debug: (message: string) => void): readonly NoopStore[] {
  moduleCache ??= createRequire(process.execPath).cache;
  const files = keys(moduleCache);
  if (files.length === scannedModules) return stores;
  const found: NoopStore[] = [];
  // Each loaded copy's package root, and whether a usable store was found in it.
  const copies: Record<string, boolean> = { __proto__: null } as unknown as Record<string, boolean>;
  for (let i = 0; i < files.length; i++) {
    const file = files[i];
    const root = apply(exec, DD_TRACE_FILE, [file]) as RegExpExecArray | null;
    if (root === null) continue;
    copies[root[1]] ||= false;
    if (apply(exec, STORE_MODULE, [file]) === null) continue;
    const store = noopStore(moduleCache[file]?.exports);
    if (store) {
      found[found.length] = store;
      copies[root[1]] = true;
    }
  }
  stores = found;
  scannedModules = files.length;
  const roots = keys(copies);
  let skipped = false;
  for (let i = 0; i < roots.length; i++) if (!copies[roots[i]]) skipped = true;
  if (skipped && !reported) {
    reported = true;
    debug(
      "dd-trace is loaded, but its internal no-op store isn't where dd-trace 6.25.0 keeps it: " +
        "dd-trace may trace Struct's own requests. See the README's \"Struct's own requests and dd-trace\"."
    );
  }
  return stores;
}

/**
 * Calls `send` and returns what it returns, inside the no-op store of every dd-trace copy the app
 * has loaded. Without dd-trace, or when finding its store fails, `send` runs directly.
 */
export function untraced<R>(send: () => R, debug: (message: string) => void = defaultDebug): R {
  return startOwnWork(() => sendUntraced(send, debug));
}

function sendUntraced<R>(send: () => R, debug: (message: string) => void): R {
  let found: readonly NoopStore[];
  try {
    found = loadedStores(debug);
  } catch {
    return send();
  }
  if (found.length === 0) return send();
  let sent = false;
  let run = (): R => {
    sent = true;
    return send();
  };
  for (let i = 0; i < found.length; i++) {
    const store = found[i];
    const inner = run;
    run = () => store.run({ noop: true }, inner);
  }
  try {
    return run();
  } catch (error) {
    if (sent) throw error;
    return send();
  }
}

/** The dd-trace tracer `insideDdTraceNoop` last found stores for, and those stores. */
let checkedTracer: unknown;
let checkedStores: readonly NoopStore[] = [];

/**
 * Whether the current request is one dd-trace makes for itself: inside the no-op store of a loaded
 * dd-trace copy. Without dd-trace (no `global._ddtrace`) it reads one property and returns false.
 * The stores are looked up again only when that tracer changes, so an app's request costs a
 * property read and one store read per dd-trace copy. Never throws.
 */
export function insideDdTraceNoop(debug: (message: string) => void = defaultDebug): boolean {
  try {
    const tracer = (globalThis as { _ddtrace?: unknown })._ddtrace;
    if (tracer === undefined) return false;
    if (tracer !== checkedTracer) {
      checkedStores = loadedStores(debug);
      checkedTracer = tracer;
    }
    for (let i = 0; i < checkedStores.length; i++) {
      const store = checkedStores[i];
      const handle =
        typeof store.getHandle === "function" ? store.getHandle() : typeof store.getStore === "function" ? store.getStore() : undefined;
      if (handle?.noop === true) return true;
    }
  } catch {
    // A store that throws leaves the request recorded, as before.
  }
  return false;
}

/** Tests only: forget the last scan and whether the debug line was logged. */
export function resetUntracedForTests(): void {
  stores = [];
  scannedModules = -1;
  reported = false;
  checkedTracer = undefined;
  checkedStores = [];
}
