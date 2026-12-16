/**
 * Vite and Rollup plugin for Observations: applies the in-place guard transform to each
 * first-party script module of a Node server build as the bundler loads it, so the server bundle
 * gets the same guards, with the same module IDs (package name plus the source file's path), as
 * the Next.js loader and the load hook give the same source.
 *
 * In Vite it runs only in builds, and only for environments that build for a Node server (the
 * SSR build); browser and worker builds and the dev server get nothing. In a plain Rollup build
 * it guards every first-party script it loads, so it belongs in the server build's config.
 *
 * Guards go only into code Node will run strict. Each module is guarded only when it
 * is strict code itself, and each output chunk that holds a guarded module must prove that Node
 * runs it strict: an `.mjs` name, a `"use strict"` directive, or ES module syntax (Node runs that
 * as an ES module or refuses to load it at all). A chunk without that proof fails the build,
 * because its guards can't be taken back out.
 */
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import * as path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

import { parse } from '@babel/parser';

import { earlierSourceMap, mayReferenceSourceMap } from './earlier-source-map.js';
import { GUARD_PROPERTIES, reservedGuardProperties } from './guard-properties.js';
import { relativeSourcePath } from './load-transform.js';
import {
  normalizeFileTracingMode,
  observationsSwitchedOff,
  parseFileTracingMode,
} from './options.js';
import { safeMessage } from './transform/safe-message.js';
import { parserPlugins } from './transform/parser-options.js';
import type { RawSourceMap } from './transform/source-map.js';
import { GUARD_MARKER, isMarked, type SourceGrammar } from './transform/transform.js';
import { recordUnchangedFile } from './transform/unchanged-files.js';
import {
  observationsTarget,
  runObservationsLoader,
  type ObservationsLoaderOptions,
} from './transform/webpack-loader.js';

export type StructViteOptions = ObservationsLoaderOptions;

/** The part of a Vite environment this plugin reads. */
export interface ViteEnvironmentLike {
  name?: string;
  config?: {
    consumer?: string;
    resolve?: { conditions?: readonly string[] };
  };
}

/** The part of Vite's resolved config this plugin reads. */
export interface ViteConfigLike {
  root?: string;
  ssr?: { target?: string };
}

/** The part of Vite's user config this plugin reads to keep the guards' property names. */
export interface ViteUserConfigLike {
  esbuild?: unknown;
  build?: { terserOptions?: unknown };
}

/** The config the plugin adds: the guards' names reserved from property mangling. */
export interface GuardPropertyConfig {
  esbuild?: { reserveProps: RegExp };
  /** `{ mangle: { properties: { ...the app's, reserved } } }`, typed loosely as Vite types it. */
  build?: { terserOptions: object };
}

/**
 * Module metadata (it survives Rollup's cache): whether the module's code holds guards, and the
 * state it was guarded for (module ID and own map), so a cached module is guarded again when
 * that state or the plugin's settings change.
 */
export type StructModuleMeta = {
  'struct-observations': { guarded: boolean; state: string | null };
};

/** The part of a Rollup output chunk this plugin reads and changes. */
export interface OutputChunkLike {
  type: 'chunk';
  fileName: string;
  code: string;
  moduleIds: readonly string[];
}

interface PluginContextLike {
  environment?: ViteEnvironmentLike;
  addWatchFile?(file: string): void;
  getModuleInfo(id: string): { meta: Record<string, unknown> } | null;
  error(message: string): never;
}

/** A Vite and Rollup plugin, structurally: pass it in `plugins`. */
export interface StructObservationsPlugin {
  name: string;
  enforce: 'pre';
  apply: 'build';
  config(config: object): GuardPropertyConfig | null;
  configEnvironment(name: string, config: object): Pick<GuardPropertyConfig, 'build'> | null;
  configResolved(config: ViteConfigLike): void;
  applyToEnvironment(environment: ViteEnvironmentLike): boolean;
  buildStart(this: PluginContextLike): void;
  shouldTransformCachedModule(
    this: PluginContextLike,
    options: { id: string; meta: Record<string, unknown> }
  ): boolean | null;
  load(
    this: PluginContextLike,
    id: string,
    options?: { ssr?: boolean }
  ): { code: string; map: string } | null;
  transform(
    this: PluginContextLike,
    code: string,
    id: string,
    options?: { ssr?: boolean }
  ): { code?: string; map?: string; meta: StructModuleMeta } | null;
  generateBundle: {
    order: 'post';
    handler(
      this: PluginContextLike,
      outputOptions: unknown,
      bundle: Record<string, OutputChunkLike | { type: 'asset' }>
    ): void;
  };
}

