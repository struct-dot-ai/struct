/**
 * Flushing Struct's own telemetry components.
 *
 * Every component Struct owns registers here with a role:
 *
 * - `provider`: the private providers `struct.init()` builds;
 * - `span`: Struct's span processor inside the app's providers;
 * - `log`, `metric`: Struct's log processor and metric reader inside the app's providers;
 * - `observations`: the Observation queue: it drains the capture core and
 *   sends what is queued.
 *
 * `struct.flush()` flushes every role. The per-request flush on Vercel skips `span`:
 * `@vercel/otel` already flushes the app's span processors, Struct's among them, but schedules
 * nothing for log processors or metric readers. Both call `forceFlush()` only, never
 * `shutdown()`, and never touch the app's own components. The deadline only stops Struct
 * waiting. Records no export has taken stay in their queue for the next flush or scheduled
 * export; an export already in progress either finishes or is lost, as with a standard batch
 * processor.
 *
 * The per-request flush is on only after `enableRequestFlush()` receives the marker
 * `withStruct` puts in the Next.js build (`STRUCT_NEXT_FLUSH`), so apps that only call
 * `struct.init()` get no new per-request work. Outside Vercel the same call makes web servers
 * send what Struct holds as they close, so a self-hosted Next.js app keeps its last data.
 *
 * State lives on `globalThis` under `Symbol.for` keys, so the ESM and CommonJS copies of the
 * SDK share it.
 */

import type { Server } from "node:http";

import { getGlobalState, peekGlobalState, STRUCT_STATE_KEY } from "./global-state.js";
import { nodeRequire } from "./node-require.js";

/** What Struct flushes: anything with OpenTelemetry's `forceFlush()`. */
export interface StructFlushable {
  forceFlush(): Promise<void>;
  /**
   * A gated component (`struct.init()`'s log processor) also takes the caller's deadline, so a
   * caller whose deadline passes leaves nothing behind on a flush that never settles. Resolves
   * whether the flush finished in time.
   */
  flushWithin?(timeoutMs: number): Promise<boolean>;
  /**
   * Optional: runs for every component before any of them flushes, so what it hands to another
   * component (the Observations runtime's health records, to the logger) is in that flush.
   */
  prepareFlush?(): void;
}

/** What a registered component is; the per-request flush skips `span`. */
export type FlushRole = "provider" | "span" | "log" | "metric" | "observations";

/** Which components a flush calls: every role, or every role but `span`. */
export type FlushScope = "all" | "request";

/** Default budget of `struct.flush()` and the per-request flush on Vercel, in wall-clock ms. */
export const DEFAULT_FLUSH_TIMEOUT_MS = 2_000;

/** How long a closed web server waits for Struct's data before it reports the close, in wall-clock ms. */
const SERVER_CLOSE_TIMEOUT_MS = 2_000;

/** The `env` key `withStruct` sets in the Next.js config, and the only value that turns the
 * per-request flush on. */
export const NEXT_FLUSH_MARKER_KEY = "STRUCT_NEXT_FLUSH";
export const NEXT_FLUSH_MARKER_VALUE = "1";

/** Largest delay Node's timers accept; longer ones fire at once. */
const MAX_TIMER_MS = 2_147_483_647;

/** The key Vercel's runtime stores its request-context reader under (as `@vercel/otel` reads it). */
export const VERCEL_REQUEST_CONTEXT = Symbol.for("@vercel/request-context");

/** The fields of Vercel's request context Struct uses. */
interface VercelRequestContext {
  waitUntil(promiseOrFunc: Promise<unknown> | (() => Promise<unknown>)): void;
}

let fallbackFlushables: Map<StructFlushable, FlushRole> | undefined;
let fallbackScheduled: WeakSet<object> | undefined;

