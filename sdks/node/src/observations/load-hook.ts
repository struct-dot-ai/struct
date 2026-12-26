/**
 * The load-time entry for Observations on Node: a synchronous `module.registerHooks()`
 * load hook that applies the in-place guard transform to first-party modules as Node
 * loads them. `node --import @struct-ai/sdk/observations` installs it (see ./preload.ts).
 *
 * When the hook runs:
 * - Only Node 22.22.3+, 24.13.1+ and 26 install the hook. Anything else installs nothing and
 *   records why, so the runtime can emit a health condition saying the build-time
 *   transform is needed.
 * - `STRUCT_OBSERVATIONS=off` installs nothing.
 * - The hook installs only the transform: no providers, no instrumentations, no network.
 * - On Node 24 and 26 it runs the transform in a short-lived worker thread
 *   (./transform-thread.ts), so Babel never loads in the app's thread, and falls back to the
 *   app's thread when the worker can't be used. Node 22 transforms in the app's thread. Every
 *   path gives the same output and records the same diagnostics.
 * - It calls `nextLoad` first and transforms what the rest of the chain produced. Errors
 *   from `nextLoad` propagate unchanged; the hook's own failures are contained, and
 *   anything it can't or mustn't change passes through untouched.
 */
import { realpathSync } from 'node:fs';
import * as nodeModule from 'node:module';
import { fileURLToPath } from 'node:url';
import { isMainThread } from 'node:worker_threads';

import { loadTransformModule } from './load-local.js';
import type { LoadTransformRequest } from './load-transform.js';
import { observationsSwitchedOff } from './options.js';
import {
  createTransformThread,
  type TransformReply,
  type TransformThreadOptions,
} from './transform-thread.js';
import { isMarked } from './transform/marker.js';
import { pathExclusion } from './transform/path-exclusion.js';
import { safeMessage } from './transform/safe-message.js';
import { recordUnchangedFile } from './transform/unchanged-files.js';
import { registerUnguardedModule } from './transform/unguarded-modules.js';

/** `Symbol.for` key of the load-time hook's status on `globalThis`. */
export const LOAD_HOOK_STATUS_KEY = Symbol.for('struct.observations.load-hook/1');

/** Node release lines qualified for the load-time transform, with their first good release. */
const QUALIFIED_LINES: Readonly<Record<number, readonly [minor: number, patch: number]>> = {
  22: [22, 3],
  24: [13, 1],
  26: [0, 0],
};

export type LoadHookRefusal =
  | 'disabled'
  | 'worker_thread'
  | 'unsupported_node'
  | 'unavailable'
  | 'install_error';

export type LoadHookStatus =
  | {
      installed: true;
      nodeVersion: string;
      include: string[];
      exclude: string[];
    }
  | {
      installed: false;
      reason: LoadHookRefusal;
      nodeVersion: string;
      /** A sentence for the health condition and the startup log. */
      message: string;
    };

/** The status this process recorded, or null when no entry ran. */
export function loadHookStatus(): LoadHookStatus | null {
  const value = (globalThis as Record<symbol, unknown>)[LOAD_HOOK_STATUS_KEY];
  return value && typeof value === 'object' ? (value as LoadHookStatus) : null;
}

/**
 * Node lines whose load hook transforms in a worker thread. On 22 the hook transforms in the
 * app's thread: in the Node 22.22.3 measurement on the lab VM the young generation stayed at
 * 16 MiB, and the thread added startup cost without a measured memory benefit.
 */
const TRANSFORM_THREAD_LINES: ReadonlySet<number> = new Set([24, 26]);

/** True when the load hook should run the transform in a worker thread on this Node. */
export function usesTransformThread(version: string): boolean {
  const match = /^v?(\d+)\./.exec(version);
  return match !== null && TRANSFORM_THREAD_LINES.has(Number(match[1]));
}

/** True for Node 22.22.3+ on the 22 line, 24.13.1+ on the 24 line and for the 26 line. */
export function supportsLoadTimeTransform(version: string): boolean {
  const match = /^v?(\d+)\.(\d+)\.(\d+)/.exec(version);
  if (!match) return false;
  const [major, minor, patch] = [Number(match[1]), Number(match[2]), Number(match[3])];
  const first = QUALIFIED_LINES[major];
  if (!first) return false;
  return minor > first[0] || (minor === first[0] && patch >= first[1]);
}

/**
 * Splits a comma-separated glob list, keeping commas inside `{a,b}` alternatives.
 * Blank entries are dropped.
 */
export function parseGlobList(value: string | undefined): string[] {
  if (!value) return [];
  const out: string[] = [];
  let depth = 0;
  let current = '';
  for (const c of value) {
    if (c === '{') depth++;
    else if (c === '}' && depth > 0) depth--;
    if (c === ',' && depth === 0) {
      out.push(current);
      current = '';
    } else {
      current += c;
    }
  }
  out.push(current);
  return out.map((glob) => glob.trim()).filter((glob) => glob !== '');
}

