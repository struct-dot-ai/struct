/**
 * Single process-wide state registry on `globalThis`, shared across ESM and
 * CommonJS copies of `@struct-ai/sdk`.
 *
 * Keeps zero imports so minimal-graph entries (`@struct-ai/sdk/observations`,
 * `@struct-ai/sdk/next`, `@struct-ai/sdk/register`) and the primordial-safe
 * Observations runtime can share it without pulling in providers,
 * instrumentations, or replaceable globals.
 *
 * External / cross-bundle compiled-code seams remain on their own symbols:
 * - `Symbol.for("struct.observations.runtime/1")` (transformed user modules)
 * - `Symbol.for("struct.observations.load-hook/1")` (load-time hook status)
 */
const savedCreate = Object.create;
const savedDefineProperty = Object.defineProperty;

export const STRUCT_STATE_KEY = Symbol.for("@struct-ai/sdk.state/1");

const OBSERVATIONS_RUNTIME_KEY = Symbol.for("struct.observations.runtime/1");
const REGISTRY_OBSERVATIONS_SLOT = Symbol.for("@struct-ai/sdk.observations.state/1");

export interface StructObservationsGlobalState {
  health?: unknown;
  stream?: string;
  counters?: { epoch: number; token: number };
  reactions?: { outstanding: number; capped: number };
  compressions?: { batches: number; bytes: number };
  inflate?: { busy: boolean };
  unchangedFiles?: { files: unknown[]; dropped: number };
}

export interface StructIntegrationsGlobalState {
  generation: number;
  openai?: unknown;
  anthropic?: unknown;
  langchain?: { sdk: unknown; handler: unknown };
  vercelAi?: { entry: unknown; sdk: unknown; lazySdk?: { value: unknown } };
  seenCopies?: Record<string, unknown>;
  langchainGenerators?: WeakMap<object, { return?: (...a: unknown[]) => unknown }>;
}

export interface StructAutoInstrumentActive {
  sdk: unknown;
  enabled: ReadonlySet<string>;
}

export interface StructAutoInstrumentState {
  active: StructAutoInstrumentActive | undefined;
  generation: number;
}

export interface StructGlobalState {
  flushables?: Map<unknown, unknown>;
  requestFlush?: boolean;
  requestFlushScheduled?: WeakSet<object>;
  contentCaptureNoticeLogged?: boolean;
  consoleLogs?: {
    internal: import("node:async_hooks").AsyncLocalStorage<boolean>;
    claims: Set<{ provider: object }>;
    binding?: { provider: object; application: boolean; restore(): void };
  };
  contextStorage?: unknown;
  register?: { active: boolean; esmHook: boolean };
  /** When Struct last answered an export, on the monotonic clock (`last-send.ts`). */
  answeredAt?: number;
  /** How long `struct.shutdown()` took to send everything, or to give up. */
  shutdownMs?: number;
  nodeStart?: {
    sdk: unknown;
    version: string;
    exporters: object[];
    batches?: Pick<typeof import("./preload-batches.js"), "BatchSpanProcessor" | "BatchLogRecordProcessor">;
    closeExportAttempts: (exporter: object) => boolean;
    shutdown: (timeoutMs: number) => Promise<void>;
  };
  autoInstrument?: StructAutoInstrumentState;
  onEsmModule?: (target: string, ns: unknown) => void;
  cjsHookInstalled?: boolean;
  esmHookInstalled?: boolean;
  integrations?: StructIntegrationsGlobalState;
  observations?: StructObservationsGlobalState;
}

/** Only an explicit combined preload can supply an SDK to both module formats. */
export function peekNodeStart(): StructGlobalState["nodeStart"] {
  try {
    const owner = peekGlobalState()?.nodeStart;
    if (!owner) return undefined;
    // Snapshot under the same guard as the lookup. A throwing field on a
    // malformed registry must not break an ordinary SDK import or shutdown.
    const { sdk, version, exporters, closeExportAttempts, shutdown } = owner;
    if (
      !sdk || typeof sdk !== "object" || typeof version !== "string" ||
      !Array.isArray(exporters) || typeof closeExportAttempts !== "function" ||
      typeof shutdown !== "function"
    ) return undefined;
    return { sdk, version, exporters, closeExportAttempts, shutdown, batches: owner.batches };
  } catch {
    return undefined;
  }
}

let fallbackState: StructGlobalState | undefined;
let fallbackObservations: StructObservationsGlobalState | undefined;
let fallbackIntegrations: StructIntegrationsGlobalState | undefined;