/** The grammar of each script extension the plugin guards; CommonJS sources stay as they are. */
const GRAMMARS: Readonly<Record<string, SourceGrammar>> = {
  '.js': 'js',
  '.mjs': 'js',
  '.jsx': 'jsx',
  '.ts': 'ts',
  '.mts': 'ts',
  '.tsx': 'tsx',
};

/** Resolve conditions of server environments that don't run on Node (workers, edge, Deno). */
const NON_NODE_CONDITIONS: ReadonlySet<string> = new Set([
  'browser',
  'deno',
  'edge-light',
  'worker',
  'workerd',
]);

/** True for a Vite environment that builds for a Node server. */
export function isNodeServerEnvironment(
  environment: ViteEnvironmentLike,
  config: ViteConfigLike = {}
): boolean {
  if (environment.config?.consumer !== 'server') return false;
  if (environment.name === 'ssr' && config.ssr?.target === 'webworker') return false;
  const conditions = environment.config.resolve?.conditions ?? [];
  return !conditions.some((condition) => NON_NODE_CONDITIONS.has(condition));
}

/**
 * True when Node runs this output chunk strict: an `.mjs` name; a `"use strict"` directive
 * (unescaped) at its start; or ES module syntax (import or export statements, `import.meta`,
 * top-level `await`), which Node either runs as an ES module or refuses to load.
 */
export function chunkRunsStrict(fileName: string, code: string): boolean {
  if (fileName.endsWith('.mjs')) return true;
  let program;
  try {
    program = parse(code, {
      sourceType: 'unambiguous',
      attachComment: false,
      allowReturnOutsideFunction: true,
    }).program;
  } catch {
    try {
      // `import.meta` and top-level await parse only in a module.
      parse(code, { sourceType: 'module', attachComment: false });
      return true;
    } catch {
      return false;
    }
  }
  if (program.sourceType === 'module') return true;
  return program.directives.some((directive) => {
    const literal = code.slice(directive.value.start!, directive.value.end!);
    return literal === '"use strict"' || literal === "'use strict'";
  });
}

/** The ID's file when it names a plain script file; null for a virtual module or a query. */
function scriptFile(id: string): { file: string; grammar: SourceGrammar } | null {
  if (id.startsWith('\0') || id.includes('?') || !path.isAbsolute(id)) return null;
  const grammar = GRAMMARS[path.extname(id)];
  return grammar === undefined ? null : { file: id, grammar };
}

/**
 * A `sourceMappingURL` comment as esbuild reads one: the URL runs to the first whitespace.
 * Unlike Node, esbuild accepts text after the URL.
 */