/** What a synchronous `load` hook returns (Node's `LoadFnOutput`). */
export interface LoadResult {
  format?: string | null;
  source?: string | ArrayBuffer | ArrayBufferView | null;
  shortCircuit?: boolean;
}

export type NextLoad = (url: string, context?: LoadContext) => LoadResult;

export interface LoadContext {
  format?: string | null;
  conditions?: string[];
  importAttributes?: Record<string, string>;
}

export type LoadHook = (url: string, context: LoadContext, nextLoad: NextLoad) => LoadResult;

export interface LoadHookOptions {
  /** When set, only files matching one of these globs get guards. */
  include?: string[];
  /** Files matching one of these globs get no guards. */
  exclude?: string[];
  /** Directory `include`/`exclude` paths are relative to. Default: the working directory. */
  rootDir?: string;
  /**
   * Run the transform in a short-lived worker thread (./transform-thread.ts), falling back to
   * the app's thread when the worker can't be used. Enabled by installation on Node 24 and 26;
   * default false for createLoadHook(). Options are for tests.
   */
  thread?: boolean | TransformThreadOptions;
}

/** Formats the hook transforms, and the module format the transform should assume. */
const SOURCE_FORMATS: Readonly<Record<string, 'module' | 'commonjs' | undefined>> = {
  module: 'module',
  'module-typescript': 'module',
  commonjs: 'commonjs',
  'commonjs-typescript': 'commonjs',
};

const decoder = new TextDecoder();

function sourceText(source: LoadResult['source']): string | null {
  if (typeof source === 'string') return source;
  if (ArrayBuffer.isView(source)) {
    return decoder.decode(new Uint8Array(source.buffer, source.byteOffset, source.byteLength));
  }
  if (
    source instanceof ArrayBuffer ||
    Object.prototype.toString.call(source) === '[object SharedArrayBuffer]'
  ) {
    return decoder.decode(new Uint8Array(source as ArrayBuffer));
  }
  return null;
}

function realPath(file: string): string {
  try {
    return realpathSync.native(file);
  } catch {
    return file;
  }
}

/** Records the transform thread's diagnostics as the transform would have in this thread. */
function recorded(reply: TransformReply): string | null {
  for (const event of reply.events) {
    if (event[0] === 'unchanged') recordUnchangedFile(event[1], event[2], event[3]);
    else registerUnguardedModule(event[1], event[2], event[3]);
  }
  return reply.code;
}

/** Builds the synchronous load hook. Exported for tests; the preload installs it. */
export function createLoadHook(options: LoadHookOptions = {}): LoadHook {
  const include = options.include ?? [];
  const exclude = options.exclude ?? [];
  const rootDir = options.rootDir ?? process.cwd();
  const thread = options.thread
    ? createTransformThread(options.thread === true ? {} : options.thread)
    : null;
  // A module loaded while the transform runs (it shouldn't happen) passes through.
  let busy = false;

  function guarded(url: string, result: LoadResult): LoadResult | null {
    if (!url.startsWith('file:')) return null;
    const format = result.format ?? undefined;
    if (format !== undefined && !Object.hasOwn(SOURCE_FORMATS, format)) return null;
    const filename = fileURLToPath(url);
    // Rule most files out by path before decoding them; most are in node_modules.
    if (pathExclusion(realPath(filename)) !== null) return null;
    const text = sourceText(result.source);
    // Prebuilt modules already carry their guards and source maps. The transform
    // would pass them through without a diagnostic, so avoid starting its worker.
    if (text === null || isMarked(text)) return null;
    const request: LoadTransformRequest = {
      url,
      filename,
      text,
      ...(format !== undefined && SOURCE_FORMATS[format] ? { format: SOURCE_FORMATS[format] } : {}),
      // A `*-typescript` format means TypeScript whatever the file's extension.
      typescript: format?.endsWith('-typescript') === true,
      include,
      exclude,
      rootDir,
    };
    const reply = thread?.transform(request) ?? null;
    const code =
      reply === null ? loadTransformModule().transformLoadedSource(request) : recorded(reply);
    return code === null ? null : { ...result, source: code };
  }

  return function structObservationsLoad(url, context, nextLoad) {
    const result = nextLoad(url, context);
    if (busy) return result;
    busy = true;
    try {
      return guarded(url, result) ?? result;
    } catch (error) {
      let file = url;
      try {
        file = fileURLToPath(url);
      } catch {
        // keep the URL
      }
      recordUnchangedFile(file, 'loader_error', safeMessage(error));
      return result;
    } finally {
      busy = false;
    }
  };
}