function components(): Map<StructFlushable, FlushRole> {
  try {
    const state = getGlobalState();
    let value = state.flushables;
    if (!(value instanceof Map)) {
      value = fallbackFlushables ?? new Map<StructFlushable, FlushRole>();
      Object.defineProperty(state, "flushables", { value, configurable: true, enumerable: true, writable: true });
    }
    return value as Map<StructFlushable, FlushRole>;
  } catch {
    if (fallbackFlushables === undefined) {
      fallbackFlushables = new Map<StructFlushable, FlushRole>();
    }
    return fallbackFlushables;
  }
}

/** Request contexts that already have Struct's flush scheduled, shared by every SDK copy. */
function scheduled(): WeakSet<object> {
  try {
    const state = getGlobalState();
    let value = state.requestFlushScheduled;
    if (!(value instanceof WeakSet)) {
      value = fallbackScheduled ?? new WeakSet<object>();
      Object.defineProperty(state, "requestFlushScheduled", { value, configurable: true, enumerable: true, writable: true });
    }
    return value;
  } catch {
    if (fallbackScheduled === undefined) {
      fallbackScheduled = new WeakSet<object>();
    }
    return fallbackScheduled;
  }
}

/** Saved at load: unregistering runs no `Map` method an app replaced later. */
const mapDelete = Map.prototype.delete;
const applyFn = Reflect.apply;

/**
 * Register a Struct-owned component for `struct.flush()` and, unless its role is `span`, the
 * per-request flush on Vercel. Returns a function that unregisters it; call it when the
 * component shuts down.
 */
export function registerFlushable(component: StructFlushable, role: FlushRole): () => void {
  components().set(component, role);
  return () => {
    applyFn(mapDelete, components(), [component]);
  };
}

/**
 * When `marker` is `withStruct`'s build marker, turn on the per-request flush on Vercel and,
 * anywhere else, the send as web servers close (`sendAsServersClose`).
 *
 * Next.js inlines `withStruct`'s `env.STRUCT_NEXT_FLUSH` only into bundled code, and the SDK
 * loads outside the bundle, so the app's `instrumentation.ts` hands the inlined value over:
 * `enableRequestFlush(process.env.STRUCT_NEXT_FLUSH)`. Without `withStruct` the value is
 * `undefined` and nothing changes. Never throws.
 */
export function enableRequestFlush(marker: unknown): void {
  try {
    if (marker !== NEXT_FLUSH_MARKER_VALUE) return;
    Object.defineProperty(getGlobalState(), "requestFlush", { value: true, configurable: true, enumerable: true, writable: true });
    if (!process.env.VERCEL) sendAsServersClose();
  } catch {
    // A frozen global loses only these flushes.
  }
}

/**
 * Makes every `http.Server` in this process send what Struct holds as it starts to close, and
 * again before it reports that it has closed, waiting at most `SERVER_CLOSE_TIMEOUT_MS`.
 *
 * On SIGTERM, Next.js closes its web server, waits for the running requests, then calls
 * `process.exit()`. It has no shutdown hook, but it waits for that close. Waiting there needs no
 * signal listener, and the exit code and the order of the stop stay Next.js's own.
 */
function sendAsServersClose(): void {
  const state = getGlobalState();
  // Where a frozen `globalThis` leaves each SDK copy its own state, each would wrap close() again.
  if ((globalThis as Record<symbol, unknown>)[STRUCT_STATE_KEY] !== state || state.serverClose !== undefined) return;
  const { prototype } = (nodeRequire("node:http") as typeof import("node:http")).Server;
  const original = prototype.close;
  Object.defineProperty(state, "serverClose", { value: original, configurable: true, enumerable: true, writable: true });
  prototype.close = function close(this: Server, callback?: (error?: Error) => void): Server {
    const result = original.call(this, (...args) => {
      // The flush's own timers don't keep Node running, and nothing else may be left to.
      const running = setTimeout(noop, MAX_TIMER_MS);
      void flushStructComponents(SERVER_CLOSE_TIMEOUT_MS).then(() => {
        clearTimeout(running);
        // Outside the promise, so an error the app throws stays an uncaught exception.
        if (typeof callback === "function") process.nextTick(() => callback.apply(this, args));
      });
    });
    // A client that keeps sending can hold the server open until the platform kills the app.
    void flushStructComponents(SERVER_CLOSE_TIMEOUT_MS);
    return result;
  };
}

