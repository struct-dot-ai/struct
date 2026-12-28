import * as nodeModule from "node:module";
import * as path from "node:path";

import type { AiInstrumentationsConfig, StructSDK } from "../core.js";
import {
  getGlobalState,
  getIntegrationsState,
  peekGlobalState,
  type StructAutoInstrumentActive,
  type StructAutoInstrumentState,
} from "../global-state.js";
import * as anthropicIntegration from "./anthropic.js";
import * as langchainIntegration from "./langchain.js";
import { loadCopies, loadOptionalCopies } from "./load.js";
import * as openaiIntegration from "./openai.js";
import * as vercelAiIntegration from "./vercel-ai.js";

export const DISABLED_INSTRUMENTATIONS_ENV = "STRUCT_DISABLED_INSTRUMENTATIONS";

export type IntegrationName = "openai" | "anthropic" | "langchain" | "vercel-ai";

const ALL_INTEGRATIONS: readonly IntegrationName[] = [
  "openai",
  "anthropic",
  "langchain",
  "vercel-ai",
];

const ENV_ALIASES: Readonly<Record<string, IntegrationName>> = {
  openai: "openai",
  anthropic: "anthropic",
  langchain: "langchain",
  "vercel-ai": "vercel-ai",
  vercelai: "vercel-ai",
  vercel_ai: "vercel-ai",
  ai: "vercel-ai",
  "ai-sdk": "vercel-ai",
};

type TargetKey =
  | "openai"
  | "anthropic"
  | "langchain:callbacks"
  | "langchain:chat_models"
  | "langchain:stream"
  | "langchain:runnables";

const CJS_SPECIFIER_TARGETS: Readonly<Record<string, TargetKey>> = {
  openai: "openai",
  "openai/client": "openai",
  "@anthropic-ai/sdk": "anthropic",
  "@anthropic-ai/sdk/client": "anthropic",
  "@anthropic-ai/bedrock-sdk": "anthropic",
  "@anthropic-ai/vertex-sdk": "anthropic",
  "@langchain/core/callbacks/manager": "langchain:callbacks",
  "@langchain/core/language_models/chat_models": "langchain:chat_models",
  "@langchain/core/utils/stream": "langchain:stream",
  "@langchain/core/runnables": "langchain:runnables",
};

const PATH_TARGETS: ReadonlyArray<{ target: TargetKey; pattern: RegExp }> = [
  { target: "openai", pattern: /(?:^|\/)node_modules\/openai\/(?:dist\/)?(?:index|client)(?:\.m?c?js)?$/ },
  {
    target: "anthropic",
    pattern: /(?:^|\/)node_modules\/@anthropic-ai\/(?:sdk|bedrock-sdk|vertex-sdk)\/(?:dist\/)?(?:index|client)(?:\.m?c?js)?$/,
  },
  {
    target: "langchain:callbacks",
    pattern: /(?:^|\/)node_modules\/@langchain\/core\/(?:dist\/)?callbacks\/manager(?:\.m?c?js)?$/,
  },
  {
    target: "langchain:chat_models",
    pattern: /(?:^|\/)node_modules\/@langchain\/core\/(?:dist\/)?language_models\/chat_models(?:\.m?c?js)?$/,
  },
  {
    target: "langchain:stream",
    pattern: /(?:^|\/)node_modules\/@langchain\/core\/(?:dist\/)?utils\/stream(?:\.m?c?js)?$/,
  },
  {
    target: "langchain:runnables",
    pattern: /(?:^|\/)node_modules\/@langchain\/core\/(?:dist\/)?runnables\/(?:index|base)(?:\.m?c?js)?$/,
  },
];

const ORIG_PARAM = "__struct_orig=1";
const STATE_SYMBOL_NAME = "@struct-ai/sdk.state/1";
const DEFAULT_EXPORT_RE = /\bexport\s+(?:default\b|\{[^}]*\bas\s+default\b)/;
const decoder = new TextDecoder();

