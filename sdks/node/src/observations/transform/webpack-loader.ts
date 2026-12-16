/**
 * Webpack loader (also usable as a Turbopack loader) that applies the in-place
 * guard transform to first-party server code. Wire it through
 * `observationsWebpackRule` / `observationsTurbopackRules` in ./next-rules.ts,
 * which limit it to the Node server compilation.
 *
 * The loader never fails a build: anything it can't or mustn't change passes
 * through untouched, with the incoming source map.
 */
import { existsSync, realpathSync } from 'node:fs';
import * as path from 'node:path';

import { parseFileTracingMode, type FileTracingMode } from '../options.js';
import { matchesAny } from './glob.js';
import { lookUpPackage, type PackageLocation } from './package-info.js';
import {
  pathExclusion,
  transform,
  type RawSourceMap,
  type SkippedFunction,
  type SourceGrammar,
  type SourceMapInput,
} from './transform.js';
import { safeMessage } from './safe-message.js';
import { registerUnguardedModule } from './unguarded-modules.js';
import {
  isFailureReason,
  recordUnchangedFile,
  type FailureReason,
} from './unchanged-files.js';

export { registerUnguardedModule };

/** Loader options. JSON only, so Turbopack can pass them to its loader worker. */
export interface ObservationsLoaderOptions {
  /** When set, only files matching one of these globs get guards. */
  include?: string[];
  /** Files matching one of these globs get no guards. */
  exclude?: string[];
  /**
   * Protect Next.js / Turbopack NFT file tracing from guard wrappers.
   * Defaults to `'function'` in Next.js builds via `observationsWebpackRule` / `observationsTurbopackRules`.
   */
  preserveFileTracing?: FileTracingMode;
}

/** The part of webpack's loader context this loader uses. Turbopack provides it too. */
export interface LoaderContextLike {
  resourcePath: string;
  rootContext?: string;
  getOptions?: () => unknown;
  query?: unknown;
  addDependency?: (file: string) => void;
  addMissingDependency?: (file: string) => void;
  callback: (
    error: Error | null,
    content?: string | Buffer,
    sourceMap?: unknown,
    meta?: unknown
  ) => void;
}

export interface LoaderInput {
  resourcePath: string;
  /** Project root that `include`/`exclude` paths are relative to. */
  rootContext: string;
  options: ObservationsLoaderOptions;
  source: string;
  inputSourceMap?: SourceMapInput;
  includeSourceContent?: boolean;
  /** The module format when the caller knows it (the load-time hook does). */
  format?: 'module' | 'commonjs';
  /** True when Node will strip types from the source (a `*-typescript` format). */
  typescript?: boolean;
  /** The grammar the caller's compiler parses the file with, when it isn't the extension's. */
  grammar?: SourceGrammar;
  /**
   * True in the process that runs the module (the load-time hook): a module the transform left
   * unguarded registers its skipped functions in the guard registry, as a header would, and the
   * header records the file's absolute path. A build records its path inside its package instead.
   */
  register?: boolean;
  /**
   * Where failures and unguarded modules are reported. Default: this process's records
   * (`recordUnchangedFile`, `registerUnguardedModule`). The load-time hook's transform thread
   * collects them instead and the hook records them in the app's thread.
   */
  diagnostics?: LoadDiagnostics;
  /**
   * Called with every package.json path the package lookup checked, whether the
   * file is then transformed, filtered out by a glob, or left unchanged: each of
   * them can change the module ID and so whether a glob matches.
   */
  watch?: (manifests: string[]) => void;
}

export interface LoadDiagnostics {
  unchangedFile(file: string, reason: FailureReason, detail?: string): void;
  unguardedModule(id: string, file: string, skipped: readonly SkippedFunction[]): void;
}

const PROCESS_DIAGNOSTICS: LoadDiagnostics = {
  unchangedFile: recordUnchangedFile,
  unguardedModule: registerUnguardedModule,
};

export interface LoaderOutput {
  code: string;
  map: RawSourceMap;
  /** The package.json whose name went into the module ID. */
  packageJsonPath: string;
  /** Every package.json path the package lookup checked; all are build dependencies. */
  checked: string[];
}

const SDK_PACKAGE_NAME = '@struct-ai/sdk';

function stringList(value: unknown): string[] {
  return Array.isArray(value) ? value.filter((v): v is string => typeof v === 'string') : [];
}

function realPath(file: string): string {
  try {
    return realpathSync.native(file);
  } catch {
    return file;
  }
}

const NODE_MODULES = /[\\/]node_modules[\\/]/;

/**
 * True for a real dependency: a path under node_modules whose real path is still
 * under node_modules. A workspace package reached through a node_modules symlink
 * (webpack `resolve.symlinks: false` keeps that path) is first-party code.
 */
export function isDependencyPath(file: string): boolean {
  return NODE_MODULES.test(file) && NODE_MODULES.test(realPath(file));
}