/** Whether `enableRequestFlush` received `withStruct`'s marker in this process. */
export function requestFlushEnabled(): boolean {
  try {
    return peekGlobalState()?.requestFlush === true;
  } catch {
    return false;
  }
}

/** The timeout to use: a finite, non-negative number of milliseconds, else the default. */
export function flushTimeout(timeoutMs: unknown): number {
  if (typeof timeoutMs !== "number" || !Number.isFinite(timeoutMs) || timeoutMs < 0) {
    return DEFAULT_FLUSH_TIMEOUT_MS;
  }
  return Math.min(timeoutMs, MAX_TIMER_MS);
}

function noop(): void {}

/** Calls one component's `forceFlush()`; a throw or rejection becomes a resolved promise. */
function callForceFlush(component: StructFlushable): Promise<void> {
  try {
    return Promise.resolve(component.forceFlush()).then(noop, noop);
  } catch {
    return Promise.resolve();
  }
}

/** One flush of a gate, and the callers still waiting for it. */
interface GateFlight {
  waiters: Set<() => void>;
}

/**
 * Coordinates the flushes of `struct.init()`'s log processor at its real operation, the batch
 * log processor's flush. (The factories' components coordinate in `otel-factories.ts`.)
 *
 * OpenTelemetry's batch log processor returns at once from a flush that arrives while another
 * runs, and the running one exports only what it took when it started.
 * So a flush that arrives while one runs waits for it and for one follow-up started after it,
 * which every later caller shares: at most one flush runs and one waits.
 *
 * It can wait forever on a resource (an asynchronous attribute that never settles).
 * Each caller therefore waits through a subscription it removes at its own deadline
 * (`flushWithin`), so nothing piles up however often Struct or the app flushes. A follow-up whose
 * callers all left is not started: the records stay queued for the next flush or scheduled export.
 */
export class FlushGate {
  private running: GateFlight | undefined;
  private queued: GateFlight | undefined;
  private idleWaiters: Array<() => void> = [];

  constructor(private readonly run: () => Promise<void>) {}

  /**
   * Resolves once no flush runs or waits. Shutdown waits for this: the batch log processor's
   * shutdown skips its own final flush while another flush runs, so records emitted during that
   * flush would stay queued forever. The caller bounds the wait (`struct.shutdown()`'s deadline).
   */
  idle(): Promise<void> {
    if (this.running === undefined && this.queued === undefined) return Promise.resolve();
    return new Promise<void>((resolve) => this.idleWaiters.push(resolve));
  }

  /** Waits at most `timeoutMs` for a flush that covers everything held now; true if it finished. */
  flushWithin(timeoutMs: number): Promise<boolean> {
    let finished: () => void = noop;
    const done = new Promise<void>((resolve) => (finished = resolve));
    let flight: GateFlight;
    try {
      flight = this.join(finished);
    } catch {
      return Promise.resolve(true);
    }
    return new Promise<boolean>((resolve) => {
      const timer = setTimeout(() => {
        flight.waiters.delete(finished);
        resolve(false);
      }, flushTimeout(timeoutMs));
      timer.unref?.();
      void done.then(() => {
        clearTimeout(timer);
        resolve(true);
      });
    });
  }

  /** Test-only: callers still waiting on the running and the queued flush. */
  waiting(): number {
    return (this.running?.waiters.size ?? 0) + (this.queued?.waiters.size ?? 0);
  }