export const patchedIntegrations = new Set<string>();

export function resetPatchedIntegrations(): void {
  patchedIntegrations.clear();
}

function integrationForTarget(target: TargetKey): IntegrationName {
  if (target === "openai") return "openai";
  if (target === "anthropic") return "anthropic";
  return "langchain";
}

function matchTargetPath(filePathOrUrl: string): TargetKey | undefined {
  const normalized = filePathOrUrl.replace(/\\/g, "/");
  for (const entry of PATH_TARGETS) {
    if (entry.pattern.test(normalized)) return entry.target;
  }
  return undefined;
}

function safeReadBool(obj: object, key: keyof AiInstrumentationsConfig): boolean | undefined {
  try {
    const val = (obj as Record<string, unknown>)[key];
    return typeof val === "boolean" ? val : undefined;
  } catch {
    return undefined;
  }
}

/**
 * Resolves which AI-library integrations are enabled given `InitOptions.instrumentations`
 * and `STRUCT_DISABLED_INSTRUMENTATIONS` (comma-separated, supporting `*`).
 * Isolates throwing getters on `config` so hostile option objects never reject.
 */
export function resolveEnabledIntegrations(
  config?: false | AiInstrumentationsConfig,
  envValue: string | undefined = process.env[DISABLED_INSTRUMENTATIONS_ENV]
): Set<IntegrationName> {
  if (config === false) return new Set();
  const isObj = config !== null && typeof config === "object";
  if (isObj && safeReadBool(config, "enabled") === false) return new Set();

  const enabled = new Set<IntegrationName>(ALL_INTEGRATIONS);

  if (typeof envValue === "string" && envValue.trim() !== "") {
    for (const raw of envValue.split(",")) {
      const token = raw.trim().toLowerCase();
      if (!token) continue;
      if (token === "*") return new Set();
      const canonical = ENV_ALIASES[token];
      if (canonical !== undefined) enabled.delete(canonical);
    }
  }

  if (isObj) {
    if (safeReadBool(config, "openai") === false) enabled.delete("openai");
    if (safeReadBool(config, "anthropic") === false) enabled.delete("anthropic");
    if (safeReadBool(config, "langchain") === false) enabled.delete("langchain");
    if (safeReadBool(config, "vercelAi") === false || safeReadBool(config, "ai") === false) {
      enabled.delete("vercel-ai");
    }
  }

  return enabled;
}

function applyTarget(
  sdk: StructSDK,
  enabled: ReadonlySet<string>,
  target: TargetKey,
  mod: unknown
): void {
  const integration = integrationForTarget(target);
  if (!enabled.has(integration)) return;
  try {
    let didPatch = false;
    switch (target) {
      case "openai":
        didPatch = openaiIntegration.patchCopy(sdk, mod);
        break;
      case "anthropic":
        didPatch = anthropicIntegration.patchCopy(sdk, mod);
        break;
      case "langchain:callbacks":
        didPatch = langchainIntegration.patchCallbacksCopy(sdk, mod);
        break;
      case "langchain:chat_models":
        didPatch = langchainIntegration.patchChatModelsCopy(sdk, mod);
        break;
      case "langchain:stream":
        didPatch = langchainIntegration.patchStreamCopy(sdk, mod);
        break;
      case "langchain:runnables":
        didPatch = langchainIntegration.patchRunnablesCopy(sdk, mod);
        break;
    }
    if (didPatch) patchedIntegrations.add(integration);
  } catch (err) {
    try {
      sdk.getInternalLogger().debug(`Failed to instrument ${integration}`, err);
    } catch {
      /* never propagate logging faults */
    }
  }
}

function getAutoInstrumentBox(): StructAutoInstrumentState | undefined {
  try {
    const box = peekGlobalState()?.autoInstrument;
    if (box !== undefined && box !== null && typeof box === "object" && "active" in box) {
      return box;
    }
  } catch {
    /* hostile getter */
  }
  return undefined;
}

