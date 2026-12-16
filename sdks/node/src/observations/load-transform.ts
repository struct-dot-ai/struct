/**
 * The Observations load-time transform of one module, as the load hook runs it: the guard
 * transform plus the hook's source-map handling. The hook runs it in its transform thread
 * (./transform-thread.ts) or, when that thread is unavailable, in the app's thread. Both get
 * the same output and the same diagnostics from it.
 *
 * It loads Babel, so the hook loads this module only when it needs it.
 */
import * as path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

import {
  earlierSourceMap,
  inlineSourceMap,
  lastSourceMappingComment,
  mayReferenceSourceMap,
  sourceMapComment,
} from './earlier-source-map.js';
import { safeMessage } from './transform/safe-message.js';
import type { RawSourceMap } from './transform/source-map.js';
import { runObservationsLoader, type LoadDiagnostics } from './transform/webpack-loader.js';
import { recordUnchangedFile } from './transform/unchanged-files.js';
import { registerUnguardedModule } from './transform/unguarded-modules.js';

/** One module the hook decided to transform. Plain data: it crosses to the transform thread. */
export interface LoadTransformRequest {
  url: string;
  /** The module's path, from its URL. */
  filename: string;
  /** The loaded source, decoded. */
  text: string;
  /** The module format the transform should assume, when Node's format names one. */
  format?: 'module' | 'commonjs';
  /** True when Node will strip types from the source (a `*-typescript` format). */
  typescript: boolean;
  include: string[];
  exclude: string[];
  rootDir: string;
}

const PROCESS_DIAGNOSTICS: LoadDiagnostics = {
  unchangedFile: recordUnchangedFile,
  unguardedModule: registerUnguardedModule,
};

/**
 * The transformed source with its inline map, or null when the module passes through.
 * Never throws: a failure is reported as a `loader_error` for the module's file.
 */
export function transformLoadedSource(
  request: LoadTransformRequest,
  diagnostics: LoadDiagnostics = PROCESS_DIAGNOSTICS
): string | null {
  try {
    return transformSource(request, diagnostics);
  } catch (error) {
    let file = request.url;
    try {
      file = fileURLToPath(request.url);
    } catch {
      // keep the URL
    }
    diagnostics.unchangedFile(file, 'loader_error', safeMessage(error));
    return null;
  }
}

function transformSource(request: LoadTransformRequest, diagnostics: LoadDiagnostics): string | null {
  const output = guardModuleText({
    url: request.url,
    text: request.text,
    rootDir: request.rootDir,
    include: request.include,
    exclude: request.exclude,
    ...(request.format ? { format: request.format } : {}),
    ...(request.typescript ? { typescript: true } : {}),
    register: true,
    diagnostics,
  });
  return output ? output.code : null;
}

/**
 * The map's sources resolved as Node resolves them (`sourceRoot` prepended; an absolute path
 * as a path, anything else against the module's URL), each `file:` one as an escaped URL path
 * relative to the module's folder, so `#`, `?` and `%` in a name stay part of it, or as
 * a `file:` URL when no relative path exists (another Windows drive). The result needs no
 * `sourceRoot`.
 */
function relativeSources(map: RawSourceMap, filename: string): string[] {
  const dir = path.dirname(filename);
  const base = pathToFileURL(filename);
  const root = typeof map.sourceRoot === 'string' ? map.sourceRoot : '';
  return (map.sources ?? []).map((source) => {
    if (typeof source !== 'string') return String(source);
    const joined = root + source;
    let file = joined;
    if (!path.isAbsolute(joined)) {
      let url: URL;
      try {
        url = new URL(joined, base);
      } catch {
        return joined;
      }
      if (url.protocol !== 'file:') return root === '' ? source : url.href;
      try {
        file = fileURLToPath(url);
      } catch {
        return url.href;
      }
    }
    return relativeSourcePath(dir, file) ?? pathToFileURL(file).href;
  });
}

