/**
 * esbuild plugin for Observations: applies the in-place guard transform to each first-party
 * source file as esbuild loads it, so a bundled Node server gets the same guards, with the same
 * module IDs (package name plus the source file's path), as the Next.js loader and the load
 * hook give the same source.
 *
 * Guards go only into code Node will run strict, and esbuild's options must prove it:
 * a `"use strict";` directive banner, or output named `.mjs`. A bundle with neither gets nothing
 * and a warning with the reason. Without that proof, file-by-file ES module output gets no
 * guards; file-by-file CommonJS output gets guards only in files with their own "use strict".
 * It never fails a build: anything it can't or mustn't change loads unchanged.
 */
import { readFileSync } from 'node:fs';
import * as path from 'node:path';
import { pathToFileURL } from 'node:url';

import { parse } from '@babel/parser';

import { earlierSourceMap, inlineSourceMap, mayReferenceSourceMap } from './earlier-source-map.js';
import { GUARD_PROPERTIES, reservedGuardProperties } from './guard-properties.js';
import { observationsSwitchedOff, parseFileTracingMode } from './options.js';
import { safeMessage } from './transform/safe-message.js';
import type { RawSourceMap } from './transform/source-map.js';
import { GUARD_MARKER } from './transform/transform.js';
import { recordUnchangedFile } from './transform/unchanged-files.js';
import {
  isDependencyPath,
  runObservationsLoader,
  type ObservationsLoaderOptions,
} from './transform/webpack-loader.js';

export { GUARD_PROPERTIES, reservedGuardProperties };

/** The part of esbuild's build options this plugin reads. */
export interface EsbuildBuildOptionsLike {
  platform?: string;
  format?: string;
  bundle?: boolean;
  banner?: Record<string, string>;
  absWorkingDir?: string;
  loader?: Record<string, string>;
  outfile?: string;
  outdir?: string;
  outExtension?: Record<string, string>;
  mangleProps?: unknown;
  reserveProps?: unknown;
}

/** The esbuild loaders the plugin hands guarded source to. */
export type EsbuildScriptLoader = 'js' | 'jsx' | 'ts' | 'tsx';

/** What an `onLoad` callback returns. */
export interface EsbuildOnLoadResultLike {
  contents: string;
  loader: EsbuildScriptLoader;
  watchFiles?: string[];
}

/** The part of esbuild's plugin build object this plugin uses. */
export interface EsbuildPluginBuildLike {
  initialOptions: EsbuildBuildOptionsLike;
  onLoad(
    options: { filter: RegExp; namespace?: string },
    callback: (args: {
      path: string;
      namespace: string;
      with?: Record<string, string>;
    }) => EsbuildOnLoadResultLike | undefined
  ): void;
}

/** An esbuild plugin, structurally: pass it in `plugins`. */
export interface EsbuildPluginLike {
  name: string;
  setup(build: EsbuildPluginBuildLike): void;
}

export type StructEsbuildOptions = ObservationsLoaderOptions;

/**
 * What the plugin does for a build: nothing (`refusal`), or guard files, where `fileFormat`
 * `commonjs` means Node runs each output file as CommonJS, so only a file's own "use strict"
 * makes it strict.
 */
export type EsbuildPlan =
  | { refusal: string }
  | { refusal: null; fileFormat?: 'commonjs'; note?: string };

const FILTER = /\.[cm]?[jt]sx?$/;
const SCRIPT_LOADERS: ReadonlySet<string> = new Set(['js', 'jsx', 'ts', 'tsx']);
const DEFAULT_LOADERS: Readonly<Record<string, EsbuildScriptLoader>> = {
  '.js': 'js',
  '.mjs': 'js',
  '.cjs': 'js',
  '.jsx': 'jsx',
  '.ts': 'ts',
  '.mts': 'ts',
  '.cts': 'ts',
  '.tsx': 'tsx',
};
const STRICT_BANNER = '"use strict";';

function warn(message: string): void {
  try {
    console.warn(`[struct-sdk] esbuild: ${message}`);
  } catch {
    // A host's console may throw; the build must not.
  }
}

/**
 * True when the banner starts the output with a real "use strict" directive: one in the
 * directive prologue, spelled without escapes and ended by its own semicolon, so code esbuild
 * puts after the banner can't continue it into an expression (`'use strict'\n(() => …)()`).
 */
export function isStrictBanner(banner: unknown): boolean {
  if (typeof banner !== 'string') return false;
  try {
    const { program } = parse(banner, { sourceType: 'script', attachComment: false });
    return program.directives.some((directive) => {
      const literal = banner.slice(directive.value.start!, directive.value.end!);
      return (
        (literal === '"use strict"' || literal === "'use strict'") &&
        banner.slice(directive.start!, directive.end!).endsWith(';')
      );
    });
  } catch {
    return false;
  }
}

/**
 * How Node will run the build's JavaScript output, when its name alone proves it: `.mjs` is an ES
 * module and `.cjs` CommonJS wherever they sit. esbuild names a single output by `outfile`, which
 * wins over `outExtension`. A `.js` output proves nothing: a package.json written into the
 * output folder, or any folder below it, decides, and a build can't see those, so it counts as
 * CommonJS.
 */
export function outputModuleFormat(options: EsbuildBuildOptionsLike): 'module' | 'commonjs' {
  const extension = options.outfile
    ? path.extname(options.outfile)
    : (options.outExtension?.['.js'] ?? '.js');
  return extension === '.mjs' ? 'module' : 'commonjs';
}

const STRICT_OPTIONS = `add banner: { js: '${STRICT_BANNER}' } (harmless in an ES module), or name the output .mjs (outfile, or outExtension: { ".js": ".mjs" })`;