function ensureAutoInstrumentBox(): StructAutoInstrumentState | undefined {
  const existing = getAutoInstrumentBox();
  if (existing !== undefined) return existing;
  try {
    const state = getGlobalState();
    const fresh: StructAutoInstrumentState = { active: undefined, generation: 0 };
    state.autoInstrument = fresh;
    return fresh;
  } catch {
    return undefined;
  }
}

function getActiveAutoInstrument(): StructAutoInstrumentActive | undefined {
  try {
    return getAutoInstrumentBox()?.active;
  } catch {
    return undefined;
  }
}

function bumpAutoInstrumentGeneration(box: StructAutoInstrumentState | undefined): number {
  let gen = 0;
  if (box !== undefined) {
    try {
      box.generation += 1;
      gen = box.generation;
    } catch {
      /* frozen box */
    }
  }
  try {
    const ints = getIntegrationsState();
    ints.generation += 1;
    if (gen === 0) gen = ints.generation;
  } catch {
    /* frozen integrations namespace — dispatch box generation still fences async fallbacks */
  }
  return gen;
}

function handleModuleLoaded(target: TargetKey, mod: unknown): void {
  const active = getActiveAutoInstrument();
  if (active === undefined) return;
  applyTarget(active.sdk as StructSDK, active.enabled, target, mod);
}

interface NodeModuleInternal {
  _cache?: Record<string, { filename?: string; exports?: unknown } | undefined>;
  _load?: (request: string, parent: { filename?: string } | undefined, isMain: boolean) => unknown;
  _resolveFilename?: (request: string, parent: { filename?: string } | undefined, isMain: boolean) => string;
}

function getModuleInternal(): NodeModuleInternal {
  return (nodeModule as unknown as { Module?: NodeModuleInternal }).Module ?? (nodeModule as unknown as NodeModuleInternal);
}

/**
 * Inspect already-loaded CommonJS modules in `Module._cache` without loading
 * any new module, patching any enabled AI libraries already present in memory.
 */
function patchAlreadyLoadedCjs(sdk: StructSDK, enabled: ReadonlySet<IntegrationName>): void {
  try {
    const cache = getModuleInternal()._cache;
    if (!cache || typeof cache !== "object") return;
    for (const mod of Object.values(cache)) {
      const filename = mod?.filename;
      if (typeof filename !== "string" || !filename.includes("node_modules")) continue;
      const target = matchTargetPath(filename);
      if (target !== undefined) {
        applyTarget(sdk, enabled, target, mod?.exports);
      }
    }
  } catch (err) {
    try {
      sdk.getInternalLogger().debug("Failed to inspect already-loaded CJS modules", err);
    } catch {
      /* never propagate */
    }
  }
}

function mayMatchTargetCjs(request: string, parent: { filename?: string } | undefined): boolean {
  if (
    request === "openai" ||
    request.startsWith("openai/") ||
    request.startsWith("@anthropic-ai/") ||
    request.startsWith("@langchain/core") ||
    request.includes("node_modules")
  ) {
    return true;
  }
  if (request.startsWith(".") && typeof parent?.filename === "string") {
    const parentFile = parent.filename.replace(/\\/g, "/");
    return (
      parentFile.includes("/node_modules/openai/") ||
      parentFile.includes("/node_modules/@anthropic-ai/") ||
      parentFile.includes("/node_modules/@langchain/core/")
    );
  }
  return false;
}

