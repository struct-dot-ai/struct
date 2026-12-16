/**
 * `withStruct(nextConfig)` for Next.js.
 *
 * Next.js bundles most server code; only packages in `serverExternalPackages` load as separate
 * modules. Struct patches the AI libraries in place, so they and the SDK itself must load
 * outside the bundle, where the app's calls and Struct's patches reach the same module.
 * `withStruct` adds them to `serverExternalPackages` and keeps the app's own entries.
 *
 * It also turns on the flush after each request on Vercel. A config wrapper runs at build
 * time, so it leaves a marker in the build: `env.STRUCT_NEXT_FLUSH = "1"`. Next.js inlines
 * `env` values only into bundled code, and the SDK loads outside the bundle, so the app's
 * `instrumentation.ts` hands the inlined value to `enableRequestFlush()`; Struct's processors
 * then schedule the flush through Vercel's request context (`flush.ts`). Keeping the SDK
 * external gives the instrumentation hook and the routes one copy of it.
 *
 * It also compiles Observations guards into the app's own server code through
 * a webpack rule and Turbopack rules that run Struct's guard loader on the Node
 * server compilation only. Where a Next.js version can't limit a rule to it, the rule is left
 * out with a warning. `withStruct(config, { observations: false })` builds without guards;
 * `include` and `exclude` globs narrow which files get them.
 *
 * This module runs while Next.js loads its config, so it imports nothing that loads
 * OpenTelemetry, and never throws: on input it can't use, it returns the config unchanged and
 * says why.
 */

import { createRequire } from "node:module";
import * as path from "node:path";

import { NEXT_FLUSH_MARKER_KEY, NEXT_FLUSH_MARKER_VALUE } from "./flush.js";
import {
  mergeTurbopackRules,
  observationsTurbopackRules,
  observationsWebpackRule,
  type WebpackBuildContext,
} from "./observations/transform/next-rules.js";
import { observationsSwitchedOff, parseFileTracingMode, type FileTracingMode } from "./observations/options.js";
import type { ObservationsLoaderOptions } from "./observations/transform/webpack-loader.js";

export type { FileTracingMode };
export { enableRequestFlush } from "./flush.js";

/**
 * The packages `withStruct` adds to `serverExternalPackages`: the SDK and the AI libraries its
 * integrations patch in place. The Vercel AI SDK needs no entry: Struct registers with it
 * through its global registry (`globalThis.AI_SDK_TELEMETRY_INTEGRATIONS`), which a bundled
 * copy reads too.
 */
export const STRUCT_SERVER_EXTERNAL_PACKAGES: readonly string[] = Object.freeze([
  "@struct-ai/sdk",
  "openai",
  "@anthropic-ai/sdk",
  "@langchain/core",
]);

function warn(message: string): void {
  try {
    console.warn(`[struct-sdk] withStruct: ${message}`);
  } catch {
    // A host's console may throw; the build must not.
  }
}