/**
 * `file` as an escaped URL path relative to `dir`, or null when there is none (another
 * Windows drive). `paths` is `node:path`; tests pass `path.win32`.
 */
export function relativeSourcePath(
  dir: string,
  file: string,
  paths: typeof path.posix = path
): string | null {
  const relative = paths.relative(dir, file);
  if (paths.isAbsolute(relative)) return null;
  return relative.split(paths.sep).map(encodeURIComponent).join('/');
}

/** What the load hook makes of one module's text. */
export interface GuardedModuleText {
  code: string;
  /**
   * The map the text's own `sourceMappingURL` names: `undefined` for none, `null` when it
   * can't be read (it stays referenced and nothing is appended), else its text or object.
   */
  earlierMap: RawSourceMap | string | null | undefined;
}

/**
 * The load hook's change to one module: the guarded code with an inline map appended, or null
 * when the module stays as it is. Shared with the post-build command, so both write the same
 * code for the same file and format.
 */
export function guardModuleText(input: {
  url: string;
  text: string;
  rootDir: string;
  include: string[];
  exclude: string[];
  format?: 'module' | 'commonjs';
  typescript?: boolean;
  register: boolean;
  /**
   * Name the inline map's file by its base name and its sources relative to the module's folder
   * instead of by absolute URL, so a file written at build time still maps after the build tree
   * moves (the post-build command).
   */
  relativeSources?: boolean;
  /** Where the transform's failures and unguarded functions go. Default: this process's records. */
  diagnostics?: LoadDiagnostics;
}): GuardedModuleText | null {
  const filename = fileURLToPath(input.url);
  let earlier: RawSourceMap | string | null | undefined;
  let directive: { start?: number | null; end?: number | null } | null = null;
  const output = runObservationsLoader({
    resourcePath: filename,
    rootContext: input.rootDir,
    options: { include: input.include, exclude: input.exclude },
    source: input.text,
    inputSourceMap: mayReferenceSourceMap(input.text)
      ? (comments: readonly { value: string; start?: number | null; end?: number | null }[]) => {
          directive = lastSourceMappingComment(comments);
          return (earlier = earlierSourceMap(comments, input.url));
        }
      : null,
    includeSourceContent: false,
    ...(input.format ? { format: input.format } : {}),
    ...(input.typescript ? { typescript: true } : {}),
    register: input.register,
    ...(input.diagnostics ? { diagnostics: input.diagnostics } : {}),
  });
  if (!output) return null;
  let code = output.code;
  if (earlier !== null) {
    const map: RawSourceMap = { ...output.map };
    if (earlier === undefined) {
      // The file on disk is the original; Node needs no copy of it to map stack traces.
      delete map.sourcesContent;
      // Name the file as Node loaded it: with --preserve-symlinks that is the symlink
      // path, not the real path the transform used for filtering and module IDs.
      map.sources = [pathToFileURL(filename).href];
    }
    if (input.relativeSources === true) {
      map.file = path.basename(filename);
      map.sources = relativeSources(map, filename);
      delete map.sourceRoot;
    }
    code = withSourceMap(code, input.text, directive, map);
  }
  // An earlier map that can't be read stays referenced: lines are unchanged, so it
  // still maps them, only columns on guarded lines drift.
  return { code, earlierMap: earlier };
}

/**
 * Puts the composed map in place of a map comment that ends the file, so the file keeps its line
 * count; otherwise appends it as one new last line.
 */
function withSourceMap(
  code: string,
  source: string,
  directive: { start?: number | null; end?: number | null } | null,
  map: RawSourceMap
): string {
  if (directive?.start != null && directive.end != null) {
    const tail = source.slice(directive.start);
    const after = source.slice(directive.end);
    if (/^\s*$/.test(after) && code.endsWith(tail)) {
      return code.slice(0, code.length - tail.length) + sourceMapComment(map) + after;
    }
  }
  return code.endsWith('\n') ? `${code}${sourceMapComment(map)}\n` : code + inlineSourceMap(map);
}