function resolveCjsTarget(
  request: string,
  parent: { filename?: string } | undefined,
  isMain: boolean,
  mod: NodeModuleInternal
): TargetKey | undefined {
  if (!mayMatchTargetCjs(request, parent)) return undefined;
  const direct = CJS_SPECIFIER_TARGETS[request];
  if (direct !== undefined) return direct;
  const fromPath = matchTargetPath(request);
  if (fromPath !== undefined) return fromPath;
  if (request.startsWith(".") && typeof parent?.filename === "string") {
    const resolved = path.resolve(path.dirname(parent.filename), request);
    const matched = matchTargetPath(resolved);
    if (matched !== undefined) return matched;
  }
  if (typeof mod._resolveFilename === "function") {
    try {
      const resolvedFilename = mod._resolveFilename(request, parent, isMain);
      if (typeof resolvedFilename === "string") {
        return matchTargetPath(resolvedFilename);
      }
    } catch {
      /* resolution failed — ignore */
    }
  }
  return undefined;
}

function ensureCjsHook(sdk: StructSDK): void {
  const state = getGlobalState();
  if (state.cjsHookInstalled) return;
  const mod = getModuleInternal();
  const originalLoad = mod._load;
  if (typeof originalLoad !== "function") return;
  try {
    state.cjsHookInstalled = true;
  } catch {
    /* frozen shared root — cannot record hook state */
    return;
  }
  try {
    mod._load = function structLazyLoad(
      this: unknown,
      request: string,
      parent: { filename?: string } | undefined,
      isMain: boolean
    ): unknown {
      const exports = (originalLoad as Function).apply(this, arguments) as unknown;
      if (typeof request === "string") {
        try {
          const target = resolveCjsTarget(request, parent, isMain, mod);
          if (target !== undefined) handleModuleLoaded(target, exports);
        } catch {
          /* never break host require() */
        }
      }
      return exports;
    };
  } catch (err) {
    try {
      state.cjsHookInstalled = false;
    } catch {
      /* ignore */
    }
    try {
      sdk.getInternalLogger().debug("Failed to install CJS lazy instrumentation hook", err);
    } catch {
      /* never propagate */
    }
  }
}

function sourceToString(source: unknown): string | undefined {
  if (typeof source === "string") return source;
  if (ArrayBuffer.isView(source)) {
    return decoder.decode(new Uint8Array(source.buffer, source.byteOffset, source.byteLength));
  }
  if (source instanceof ArrayBuffer) {
    return decoder.decode(new Uint8Array(source));
  }
  return undefined;
}

function hasDefaultExport(source: unknown): boolean {
  const text = sourceToString(source);
  return text !== undefined && DEFAULT_EXPORT_RE.test(text);
}

type RegisterHooksFn = (hooks: {
  resolve?: (
    specifier: string,
    context: Record<string, unknown>,
    nextResolve: (specifier: string, context?: Record<string, unknown>) => { url: string; [key: string]: unknown }
  ) => { url: string; [key: string]: unknown };
  load?: (
    url: string,
    context: Record<string, unknown>,
    nextLoad: (url: string, context?: Record<string, unknown>) => { format?: string | null; source?: unknown; shortCircuit?: boolean }
  ) => { format?: string | null; source?: unknown; shortCircuit?: boolean };
}) => unknown;

/**
 * Installs the synchronous ESM lazy load hook via `module.registerHooks()`.
 * Returns `true` when synchronous hooks are installed and active, or `false`
 * on Node versions without `module.registerHooks()` (e.g. Node 18.19 / 20.x)
 * or when registration fails.
 */