type RegisterHooks = (hooks: { load?: LoadHook }) => unknown;

export interface InstallOptions {
  env?: Record<string, string | undefined>;
  nodeVersion?: string;
  registerHooks?: RegisterHooks;
  rootDir?: string;
}

/**
 * Installs the load hook once per process, or records why not. Never throws. Every
 * copy of the SDK in a process (ESM and CommonJS, two versions) shares the status, so
 * the hook is installed at most once.
 */
export function installLoadHook(options: InstallOptions = {}): LoadHookStatus {
  const holder = globalThis as Record<symbol, unknown>;
  const nodeVersion = options.nodeVersion ?? process.versions.node;
  const refusal = (reason: LoadHookRefusal, message: string): LoadHookStatus => ({
    installed: false,
    reason,
    nodeVersion,
    message: message.slice(0, 300),
  });
  /** True when every field of the stored status can still be written and removed. */
  const changeable = (value: object): boolean => {
    try {
      if (!Object.isExtensible(value)) return false;
      return Object.values(Object.getOwnPropertyDescriptors(value)).every(
        (field) => field.configurable === true && field.writable === true
      );
    } catch {
      return false;
    }
  };
  /** Stores the status and reads it back; false when the global can't hold it. */
  const store = (status: LoadHookStatus): boolean => {
    try {
      holder[LOAD_HOOK_STATUS_KEY] = status;
      return loadHookStatus() === status;
    } catch {
      return false;
    }
  };
  try {
    const current = loadHookStatus();
    if (current?.installed) return current;
  } catch (error) {
    // Another copy's status can't be read, so it may have installed the hook already.
    // Don't add a second one.
    return refusal(
      'install_error',
      `The Observations load-time status could not be read: ${safeMessage(error)}`
    );
  }
  let status: LoadHookStatus;
  try {
    const env = options.env ?? process.env;
    const register =
      options.registerHooks ??
      (nodeModule as unknown as { registerHooks?: RegisterHooks }).registerHooks;
    if (observationsSwitchedOff(env.STRUCT_OBSERVATIONS)) {
      status = refusal(
        'disabled',
        `STRUCT_OBSERVATIONS=${String(env.STRUCT_OBSERVATIONS).trim()}: the Observations load-time transform is not installed.`
      );
    } else if (!isMainThread) {
      status = refusal(
        'worker_thread',
        'Worker threads capture no Observations, so their modules stay as they are.'
      );
    } else if (!supportsLoadTimeTransform(nodeVersion)) {
      status = refusal(
        'unsupported_node',
        `Node ${nodeVersion} can't run the Observations load-time transform; it needs ` +
          'Node 22.22.3+, 24.13.1+ or 26. On this Node version, Observations need the build-time transform.'
      );
    } else if (typeof register !== 'function') {
      status = refusal(
        'unavailable',
        `module.registerHooks() is not available on Node ${nodeVersion}.`
      );
    } else {
      // The shared status is what keeps every copy of the SDK from installing a second
      // hook, so it must be stored, and stay changeable, before registering. If the
      // global can't hold it (a read-only property, a setter that drops writes) or holds
      // it frozen, sealed or with locked fields, install nothing.
      const pending = refusal(
        'install_error',
        'The Observations load-time transform was being installed.'
      ) as Record<string, unknown>;
      if (!store(pending as LoadHookStatus) || !changeable(pending)) {
        return refusal(
          'install_error',
          'The Observations load-time status could not be stored, so the hook was not installed.'
        );
      }
      const include = parseGlobList(env.STRUCT_OBSERVATIONS_INCLUDE);
      const exclude = parseGlobList(env.STRUCT_OBSERVATIONS_EXCLUDE);
      const rootDir = options.rootDir ?? process.cwd();
      try {
        register({
          load: createLoadHook({
            include,
            exclude,
            rootDir,
            thread: usesTransformThread(nodeVersion),
          }),
        });
      } catch (error) {
        pending.message =
          `The Observations load-time transform failed to install: ${safeMessage(error)}`.slice(
            0,
            300
          );
        return pending as LoadHookStatus;
      }
      // Update the stored object in place. The `installed` mark goes first: it is what
      // stops another copy from registering, so the rest can't undo it.
      try {
        pending.installed = true;
      } catch {
        // Checked as changeable above; nothing else can be done about the mark here.
      }
      try {
        delete pending.reason;
        delete pending.message;
        Object.assign(pending, { include, exclude });
      } catch {
        // The hook is installed either way.
      }
      return pending as LoadHookStatus;
    }
  } catch (error) {
    status = refusal(
      'install_error',
      `The Observations load-time transform failed to install: ${safeMessage(error)}`
    );
  }
  // A refusal is recorded best effort; nothing depends on it being stored.
  store(status);
  return status;
}
