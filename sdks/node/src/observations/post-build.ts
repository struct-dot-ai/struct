/**
 * The post-build command for Observations: rewrites compiled JavaScript in place (tsc output or
 * plain JavaScript) with the in-place guard transform, so an app that runs `node dist/server.js`
 * gets the guards the load hook would add to the same files, without a preload.
 *
 * - Each file gets exactly the code the load hook produces for it (`guardModuleText`, shared),
 *   in the module format Node would give it: by extension, else the nearest package.json
 *   "type", else, with no "type", by Node's syntax detection.
 * - Files already guarded are left as they are, so running it again changes nothing.
 * - Bundled output is refused with a reason: a bundle is one file holding many modules (and
 *   often dependencies), so guards belong in the bundler (see ./esbuild.ts).
 * - A file's own source map, inline or a file next to it, is composed into an inline map
 *   appended to the file, as the load hook does; a map that can't be read leaves the file as it
 *   is. Line numbers never change, so files without a map keep their stack lines.
 */
import { randomBytes } from 'node:crypto';
import {
  closeSync,
  fchmodSync,
  openSync,
  readdirSync,
  readFileSync,
  realpathSync,
  renameSync,
  rmSync,
  statSync,
  writeFileSync,
} from 'node:fs';
import * as path from 'node:path';
import { pathToFileURL } from 'node:url';

import { parse } from '@babel/parser';

import { earlierSourceMap, mayReferenceSourceMap } from './earlier-source-map.js';
import { guardModuleText } from './load-transform.js';
import { safeMessage } from './transform/safe-message.js';
import type { RawSourceMap } from './transform/source-map.js';
import { isMarked } from './transform/transform.js';
import { clearUnchangedFiles, unchangedFiles } from './transform/unchanged-files.js';
import { observationsTarget } from './transform/webpack-loader.js';

export interface PostBuildOptions {
  /** When set, only files matching one of these globs get guards. */
  include?: string[];
  /** Files matching one of these globs get no guards. */
  exclude?: string[];
  /** Directory `include`/`exclude` paths are relative to. Default: the working directory. */
  rootDir?: string;
}

export type PostBuildOutcome =
  | { file: string; result: 'guarded'; map: 'composed' | 'none' }
  | { file: string; result: 'already_guarded' }
  | { file: string; result: 'unchanged' }
  | { file: string; result: 'bundle'; reason: string }
  | { file: string; result: 'failed'; reason: string };

export interface PostBuildReport {
  files: PostBuildOutcome[];
  guarded: number;
  alreadyGuarded: number;
  unchanged: number;
  bundles: number;
  failed: number;
}

const SCRIPT = /\.(?:c|m)?js$/;
/** Runtime helpers only bundlers emit. */
/** Each bundler runtime identifier, what it names, and whether only a call to it counts. */
const BUNDLER_RUNTIMES: readonly { name: string; runtime: string; callOnly?: true }[] = [
  { name: '__webpack_require__', runtime: 'webpack runtime (__webpack_require__)' },
  { name: '__commonJS', runtime: 'esbuild runtime (__commonJS/__toESM)' },
  { name: '__toESM', runtime: 'esbuild runtime (__commonJS/__toESM)' },
  { name: '__esm', runtime: 'esbuild runtime (__commonJS/__toESM)', callOnly: true },
  { name: '__vite_ssr_import__', runtime: 'Vite SSR runtime (__vite_ssr_import__)' },
  { name: 'parcelRequire', runtime: 'Parcel runtime (parcelRequire)' },
];
/** A cheap text check before tokenizing: any runtime name as a whole word. */
const BUNDLER_TEXT = new RegExp(`\\b(?:${BUNDLER_RUNTIMES.map(({ name }) => name).join('|')})\\b`);

/**
 * Every `.js`, `.cjs` and `.mjs` file under `target` (a folder or one file), outside
 * `node_modules`, by real path: a target that is a link is followed once, links below it are
 * not, and each file is changed where it really is, so links stay links.
 */
export function compiledFiles(target: string): string[] {
  const real = realpathSync(target);
  if (statSync(real).isFile()) return SCRIPT.test(real) ? [real] : [];
  const out: string[] = [];
  const walk = (current: string): void => {
    for (const entry of readdirSync(current, { withFileTypes: true })) {
      if (entry.name === 'node_modules') continue;
      const full = path.join(current, entry.name);
      if (entry.isDirectory()) walk(full);
      else if (entry.isFile() && SCRIPT.test(entry.name)) out.push(full);
    }
  };
  walk(real);
  return out.sort();
}