function ensureEsmHook(sdk: StructSDK, registerHooksOverride?: RegisterHooksFn | null): boolean {
  const state = getGlobalState();
  // Refresh the callback to the latest SDK copy's handler when the root is writable;
  // if the root is frozen after an earlier init, the existing callback already reads
  // the mutable autoInstrument dispatch box, so continue without aborting autoInstrument().
  try {
    state.onEsmModule = (target: string, ns: unknown) => {
      handleModuleLoaded(target as TargetKey, ns);
    };
  } catch {
    /* frozen shared root — preserve existing callback */
  }
  if (state.esmHookInstalled && registerHooksOverride === undefined) return true;
  const registerHooks =
    registerHooksOverride === undefined
      ? (nodeModule as unknown as { registerHooks?: RegisterHooksFn }).registerHooks
      : registerHooksOverride ?? undefined;
  if (typeof registerHooks !== "function") return false;
  try {
    state.esmHookInstalled = true;
  } catch {
    return false;
  }
  try {
    registerHooks({
      resolve(specifier, context, nextResolve) {
        let origBase: string | undefined;
        try {
          if (typeof specifier === "string" && specifier.endsWith(`?${ORIG_PARAM}`)) {
            origBase = specifier.slice(0, -(ORIG_PARAM.length + 1));
          }
        } catch {
          origBase = undefined;
        }
        if (origBase !== undefined) {
          const resolved = nextResolve(origBase, context);
          return { ...resolved, url: `${resolved.url}?${ORIG_PARAM}` };
        }
        return nextResolve(specifier, context);
      },
      load(url, context, nextLoad) {
        let origBase: string | undefined;
        let target: TargetKey | undefined;
        try {
          if (typeof url === "string") {
            if (url.endsWith(`?${ORIG_PARAM}`)) {
              origBase = url.slice(0, -(ORIG_PARAM.length + 1));
            } else if (url.includes("/node_modules/")) {
              const matched = matchTargetPath(url);
              if (matched !== undefined) {
                const active = getActiveAutoInstrument();
                if (active !== undefined && active.enabled.has(integrationForTarget(matched))) {
                  target = matched;
                }
              }
            }
          }
        } catch {
          origBase = undefined;
          target = undefined;
        }
        if (origBase !== undefined) {
          return nextLoad(origBase, context);
        }
        if (target === undefined) {
          return nextLoad(url, context);
        }
        const orig = nextLoad(url, context);
        try {
          if (orig.format !== "module") return orig;
          const origSpec = JSON.stringify(`${url}?${ORIG_PARAM}`);
          const lines = [
            `import * as __struct_ns from ${origSpec};`,
            `try { globalThis[Symbol.for(${JSON.stringify(STATE_SYMBOL_NAME)})]?.onEsmModule?.(${JSON.stringify(target)}, __struct_ns); } catch {}`,
            `export * from ${origSpec};`,
          ];
          if (hasDefaultExport(orig.source)) {
            lines.push("export default __struct_ns.default;");
          }
          return { format: "module", source: lines.join("\n"), shortCircuit: true };
        } catch {
          return orig;
        }
      },
    });
    return true;
  } catch (err) {
    state.esmHookInstalled = false;
    try {
      sdk.getInternalLogger().debug("Failed to install ESM lazy instrumentation hook", err);
    } catch {
      /* never propagate */
    }
    return false;
  }
}

function isOwnerStillCurrent(sdk: StructSDK, name: IntegrationName, gen: number): boolean {
  try {
    const box = getAutoInstrumentBox();
    if (box === undefined || box.generation !== gen) return false;
    return box.active?.sdk === sdk && box.active.enabled.has(name);
  } catch {
    return false;
  }
}

/**
 * Fallback for advertised Node versions without `module.registerHooks()` (Node 18.19 / 20.x):
 * loads enabled peers asynchronously and fences ownership/generation AFTER each await and
 * BEFORE publishing any patch context, so an intervening shutdown or opt-out can never be undone.
 */