const SOURCE_MAP_DIRECTIVE = /^[#@]\s*sourceMappingURL=(\S+)/;

/**
 * The map's sources as bundlers read them: paths relative to the module's folder, each segment
 * URL-escaped as Node reads the emitted map (so `#`, `?` and `%` stay part of a name), or the
 * absolute path when there is none (another Windows drive). They are resolved as Node resolves
 * them: `sourceRoot` prepended, then against the module's URL. Null when a source is another
 * kind of URL (`https:`, `webpack:`): bundlers resolve every source as a path and would mangle it.
 */
function bundlerSources(map: RawSourceMap, file: string): string[] | null {
  const base = pathToFileURL(file);
  const root = typeof map.sourceRoot === 'string' ? map.sourceRoot : '';
  const sources: string[] = [];
  for (const source of map.sources) {
    if (typeof source !== 'string') {
      sources.push('');
      continue;
    }
    const joined = root + source;
    let target = joined;
    if (!path.isAbsolute(joined)) {
      try {
        const url = new URL(joined, base);
        if (url.protocol !== 'file:') return null;
        target = fileURLToPath(url);
      } catch {
        return null;
      }
    }
    sources.push(relativeSourcePath(path.dirname(file), target) ?? target);
  }
  return sources;
}

/**
 * A comment as blank space with the same line breaks as Node counts them. A lone CR, U+2028 and
 * U+2029 become `\n`, which bundlers also count as a line break (they count only `\n`), so the
 * blanked text has the same lines for both, and the loaded map's lines stay right.
 */
function blankComment(comment: string): string {
  return comment.replace(/\r\n|[\r\u2028\u2029]|[^\n]/g, (char) =>
    char === '\r\n' ? char : char === '\r' || char === '\u2028' || char === '\u2029' ? '\n' : ' '
  );
}

/** What `load` makes of a file that names its own source map. */
export type OwnMapLoad =
  /** The code with every directive blanked, and the map the last one names. */
  | { code: string; map: string }
  /** The file names a map the bundler can't be handed (unreadable, or an indexed map). */
  | { unsupported: string };

/**
 * A compiled file's own source map as the bundler's load-stage map, with every directive blanked
 * to spaces, keeping line terminators (no position moves), so no later step reads a map again.
 * The map is the one the last directive names, as in Node. Null when the file names no map. A
 * map that can't be handed over flat is `unsupported`: the file then gets no guards, so the
 * bundler's own handling of its map stays right.
 */
export function loadWithOwnMap(
  file: string,
  grammar: SourceGrammar,
  onMapFile?: (file: string) => void
): OwnMapLoad | null {
  const text = readFileSync(file, 'utf8');
  if (!mayReferenceSourceMap(text)) return null;
  let comments;
  try {
    comments =
      parse(text, {
        sourceType: 'unambiguous',
        allowReturnOutsideFunction: true,
        allowAwaitOutsideFunction: true,
        attachComment: false,
        errorRecovery: true,
        // The guard transform's grammar, so both stages accept the same files.
        plugins: parserPlugins(grammar, false),
      }).comments ?? [];
  } catch {
    // The guard transform reports a file it can't parse.
    return null;
  }
  const directives = comments.filter((comment) =>
    SOURCE_MAP_DIRECTIVE.test(comment.value.trimStart())
  );
  const last = directives.at(-1);
  if (last === undefined) return null;
  const url = SOURCE_MAP_DIRECTIVE.exec(last.value.trimStart())![1]!;
  const earlier = earlierSourceMap(
    [{ value: `# sourceMappingURL=${url}` }],
    pathToFileURL(file).href,
    onMapFile
  );
  if (earlier === null || earlier === undefined) return { unsupported: "it can't be read" };
  let map: RawSourceMap;
  try {
    map = typeof earlier === 'string' ? (JSON.parse(earlier) as RawSourceMap) : earlier;
  } catch {
    return { unsupported: "it can't be read" };
  }
  if (
    !map ||
    typeof map !== 'object' ||
    !Array.isArray(map.sources) ||
    typeof map.mappings !== 'string' ||
    !Array.isArray(map.names)
  ) {
    return { unsupported: 'it is not one flat map with sources, names and mappings' };
  }
  const sources = bundlerSources(map, file);
  if (sources === null) return { unsupported: 'it names a source by a URL that is not a file' };
  map.sources = sources;
  delete map.sourceRoot;
  let code = '';
  let at = 0;
  for (const comment of directives) {
    const start = comment.start ?? 0;
    const end = comment.end ?? start;
    code += text.slice(at, start) + blankComment(text.slice(start, end));
    at = end;
  }
  return { code: code + text.slice(at), map: JSON.stringify(map) };
}

/**
 * Vite user config that keeps the guards' property names out of esbuild's `mangleProps` and
 * Terser's property mangling, adding to the app's own reservations; null when neither is on.
 */
export function guardPropertyConfig(config: ViteUserConfigLike): GuardPropertyConfig | null {
  const result: GuardPropertyConfig = {};
  const esbuild = config.esbuild as { mangleProps?: unknown; reserveProps?: unknown } | undefined;
  if (typeof esbuild === 'object' && esbuild !== null && esbuild.mangleProps !== undefined) {
    result.esbuild = { reserveProps: reservedGuardProperties(esbuild.reserveProps) };
  }
  const terser = config.build?.terserOptions as { mangle?: unknown } | undefined;
  const mangle = terser?.mangle as { properties?: unknown } | undefined;
  if (typeof mangle === 'object' && mangle !== null && mangle.properties) {
    const properties =
      typeof mangle.properties === 'object' ? (mangle.properties as { reserved?: unknown }) : {};
    const reserved = Array.isArray(properties.reserved) ? properties.reserved : [];
    result.build = {
      terserOptions: {
        mangle: { properties: { ...properties, reserved: [...reserved, ...GUARD_PROPERTIES] } },
      },
    };
  }
  return result.esbuild || result.build ? result : null;
}

const meta = (guarded: boolean, state: string | null): StructModuleMeta => ({
  'struct-observations': { guarded, state },
});

/** Calls `addWatchFile` for each file; watching is best effort. */
function watchFiles(context: PluginContextLike, files: readonly string[]): void {
  for (const file of files) {
    try {
      context.addWatchFile?.(file);
    } catch {
      // Watching is best effort.
    }
  }
}

/** True when the module's code holds guards, as its metadata records (cached builds keep it). */
function holdsGuards(context: PluginContextLike, id: string): boolean {
  const info = context.getModuleInfo(id);
  const entry = info?.meta['struct-observations'] as { guarded?: unknown } | undefined;
  return entry?.guarded === true;
}

/**
 * The plugin. `include` and `exclude` globs narrow which files get guards, as for
 * `withStruct`; `STRUCT_OBSERVATIONS=off` at build time adds none.
 */
export function structObservations(options: StructViteOptions = {}): StructObservationsPlugin {
  const preserveFileTracing = parseFileTracingMode(options.preserveFileTracing);
  const fileTracingMode = normalizeFileTracingMode(preserveFileTracing);
  const loaderOptions: ObservationsLoaderOptions = {
    ...(Array.isArray(options.include) ? { include: [...options.include] } : {}),
    ...(Array.isArray(options.exclude) ? { exclude: [...options.exclude] } : {}),
    ...(preserveFileTracing !== undefined ? { preserveFileTracing } : {}),
  };
  let vite: ViteConfigLike | null = null;
  let off = false;
  type Loaded = Map<string, { map: string | null; unsupported: string | null; mapFiles: string[] }>;
  /**
   * What `load` last made of each file it may guard, per build environment (Vite can build
   * several at once with one shared plugin; plain Rollup has one): its own map (or why it can't
   * be handed over), and the map files it read.
   */
  const loadedByEnvironment = new Map<string, Loaded>();
  function loaded(context: PluginContextLike): Loaded {
    const key = context.environment?.name ?? '';
    let entries = loadedByEnvironment.get(key);
    if (entries === undefined) {
      entries = new Map();
      loadedByEnvironment.set(key, entries);
    }
    return entries;
  }
  /** What a module's guards depend on besides its code: its module ID, file-tracing mode, and its own map. */
  const state = (context: PluginContextLike, id: string, moduleId: string): string => {
    const own = loaded(context).get(id);
    const map = own?.unsupported != null ? `\0unsupported` : (own?.map ?? '');
    return `${moduleId}\0${fileTracingMode}\0${createHash('sha256').update(map).digest('hex')}`;
  };
  /** The first-party script file behind this ID when this build guards it, else null. */
  function target(
    context: PluginContextLike,
    id: string,
    ssr: boolean | undefined,
    watch?: (files: string[]) => void
  ): { file: string; grammar: SourceGrammar; moduleId: string } | null {
    if (off) return null;
    if (vite !== null) {
      const environment = context.environment;
      const server =
        environment !== undefined ? isNodeServerEnvironment(environment, vite) : ssr === true;
      if (!server) return null;
    }
    const script = scriptFile(id);
    if (script === null) return null;
    const rootContext = vite?.root ?? process.cwd();
    const found = observationsTarget({
      resourcePath: script.file,
      rootContext,
      options: loaderOptions,
      ...(watch ? { watch } : {}),
    });
    return found ? { ...script, moduleId: found.moduleId } : null;
  }
  return {
    name: 'struct-observations',
    enforce: 'pre',
    apply: 'build',
    config(config) {
      try {
        return guardPropertyConfig(config as ViteUserConfigLike);
      } catch {
        return null;
      }
    },
    // An environment's own `build.terserOptions` (`environments.ssr.build`) replaces the top
    // level's for that environment's build, so its property mangling needs the same reservations.
    configEnvironment(_name, config) {
      try {
        const build = (config as ViteUserConfigLike).build;
        const result = guardPropertyConfig(build === undefined ? {} : { build });
        return result?.build ? { build: result.build } : null;
      } catch {
        return null;
      }
    },
    configResolved(config) {
      vite = config;
    },
    applyToEnvironment(environment) {
      return isNodeServerEnvironment(environment, vite ?? {});
    },
    buildStart() {
      off = observationsSwitchedOff(process.env.STRUCT_OBSERVATIONS);
      loaded(this).clear();
    },
    // Rollup restores a cached module whose loaded code is unchanged without calling transform;
    // it is transformed again when what it was guarded for (or whether it is) has changed: the
    // off switch, globs, environment, package manifest, or its own map. Otherwise null, so later
    // plugins' hooks still decide (Rollup stops at the first non-null answer).
    shouldTransformCachedModule({ id, meta: cached }) {
      try {
        const entry = cached['struct-observations'] as { state?: unknown } | undefined;
        const before = typeof entry?.state === 'string' ? entry.state : null;
        const script = target(this, id, undefined);
        return (script === null ? null : state(this, id, script.moduleId)) !== before ? true : null;
      } catch {
        return true;
      }
    },
    load(id, loadOptions) {
      try {
        const script = target(this, id, loadOptions?.ssr);
        if (script === null) return null;
        const mapFiles: string[] = [];
        const result = loadWithOwnMap(script.file, script.grammar, (file) => mapFiles.push(file));
        // In a plain Rollup build, TypeScript plugins (@rollup/plugin-typescript) compile in
        // `load`, which loading the file here would skip; Vite compiles in `transform`.
        const typescriptLoad =
          vite === null && result !== null && (script.grammar === 'ts' || script.grammar === 'tsx');
        if (result !== null && ('unsupported' in result || typescriptLoad)) {
          const unsupported =
            'unsupported' in result
              ? result.unsupported
              : 'a TypeScript file in a plain Rollup build, which a TypeScript plugin may load';
          loaded(this).set(id, { map: null, unsupported, mapFiles });
          return null;
        }
        loaded(this).set(id, { map: result?.map ?? null, unsupported: null, mapFiles });
        return result;
      } catch {
        return null;
      }
    },
    transform(code, id, transformOptions) {
      try {
        // Manifests and map files watched from transform are this module's transform
        // dependencies, so a watch rebuild after a change to one transforms it again.
        const script = target(this, id, transformOptions?.ssr, (files) => watchFiles(this, files));
        // Code a build step already guarded (a bundle built again) keeps its guards whether or
        // not this build adds any, so its chunk still needs the check.
        if (script === null) return isMarked(code) ? { meta: meta(true, null) } : null;
        const own = loaded(this).get(id);
        // Loading the file here skips Rollup's own read, which would have watched it.
        watchFiles(this, [script.file, ...(own?.mapFiles ?? [])]);
        const current = state(this, id, script.moduleId);
        if (isMarked(code)) return { meta: meta(true, current) };
        // Guards before a map the bundler composes later would shift it: no guards.
        if (own?.unsupported != null) {
          recordUnchangedFile(
            script.file,
            'source_map_error',
            `its own source map: ${own.unsupported}`
          );
          return { meta: meta(false, current) };
        }
        const output = runObservationsLoader({
          resourcePath: script.file,
          rootContext: vite?.root ?? process.cwd(),
          options: loaderOptions,
          source: code,
          // The file's own map came in at load time; this map covers only the insertions.
          inputSourceMap: null,
          grammar: script.grammar,
        });
        if (!output) return { meta: meta(false, current) };
        return { code: output.code, map: JSON.stringify(output.map), meta: meta(true, current) };
      } catch (error) {
        try {
          recordUnchangedFile(safeMessage(id), 'loader_error', safeMessage(error));
        } catch {
          // Diagnostics are best effort.
        }
        return null;
      }
    },
    generateBundle: {
      order: 'post',
      handler(_outputOptions, bundle) {
        const sloppy: string[] = [];
        for (const output of Object.values(bundle)) {
          if (output.type !== 'chunk' || !output.moduleIds.some((id) => holdsGuards(this, id))) {
            continue;
          }
          if (!chunkRunsStrict(output.fileName, output.code)) {
            sloppy.push(output.fileName);
            continue;
          }
          // Marks the chunk, without moving a line, so the load hook never guards it again.
          const url = /\n\/\/# sourceMappingURL=[^\n]*\n?$/.exec(output.code);
          output.code =
            url === null
              ? `${output.code}\n${GUARD_MARKER}`
              : `${output.code.slice(0, url.index)}\n${GUARD_MARKER}${url[0]}`;
        }
        if (sloppy.length > 0) {
          this.error(
            `[struct-sdk] Observations guards are in ${sloppy.join(', ')}, which Node may run in sloppy mode: ` +
              'not named .mjs, with no "use strict" and no import or export. Name the output .mjs ' +
              '(output.entryFileNames and chunkFileNames), add import or export syntax, or exclude ' +
              "those modules with the plugin's exclude option before guards are added. For input " +
              'that already holds guards, rebuild it without them or emit strict output. Guards ' +
              "can't be taken back out of a chunk, so the build stops."
          );
        }
      },
    },
  };
}