function isPlainConfig(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

/** `withStruct`'s own options. */
export interface WithStructOptions {
  /**
   * Compile Observations guards into the app's server code. On by default; `false` builds
   * without them (the `STRUCT_OBSERVATIONS=off` environment variable at build time does too).
   */
  observations?: boolean;
  /** When set, only files matching one of these globs get guards (project-relative paths or
   * module IDs such as `@acme/app/src/agent.ts`). */
  include?: string[];
  /** Files matching one of these globs get no guards. */
  exclude?: string[];
  /**
   * Protect Next.js / Turbopack NFT file tracing from guard wrappers. Defaults to `'function'`
   * (`true`): skip individual functions that directly call or reference NFT-traced Node APIs
   * while keeping sibling functions guarded. Pass `'file'` to leave an entire file unchanged
   * when it uses NFT-traced APIs, or `false` to disable.
   */
  preserveFileTracing?: FileTracingMode;
}

function globList(value: unknown): string[] | undefined {
  return Array.isArray(value) ? value.filter((item): item is string => typeof item === "string") : undefined;
}

function loaderOptions(options: WithStructOptions): ObservationsLoaderOptions {
  const loader: ObservationsLoaderOptions = {};
  const include = globList(options.include);
  const exclude = globList(options.exclude);
  if (include && include.length > 0) loader.include = include;
  if (exclude && exclude.length > 0) loader.exclude = exclude;
  const preserveFileTracing = parseFileTracingMode(options.preserveFileTracing);
  if (preserveFileTracing !== undefined) loader.preserveFileTracing = preserveFileTracing;
  return loader;
}

function observationsWanted(options: WithStructOptions): boolean {
  if (options.observations === false) return false;
  return !observationsSwitchedOff(process.env.STRUCT_OBSERVATIONS);
}

/**
 * The version of the Next.js that is building this app, or undefined. `next build apps/site`
 * runs from another working directory, and Next may be installed only in the app, so the running
 * `next` executable decides first (its package is the one building); then the working directory.
 */
export function nextVersion(argv1: string | undefined = process.argv[1], cwd: string = process.cwd()): string | undefined {
  for (const from of [argv1 !== undefined && argv1 !== "" ? argv1 : undefined, path.join(cwd, "package.json")]) {
    if (from === undefined) continue;
    try {
      const manifest = createRequire(from)("next/package.json") as { version?: unknown };
      if (typeof manifest.version === "string") return manifest.version;
    } catch {
      // Try the next place.
    }
  }
  return undefined;
}

type WebpackFunction = (config: unknown, context: unknown) => unknown;

/** Marks the `webpack` hook `withStruct` installed, so wrapping a config twice adds nothing. */
const STRUCT_WEBPACK = Symbol.for("@struct-ai/sdk.withStruct.webpack");

function hasStructWebpack(value: unknown): boolean {
  return typeof value === "function" && (value as unknown as Record<symbol, unknown>)[STRUCT_WEBPACK] === true;
}

/** Wraps the app's `webpack` hook (if any) to add the guard rule to the Node server compilation. */
function withWebpackRule(original: unknown, loader: ObservationsLoaderOptions): WebpackFunction {
  const warned = new Set<string>();
  const structWebpack = function (this: unknown, config: unknown, context: unknown): unknown {
    const result = typeof original === "function" ? (original as WebpackFunction).call(this, config, context) : config;
    try {
      const build = (context ?? {}) as Partial<WebpackBuildContext>;
      const decision = observationsWebpackRule(
        { isServer: build.isServer === true, nextRuntime: build.nextRuntime },
        loader
      );
      if (!decision.apply) {
        if (decision.refused && !warned.has(decision.reason)) {
          warned.add(decision.reason);
          warn(`Observations guards left out: ${decision.reason}.`);
        }
        return result;
      }
      const target = (result ?? config) as { module?: { rules?: unknown[] } };
      if (target && typeof target === "object") {
        target.module ??= {};
        target.module.rules ??= [];
        if (Array.isArray(target.module.rules)) target.module.rules.push(decision.rule);
      }
    } catch {
      // Fixed text: rendering the caught value can throw too.
      warn("could not add the Observations guard rule; building without guards.");
    }
    return result;
  };
  Object.defineProperty(structWebpack, STRUCT_WEBPACK, { value: true });
  return structWebpack;
}

/** The config with the guard rules for webpack and Turbopack, or unchanged. */
function applyObservations(config: Record<string, unknown>, options: WithStructOptions): Record<string, unknown> {
  if (!observationsWanted(options) || hasStructWebpack(config.webpack)) return config;
  const loader = loaderOptions(options);
  const next: Record<string, unknown> = { ...config, webpack: withWebpackRule(config.webpack, loader) };
  const version = nextVersion();
  const turbopack = config.turbopack;
  if (version !== undefined && (turbopack === undefined || isPlainConfig(turbopack))) {
    const decision = observationsTurbopackRules(version, loader);
    if (decision.apply) {
      const current = (turbopack ?? {}) as Record<string, unknown>;
      const rules = current.rules;
      next.turbopack = {
        ...current,
        rules: mergeTurbopackRules(isPlainConfig(rules) ? rules : undefined, decision.rule),
      };
    } else if (decision.refused && process.env.TURBOPACK) {
      // Only when this build runs Turbopack: a webpack build gets its guards from the rule above.
      warn(`Observations guards left out: ${decision.reason}.`);
    }
  } else if (version === undefined && process.env.TURBOPACK) {
    warn("Observations guards left out: the Next.js building this app could not be found.");
  }
  return next;
}

/** The package names in `value` when it is a list, else none. */
function packageNames(value: unknown): string[] {
  return Array.isArray(value) ? value.filter((name): name is string => typeof name === "string") : [];
}

/**
 * Packages the app has Next.js compile into the bundle: `transpilePackages` and
 * `experimental.optimizePackageImports`. Next.js refuses a package in one of these and in
 * `serverExternalPackages` too, so `withStruct` leaves such a package where the app put it.
 */
function bundledPackages(config: Record<string, unknown>): Set<string> {
  const experimental = config.experimental;
  return new Set([
    ...packageNames(config.transpilePackages),
    ...(isPlainConfig(experimental) ? packageNames(experimental.optimizePackageImports) : []),
  ]);
}

/** The config with Struct's packages in `serverExternalPackages`, the flush marker in `env`
 * and the Observations guard rules, or the config unchanged. */
function applyStruct<C>(config: C, options: WithStructOptions = {}): C {
  try {
    if (!isPlainConfig(config)) {
      warn("expected a Next.js config object; leaving the config unchanged.");
      return config;
    }
    const current = config.serverExternalPackages;
    if (current !== undefined && !(Array.isArray(current) && current.every((name) => typeof name === "string"))) {
      warn("serverExternalPackages is not a list of package names; leaving the config unchanged.");
      return config;
    }
    const env = config.env;
    if (env !== undefined && !isPlainConfig(env)) {
      warn("env is not an object; leaving the config unchanged.");
      return config;
    }
    const existing = (current ?? []) as string[];
    const bundled = bundledPackages(config);
    const absent = STRUCT_SERVER_EXTERNAL_PACKAGES.filter((name) => !existing.includes(name));
    const skipped = absent.filter((name) => bundled.has(name));
    if (skipped.length > 0) {
      warn(
        `left ${skipped.join(", ")} out of serverExternalPackages: the config also lists ` +
          "them in transpilePackages or experimental.optimizePackageImports, which Next.js " +
          "doesn't allow together. Struct may not trace calls through them."
      );
    }
    const missing = absent.filter((name) => !bundled.has(name));
    const marked = env?.[NEXT_FLUSH_MARKER_KEY] === NEXT_FLUSH_MARKER_VALUE;
    const base =
      missing.length === 0 && marked
        ? config
        : {
            ...config,
            serverExternalPackages: [...existing, ...missing],
            env: { ...env, [NEXT_FLUSH_MARKER_KEY]: NEXT_FLUSH_MARKER_VALUE },
          };
    if (config.webpack !== undefined && typeof config.webpack !== "function") {
      warn("webpack is not a function; building without Observations guards.");
      return base as C;
    }
    return applyObservations(base, options) as C;
  } catch {
    // Fixed text: rendering the caught value can throw too (an object with no prototype).
    warn("could not update the config; leaving it unchanged.");
    return config;
  }
}

/**
 * Wrap a Next.js config so the Struct SDK and the AI libraries it instruments load outside the
 * server bundle.
 *
 * ```ts
 * // next.config.ts
 * import { withStruct } from "@struct-ai/sdk/next";
 * export default withStruct({ reactStrictMode: true });
 * ```
 *
 * Takes a config object or a config function (sync or async), and returns the same kind.
 * Adds `@struct-ai/sdk`, `openai`, `@anthropic-ai/sdk` and `@langchain/core` to
 * `serverExternalPackages` after the app's own entries, and `STRUCT_NEXT_FLUSH: "1"` to `env`
 * for `enableRequestFlush()`; applying it twice changes nothing. A package the app lists in
 * `transpilePackages` or `experimental.optimizePackageImports` is left out, with a warning,
 * because Next.js refuses it in both.
 * Needs Next.js 15 or later, where `serverExternalPackages` is stable.
 *
 * It also compiles a dormant Observations guard into each named function of the app's own server
 * code, through a webpack rule and (Next.js 16 and later) Turbopack rules limited to the Node
 * server compilation. Pass `{ observations: false }` to build without them, or `include` and
 * `exclude` globs to narrow them. Applying `withStruct` twice keeps the existing guard rules.
 */
export function withStruct<C>(nextConfig: C, options: WithStructOptions = {}): C {
  if (typeof nextConfig === "function") {
    const original = nextConfig as unknown as (...args: unknown[]) => unknown;
    const wrapped = function (this: unknown, ...args: unknown[]): unknown {
      // The app's own config function may throw or reject; that stays the app's error.
      const result = original.apply(this, args);
      // Read the app's `then` once, as `await` does: a getter may answer only the first read.
      let then: unknown;
      try {
        then =
          result !== null && (typeof result === "object" || typeof result === "function")
            ? (result as { then?: unknown }).then
            : undefined;
      } catch {
        warn("could not read the config function's result; leaving it unchanged.");
        return result;
      }
      if (typeof then === "function") {
        const thenMethod = then as (onFulfilled: (value: unknown) => void, onRejected: (reason: unknown) => void) => unknown;
        // As `await` does: call `then` in a later microtask, and adopt what it settles with
        // first (it may be another promise).
        return Promise.resolve()
          .then(
            () =>
              new Promise<unknown>((resolve, reject) => {
                thenMethod.call(result, resolve, reject);
              })
          )
          .then((config) => applyStruct(config, options));
      }
      return applyStruct(result, options);
    };
    return wrapped as unknown as C;
  }
  return applyStruct(nextConfig, options);
}