async function fallbackPatchEsm(
  sdk: StructSDK,
  enabled: ReadonlySet<IntegrationName>,
  gen: number
): Promise<void> {
  if (enabled.has("anthropic") && isOwnerStillCurrent(sdk, "anthropic", gen)) {
    try {
      const copies = await loadCopies("@anthropic-ai/sdk");
      const companions = [
        ...(await loadOptionalCopies("@anthropic-ai/bedrock-sdk").catch(() => [])),
        ...(await loadOptionalCopies("@anthropic-ai/vertex-sdk").catch(() => [])),
      ];
      if (isOwnerStillCurrent(sdk, "anthropic", gen)) {
        let patched = false;
        for (const mod of [...copies, ...companions]) {
          if (anthropicIntegration.patchCopy(sdk, mod)) patched = true;
        }
        if (patched) patchedIntegrations.add("anthropic");
      }
    } catch {
      /* optional peer not installed or failed to patch */
    }
  }

  if (enabled.has("openai") && isOwnerStillCurrent(sdk, "openai", gen)) {
    try {
      const copies = await loadCopies("openai");
      if (isOwnerStillCurrent(sdk, "openai", gen)) {
        let patched = false;
        for (const mod of copies) {
          if (openaiIntegration.patchCopy(sdk, mod)) patched = true;
        }
        if (patched) patchedIntegrations.add("openai");
      }
    } catch {
      /* optional peer not installed or failed to patch */
    }
  }

  if (enabled.has("langchain") && isOwnerStillCurrent(sdk, "langchain", gen)) {
    try {
      const callbacks = await loadCopies("@langchain/core/callbacks/manager");
      const chatModels = await loadCopies("@langchain/core/language_models/chat_models").catch(() => []);
      const streams = await loadCopies("@langchain/core/utils/stream").catch(() => []);
      const runnables = await loadCopies("@langchain/core/runnables").catch(() => []);
      if (isOwnerStillCurrent(sdk, "langchain", gen)) {
        let patched = false;
        for (const mod of callbacks) {
          if (langchainIntegration.patchCallbacksCopy(sdk, mod)) patched = true;
        }
        for (const mod of chatModels) {
          if (langchainIntegration.patchChatModelsCopy(sdk, mod)) patched = true;
        }
        for (const mod of streams) {
          if (langchainIntegration.patchStreamCopy(sdk, mod)) patched = true;
        }
        for (const mod of runnables) {
          if (langchainIntegration.patchRunnablesCopy(sdk, mod)) patched = true;
        }
        if (patched) patchedIntegrations.add("langchain");
      }
    } catch {
      /* optional peer not installed or failed to patch */
    }
  }
}

function deactivateIntegration(name: IntegrationName, owner?: StructSDK): void {
  try {
    switch (name) {
      case "openai":
        openaiIntegration.deactivate(owner);
        break;
      case "anthropic":
        anthropicIntegration.deactivate(owner);
        break;
      case "langchain":
        langchainIntegration.deactivate(owner);
        break;
      case "vercel-ai":
        vercelAiIntegration.deactivate(owner);
        break;
    }
  } catch {
    /* never propagate teardown faults */
  }
}

/**
 * Configures lazy AI-library auto-instrumentation for `sdk`.
 *
 * Unused AI libraries are NOT eagerly imported at `init()` time on Node versions
 * with `module.registerHooks()` (Node 22.15+, 24+, 26+):
 * - Already-loaded CJS copies in `Module._cache` (and previously seen copies)
 *   are patched/rebound immediately without loading any new modules.
 * - Future `require()` and ESM `import` / `import()` loads of enabled AI libraries
 *   are intercepted lazily on load via `Module._load` and `module.registerHooks()`.
 * - On older advertised engines without `module.registerHooks()` (Node 18.19 / 20.x),
 *   enabled ESM libraries fall back to direct patching while still honoring opt-out.
 * - Vercel AI SDK (`ai` + `@ai-sdk/otel`) registers a lightweight lazy Proxy on
 *   `globalThis.AI_SDK_TELEMETRY_INTEGRATIONS` without importing either package
 *   until `ai` actually dispatches telemetry.
 *
 * Never rejects. Returns a `Promise<void>` to keep `struct.ready` backwards-compatible.
 */
