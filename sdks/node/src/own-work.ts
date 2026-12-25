/**
 * Struct's own work, which an error from the app's loggers must not end.
 *
 * Struct prints through `console`, which an app can replace. OpenTelemetry reports through `diag`,
 * and an app can give that a logger of its own. OpenTelemetry doesn't expect the logger to throw:
 * the error ends whatever it was doing, such as adding a span to a queue or reading an answer from
 * Struct's server. The span is lost then, or the export never finishes. So while Struct works, an
 * error from the logger stays in the logger, which still gets every message. Elsewhere the app gets
 * the error, as it does without Struct.
 *
 * This module imports nothing from `core.ts`, so the exporters can use it.
 */
import { types } from "node:util";

import { getStore, runWithContext } from "./context.js";
import { getGlobalState, peekGlobalState } from "./global-state.js";

/** Where every copy of `@opentelemetry/api` 1.x keeps the logger an app registers. */
const OTEL_API = Symbol.for("opentelemetry.js.api.1");
/** On a logger that Struct contains: the steps of its own work running now, in every copy of the SDK. */
const STEPS = Symbol.for("struct.own_steps");
const LEVELS = ["error", "warn", "info", "debug", "verbose"] as const;

type AppLogger = Record<(typeof LEVELS)[number], (...args: unknown[]) => unknown> & { [STEPS]: number };

const openTelemetry = () => (globalThis as { [OTEL_API]?: { diag?: AppLogger } })[OTEL_API];

/** Promises `contain` already watches: a logger can give the same one for every message. */
const watched = new WeakSet<Promise<unknown>>();

/** Runs `log`. If it throws, or gives a promise that fails, only `onError` hears of it. */
function contain(log: () => unknown, onError: (error: unknown) => void): void {
  try {
    const logged = log();
    if (!types.isPromise(logged) || watched.has(logged)) return;
    watched.add(logged);
    logged.catch(onError);
  } catch (error) {
    onError(error);
  }
}

const print = (level: "debug" | "error" | "info" | "warn") => (...args: unknown[]): void =>
  contain(() => console[level](...args), () => undefined);

/** `console` for what Struct prints: an error from the app's own version of it goes no further. */
export const safeConsole = { debug: print("debug"), error: print("error"), info: print("info"), warn: print("warn") };

let reported = false;

/** Whether nothing was reported yet in this process, by the SDK's ESM or its CommonJS copy. */
function claimReport(): boolean {
  try {
    const state = getGlobalState();
    if (state.loggerFailureLogged === true) return false;
    return (state.loggerFailureLogged = true);
  } catch {
    if (reported) return false;
    return (reported = true);
  }
}

function report(error: unknown): void {
  if (!claimReport()) return;
  safeConsole.warn(
    "[struct-sdk] The app's OpenTelemetry logger failed while Struct was using it. Struct continues.",
    error
  );
}

/** A preload made Struct the app's whole OpenTelemetry setup. */
const preloaded = (): boolean => peekGlobalState()?.register?.active === true;

const working = (logger: AppLogger): boolean =>
  logger[STEPS] > 0 || preloaded() || getStore()?.ownWork === true;

/** The logger the app has registered with OpenTelemetry, if any, contained from now on while Struct works. */
function containedLogger(): AppLogger | undefined {
  try {
    const logger = openTelemetry()?.diag;
    if (!logger || logger[STEPS] !== undefined) return logger;
    logger[STEPS] = 0;
    for (let i = 0; i < LEVELS.length; i++) {
      const log = logger[LEVELS[i]!];
      logger[LEVELS[i]!] = (...args) =>
        working(logger) ? contain(() => log.apply(logger, args), report) : log.apply(logger, args);
    }
    if (preloaded()) containLaterLoggers(); // again, because `diag.disable()` undoes it
    return logger;
  } catch {
    return undefined;
  }
}

/** Runs a step of Struct's own work. The app's logger is contained until the step returns. */
export function runOwnWork<T>(step: () => T): T {
  const logger = containedLogger();
  if (!logger) return step();
  logger[STEPS]++;
  try {
    return step();
  } finally {
    logger[STEPS]--;
  }
}

/** Starts work of Struct's own that goes on after `work` returns. The app's logger is contained in all of it. */
export function startOwnWork<T>(work: () => T): T {
  return containedLogger() ? runWithContext({ ownWork: true }, work) : work();
}

/**
 * For an answer from Struct's server: contains the app's logger while OpenTelemetry reports on it.
 * The app may have registered that logger after the send started, too late for `startOwnWork`.
 * The reports come within 8 microtasks. Code of the app that awaits a flush goes on after 10 or more.
 */
export async function ownWorkAfterAnswer(): Promise<void> {
  const logger = containedLogger();
  if (!logger) return;
  logger[STEPS]++;
  for (let microtask = 0; microtask < 9; microtask++) await undefined;
  logger[STEPS]--;
}

/** Makes each call of these methods work of Struct's own (`startOwnWork`). Returns `component`, one of Struct's. */
export function ownWorkIn<T extends object>(component: T, ...methods: string[]): T {
  const own = component as Record<string, (...args: unknown[]) => unknown>;
  for (const name of methods) {
    const run = own[name]!;
    own[name] = (...args) => startOwnWork(() => run.apply(component, args));
  }
  return component;
}

/** For a preload: contains a logger as soon as the app registers it, before Struct's next step. */
export function containLaterLoggers(): void {
  const api = openTelemetry();
  if (!api) return;
  let logger = api.diag;
  Object.defineProperty(api, "diag", {
    configurable: true,
    enumerable: true,
    get: () => logger,
    set: (next: AppLogger | undefined) => {
      logger = next;
      containedLogger();
    },
  });
}