/** What the plugin does for a build with these options; see `EsbuildPlan`. */
export function esbuildPlan(options: EsbuildBuildOptionsLike): EsbuildPlan {
  if (options.platform !== 'node') {
    return {
      refusal: `platform is ${JSON.stringify(options.platform ?? 'browser')}; Observations guards go only into Node server builds (platform: "node").`,
    };
  }
  if (isStrictBanner(options.banner?.js)) return { refusal: null };
  const format = options.format ?? (options.bundle ? 'cjs' : undefined);
  const node = outputModuleFormat(options);
  if (format === 'iife') {
    return {
      refusal: `format "iife" output runs in sloppy mode, and Observations guards need strict code. Use format: "esm", or add banner: { js: '${STRICT_BANNER}' }.`,
    };
  }
  if (options.bundle) {
    if (format === 'esm' && node === 'module') return { refusal: null };
    if (format !== 'esm') {
      return {
        refusal: `format ${JSON.stringify(format)} output runs in sloppy mode, and Observations guards need strict code. Use format: "esm" and ${STRICT_OPTIONS}.`,
      };
    }
    return {
      refusal: `Node may run this ES module bundle as CommonJS, in sloppy mode: its .js name leaves that to package.json files the build can't see, and Observations guards need strict code. To add them, ${STRICT_OPTIONS}.`,
    };
  }
  if (node === 'module' && format !== 'cjs') return { refusal: null };
  if (format === 'esm') {
    return {
      refusal: `Node may run this build's ES module output as CommonJS, in sloppy mode: it isn't named .mjs, and esbuild drops each file's own "use strict" from ES module output. To add Observations guards, ${STRICT_OPTIONS}.`,
    };
  }
  return {
    refusal: null,
    fileFormat: 'commonjs',
    note: `Node may run this build's .js output as CommonJS, so only files that start with "use strict" get Observations guards. For guards in every file, ${STRICT_OPTIONS}.`,
  };
}

/** Why this build gets no guards, or null when it does. */
export function esbuildRefusal(options: EsbuildBuildOptionsLike): string | null {
  return esbuildPlan(options).refusal;
}

/**
 * The esbuild plugin. `include` and `exclude` globs narrow which files get guards, as for
 * `withStruct`; `STRUCT_OBSERVATIONS=off` at build time adds none.
 */
export function structObservations(options: StructEsbuildOptions = {}): EsbuildPluginLike {
  const preserveFileTracing = parseFileTracingMode(options.preserveFileTracing);
  const loaderOptions: ObservationsLoaderOptions = {
    ...(Array.isArray(options.include) ? { include: [...options.include] } : {}),
    ...(Array.isArray(options.exclude) ? { exclude: [...options.exclude] } : {}),
    ...(preserveFileTracing !== undefined ? { preserveFileTracing } : {}),
  };
  return {
    name: 'struct-observations',
    setup(build) {
      try {
        if (observationsSwitchedOff(process.env.STRUCT_OBSERVATIONS)) return;
        const initial = build.initialOptions ?? {};
        const plan = esbuildPlan(initial);
        if (plan.refusal !== null) {
          warn(`no Observations guards: ${plan.refusal}`);
          return;
        }
        if (plan.note !== undefined) warn(plan.note);
        // esbuild drops the transform's marker comment from each file; a banner keeps one in
        // the output, even minified, so the load hook never guards it a second time.
        const banner = initial.banner?.js;
        initial.banner = {
          ...initial.banner,
          js:
            typeof banner === 'string' && banner !== ''
              ? `${banner}\n${GUARD_MARKER}`
              : GUARD_MARKER,
        };
        if (initial.mangleProps !== undefined) {
          initial.reserveProps = reservedGuardProperties(initial.reserveProps);
        }
        const rootContext = initial.absWorkingDir ?? process.cwd();
        const loaders: Record<string, string> = { ...DEFAULT_LOADERS, ...(initial.loader ?? {}) };
        build.onLoad({ filter: FILTER, namespace: 'file' }, (args) => {
          try {
            if (isDependencyPath(args.path)) return undefined;
            // An import with attributes (`with { type: "text" }`) is esbuild's to load as asked.
            if (args.with !== undefined && Object.keys(args.with).length > 0) return undefined;
            const loader = loaders[path.extname(args.path)];
            // A file the build loads as something other than a script is not ours to change.
            if (loader === undefined || !SCRIPT_LOADERS.has(loader)) return undefined;
            const grammar = loader as EsbuildScriptLoader;
            const source = readFileSync(args.path, 'utf8');
            let earlier: RawSourceMap | string | null | undefined;
            let mapFile: string | undefined;
            const output = runObservationsLoader({
              resourcePath: args.path,
              rootContext,
              options: loaderOptions,
              source,
              inputSourceMap: mayReferenceSourceMap(source)
                ? (comments) =>
                    (earlier = earlierSourceMap(comments, pathToFileURL(args.path).href, (file) => {
                      mapFile = file;
                    }))
                : null,
              grammar,
              ...(plan.fileFormat ? { format: plan.fileFormat } : {}),
            });
            if (!output) return undefined;
            // A map that can't be read stays referenced, as the load hook leaves it.
            return {
              contents: earlier === null ? output.code : output.code + inlineSourceMap(output.map),
              loader: grammar,
              // A map file the guard read replaces esbuild's own read of it, so watch it too.
              watchFiles: mapFile === undefined ? output.checked : [...output.checked, mapFile],
            };
          } catch (error) {
            try {
              recordUnchangedFile(safeMessage(args.path), 'loader_error', safeMessage(error));
            } catch {
              // Diagnostics are best effort.
            }
            return undefined;
          }
        });
      } catch (error) {
        warn(`no Observations guards: the plugin failed to start: ${safeMessage(error)}`);
      }
    },
  };
}