/** Reads the shared state object without allocating it if absent or malformed. Never throws. */
export function peekGlobalState(): StructGlobalState | undefined {
  try {
    const current = (globalThis as unknown as Record<symbol, unknown>)[STRUCT_STATE_KEY];
    if (current !== null && typeof current === "object") return current as StructGlobalState;
  } catch {
    /* hostile globalThis getter — fall through to module-local fallback */
  }
  return fallbackState;
}

/**
 * Returns the process-wide shared state object, creating it if absent or malformed.
 * Degrades to a module-local fallback if `globalThis` is frozen or rejects property writes.
 */
export function getGlobalState(): StructGlobalState {
  try {
    const current = (globalThis as unknown as Record<symbol, unknown>)[STRUCT_STATE_KEY];
    if (current !== null && typeof current === "object") return current as StructGlobalState;
    const fresh = savedCreate(null) as StructGlobalState;
    savedDefineProperty(globalThis, STRUCT_STATE_KEY, {
      __proto__: null,
      value: fresh,
      configurable: true,
      enumerable: false,
      writable: true,
    } as PropertyDescriptor);
    return fresh;
  } catch {
    if (fallbackState === undefined) {
      fallbackState = savedCreate(null) as StructGlobalState;
    }
    return fallbackState;
  }
}

/**
 * Returns the genuinely process-shared Observations namespace, preferring
 * `globalThis[STRUCT_STATE_KEY].observations` and falling back to a
 * non-enumerable slot directly on the shared `struct.observations.runtime/1`
 * guard registry (never adding another `globalThis` symbol) when the state root
 * was frozen before `observations` existed. Returns `undefined` if neither can
 * hold a writable shared namespace across ESM and CommonJS copies.
 */
export function getSharedObservationsState(): StructObservationsGlobalState | undefined {
  try {
    let root = (globalThis as unknown as Record<symbol, unknown>)[STRUCT_STATE_KEY];
    if (root === null || typeof root !== "object") {
      root = savedCreate(null) as StructGlobalState;
      savedDefineProperty(globalThis, STRUCT_STATE_KEY, {
        __proto__: null,
        value: root,
        configurable: true,
        enumerable: false,
        writable: true,
      } as PropertyDescriptor);
    }
    const state = root as StructGlobalState;
    const current = state.observations;
    if (current !== null && typeof current === "object") return current;
    const fresh = savedCreate(null) as StructObservationsGlobalState;
    savedDefineProperty(state, "observations", {
      __proto__: null,
      value: fresh,
      configurable: true,
      enumerable: true,
      writable: true,
    } as PropertyDescriptor);
    return fresh;
  } catch {
    /* frozen or hostile state root — fall through to shared guard registry */
  }
  try {
    const registry = (globalThis as unknown as Record<symbol, unknown>)[OBSERVATIONS_RUNTIME_KEY];
    if (registry !== null && typeof registry === "object") {
      const slot = (registry as Record<symbol, unknown>)[REGISTRY_OBSERVATIONS_SLOT];
      if (slot !== null && typeof slot === "object") {
        return slot as StructObservationsGlobalState;
      }
      const fresh = savedCreate(null) as StructObservationsGlobalState;
      savedDefineProperty(registry, REGISTRY_OBSERVATIONS_SLOT, {
        __proto__: null,
        value: fresh,
        configurable: true,
        enumerable: false,
        writable: true,
      } as PropertyDescriptor);
      return fresh;
    }
  } catch {
    /* guard registry absent or frozen */
  }
  return undefined;
}

/** Returns the Observations sub-namespace inside the shared state object. Never throws. */
export function getObservationsState(): StructObservationsGlobalState {
  const shared = getSharedObservationsState();
  if (shared !== undefined) return shared;
  if (fallbackObservations === undefined) {
    fallbackObservations = savedCreate(null) as StructObservationsGlobalState;
  }
  return fallbackObservations;
}

/** Returns the Integrations sub-namespace inside the shared state object. Never throws. */
export function getIntegrationsState(): StructIntegrationsGlobalState {
  try {
    const state = getGlobalState();
    const current = state.integrations;
    if (current !== null && typeof current === "object" && typeof current.generation === "number") {
      return current;
    }
    const fresh = savedCreate(null) as StructIntegrationsGlobalState;
    fresh.generation = 0;
    savedDefineProperty(state, "integrations", {
      __proto__: null,
      value: fresh,
      configurable: true,
      enumerable: true,
      writable: true,
    } as PropertyDescriptor);
    return fresh;
  } catch {
    if (fallbackIntegrations === undefined) {
      fallbackIntegrations = savedCreate(null) as StructIntegrationsGlobalState;
      fallbackIntegrations.generation = 0;
    }
    return fallbackIntegrations;
  }
}