  private join(waiter: () => void): GateFlight {
    if (this.running === undefined) {
      const flight: GateFlight = { waiters: new Set([waiter]) };
      this.start(flight);
      return flight;
    }
    const queued = (this.queued ??= { waiters: new Set() });
    queued.waiters.add(waiter);
    return queued;
  }

  private start(flight: GateFlight): void {
    this.running = flight;
    let op: Promise<void>;
    try {
      op = Promise.resolve(this.run());
    } catch {
      op = Promise.resolve();
    }
    const finish = (): void => this.finish(flight);
    void op.then(finish, finish);
  }

  private finish(flight: GateFlight): void {
    if (this.running === flight) this.running = undefined;
    for (const waiter of flight.waiters) waiter();
    flight.waiters.clear();
    const next = this.queued;
    this.queued = undefined;
    if (next !== undefined && next.waiters.size > 0) {
      this.start(next);
      return;
    }
    for (const resolve of this.idleWaiters.splice(0)) resolve();
  }
}

/** One caller's wait for one component: true if it finished, false if a gated wait expired. */
function waitFor(component: StructFlushable, timeoutMs: number): Promise<boolean> {
  try {
    if (typeof component.flushWithin === "function") {
      return Promise.resolve(component.flushWithin(timeoutMs)).then(
        (finished) => finished !== false,
        () => true
      );
    }
  } catch {
    // fall through to a plain flush
  }
  return callForceFlush(component).then(() => true);
}

/**
 * Call `forceFlush()` on the registered components in `scope` and wait at most `timeoutMs`.
 * Resolves `true` when every flush settled in time and `false` when the deadline passed
 * first. Never rejects.
 */
export function flushStructComponents(
  timeoutMs: number = DEFAULT_FLUSH_TIMEOUT_MS,
  scope: FlushScope = "all"
): Promise<boolean> {
  const timeout = flushTimeout(timeoutMs);
  let waits: Array<Promise<boolean>>;
  try {
    for (const [component, role] of components()) {
      if (scope === "request" && role === "span") continue;
      try {
        component.prepareFlush?.();
      } catch {
        // A component's preparation is best effort.
      }
    }
    waits = [];
    for (const [component, role] of components()) {
      if (scope === "request" && role === "span") continue;
      // Gated components drop this caller themselves at the deadline.
      waits.push(waitFor(component, timeout));
    }
  } catch {
    return Promise.resolve(true);
  }
  if (waits.length === 0) return Promise.resolve(true);
  return new Promise<boolean>((resolve) => {
    let left = waits.length;
    let allFinished = true;
    const handle = setTimeout(() => resolve(false), timeout);
    // The timer alone must not keep the process alive.
    handle.unref?.();
    for (const wait of waits) {
      void wait.then((finished) => {
        if (!finished) allFinished = false;
        left -= 1;
        if (left > 0) return;
        clearTimeout(handle);
        resolve(allFinished);
      });
    }
  });
}

/** Vercel's request context for the current request, if there is one. Never throws. */
function currentRequestContext(): Partial<VercelRequestContext> | undefined {
  try {
    const reader = (globalThis as { [VERCEL_REQUEST_CONTEXT]?: { get?: () => unknown } })[VERCEL_REQUEST_CONTEXT];
    if (reader === undefined || reader === null) return undefined;
    const get = reader.get;
    if (typeof get !== "function") return undefined;
    const requestContext = get.call(reader) as Partial<VercelRequestContext> | undefined;
    if (requestContext === null || typeof requestContext !== "object") return undefined;
    return requestContext;
  } catch {
    return undefined;
  }
}

/**
 * How long a flush of Struct's span processor may make the app wait, when the app flushes it at
 * the end of a Vercel request: `DEFAULT_FLUSH_TIMEOUT_MS` (2 s) once `withStruct`'s marker is
 * handed over and a request context is current, else `undefined` (no cap).
 *
 * `@vercel/otel` flushes the app's span processors, Struct's among them, in `waitUntil` after
 * each request. Struct's span exporter has a 10 s export budget, so with ingest stalled that wait
 * kept each invocation open about 10 s. Cap it at 2 s, like Struct's
 * own per-request flush. Only the wait is capped: the export keeps its own budget, and records
 * no export has taken stay queued for the next flush or scheduled export.
 */
