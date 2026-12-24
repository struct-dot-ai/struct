import { AsyncLocalStorage } from "node:async_hooks";
import { Buffer } from "node:buffer";
import { types } from "node:util";
import { context, type Context } from "@opentelemetry/api";
import { SeverityNumber, type LoggerProvider } from "@opentelemetry/api-logs";
import type { LogRecordProcessor } from "@opentelemetry/sdk-logs";
import type { PeriodicExportingMetricReader } from "@opentelemetry/sdk-metrics";
import type { SpanProcessor } from "@opentelemetry/sdk-trace-base";
import type { StructFlushable } from "./flush.js";
import { getGlobalState, STRUCT_STATE_KEY, type StructGlobalState } from "./global-state.js";
import { SDK_VERSION } from "./version.js";

const levels = {
  debug: SeverityNumber.DEBUG,
  info: SeverityNumber.INFO,
  log: SeverityNumber.INFO,
  warn: SeverityNumber.WARN,
  error: SeverityNumber.ERROR,
};
const { defineProperty, getOwnPropertyDescriptor: descriptor } = Object;
const invoke = Reflect.apply;
const clock = Date.now;
const encode = Buffer.from;
const decode = Buffer.prototype.toString;
type Registry = NonNullable<StructGlobalState["consoleLogs"]>;

function registry(): Registry {
  const shared = getGlobalState();
  if (!shared.consoleLogs) {
    defineProperty(shared, "consoleLogs", {
      value: { internal: new AsyncLocalStorage<boolean>(), claims: new Set() },
    });
  }
  return shared.consoleLogs!;
}

function inScope<T>(internal: boolean, run: () => T): T {
  let scope: Registry["internal"];
  let switchScope: boolean;
  try {
    scope = registry().internal;
    switchScope = Boolean(scope.getStore()) !== internal;
  } catch {
    return run();
  }
  return switchScope ? scope.run(internal, run) : run();
}

export function diagnostic<T>(run: () => T): T {
  return inScope(true, run);
}

export function guardBatch<
  T extends (SpanProcessor | LogRecordProcessor) & Pick<StructFlushable, "flushWithin">,
>(processor: T): T {
  const flush = processor.forceFlush.bind(processor);
  const flushWithin = processor.flushWithin?.bind(processor);
  const stop = processor.shutdown.bind(processor);
  processor.forceFlush = () => diagnostic(flush);
  if (flushWithin) processor.flushWithin = timeoutMs => diagnostic(() => flushWithin(timeoutMs));
  processor.shutdown = () => diagnostic(stop);
  if ("onEmit" in processor) {
    const emit = processor.onEmit.bind(processor);
    processor.onEmit = (record, ctx) => diagnostic(() => emit(record, ctx));
  } else {
    const end = processor.onEnd.bind(processor);
    processor.onEnd = span => diagnostic(() => end(span));
  }
  return processor;
}

export function guardReader(Reader: typeof PeriodicExportingMetricReader): typeof PeriodicExportingMetricReader {
  return class extends Reader {
    protected override onInitialized() {
      diagnostic(() => super.onInitialized());
    }

    protected override onForceFlush() {
      return diagnostic(() => super.onForceFlush());
    }

    override collect(...args: Parameters<PeriodicExportingMetricReader["collect"]>) {
      return inScope(false, () => super.collect(...args));
    }
  };
}

function text(value: unknown) {
  if (typeof value !== "string") return undefined;
  if (value.length > 1024) return "[console message omitted: too long]";
  return invoke(decode, encode(value), []) as string;
}

function silently(task: () => void) {
  try { task(); } catch {}
}

function bind(state: Registry, provider: LoggerProvider, application: boolean) {
  const target = descriptor(globalThis, "console")?.value;
  if (!target || types.isProxy(target)) return;
  const undo: Array<() => void> = [];
  let installed = false;
  const binding = {
    provider, application,
    restore() {
      installed = false;
      for (const restore of undo.splice(0)) silently(restore);
      if (state.binding === binding) delete state.binding;
    },
  };
  state.binding = binding;
  try {
    const logger = provider.getLogger("struct.console", SDK_VERSION);
    if (state.binding !== binding) return;
    for (const name of Object.keys(levels) as Array<keyof typeof levels>) {
      const property = descriptor(target, name);
      const original = property?.value;
      if (!property || typeof original !== "function") return;
      const severityText = name.toUpperCase();
      const method = function(this: unknown, ...args: unknown[]) {
        let event: { timestamp: number; context: Context } | undefined;
        if (installed) silently(() => {
          if (!state.internal.getStore()) {
            event = state.internal.run(true, () => ({ timestamp: clock(), context: context.active() }));
          }
        });
        try {
          return invoke(original, this, args);
        } finally {
          const snapshot = event;
          if (snapshot && installed) silently(() => state.internal.run(true, () => {
            logger.emit({
              ...snapshot,
              severityNumber: levels[name],
              severityText,
              attributes: { "struct.console.method": name },
              body: args.length ? text(args[0]) : undefined,
            });
          }));
        }
      };
      undo.push(() => {
        if (descriptor(target, name)?.value === method) defineProperty(target, name, property);
      });
      defineProperty(target, name, { ...property, value: method });
    }
    installed = true;
    return binding.restore;
  } finally {
    if (!installed) binding.restore();
  }
}

export function captureConsole(provider: LoggerProvider, application: boolean): (() => void) | undefined {
  let release: (() => void) | undefined;
  silently(() => {
    const root = getGlobalState();
    if (descriptor(globalThis, STRUCT_STATE_KEY)?.value !== root) return;
    const state = registry();
    if (!application) {
      if (!state.binding && !state.claims.size) release = bind(state, provider, false);
      return;
    }
    const token = { provider };
    state.claims.add(token);
    let restore: (() => void) | undefined;
    release = () => {
      state.claims.delete(token);
      restore?.();
    };
    if (state.binding?.application && state.binding.provider === provider) return;
    state.binding?.restore();
    for (const claim of state.claims) if (claim.provider !== provider) return;
    restore = bind(state, provider, true);
  });
  const stop = release;
  return stop && (() => silently(stop));
}