export async function autoInstrument(
  sdk: StructSDK,
  config?: false | AiInstrumentationsConfig,
  options?: { _registerHooks?: RegisterHooksFn | null }
): Promise<void> {
  try {
    const enabled = resolveEnabledIntegrations(config);
    const box = ensureAutoInstrumentBox();
    const gen = bumpAutoInstrumentGeneration(box);

    // Opt-outs apply immediately and independently of any frozen shared state
    // so deactivation can never be skipped by generation or root write failures.
    for (const name of ALL_INTEGRATIONS) {
      if (!enabled.has(name)) {
        deactivateIntegration(name);
        patchedIntegrations.delete(name);
      }
    }

    if (enabled.size === 0) {
      if (box !== undefined) {
        try {
          box.active = undefined;
        } catch {
          /* frozen box */
        }
      }
      return;
    }

    if (box !== undefined) {
      try {
        box.active = { sdk, enabled };
      } catch {
        /* frozen box */
      }
    }

    // Rebind any copies previously seen in this process without loading anything new.
    if (enabled.has("openai")) {
      try {
        if (openaiIntegration.rebind(sdk)) patchedIntegrations.add("openai");
      } catch (err) {
        try { sdk.getInternalLogger().debug("Failed to rebind openai", err); } catch { /* ignore */ }
      }
    }
    if (enabled.has("anthropic")) {
      try {
        if (anthropicIntegration.rebind(sdk)) patchedIntegrations.add("anthropic");
      } catch (err) {
        try { sdk.getInternalLogger().debug("Failed to rebind anthropic", err); } catch { /* ignore */ }
      }
    }
    if (enabled.has("langchain")) {
      try {
        if (langchainIntegration.rebind(sdk)) patchedIntegrations.add("langchain");
      } catch (err) {
        try { sdk.getInternalLogger().debug("Failed to rebind langchain", err); } catch { /* ignore */ }
      }
    }

    // Patch any enabled AI libraries already loaded in the CJS cache.
    patchAlreadyLoadedCjs(sdk, enabled);

    // Install lazy module-load hooks for any enabled provider/framework libraries.
    const needsModuleHooks =
      enabled.has("openai") || enabled.has("anthropic") || enabled.has("langchain");
    let esmHookActive = true;
    if (needsModuleHooks) {
      ensureCjsHook(sdk);
      esmHookActive = ensureEsmHook(sdk, options?._registerHooks);
    }

    // Register Vercel AI SDK integration: synchronous lazy Proxy on Node >=22.12 (zero eager loads),
    // or fenced async fallback on Node 22.0–22.11 where `require(esm)` is disabled by default.
    if (enabled.has("vercel-ai")) {
      try {
        const registered = vercelAiIntegration.supportsSyncOtelLoad()
          ? vercelAiIntegration.registerLazy(sdk)
          : await vercelAiIntegration.registerAsyncFallback(sdk, () =>
              isOwnerStillCurrent(sdk, "vercel-ai", gen)
            );
        if (registered) patchedIntegrations.add("vercel-ai");
      } catch (err) {
        try { sdk.getInternalLogger().debug("Failed to instrument vercel-ai", err); } catch { /* ignore */ }
      }
    }

    // Preserve ESM instrumentation on older advertised Node versions without `module.registerHooks()`.
    if (needsModuleHooks && !esmHookActive) {
      await fallbackPatchEsm(sdk, enabled, gen);
    }
  } catch (err) {
    try {
      sdk.getInternalLogger().debug("autoInstrument failed", err);
    } catch {
      /* never propagate faults out of autoInstrument */
    }
  }
}

/**
 * Releases active auto-instrumentation state owned by `sdk` on shutdown.
 * Ownership-checked so shutting down an older SDK never disables a newer active SDK.
 */
export function releaseAutoInstrument(sdk: StructSDK): void {
  try {
    const box = getAutoInstrumentBox();
    if (box?.active?.sdk === sdk) {
      box.active = undefined;
      bumpAutoInstrumentGeneration(box);
    }
  } catch {
    /* frozen or hostile shared state — still deactivate integrations below */
  }
  for (const name of ALL_INTEGRATIONS) {
    deactivateIntegration(name, sdk);
  }
}