/**
 * The file the loader would guard, by its real path, package and module ID, or null when it
 * passes through whatever its text: a dependency, test or excluded path, no package, the SDK
 * itself, or outside the `include` and `exclude` globs. Glob paths are matched against both the
 * path relative to the project root and the module ID (package name plus path inside the
 * package).
 */
export function observationsTarget(
  input: Pick<LoaderInput, 'resourcePath' | 'rootContext' | 'options' | 'watch'>
): { file: string; location: PackageLocation; moduleId: string } | null {
  // First-party means the real path is outside every node_modules folder, so a
  // workspace package reached through a symlink still counts.
  const file = realPath(input.resourcePath);
  if (pathExclusion(file) !== null) return null;
  // Watch every manifest checked, also when none was found: adding one can
  // make the file eligible.
  const { location, checked } = lookUpPackage(file);
  input.watch?.(checked);
  if (!location) return null;
  // The SDK never guards itself, even when it is a workspace package outside node_modules.
  if (location.packageName === SDK_PACKAGE_NAME) return null;
  const moduleId = `${location.packageName}/${location.pathInPackage}`;
  const relative = path.relative(input.rootContext, file).split(path.sep).join('/');
  const include = stringList(input.options.include);
  const exclude = stringList(input.options.exclude);
  if (include.length > 0 && !matchesAny([relative, moduleId], include)) return null;
  if (exclude.length > 0 && matchesAny([relative, moduleId], exclude)) return null;
  return { file, location, moduleId };
}

/** Decides and transforms one file (see `observationsTarget`). Returns null when it passes through. */
export function runObservationsLoader(input: LoaderInput): LoaderOutput | null {
  const target = observationsTarget(input);
  if (!target) return null;
  const { file, location, moduleId } = target;
  const preserveFileTracing = parseFileTracingMode(input.options.preserveFileTracing);
  const result = transform(input.source, {
    filename: file,
    ...(input.register === true ? {} : { recordedFile: location.pathInPackage }),
    packageName: location.packageName,
    pathInPackage: location.pathInPackage,
    sourceMap: input.inputSourceMap ?? null,
    ...(input.includeSourceContent === false ? { includeSourceContent: false } : {}),
    ...(input.format ? { format: input.format } : {}),
    ...(input.typescript ? { typescript: true } : {}),
    ...(input.grammar ? { grammar: input.grammar } : {}),
    ...(preserveFileTracing !== undefined ? { preserveFileTracing } : {}),
  });
  if ('unchanged' in result) {
    // Failures are kept for the runtime's health records; deliberate skips are not.
    const diagnostics = input.diagnostics ?? PROCESS_DIAGNOSTICS;
    if (isFailureReason(result.reason)) diagnostics.unchangedFile(file, result.reason, result.detail);
    if (input.register === true && result.skipped !== undefined && result.skipped.length > 0) {
      diagnostics.unguardedModule(moduleId, file, result.skipped);
    }
    return null;
  }
  return {
    code: result.code,
    map: { ...result.map, file: input.resourcePath },
    packageJsonPath: location.packageJsonPath,
    checked: location.checked,
  };
}

function loaderOptions(context: LoaderContextLike): ObservationsLoaderOptions {
  const raw =
    typeof context.getOptions === 'function'
      ? context.getOptions()
      : typeof context.query === 'object'
        ? context.query
        : {};
  return raw && typeof raw === 'object' ? (raw as ObservationsLoaderOptions) : {};
}

export default function structObservationsLoader(
  this: LoaderContextLike,
  source: string | Buffer,
  inputSourceMap?: unknown,
  meta?: unknown
): void {
  let output: LoaderOutput | null = null;
  try {
    output = runObservationsLoader({
      resourcePath: this.resourcePath,
      rootContext: this.rootContext ?? process.cwd(),
      options: loaderOptions(this),
      source: typeof source === 'string' ? source : source.toString('utf8'),
      inputSourceMap:
        typeof inputSourceMap === 'string' || (inputSourceMap && typeof inputSourceMap === 'object')
          ? (inputSourceMap as RawSourceMap | string)
          : null,
      // A name edited, or a manifest added or removed on the way up, changes the
      // module ID: watch every manifest the lookup checked, also when the file
      // passes through.
      watch: (manifests) => {
        for (const manifest of manifests) {
          if (existsSync(manifest)) this.addDependency?.(manifest);
          else this.addMissingDependency?.(manifest);
        }
      },
    });
  } catch (error) {
    output = null;
    // Reading a hostile thrown value can throw too; never let that escape.
    try {
      recordUnchangedFile(safeMessage(this.resourcePath), 'loader_error', safeMessage(error));
    } catch {
      // Diagnostics are best effort.
    }
  }
  if (output) this.callback(null, output.code, output.map, meta);
  else this.callback(null, source, inputSourceMap, meta);
}