function packageType(file: string): string | undefined {
  for (let dir = path.dirname(file); ; dir = path.dirname(dir)) {
    let text: string | undefined;
    try {
      text = readFileSync(path.join(dir, 'package.json'), 'utf8');
    } catch {
      // none here
    }
    if (text !== undefined) {
      try {
        const type = (JSON.parse(text) as { type?: unknown } | null)?.type;
        // Node recognizes only these two; any other value leaves the type unspecified.
        return type === 'module' || type === 'commonjs' ? type : undefined;
      } catch {
        return undefined;
      }
    }
    if (path.dirname(dir) === dir) return undefined;
  }
}

/** Names Node's CommonJS wrapper declares; a top-level lexical declaration of one fails there. */
const WRAPPER_NAMES: ReadonlySet<string> = new Set([
  'require',
  'module',
  'exports',
  '__filename',
  '__dirname',
]);

function patternNames(node: unknown, out: string[]): void {
  if (!node || typeof node !== 'object') return;
  const n = node as { type?: string } & Record<string, unknown>;
  if (n.type === 'Identifier') out.push(n.name as string);
  else if (n.type === 'ObjectPattern') {
    for (const p of n.properties as { value?: unknown; argument?: unknown }[]) {
      patternNames(p.value ?? p.argument, out);
    }
  } else if (n.type === 'ArrayPattern') {
    for (const e of n.elements as unknown[]) patternNames(e, out);
  } else if (n.type === 'AssignmentPattern') patternNames(n.left, out);
  else if (n.type === 'RestElement') patternNames(n.argument, out);
}

/**
 * True when Node runs a `.js` with no package "type" as an ES module: it has import/export,
 * `import.meta` or top-level `await`, or it declares one of the CommonJS wrapper's names with
 * `let`, `const` or `class` at the top level, which fails as CommonJS (Node's syntax detection).
 */
function hasModuleSyntax(text: string): boolean {
  let program: ReturnType<typeof parse>['program'];
  try {
    program = parse(text, {
      sourceType: 'unambiguous',
      allowReturnOutsideFunction: true,
      attachComment: false,
      errorRecovery: true,
    }).program;
  } catch {
    return false;
  }
  if (program.sourceType === 'module') return true;
  for (const statement of program.body) {
    const names: string[] = [];
    if (statement.type === 'VariableDeclaration' && statement.kind !== 'var') {
      for (const declarator of statement.declarations) patternNames(declarator.id, names);
    } else if (statement.type === 'ClassDeclaration' && statement.id) {
      names.push(statement.id.name);
    }
    if (names.some((name) => WRAPPER_NAMES.has(name))) return true;
  }
  return false;
}

/**
 * The module format Node gives the file: by extension, else the nearest package.json "type",
 * else (no "type") ES module when the text has module syntax, as Node's syntax detection does.
 */
export function nodeFormat(file: string, text?: string): 'module' | 'commonjs' {
  if (file.endsWith('.mjs')) return 'module';
  if (file.endsWith('.cjs')) return 'commonjs';
  const type = packageType(file);
  if (type === 'module') return 'module';
  if (type !== undefined) return 'commonjs';
  const source = text ?? readFileSync(file, 'utf8');
  return hasModuleSyntax(source) ? 'module' : 'commonjs';
}

/** The map the file's own `sourceMappingURL` comment names, read from real comment tokens. */
function ownSourceMap(text: string, url: string): RawSourceMap | string | null | undefined {
  if (!mayReferenceSourceMap(text)) return undefined;
  let comments: readonly { value: string }[];
  try {
    comments =
      parse(text, {
        sourceType: 'unambiguous',
        allowReturnOutsideFunction: true,
        allowAwaitOutsideFunction: true,
        attachComment: false,
        errorRecovery: true,
      }).comments ?? [];
  } catch {
    // The transform reports a file it can't parse.
    return undefined;
  }
  return earlierSourceMap(comments, url);
}

function sourceCount(map: RawSourceMap | string | undefined): number {
  if (map === undefined) return 0;
  try {
    const parsed = (typeof map === 'string' ? JSON.parse(map) : map) as { sources?: unknown };
    return Array.isArray(parsed?.sources) ? parsed.sources.length : 0;
  } catch {
    return 0;
  }
}

/** Why a file looks like bundled output, or null. */
export function bundleReason(
  source: string,
  map: RawSourceMap | string | undefined
): string | null {
  const sources = sourceCount(map);
  if (sources > 1) return `its source map lists ${sources} source files`;
  const runtime = bundlerRuntime(source);
  return runtime === null ? null : `it contains the ${runtime}`;
}

/**
 * The bundler runtime the file's code names, or null. Only identifiers count (`__esm` only when
 * called), so a string or comment that mentions one doesn't make a file a bundle.
 */