export function requestEndFlushCap(): number | undefined {
  try {
    if (!requestFlushEnabled()) return undefined;
    return currentRequestContext() === undefined ? undefined : DEFAULT_FLUSH_TIMEOUT_MS;
  } catch {
    return undefined;
  }
}

/** Resolves when `work` settles or after `capMs`, whichever comes first. Never rejects. */
export function waitAtMost(work: Promise<void>, capMs: number): Promise<void> {
  return new Promise<void>((resolve) => {
    const timer = setTimeout(resolve, flushTimeout(capMs));
    timer.unref?.();
    void Promise.resolve(work).then(
      () => {
        clearTimeout(timer);
        resolve();
      },
      () => {
        clearTimeout(timer);
        resolve();
      }
    );
  });
}

/**
 * On Vercel, with `withStruct`'s marker handed over, schedule one flush of Struct's components
 * (all but `span`) for the current request, through the request context's `waitUntil`, within
 * `budgetMs`. Struct-owned processors call this as a span starts or a log record is emitted;
 * the first call in a request schedules the flush and later calls do nothing. Vercel calls the
 * function after the response is sent.
 *
 * Without the marker, or outside Vercel (no request context), it does nothing. Never throws.
 */
export function scheduleRequestFlush(budgetMs: number = DEFAULT_FLUSH_TIMEOUT_MS): void {
  try {
    if (peekGlobalState()?.requestFlush !== true) return;
    const requestContext = currentRequestContext();
    if (requestContext === undefined) return;
    const seen = scheduled();
    if (seen.has(requestContext)) return;
    const waitUntil = requestContext.waitUntil;
    if (typeof waitUntil !== "function") return;
    seen.add(requestContext);
    waitUntil.call(requestContext, () => flushStructComponents(budgetMs, "request").then(noop));
  } catch {
    // The request context is the platform's: a fault here loses only this request's flush.
  }
}

/**
 * A flushable that flushes `component`, then waits for every export its exporter has in flight.
 *
 * A batch span processor starts exporting a full batch on its own, and that batch leaves its
 * queue; its `forceFlush()` exports only what is still queued, so it can finish while that batch
 * is still on the wire. The OTLP exporter's `forceFlush()` waits for every send in flight, so
 * calling it after the processor's flush covers both. Both are Struct's own objects; the caller's
 * deadline bounds the whole wait.
 */
export function drainingAfter(
  component: StructFlushable,
  exporter: { forceFlush?: () => Promise<void> }
): StructFlushable {
  const drain = (): Promise<void> => {
    try {
      return typeof exporter.forceFlush === "function" ? Promise.resolve(exporter.forceFlush()).then(noop, noop) : Promise.resolve();
    } catch {
      return Promise.resolve();
    }
  };
  return { forceFlush: () => callForceFlush(component).then(drain) };
}

/** Test-only: the roles of every registered component. */
export function registeredRolesForTests(): FlushRole[] {
  return Array.from(components().values());
}

/** Test-only: the role `component` is registered with, if it is. */
export function registeredRoleForTests(component: object): FlushRole | undefined {
  return components().get(component as StructFlushable);
}

/** Test-only: forget every registered component, turn the per-request flush off and unwrap `close()`. */
export function resetFlushablesForTests(): void {
  components().clear();
  const state = peekGlobalState();
  if (state !== undefined) {
    delete state.requestFlush;
    delete state.requestFlushScheduled;
    if (state.serverClose !== undefined) {
      (nodeRequire("node:http") as typeof import("node:http")).Server.prototype.close = state.serverClose;
      delete state.serverClose;
    }
  }
}