function bundlerRuntime(source: string): string | null {
  const named = BUNDLER_TEXT.exec(source);
  if (named === null) return null;
  let tokens: readonly unknown[];
  try {
    tokens =
      parse(source, {
        sourceType: 'unambiguous',
        allowReturnOutsideFunction: true,
        allowAwaitOutsideFunction: true,
        attachComment: false,
        errorRecovery: true,
        tokens: true,
      }).tokens ?? [];
  } catch {
    // A file Babel can't read is no file to guard; keep it out as the text suggests.
    return BUNDLER_RUNTIMES.find(({ name }) => name === named[0])!.runtime;
  }
  const label = (token: unknown) =>
    (token as { type?: { label?: unknown } } | undefined)?.type?.label;
  for (let index = 0; index < tokens.length; index++) {
    if (label(tokens[index]) !== 'name') continue;
    const value = (tokens[index] as { value?: unknown }).value;
    if (typeof value !== 'string') continue;
    const entry = BUNDLER_RUNTIMES.find(({ name }) => name === value);
    if (entry === undefined) continue;
    if (entry.callOnly && label(tokens[index + 1]) !== '(') continue;
    return entry.runtime;
  }
  return null;
}

/**
 * Writes through a temporary file this run creates exclusively (a random name, `wx`) next to the
 * file, with the file's permission bits set after creation so the umask can't narrow them, then
 * renames it over the file, so a reader never sees half a file. On failure it removes only the
 * temporary file it created.
 */
function replaceFile(file: string, text: string): void {
  const mode = statSync(file).mode & 0o7777;
  const temporary = `${file}.struct-${randomBytes(6).toString('hex')}.tmp`;
  const fd = openSync(temporary, 'wx', 0o600);
  try {
    try {
      writeFileSync(fd, text);
      fchmodSync(fd, mode);
    } finally {
      closeSync(fd);
    }
    renameSync(temporary, file);
  } catch (error) {
    try {
      rmSync(temporary, { force: true });
    } catch {
      // Leave what can't be removed; the error below names the file.
    }
    throw error;
  }
}

/** Guards one compiled file in place. Never throws. */
export function transformCompiledFile(
  file: string,
  options: PostBuildOptions = {}
): PostBuildOutcome {
  try {
    const source = readFileSync(file, 'utf8');
    if (isMarked(source)) return { file, result: 'already_guarded' };
    const rootDir = options.rootDir ?? process.cwd();
    const include = options.include ?? [];
    const exclude = options.exclude ?? [];
    // A file the loader would skip anyway reports no map or bundle trouble.
    if (
      !observationsTarget({
        resourcePath: file,
        rootContext: rootDir,
        options: { include, exclude },
      })
    ) {
      return { file, result: 'unchanged' };
    }
    const url = pathToFileURL(file).href;
    const map = ownSourceMap(source, url);
    // An empty inline map names a map but holds none: it can't be read either.
    if (map === null || map === '') {
      return { file, result: 'failed', reason: "its source map can't be read" };
    }
    const bundle = bundleReason(source, map);
    if (bundle !== null) return { file, result: 'bundle', reason: bundle };
    clearUnchangedFiles();
    const output = guardModuleText({
      url,
      text: source,
      rootDir,
      include,
      exclude,
      format: nodeFormat(file, source),
      register: false,
      relativeSources: true,
    });
    if (!output) {
      const failure = unchangedFiles().files.find((entry) => entry.file === file);
      return failure
        ? {
            file,
            result: 'failed',
            reason: failure.detail ? `${failure.reason}: ${failure.detail}` : failure.reason,
          }
        : { file, result: 'unchanged' };
    }
    replaceFile(file, output.code);
    return { file, result: 'guarded', map: map === undefined ? 'none' : 'composed' };
  } catch (error) {
    return { file, result: 'failed', reason: safeMessage(error) };
  }
}

/** Guards every compiled file under each target (a folder or one file). */
export function transformCompiledOutput(
  targets: string[],
  options: PostBuildOptions = {}
): PostBuildReport {
  const report: PostBuildReport = {
    files: [],
    guarded: 0,
    alreadyGuarded: 0,
    unchanged: 0,
    bundles: 0,
    failed: 0,
  };
  const seen = new Set<string>();
  for (const target of targets) {
    let files: string[];
    try {
      files = compiledFiles(target);
    } catch (error) {
      report.files.push({
        file: path.resolve(target),
        result: 'failed',
        reason: safeMessage(error),
      });
      report.failed++;
      continue;
    }
    for (const file of files) {
      // Overlapping targets name a file once.
      if (seen.has(file)) continue;
      seen.add(file);
      const outcome = transformCompiledFile(file, options);
      report.files.push(outcome);
      if (outcome.result === 'guarded') report.guarded++;
      else if (outcome.result === 'already_guarded') report.alreadyGuarded++;
      else if (outcome.result === 'unchanged') report.unchanged++;
      else if (outcome.result === 'bundle') report.bundles++;
      else report.failed++;
    }
  }
  return report;
}
