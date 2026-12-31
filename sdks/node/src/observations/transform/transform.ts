/**
 * The in-place guard transform for Observations on Node.
 *
 * It turns one source file into the same file with a dormant guard at the top of
 * each eligible named function, plus a composed source map.
 *
 * Guard placement rules:
 * - Text is only inserted, never moved or reprinted, and no inserted text holds a
 *   line break. Comments stay; line numbers stay.
 * - The guard talks to the runtime only through the per-module header below and the
 *   `enter`/`exit` calls of the seam contract. It never imports the runtime.
 * - `transform` never throws. A file it can't or mustn't change comes back as
 *   `{ unchanged: true, reason }`.
 */
import { parse, type ParserOptions } from '@babel/parser';
import type * as t from '@babel/types';
import MagicString from 'magic-string';

import {
  normalizeFileTracingMode,
  type FileTracingMode,
  type NormalizedFileTracingMode,
} from '../options.js';
import {
  K_DIRECT,
  analyzeFileTracingScopes,
  collectVarNames,
  isDirectTracedMemberExpr,
  isTracingAssignmentOperator,
  parameterExtractsTracedApi,
  patternExtractsTracedApi,
  patternNames,
  resolveInScopes,
  startsTracing,
  staticSpecifier,
  unwrapTypeExpr as unwrap,
  type ScopeFrame,
  type ScopeTable,
} from './file-tracing-scopes.js';
import { GUARD_MARKER, isMarked } from './marker.js';
import { parserPlugins } from './parser-options.js';
import { SOURCE_EXTENSION, pathExclusion } from './path-exclusion.js';
import { safeMessage } from './safe-message.js';
import { composeSourceMaps, parseSourceMap, type RawSourceMap } from './source-map.js';

export type { FileTracingMode } from '../options.js';
export type { RawSourceMap } from './source-map.js';

/** `Symbol.for` key of the guard runtime on `globalThis` (seam A). */
export const RUNTIME_SYMBOL_KEY = 'struct.observations.runtime/1';

export { GUARD_MARKER, isMarked } from './marker.js';

export type SiteKind = 'function' | 'arrow' | 'method';

/** One guarded function. Its index in `sites` is its slot index. */
export interface GuardSite {
  symbol: string;
  /** 1-based line of the function in the input source. */
  line: number;
  /** 0-based column of the function in the input source. */
  column: number;
  /** Parameter names in order; `null` for a destructured or rest parameter. */
  params: (string | null)[];
  async: boolean;
  kind: SiteKind;
}

export type SkipReason = 'operation_ambiguous' | 'unsupported_capability';

export type SkipDetail =
  | 'sloppy_mode'
  | 'ambiguous_symbol'
  | 'declaration_scope'
  | 'generator'
  | 'constructor'
  | 'accessor'
  | 'class_field'
  | 'symbol_grammar'
  | 'finally_return'
  | 'compiler_helper'
  | 'file_tracing'
  | 'ignored';

/** A named function that got no guard, so binding can report why. */
export interface SkippedFunction {
  symbol: string;
  reason: SkipReason;
  detail: SkipDetail;
  line: number;
  column: number;
}

export type SourceMapInput =
  | RawSourceMap
  | string
  | null
  | ((comments: readonly { value: string }[]) => RawSourceMap | string | null | undefined);

export interface TransformOptions {
  /** Path of the file, used for language detection, the source map and, by default, the header. */
  filename: string;
  /** The path the header records as the module's file, when it isn't `filename`. */
  recordedFile?: string;
  /** npm package name of the package the file belongs to. */
  packageName: string;
  /** The file's path inside its package, with `/` separators. */
  pathInPackage: string;
  /** A source map from an earlier step, composed into the result. */
  sourceMap?: SourceMapInput;
  includeSourceContent?: boolean;
  /** The module format when the caller knows it (the load-time hook does). */
  format?: 'module' | 'commonjs';
  /**
   * Parse as TypeScript whatever the extension: Node said `module-typescript` or
   * `commonjs-typescript`, so it will strip types after the hooks. Default: by extension.
   */
  typescript?: boolean;
  /**
   * The grammar the caller's compiler parses the file with when it isn't the extension's (an
   * esbuild `loader` setting such as `{ '.js': 'ts' }`): TypeScript for `ts` and `tsx`, JSX for
   * `tsx`, `jsx` and `js`. Default: by extension.
   */
  grammar?: SourceGrammar;
  /**
   * Protect Next.js / Turbopack NFT file tracing from guard wrappers.
   * - `'function'` or `true`: skip individual functions that directly call or reference
   *   NFT-traced Node APIs (`file_tracing`).
   * - `'file'`: leave the entire file unchanged (`file_tracing`) when any NFT-traced API is used.
   * - `false` or omitted: disabled.
   */
  preserveFileTracing?: FileTracingMode;
}

/** A parser grammar, named as esbuild's script loaders are. */
export type SourceGrammar = 'js' | 'jsx' | 'ts' | 'tsx';

export type UnchangedReason =
  | 'already_marked'
  | 'node_modules'
  | 'next_output'
  | 'test_file'
  | 'declaration_file'
  | 'unsupported_extension'
  | 'use_client'
  | 'temporal_workflow'
  | 'file_tracing'
  | 'ignored'
  | 'sloppy_mode'
  | 'no_functions'
  | 'reserved_identifier'
  | 'shadowed_global'
  | 'parse_error'
  | 'source_map_error'
  | 'transform_error';

export interface TransformResult {
  code: string;
  map: RawSourceMap;
  /** `target.module` for this file: package name plus path inside the package. */
  moduleId: string;
  sites: GuardSite[];
  skipped: SkippedFunction[];
  marked: true;
}

export interface TransformUnchanged {
  unchanged: true;
  reason: UnchangedReason;
  /** Parser or transform message for `parse_error`, `source_map_error`, `transform_error`. */
  detail?: string;
  /**
   * For `sloppy_mode`: every named function, each `unsupported_capability`, so a loaded module
   * can register what it left unguarded and a definition naming one reports why.
   */
  skipped?: SkippedFunction[];
}

/**
 * Names the guard declares. A source that already contains the prefix anywhere
 * (a binding, a reference, a property, even a string or comment) is left
 * unchanged as `reserved_identifier`, so an injected name can never shadow,
 * redeclare or be shadowed by the app's own.
 */
const RESERVED_PREFIX = '__struct_obs_';
const M = '__struct_obs_m'; // the module's object whose `enter` starts an observed call
const X = '__struct_obs_x'; // the module's function that ends an observed call
const H = '__struct_obs_h'; // the module's runtime handle
const S = '__struct_obs_s'; // the module's slot array
const G = '__struct_obs_g'; // the runtime or lazy registry, read once in the header
const Y = '__struct_obs_y'; // the runtime symbol, in the header
const D = '__struct_obs_d'; // this module's record, in the header
const L = '__struct_obs_l'; // the registry's module list, in the header
const I = '__struct_obs_i'; // compaction index, in the header
const J = '__struct_obs_j'; // compaction write index, in the header
const Q = '__struct_obs_q'; // compaction entry, in the header

interface CallLocals {
  token: string;
  kind: string;
  result: string;
  error: string;
}

const LONG_LOCALS: CallLocals = {
  token: '__struct_obs_t',
  kind: '__struct_obs_k',
  result: '__struct_obs_r',
  error: '__struct_obs_e',
};
const SHORT_LOCALS: CallLocals = { token: '$t', kind: '$k', result: '$r', error: '$e' };
/** A short name as a guard writes it: numbered by its slot. */
const SHORT_NAME = /^\$[tkre]\d+$/;

const SEGMENT = /^[A-Za-z_][A-Za-z0-9_]*$/;
/**
 * Helpers Babel and SWC copy into compiled files (`_defineProperty`, `_define_property`), named
 * in camel case without the leading underscore. Babel's and `@swc/helpers`' own lists, plus
 * the CommonJS module helpers both write.
 */
const COMPILER_HELPERS = new Set(
  (
    'AwaitValue OverloadYield applyDecoratedDescriptor applyDecs applyDecs2203 applyDecs2203R ' +
    'applyDecs2301 applyDecs2305 applyDecs2311 arrayLikeToArray arrayWithHoles ' +
    'arrayWithoutHoles assertClassBrand assertThisInitialized asyncGenerator ' +
    'asyncGeneratorDelegate asyncIterator asyncToGenerator awaitAsyncGenerator awaitValue ' +
    'callSpread callSuper checkInRHS checkPrivateRedeclaration classApplyDescriptorDestructure ' +
    'classApplyDescriptorDestructureSet classApplyDescriptorGet classApplyDescriptorSet ' +
    'classApplyDescriptorUpdate classCallCheck classCheckPrivateStaticAccess ' +
    'classCheckPrivateStaticFieldDescriptor classExtractFieldDescriptor classNameTDZError ' +
    'classNameTdzError classPrivateFieldDestructure classPrivateFieldDestructureSet ' +
    'classPrivateFieldGet classPrivateFieldGet2 classPrivateFieldInit classPrivateFieldInitSpec ' +
    'classPrivateFieldLooseBase classPrivateFieldLooseKey classPrivateFieldSet ' +
    'classPrivateFieldSet2 classPrivateFieldUpdate classPrivateGetter classPrivateMethodGet ' +
    'classPrivateMethodInit classPrivateMethodInitSpec classPrivateMethodSet classPrivateSetter ' +
    'classStaticPrivateFieldDestructure classStaticPrivateFieldDestructureSet ' +
    'classStaticPrivateFieldSpecGet classStaticPrivateFieldSpecSet ' +
    'classStaticPrivateFieldUpdate classStaticPrivateMethodGet classStaticPrivateMethodSet ' +
    'construct createClass createForOfIteratorHelper createForOfIteratorHelperLoose ' +
    'createModuleNsFilter createSuper decorate defaults defineAccessor ' +
    'defineEnumerableProperties defineProperties defineProperty dispose export exportStar ' +
    'extends filterModuleNamespace get getPrototypeOf getRequireWildcardCache identity ' +
    'immutableUint8Array importDeferProxy inherits inheritsLoose initializerDefineProperty ' +
    'initializerWarningHelper instanceof interopRequireDefault interopRequireWildcard ' +
    'isNativeFunction isNativeReflectConstruct iterableToArray iterableToArrayLimit ' +
    'iterableToArrayLimitLoose jsx maybeArrayLike newArrowCheck nonIterableRest ' +
    'nonIterableSpread nullishReceiverError objectDestructuringEmpty objectSpread objectSpread2 ' +
    'objectSpreadProps objectWithoutProperties objectWithoutPropertiesLoose overloadYield ' +
    'possibleConstructorReturn processResponse readOnlyError regenerator regeneratorAsync ' +
    'regeneratorAsyncGen regeneratorAsyncIterator regeneratorDefine regeneratorKeys ' +
    'regeneratorRuntime regeneratorValues set setFunctionName setPrototypeOf ' +
    'skipFirstGeneratorNext slicedToArray slicedToArrayLoose superPropBase superPropGet ' +
    'superPropSet taggedTemplateLiteral taggedTemplateLiteralLoose tdz temporalRef ' +
    'temporalUndefined throw toArray toConsumableArray toPrimitive toPropertyKey toSetter ' +
    'tsAddDisposableResource tsDecorate tsDisposeResources tsGenerator tsMetadata tsParam ' +
    'tsRewriteRelativeImportExtension tsRewriteRelativeImportExtensions tsValues typeOf typeof ' +
    'unsupportedIterableToArray update using usingCtx wrapAsyncGenerator wrapNativeSuper ' +
    'wrapRegExp writeOnlyError'
  ).split(' ')
);
/** Unprefixed helpers that Babel and SWC write only next to the helper that calls them. */
const HELPER_COMPANIONS: ReadonlyMap<string, readonly string[]> = new Map([
  ['ownKeys', ['objectSpread', 'objectSpread2', 'objectSpreadProps']],
  ['asyncGeneratorStep', ['asyncToGenerator']],
]);
const TEMPORAL_WORKFLOW = '@temporalio/workflow';

export { pathExclusion };

export function moduleIdFor(packageName: string, pathInPackage: string): string {
  const inner = pathInPackage.replace(/\\/g, '/').replace(/^\.?\//, '');
  return `${packageName}/${inner}`;
}

export function transform(
  source: string,
  options: TransformOptions
): TransformResult | TransformUnchanged {
  try {
    return transformUnsafe(source, options);
  } catch (error) {
    return { unchanged: true, reason: 'transform_error', detail: messageOf(error) };
  }
}

function transformUnsafe(
  source: string,
  options: TransformOptions
): TransformResult | TransformUnchanged {
  if (isMarked(source)) return { unchanged: true, reason: 'already_marked' };
  const excluded = pathExclusion(options.filename);
  if (excluded) return { unchanged: true, reason: excluded };
  if (source.includes(RESERVED_PREFIX)) return { unchanged: true, reason: 'reserved_identifier' };

  const extension = SOURCE_EXTENSION.exec(options.filename.replace(/\\/g, '/'))?.[1] ?? 'js';
  let program: t.Program;
  let comments: t.Comment[];
  try {
    const file = parse(
      source,
      parserOptions(extension, options.format, options.typescript === true, options.grammar)
    );
    program = file.program;
    comments = file.comments ?? [];
  } catch (error) {
    return { unchanged: true, reason: 'parse_error', detail: messageOf(error) };
  }
  // The text check above misses escaped spellings (`\u005f_struct_obs_t`); decoded
  // identifier names catch them.
  const survey = surveyNames(program);
  if (survey === null) return { unchanged: true, reason: 'reserved_identifier' };
  const { locals } = survey;
  // The header reads these globals by name, so a module binding of one would be
  // called or read instead.
  const moduleNames = moduleScopeNames(program);
  if ([...HEADER_GLOBALS].some((name) => moduleNames.has(name))) {
    return { unchanged: true, reason: 'shadowed_global' };
  }

  if (program.directives.some((d) => d.value.value === 'use client')) {
    return { unchanged: true, reason: 'use_client' };
  }
  if (isFileIgnored(source, comments, program)) {
    return { unchanged: true, reason: 'ignored' };
  }
  const useServer = program.directives.some((d) => d.value.value === 'use server');
  const fileTracingMode = normalizeFileTracingMode(options.preserveFileTracing);
  // Strict means ES module syntax, an ES module format or extension, or 'use strict'.
  // Exception: when the caller says Node will run the file as CommonJS (the load hook
  // passes Node's format), only 'use strict' counts. Node strips a type-only export and
  // runs the rest as sloppy CommonJS, so module syntax there proves nothing. Without a
  // format (the build-time loader, before TypeScript compiles the file), module syntax
  // still counts: the compiler emits strict CommonJS for any module, even a `.cts` whose
  // only export is a type or `export =`.
  const format = moduleFormat(extension, options.format);
  const strict =
    format === 'module' ||
    (program.sourceType === 'module' && options.format !== 'commonjs') ||
    program.directives.some((d) => d.value.value === 'use strict');

  const helpers = compilerHelpers(program.body);
  const scopeTable: ScopeTable | null =
    fileTracingMode !== 'off' && survey.mayTrace
      ? analyzeFileTracingScopes(program, moduleNames, loadsAtRunTime)
      : null;
  const runWalk = (exportNames: Map<t.Node, string | null> = new Map()): Walker => {
    const walker = new Walker(helpers, exportNames, {
      source,
      comments,
      useServer,
      scopeTable,
    });
    walker.statements(program.body, '', null);
    return walker;
  };
  let walk = runWalk();
  const renamed = exportedClassNames(moduleNames, walk);
  if (renamed) walk = runWalk(renamed);
  if (walk.temporalWorkflow) return { unchanged: true, reason: 'temporal_workflow' };
  const { sites, skipped, guarded } = decide(walk.functions, fileTracingMode);
  if (!strict) {
    return {
      unchanged: true,
      reason: 'sloppy_mode',
      skipped: [
        ...sites.map((site) => ({
          symbol: site.symbol,
          reason: 'unsupported_capability' as const,
          detail: 'sloppy_mode' as const,
          line: site.line,
          column: site.column,
        })),
        ...skipped,
      ],
    };
  }
  if (fileTracingMode === 'file' && walk.hasFileTracing) {
    return {
      unchanged: true,
      reason: 'file_tracing',
      skipped: [
        ...sites.map((site) => ({
          symbol: site.symbol,
          reason: 'unsupported_capability' as const,
          detail: 'file_tracing' as const,
          line: site.line,
          column: site.column,
        })),
        ...skipped,
      ],
    };
  }
  if (sites.length === 0 && skipped.length === 0) {
    return { unchanged: true, reason: 'no_functions' };
  }

  const moduleId = moduleIdFor(options.packageName, options.pathInPackage);
  const edits = new MagicString(source);
  const position = headerPosition(source, comments, program);
  if (!position) return { unchanged: true, reason: 'no_functions' };
  edits.appendRight(
    position.at,
    position.lead + header(moduleId, options.recordedFile ?? options.filename, sites, skipped)
  );

  const ordered: { seq: number; apply: () => void }[] = [];
  for (const [info, slot] of guarded) {
    const own = numbered(locals, slot);
    ordered.push({ seq: info.seq, apply: () => guardFunction(edits, source, info, slot, own) });
    for (const ret of info.returns) {
      if (ret.node.argument || info.cancellableReturn) {
        ordered.push({ seq: ret.seq, apply: () => recordReturn(edits, source, ret.node, own.result) });
      }
    }
    for (const { node, seq } of info.finalizers) {
      ordered.push({ seq, apply: () => restoreReturn(edits, node, own) });
    }
  }
  ordered.sort((a, b) => a.seq - b.seq);
  for (const edit of ordered) edit.apply();

  const code = edits.toString();
  const earlier = typeof options.sourceMap === 'function' ? options.sourceMap(comments) : options.sourceMap;
  let map: RawSourceMap = {
    ...edits.generateMap({
      hires: 'boundary',
      source: options.filename,
      includeContent: (options.includeSourceContent ?? true) && !earlier,
    }),
  };
  if (earlier) {
    try {
      map = composeSourceMaps(map, parseSourceMap(earlier));
    } catch (error) {
      return { unchanged: true, reason: 'source_map_error', detail: messageOf(error) };
    }
  }
  return { code, map, moduleId, sites, skipped, marked: true };
}

/** The format Node will run the file as: the caller's, else what the extension fixes. */
function moduleFormat(
  extension: string,
  format: TransformOptions['format']
): 'module' | 'commonjs' | undefined {
  if (format) return format;
  if (extension === 'mjs' || extension === 'mts') return 'module';
  if (extension === 'cjs' || extension === 'cts') return 'commonjs';
  return undefined;
}

function parserOptions(
  extension: string,
  format: TransformOptions['format'],
  forceTypescript: boolean,
  grammar: SourceGrammar | undefined
): ParserOptions {
  const plugins = parserPlugins(grammar ?? extension, forceTypescript);
  // A file Node will run as an ES module parses as one, even without import/export.
  const known = moduleFormat(extension, format);
  return {
    sourceType: known === 'module' ? 'module' : 'unambiguous',
    plugins,
    allowReturnOutsideFunction: known === 'commonjs' || (known === undefined && extension === 'js'),
    attachComment: false,
    createParenthesizedExpressions: false,
    errorRecovery: false,
  };
}

function messageOf(error: unknown): string {
  return safeMessage(error);
}

// ---------------------------------------------------------------------------
// Finding named functions

type FunctionNode =
  | t.FunctionDeclaration
  | t.FunctionExpression
  | t.ArrowFunctionExpression
  | t.ObjectMethod
  | t.ClassMethod
  | t.ClassPrivateMethod;

interface ReturnInfo {
  node: t.ReturnStatement;
  seq: number;
}

interface Finalizer {
  node: t.BlockStatement;
  seq: number;
}

interface FunctionInfo {
  node: FunctionNode;
  seq: number;
  symbol: string;
  kind: SiteKind;
  noThis: boolean;
  exclusion: SkipDetail | null;
  returns: ReturnInfo[];
  /** The object literal or class an accessor belongs to, to pair its getter and setter. */
  container: t.Node | null;
  /** A return sits in a `finally` inside the protected part of another `try`/`finally`. */
  finallyReturn: boolean;
  /**
   * A return sits inside a `try`, so the call can go on after it: a `finally` breaks or continues,
   * or a `catch` swallows what closing a `for...of` iterator throws.
   */
  cancellableReturn: boolean;
  /** The `finally` blocks with a return that a `catch` in the same block can cancel. */
  finalizers: Set<Finalizer>;
  /** The function body directly calls or references an NFT-traced Node API. */
  fileTracing: boolean;
}

/** Keys that never hold runtime code worth visiting. */
const SKIP_KEYS = new Set([
  'type',
  'start',
  'end',
  'loc',
  'range',
  'extra',
  'leadingComments',
  'trailingComments',
  'innerComments',
  'typeAnnotation',
  'returnType',
  'typeParameters',
  'typeArguments',
  'superTypeParameters',
  'superTypeArguments',
  'implements',
  'predicate',
  'directives',
]);

function join(path: string | null, name: string | null): string | null {
  if (path === null || name === null) return null;
  return path === '' ? name : `${path}.${name}`;
}

function helperName(name: string): string | null {
  if (!name.startsWith('_')) return null;
  const camel = name.replace(/^_+/, '').replace(/_([a-z0-9])/g, (_, c: string) => c.toUpperCase());
  if (COMPILER_HELPERS.has(camel)) return camel;
  const base = camel.replace(/\d+$/, '');
  return COMPILER_HELPERS.has(base) ? base : null;
}

/**
 * The module-level function declarations that are compiler helpers: a known helper name, or an
 * unprefixed helper written beside the helper that calls it.
 */
function compilerHelpers(body: t.Statement[]): Set<t.Node> {
  const declarations = body.filter(
    (node): node is t.FunctionDeclaration => node.type === 'FunctionDeclaration' && node.id != null
  );
  const found = new Set<string>();
  for (const node of declarations) {
    const name = helperName(node.id!.name);
    if (name !== null) found.add(name);
  }
  const helpers = new Set<t.Node>();
  for (const node of declarations) {
    const companions = HELPER_COMPANIONS.get(node.id!.name);
    if (helperName(node.id!.name) !== null || companions?.some((name) => found.has(name))) {
      helpers.add(node);
    }
  }
  return helpers;
}

function validSymbol(symbol: string): boolean {
  return symbol.split('.').every((segment) => SEGMENT.test(segment));
}

/**
 * A non-computed key as one symbol segment. A quoted key that isn't a plain
 * identifier (`'a.b'`, `'my-key'`) stays one segment, in quotes, so it can't be
 * mistaken for a nested path; the quotes put it outside the symbol grammar, so
 * it is reported as `symbol_grammar` instead of being guarded.
 */
function keyName(key: t.Node, computed: boolean): string | null {
  if (computed) return null;
  if (key.type === 'Identifier') return key.name;
  if (key.type === 'StringLiteral') {
    return SEGMENT.test(key.value) ? key.value : JSON.stringify(key.value);
  }
  return null;
}

/** Dotted name of an assignment target, or null when it isn't a plain name. */
function assignmentName(left: t.Node): string | null {
  const parts: string[] = [];
  let current: t.Node = left;
  while (current.type === 'MemberExpression') {
    const name = keyName(current.property, current.computed);
    if (name === null) return null;
    parts.unshift(name);
    current = current.object;
  }
  if (current.type !== 'Identifier') return null;
  parts.unshift(current.name);
  // CommonJS exports are named as the export itself: `exports.handler` -> `handler`.
  if (parts[0] === 'module' && parts[1] === 'exports') return parts.slice(2).join('.');
  if (parts[0] === 'exports') return parts.slice(1).join('.');
  return parts.join('.');
}

interface ExportedClass {
  node: t.ClassExpression;
  path: string | null;
  name: string;
  start: number;
  end: number;
}

function commonJsExportName(left: t.Node): string | null {
  let root: t.Node = left;
  while (root.type === 'MemberExpression') {
    if (
      root.object.type === 'Identifier' &&
      root.object.name === 'module' &&
      keyName(root.property, root.computed) === 'exports'
    ) {
      break;
    }
    root = root.object;
  }
  const isExports =
    (root.type === 'Identifier' && root.name === 'exports') || root.type === 'MemberExpression';
  if (!isExports) return null;
  const name = assignmentName(left);
  return name ? name : null;
}

/**
 * A class assigned to `module.exports` takes its own name only when that name is
 * free: the module scope binds no such name, no CommonJS export has it, and no
 * function outside the class's own body has a symbol under it (its superclass
 * expression counts as outside). Otherwise it is named `default`; when that is
 * taken too, it gets no name, as before it had one. Returns the names to walk the
 * module again with, or null when every exported class keeps its own name.
 */
function exportedClassNames(
  moduleNames: Set<string>,
  walk: Walker
): Map<t.Node, string | null> | null {
  if (walk.exported.length === 0) return null;
  const inExported = new Set<number>();
  for (const { start, end } of walk.exported) {
    for (let i = start; i < end; i++) inExported.add(i);
  }
  const others = walk.functions.filter((_, i) => !inExported.has(i)).map((info) => info.symbol);
  const free = (path: string | null, name: string): boolean => {
    const prefix = join(path, name);
    if (prefix === null) return true;
    if (path === '' && (moduleNames.has(name) || walk.commonJsExports.has(name))) return false;
    return !others.some((symbol) => symbol === prefix || symbol.startsWith(`${prefix}.`));
  };
  const names = new Map<t.Node, string | null>();
  let changed = false;
  for (const { node, path, name } of walk.exported) {
    const chosen = free(path, name) ? name : free(path, 'default') ? 'default' : null;
    names.set(node, chosen);
    if (chosen !== name) changed = true;
  }
  return changed ? names : null;
}

function isTemporalWorkflow(value: unknown): boolean {
  return (
    typeof value === 'string' &&
    (value === TEMPORAL_WORKFLOW || value.startsWith(`${TEMPORAL_WORKFLOW}/`))
  );
}

const IGNORE_PRAGMA = /^\s*struct-observations:ignore(?:\b|$)/;
const BLANK_LINE = /\r?\n[ \t]*\r?\n/;

/** Index of the last comment ending at or before `start`, or -1 when none exists. */
function lastCommentBefore(comments: t.Comment[], start: number): number {
  let lo = 0;
  let hi = comments.length - 1;
  let result = -1;
  while (lo <= hi) {
    const mid = (lo + hi) >>> 1;
    const end = comments[mid]!.end;
    if (end != null && end <= start) {
      result = mid;
      lo = mid + 1;
    } else {
      hi = mid - 1;
    }
  }
  return result;
}

/** Walks the immediately adjacent leading-comment chain before `start` (stopping on code or a blank line). */
function matchLeadingComment(
  source: string,
  comments: t.Comment[],
  start: number,
  predicate: (comment: t.Comment) => boolean
): boolean {
  let at = start;
  for (let i = lastCommentBefore(comments, start); i >= 0; i--) {
    const comment = comments[i]!;
    if (comment.start == null || comment.end == null || comment.end > at) continue;
    const gap = source.slice(comment.end, at);
    if (gap.trim() !== '' || BLANK_LINE.test(gap)) return false;
    if (predicate(comment)) return true;
    at = comment.start;
  }
  return false;
}

function commentAttachedTo(
  source: string,
  comments: t.Comment[],
  target: t.Comment,
  start: number
): boolean {
  return matchLeadingComment(source, comments, start, (comment) => comment === target);
}

function hasLeadingIgnore(
  source: string,
  comments: t.Comment[],
  start: number | null | undefined
): boolean {
  if (start == null || comments.length === 0) return false;
  return matchLeadingComment(source, comments, start, (comment) =>
    IGNORE_PRAGMA.test(comment.value)
  );
}

function isFunctionDefiningStatement(stmt: t.Statement): boolean {
  switch (stmt.type) {
    case 'FunctionDeclaration':
    case 'ClassDeclaration':
      return true;
    case 'ExportDefaultDeclaration': {
      const decl = unwrap(stmt.declaration);
      return (
        decl?.type === 'FunctionDeclaration' ||
        decl?.type === 'FunctionExpression' ||
        decl?.type === 'ArrowFunctionExpression' ||
        decl?.type === 'ClassDeclaration' ||
        decl?.type === 'ClassExpression'
      );
    }
    case 'ExportNamedDeclaration':
      return stmt.declaration != null && isFunctionDefiningStatement(stmt.declaration);
    case 'VariableDeclaration':
      return stmt.declarations.some((d) => {
        const init = unwrap(d.init);
        return (
          init?.type === 'FunctionExpression' ||
          init?.type === 'ArrowFunctionExpression' ||
          init?.type === 'ClassExpression'
        );
      });
    case 'ExpressionStatement': {
      const expr = stmt.expression;
      if (expr.type === 'AssignmentExpression' && expr.operator === '=') {
        const right = unwrap(expr.right);
        return (
          right?.type === 'FunctionExpression' ||
          right?.type === 'ArrowFunctionExpression' ||
          right?.type === 'ClassExpression'
        );
      }
      return false;
    }
    default:
      return false;
  }
}

function isFileIgnored(source: string, comments: t.Comment[], program: t.Program): boolean {
  const firstStmt = program.body[0];
  const cutoff = firstStmt?.start ?? source.length;
  for (const comment of comments) {
    if (comment.start == null || comment.end == null || comment.end > cutoff) continue;
    if (!IGNORE_PRAGMA.test(comment.value)) continue;
    if (!firstStmt) return true;
    if (
      isFunctionDefiningStatement(firstStmt) &&
      commentAttachedTo(source, comments, comment, firstStmt.start!)
    ) {
      continue;
    }
    return true;
  }
  return false;
}

function hasUseServerDirective(node: FunctionNode): boolean {
  return (
    node.body.type === 'BlockStatement' &&
    node.body.directives.some((d) => d.value.value === 'use server')
  );
}

interface WalkerOptions {
  source: string;
  comments: t.Comment[];
  useServer: boolean;
  scopeTable: ScopeTable | null;
}

class Walker {
  private readonly source: string;
  private readonly comments: t.Comment[];
  private readonly hasIgnorePragma: boolean;
  private readonly useServer: boolean;
  private readonly scopeTable: ScopeTable | null;
  private readonly scopes: ScopeFrame[];

  constructor(
    private readonly helpers: Set<t.Node> = new Set(),
    private readonly exportNames: Map<t.Node, string | null> = new Map(),
    options?: WalkerOptions
  ) {
    this.source = options?.source ?? '';
    this.comments = options?.comments ?? [];
    this.hasIgnorePragma = this.comments.some(
      (c) => c.start != null && c.end != null && IGNORE_PRAGMA.test(c.value)
    );
    this.useServer = options?.useServer ?? false;
    this.scopeTable = options?.scopeTable ?? null;
    this.scopes = this.scopeTable ? [this.scopeTable.program] : [];
  }

  functions: FunctionInfo[] = [];
  /** Each `module.exports = class X {…}`, with the range of `functions` its body added. */
  exported: ExportedClass[] = [];
  /** The first segment of every CommonJS export name assigned anywhere in the module. */
  commonJsExports = new Set<string>();
  temporalWorkflow = false;
  hasFileTracing = false;
  private seq = 0;
  /**
   * Inside the current function: 'P' for the block or catch of a `try` that has a
   * `finally`, the `finally` block itself, 'C' for a `try` with only a catch, outermost first.
   */
  private tries: ('P' | Finalizer | 'C')[] = [];
  /** Nearest enclosing named FunctionInfo, preserved across unnamed callbacks. */
  private tracingOwner: FunctionInfo | null = null;

  private markFileTracing(): void {
    this.hasFileTracing = true;
    if (this.tracingOwner) this.tracingOwner.fileTracing = true;
  }

  private hasIgnoreComment(start: number | null | undefined): boolean {
    if (!this.hasIgnorePragma) return false;
    return hasLeadingIgnore(this.source, this.comments, start);
  }

  statements(
    nodes: t.Node[],
    path: string | null,
    owner: FunctionInfo | null,
    ignored = false
  ): void {
    for (const node of nodes) this.visit(node, path, null, owner, ignored);
  }

  /**
   * `path` is the lexical symbol prefix (`''` at module top level, `null` inside
   * something unnamed). `binding` is the name the visited expression is bound to.
   */
  visit(
    node: t.Node | null | undefined,
    path: string | null,
    binding: string | null,
    owner: FunctionInfo | null,
    ignored = false
  ): void {
    if (!node) return;
    switch (node.type) {
      case 'FunctionDeclaration': {
        const isIgnored = ignored || this.hasIgnoreComment(node.start);
        const skip = this.helpers.has(node) ? 'compiler_helper' : isIgnored ? 'ignored' : null;
        this.fn(node, node.id ? join(path, node.id.name) : null, 'function', skip, null, isIgnored);
        return;
      }
      case 'FunctionExpression':
      case 'ArrowFunctionExpression': {
        const isIgnored = ignored || this.hasIgnoreComment(node.start);
        this.fn(
          node,
          binding === '' ? null : binding,
          node.type === 'ArrowFunctionExpression' ? 'arrow' : 'function',
          isIgnored ? 'ignored' : null,
          null,
          isIgnored
        );
        return;
      }
      case 'ClassDeclaration':
        this.klass(
          node,
          node.id ? join(path, node.id.name) : null,
          path,
          owner,
          ignored || this.hasIgnoreComment(node.start)
        );
        return;
      case 'ClassExpression':
        this.klass(
          node,
          binding === '' ? null : binding,
          path,
          owner,
          ignored || this.hasIgnoreComment(node.start)
        );
        return;
      case 'ObjectExpression':
        this.object(node, binding !== null ? binding : path ? path : null, path, owner, ignored);
        return;
      case 'VariableDeclaration': {
        const declIgnored = ignored || this.hasIgnoreComment(node.start);
        for (const declarator of node.declarations) {
          this.visit(declarator, path, null, owner, declIgnored);
        }
        return;
      }
      case 'VariableDeclarator': {
        const itemIgnored = ignored || this.hasIgnoreComment(node.start);
        if (node.id.type === 'Identifier') {
          this.visit(node.init, path, join(path, node.id.name), owner, itemIgnored);
        } else {
          this.visit(node.init, path, null, owner, itemIgnored);
          this.pattern(node.id, path, owner, itemIgnored);
          if (
            this.scopeTable &&
            this.scopes.length > 1 &&
            (node.init
              ? patternExtractsTracedApi(node.id, node.init, this.scopes)
              : parameterExtractsTracedApi(node.id, this.scopes))
          ) {
            this.markFileTracing();
          }
        }
        return;
      }
      case 'ExpressionStatement': {
        const stmtIgnored = ignored || this.hasIgnoreComment(node.start);
        this.visit(node.expression, path, null, owner, stmtIgnored);
        return;
      }
      case 'AssignmentExpression': {
        const assignIgnored = ignored || this.hasIgnoreComment(node.start);
        const name = node.operator === '=' ? assignmentName(node.left) : null;
        const exported = commonJsExportName(node.left);
        if (exported) this.commonJsExports.add(exported.split('.')[0]!);
        const right = unwrap(node.right);
        if (name === '' && right?.type === 'ClassExpression') {
          const own = right.id?.name ?? 'default';
          const chosen = this.exportNames.has(right) ? this.exportNames.get(right)! : own;
          const start = this.klass(
            right,
            join(path, chosen),
            path,
            owner,
            assignIgnored || this.hasIgnoreComment(right.start)
          );
          this.exported.push({ node: right, path, name: own, start, end: this.functions.length });
        } else {
          this.visit(node.right, path, join(path, name), owner, assignIgnored);
        }
        if (node.left.type === 'ObjectPattern' || node.left.type === 'ArrayPattern') {
          this.pattern(node.left, path, owner, assignIgnored);
          if (
            this.scopeTable &&
            isTracingAssignmentOperator(node.operator) &&
            patternExtractsTracedApi(node.left, node.right, this.scopes)
          ) {
            this.markFileTracing();
          }
        } else if (!(node.operator === '=' && node.left.type === 'Identifier')) {
          this.visit(node.left, path, null, owner, assignIgnored);
        }
        return;
      }
      case 'ExportDefaultDeclaration': {
        const expIgnored = ignored || this.hasIgnoreComment(node.start);
        const declaration = node.declaration;
        const fallback = join(path, 'default');
        if (declaration.type === 'FunctionDeclaration') {
          const isIgnored = expIgnored || this.hasIgnoreComment(declaration.start);
          this.fn(
            declaration,
            join(path, declaration.id?.name ?? 'default'),
            'function',
            isIgnored ? 'ignored' : null,
            null,
            isIgnored
          );
        } else if (declaration.type === 'ClassDeclaration') {
          this.klass(
            declaration,
            join(path, declaration.id?.name ?? 'default'),
            path,
            owner,
            expIgnored || this.hasIgnoreComment(declaration.start)
          );
        } else {
          this.visit(declaration, path, fallback, owner, expIgnored);
        }
        return;
      }
      case 'ImportDeclaration':
        if (loadsAtRunTime(node) && isTemporalWorkflow(node.source.value)) {
          this.temporalWorkflow = true;
        }
        return;
      case 'ExportAllDeclaration':
      case 'ExportNamedDeclaration': {
        if (loadsAtRunTime(node) && isTemporalWorkflow(node.source?.value)) {
          this.temporalWorkflow = true;
        }
        if (node.type === 'ExportNamedDeclaration') {
          const expIgnored = ignored || this.hasIgnoreComment(node.start);
          this.visit(node.declaration, path, null, owner, expIgnored);
        }
        return;
      }
      case 'CallExpression':
      case 'OptionalCallExpression':
      case 'NewExpression': {
        const first = node.arguments[0];
        if (
          (node.callee.type === 'Import' ||
            (node.callee.type === 'Identifier' && node.callee.name === 'require')) &&
          isTemporalWorkflow(staticSpecifier(first))
        ) {
          this.temporalWorkflow = true;
        }
        this.visit(node.callee, path, null, owner, ignored);
        // A nearest binding names object literals passed to a call:
        // `const searchTool = tool({ execute() {} })` -> `searchTool.execute`.
        for (const argument of node.arguments) {
          const passes = unwrap(argument)?.type === 'ObjectExpression';
          this.visit(argument, path, passes ? binding : null, owner, ignored);
        }
        return;
      }
      case 'ImportExpression':
        if (isTemporalWorkflow(staticSpecifier(node.source))) {
          this.temporalWorkflow = true;
        }
        this.visit(node.source, path, null, owner, ignored);
        this.visit(node.options, path, null, owner, ignored);
        return;
      case 'MemberExpression':
      case 'OptionalMemberExpression': {
        this.visit(node.object, path, null, owner, ignored);
        if (this.scopeTable && isDirectTracedMemberExpr(node, this.scopes)) {
          this.markFileTracing();
        }
        if (node.computed) this.visit(node.property, path, null, owner, ignored);
        return;
      }
      case 'Identifier': {
        if (this.scopeTable) {
          const mask = resolveInScopes(this.scopes, node.name);
          if (mask !== null && (mask & K_DIRECT) !== 0) {
            this.markFileTracing();
          } else if (
            mask === null &&
            (node.name === '__dirname' || node.name === '__filename' || node.name === 'fileURLToPath')
          ) {
            this.markFileTracing();
          }
        }
        return;
      }
      case 'BlockStatement': {
        const frame = this.scopeTable?.nodeFrames.get(node);
        if (frame) this.scopes.push(frame);
        this.statements(node.body, path, owner, ignored);
        if (frame) this.scopes.pop();
        return;
      }
      case 'ForStatement': {
        const frame = this.scopeTable?.nodeFrames.get(node);
        if (frame) this.scopes.push(frame);
        this.visit(node.init, path, null, owner, ignored);
        this.visit(node.test, path, null, owner, ignored);
        this.visit(node.update, path, null, owner, ignored);
        this.visit(node.body, path, null, owner, ignored);
        if (frame) this.scopes.pop();
        return;
      }
      case 'ForInStatement':
      case 'ForOfStatement': {
        const frame = this.scopeTable?.nodeFrames.get(node);
        if (frame) this.scopes.push(frame);
        if (node.left.type === 'ObjectPattern' || node.left.type === 'ArrayPattern') {
          this.pattern(node.left, path, owner, ignored);
          if (this.scopeTable && parameterExtractsTracedApi(node.left, this.scopes)) {
            this.markFileTracing();
          }
        } else {
          this.visit(node.left, path, null, owner, ignored);
        }
        this.visit(node.right, path, null, owner, ignored);
        this.visit(node.body, path, null, owner, ignored);
        if (frame) this.scopes.pop();
        return;
      }
      case 'CatchClause': {
        const paramFrame = this.scopeTable?.paramFrames.get(node);
        const bodyFrame = this.scopeTable?.bodyFrames.get(node);
        if (paramFrame) this.scopes.push(paramFrame);
        if (node.param) {
          this.pattern(node.param, path, owner, ignored);
          if (this.scopeTable && parameterExtractsTracedApi(node.param, this.scopes)) {
            this.markFileTracing();
          }
        }
        if (bodyFrame) this.scopes.push(bodyFrame);
        this.statements(node.body.body, path, owner, ignored);
        if (bodyFrame) this.scopes.pop();
        if (paramFrame) this.scopes.pop();
        return;
      }
      case 'SwitchStatement': {
        this.visit(node.discriminant, path, null, owner, ignored);
        const frame = this.scopeTable?.nodeFrames.get(node);
        if (frame) this.scopes.push(frame);
        for (const switchCase of node.cases) {
          this.visit(switchCase.test, path, null, owner, ignored);
          this.statements(switchCase.consequent, path, owner, ignored);
        }
        if (frame) this.scopes.pop();
        return;
      }
      case 'LabeledStatement':
        this.visit(node.body, path, null, owner, ignored);
        return;
      case 'BreakStatement':
      case 'ContinueStatement':
      case 'MetaProperty':
        return;
      case 'TSAsExpression':
      case 'TSSatisfiesExpression':
      case 'TSNonNullExpression':
      case 'TSTypeAssertion':
      case 'TSInstantiationExpression':
      case 'ParenthesizedExpression':
      case 'AwaitExpression':
        this.visit(
          node.type === 'AwaitExpression' ? node.argument : node.expression,
          path,
          binding,
          owner,
          ignored
        );
        return;
      case 'TSModuleDeclaration': {
        if (node.declare || node.id.type !== 'Identifier') return;
        const nsIgnored = ignored || this.hasIgnoreComment(node.start);
        const inner = join(path, node.id.name);
        if (node.body.type === 'TSModuleBlock') {
          const frame = this.scopeTable?.nodeFrames.get(node.body);
          if (frame) this.scopes.push(frame);
          this.statements(node.body.body, inner, owner, nsIgnored);
          if (frame) this.scopes.pop();
        } else {
          this.visit(node.body, inner, null, owner, nsIgnored);
        }
        return;
      }
      case 'TSImportEqualsDeclaration':
        // `import wf = require('@temporalio/workflow')` loads the module at run time.
        if (
          node.importKind !== 'type' &&
          node.moduleReference.type === 'TSExternalModuleReference' &&
          isTemporalWorkflow(node.moduleReference.expression.value)
        ) {
          this.temporalWorkflow = true;
        }
        return;
      case 'TSEnumDeclaration':
        // A non-ambient enum's initializers run at load time (a `require` in one
        // still loads that module); an ambient one is erased.
        if (!node.declare) {
          for (const member of enumMembers(node)) {
            this.visit(member.initializer, path, null, owner, ignored);
          }
        }
        return;
      case 'TSDeclareFunction':
      case 'TSInterfaceDeclaration':
      case 'TSTypeAliasDeclaration':
        return;
      case 'TryStatement': {
        this.tries.push(node.finalizer ? 'P' : 'C');
        this.visit(node.block, path, null, owner, ignored);
        this.visit(node.handler, path, null, owner, ignored);
        this.tries.pop();
        if (node.finalizer) {
          this.tries.push({ node: node.finalizer, seq: this.seq++ });
          this.visit(node.finalizer, path, null, owner, ignored);
          this.tries.pop();
        }
        return;
      }
      case 'ReturnStatement':
        // A return inside a `finally` that is cancelled there would leave the candidate at its
        // value while an outer return resumes. Refuse those a nested `finally` can cancel. For
        // those only a `catch` can, the `finally` restores the candidate.
        if (owner) {
          const finalizer = this.tries.find((entry) => typeof entry === 'object');
          const inside = finalizer ? this.tries.slice(this.tries.indexOf(finalizer) + 1) : [];
          if (inside.includes('P')) owner.finallyReturn = true;
          else if (finalizer && inside.includes('C')) owner.finalizers.add(finalizer);
          if (this.tries.length > 0) owner.cancellableReturn = true;
        }
        if (owner) owner.returns.push({ node, seq: this.seq++ });
        this.visit(node.argument, path, null, owner, ignored);
        return;
      default:
        this.children(node, path, owner, ignored);
    }
  }

  /**
   * A destructuring pattern: a default value is bound to the name it lands in, so
   * `const { handler = () => 1 } = options` names the arrow `handler`, and so does
   * `const { source: handler = () => 1 } = options`.
   */
  private pattern(
    node: t.Node | null | undefined,
    path: string | null,
    owner: FunctionInfo | null,
    ignored = false
  ): void {
    if (!node) return;
    switch (node.type) {
      case 'ObjectPattern':
        for (const property of node.properties) {
          if (property.type === 'RestElement') {
            this.pattern(property.argument, path, owner, ignored);
          } else {
            if (property.computed) this.visit(property.key, path, null, owner, ignored);
            this.pattern(property.value, path, owner, ignored);
          }
        }
        return;
      case 'ArrayPattern':
        for (const element of node.elements) this.pattern(element, path, owner, ignored);
        return;
      case 'RestElement':
        this.pattern(node.argument, path, owner, ignored);
        return;
      case 'TSParameterProperty':
        this.pattern(node.parameter, path, owner, ignored);
        return;
      case 'AssignmentPattern':
        if (node.left.type === 'Identifier') {
          this.visit(node.right, path, join(path, node.left.name), owner, ignored);
        } else {
          this.pattern(node.left, path, owner, ignored);
          this.visit(node.right, path, null, owner, ignored);
        }
        return;
      case 'Identifier':
        return;
      default:
        // A member target (`({ a: obj.x = f } = o)`) or a TypeScript wrapper.
        this.visit(node, path, null, owner, ignored);
    }
  }

  private children(
    node: t.Node,
    path: string | null,
    owner: FunctionInfo | null,
    ignored = false
  ): void {
    for (const key of Object.keys(node)) {
      if (SKIP_KEYS.has(key)) continue;
      const value = (node as unknown as Record<string, unknown>)[key];
      if (Array.isArray(value)) {
        for (const item of value) {
          if (item && typeof (item as t.Node).type === 'string')
            this.visit(item as t.Node, path, null, owner, ignored);
        }
      } else if (value && typeof (value as t.Node).type === 'string') {
        this.visit(value as t.Node, path, null, owner, ignored);
      }
    }
  }

  private fn(
    node: FunctionNode,
    symbol: string | null,
    kind: SiteKind,
    exclusion: SkipDetail | null = null,
    container: t.Node | null = null,
    ignoredSubtree = false
  ): void {
    const inlineUseServer = hasUseServerDirective(node);
    let info: FunctionInfo | null = null;
    let inner: string | null = null;
    if (symbol !== null) {
      const valid = validSymbol(symbol);
      let reason: SkipDetail | null = exclusion;
      if (!valid) reason = 'symbol_grammar';
      else if (reason === null && node.generator) reason = 'generator';
      info = {
        node,
        seq: this.seq++,
        symbol,
        kind,
        noThis: kind === 'arrow' || this.useServer || inlineUseServer,
        exclusion: reason,
        returns: [],
        container,
        finallyReturn: false,
        cancellableReturn: false,
        finalizers: new Set(),
        fileTracing: this.scopeTable?.exhausted ?? false,
      };
      if (info.fileTracing) this.hasFileTracing = true;
      this.functions.push(info);
      if (valid && exclusion !== 'compiler_helper' && exclusion !== 'ignored' && !ignoredSubtree) {
        inner = symbol;
      }
    }
    if ('decorators' in node && node.decorators) {
      for (const decorator of node.decorators) this.visit(decorator, null, null, null);
    }
    if ('key' in node && node.computed) this.visit(node.key, null, null, null);
    // A nested function has its own returns and its own try context.
    const outerTries = this.tries;
    const outerTracingOwner = this.tracingOwner;
    this.tries = [];
    if (info !== null) this.tracingOwner = info;

    const paramFrame = this.scopeTable?.paramFrames.get(node);
    const bodyFrame = this.scopeTable?.bodyFrames.get(node);
    if (paramFrame) this.scopes.push(paramFrame);
    // A default value in a parameter is named under the function:
    // `function run(handler = () => 1)` -> `run.handler`.
    for (const param of node.params) {
      this.pattern(param, inner, info, ignoredSubtree);
      if (this.scopeTable && parameterExtractsTracedApi(param, this.scopes)) {
        this.markFileTracing();
      }
    }
    if (node.body.type === 'BlockStatement') {
      if (bodyFrame) this.scopes.push(bodyFrame);
      this.statements(node.body.body, inner, info, ignoredSubtree);
      if (bodyFrame) this.scopes.pop();
    } else {
      this.visit(node.body, inner, null, info, ignoredSubtree);
    }
    if (paramFrame) this.scopes.pop();
    this.tries = outerTries;
    this.tracingOwner = outerTracingOwner;
  }

  private klass(
    node: t.ClassDeclaration | t.ClassExpression,
    className: string | null,
    path: string | null,
    owner: FunctionInfo | null,
    classIgnored = false
  ): number {
    if (node.decorators) {
      for (const decorator of node.decorators) this.visit(decorator, null, null, null, classIgnored);
    }
    const selfFrame = this.scopeTable?.nodeFrames.get(node);
    if (selfFrame) this.scopes.push(selfFrame);
    this.visit(node.superClass, path, null, owner, classIgnored);
    const bodyStart = this.functions.length;
    for (const member of node.body.body) {
      switch (member.type) {
        case 'ClassMethod': {
          const key = keyName(member.key, member.computed);
          const symbol =
            className === null || key === null
              ? null
              : member.kind === 'constructor'
                ? `${className}.prototype.constructor`
                : member.static
                  ? `${className}.${key}`
                  : `${className}.prototype.${key}`;
          const memberIgnored = classIgnored || this.hasIgnoreComment(member.start);
          const exclusion: SkipDetail | null =
            member.kind === 'constructor'
              ? 'constructor'
              : member.kind === 'get' || member.kind === 'set'
                ? 'accessor'
                : memberIgnored
                  ? 'ignored'
                  : null;
          this.fn(member, symbol, 'method', exclusion, node, memberIgnored);
          break;
        }
        case 'ClassPrivateMethod':
          this.fn(member, null, 'method', null, null, classIgnored || this.hasIgnoreComment(member.start));
          break;
        case 'ClassProperty':
        case 'ClassAccessorProperty':
        case 'ClassPrivateProperty': {
          const memberIgnored = classIgnored || this.hasIgnoreComment(member.start);
          if (member.decorators) {
            for (const decorator of member.decorators) {
              this.visit(decorator, null, null, null, memberIgnored);
            }
          }
          const computed = member.type !== 'ClassPrivateProperty' && member.computed;
          if (computed) this.visit(member.key, null, null, null, memberIgnored);
          const key = member.type === 'ClassPrivateProperty' ? null : keyName(member.key, computed);
          const value = unwrap(member.value);
          if (
            value &&
            (value.type === 'ArrowFunctionExpression' || value.type === 'FunctionExpression')
          ) {
            const symbol =
              className === null || key === null
                ? null
                : member.static
                  ? `${className}.${key}`
                  : `${className}.prototype.${key}`;
            this.fn(
              value,
              symbol,
              value.type === 'ArrowFunctionExpression' ? 'arrow' : 'function',
              'class_field',
              null,
              memberIgnored || this.hasIgnoreComment(value.start)
            );
          } else {
            this.visit(member.value, null, null, null, memberIgnored);
          }
          break;
        }
        case 'StaticBlock': {
          const staticFrame = this.scopeTable?.nodeFrames.get(member);
          if (staticFrame) this.scopes.push(staticFrame);
          this.statements(member.body, null, null, classIgnored);
          if (staticFrame) this.scopes.pop();
          break;
        }
        default:
          break;
      }
    }
    if (selfFrame) this.scopes.pop();
    return bodyStart;
  }

  private object(
    node: t.ObjectExpression,
    base: string | null,
    path: string | null,
    owner: FunctionInfo | null,
    objectIgnored = false
  ): void {
    for (const property of node.properties) {
      if (property.type === 'ObjectMethod') {
        const key = keyName(property.key, property.computed);
        const symbol = join(base, key);
        const memberIgnored = objectIgnored || this.hasIgnoreComment(property.start);
        const exclusion: SkipDetail | null =
          property.kind === 'get' || property.kind === 'set'
            ? 'accessor'
            : memberIgnored
              ? 'ignored'
              : null;
        this.fn(property, symbol, 'method', exclusion, node, memberIgnored);
      } else if (property.type === 'ObjectProperty') {
        const propIgnored = objectIgnored || this.hasIgnoreComment(property.start);
        if (property.computed) this.visit(property.key, path, null, owner, propIgnored);
        const key = keyName(property.key, property.computed);
        this.visit(property.value, path, join(base, key), owner, propIgnored);
      } else {
        this.visit(property, path, null, owner, objectIgnored);
      }
    }
  }
}

// ---------------------------------------------------------------------------
// Deciding which functions get a guard

interface Decision {
  sites: GuardSite[];
  skipped: SkippedFunction[];
  guarded: [FunctionInfo, number][];
}

function decide(all: FunctionInfo[], fileTracingMode: NormalizedFileTracingMode): Decision {
  // A getter and a setter for one property in one object or class are one
  // property: the second of the pair is not counted or reported again. Two
  // getters (or two setters) for one name, or accessors with one symbol in
  // different objects, stay distinct, so they count as ambiguous.
  const accessors = new Map<string, Map<t.Node | null, { get: number; set: number }>>();
  const functions = all.filter((info) => {
    if (info.exclusion !== 'accessor') return true;
    const kind = (info.node as { kind?: string }).kind === 'set' ? 'set' : 'get';
    const other = kind === 'get' ? 'set' : 'get';
    const byContainer = accessors.get(info.symbol) ?? new Map();
    accessors.set(info.symbol, byContainer);
    const seen = byContainer.get(info.container) ?? { get: 0, set: 0 };
    byContainer.set(info.container, seen);
    const pairsWithEarlier = seen[other] > seen[kind];
    seen[kind]++;
    return !pairsWithEarlier;
  });
  const counts = new Map<string, number>();
  for (const info of functions) {
    if (info.exclusion !== 'symbol_grammar') {
      counts.set(info.symbol, (counts.get(info.symbol) ?? 0) + 1);
    }
  }
  const sites: GuardSite[] = [];
  const skipped: SkippedFunction[] = [];
  const guarded: [FunctionInfo, number][] = [];
  for (const info of functions) {
    const line = info.node.loc?.start.line ?? 0;
    const column = info.node.loc?.start.column ?? 0;
    const skip = (reason: SkipReason, detail: SkipDetail): void => {
      skipped.push({ symbol: info.symbol, reason, detail, line, column });
    };
    if (info.exclusion === 'symbol_grammar') skip('unsupported_capability', 'symbol_grammar');
    else if ((counts.get(info.symbol) ?? 0) > 1) skip('operation_ambiguous', 'ambiguous_symbol');
    else if (info.exclusion) skip('unsupported_capability', info.exclusion);
    else if (fileTracingMode === 'function' && info.fileTracing) {
      skip('unsupported_capability', 'file_tracing');
    } else if (info.node.body.type === 'BlockStatement' && !blockWrapIsSafe(info.node.body)) {
      skip('unsupported_capability', 'declaration_scope');
    } else if (info.finallyReturn) skip('unsupported_capability', 'finally_return');
    else {
      guarded.push([info, sites.length]);
      sites.push({
        symbol: info.symbol,
        line,
        column,
        params: info.node.params.flatMap(paramName),
        async: info.node.async === true,
        kind: info.kind,
      });
    }
  }
  return { sites, skipped, guarded };
}

/** One entry per runtime parameter; a TypeScript `this` parameter is erased. */
function paramName(param: t.Node): (string | null)[] {
  if (param.type === 'Identifier') return param.name === 'this' ? [] : [param.name];
  if (param.type === 'AssignmentPattern' && param.left.type === 'Identifier') {
    return [param.left.name];
  }
  return [null];
}

/**
 * Wrapping a strict function body in a block makes its top-level function
 * declarations block-scoped. That is invalid when the body also declares the same
 * name with `var` anywhere outside nested functions, or declares one function name
 * twice. Everything else keeps its meaning.
 */
function blockWrapIsSafe(body: t.BlockStatement): boolean {
  const functionNames = new Set<string>();
  for (const statement of body.body) {
    if (statement.type === 'FunctionDeclaration' && statement.id) {
      if (functionNames.has(statement.id.name)) return false;
      functionNames.add(statement.id.name);
    }
  }
  if (functionNames.size === 0) return true;
  const varNames = new Set<string>();
  collectVarNames(body.body, varNames);
  for (const name of functionNames) if (varNames.has(name)) return false;
  return true;
}

// ---------------------------------------------------------------------------
// Emitting guards

const LS = String.fromCharCode(0x2028);
const LINE_SEPARATORS = new RegExp(`[${LS}${String.fromCharCode(0x2029)}]`, 'g');

/** JSON as a JavaScript literal; line and paragraph separators are escaped. */
function jsonLiteral(value: unknown): string {
  return JSON.stringify(value).replace(LINE_SEPARATORS, (c) => (c === LS ? '\\u2028' : '\\u2029'));
}

/** Text as a JavaScript string that leaves JSON's double quotes alone. */
function stringLiteral(text: string): string {
  return `'${text.replace(/[\\']/g, '\\$&')}'`;
}

/**
 * Large modules otherwise ask the bundler to parse and minify the same object
 * keys thousands of times. Emit only varying fields, packed into a single
 * array. Expand it in place before either registration path sees the data.
 * Each row includes at least the unique symbol, so writing site i never
 * overwrites unread fields. A shared parameter list is still a fresh array
 * literal on each loop iteration.
 */
function siteTable(sites: GuardSite[]): { literal: string; expand: string } {
  // For small modules the loop itself costs more than the keys it saves.
  if (sites.length < 16) return { literal: jsonLiteral(sites), expand: '' };

  const first = sites[0]!;
  const keys = Object.keys(first) as (keyof GuardSite)[];
  const varying = keys.filter((key) => {
    if (key !== 'params') return sites.some((site) => site[key] !== first[key]);
    return sites.some(
      ({ params }) =>
        params.length !== first.params.length || params.some((p, i) => p !== first.params[i])
    );
  });
  const fields = keys.map((key) => {
    const offset = varying.indexOf(key);
    const value =
      offset < 0 ? jsonLiteral(first[key]) : `${Q}[${I} * ${varying.length} + ${offset}]`;
    return `${jsonLiteral(key)}:${value}`;
  });
  const values = [];
  for (const site of sites) {
    for (const key of varying) values.push(site[key]);
  }
  return {
    literal: jsonLiteral(values),
    expand:
      `var ${Q} = ${D}.sites; for (var ${I} = 0; ${I} < ${sites.length}; ${I}++) { ` +
      `${Q}[${I}] = {${fields.join(',')}}; } ${Q}.length = ${sites.length}; ${Q} = void 0; `,
  };
}

/** Globals the header reads by name; a module binding one of them is refused. */
const HEADER_GLOBALS: ReadonlySet<string> = new Set(['globalThis', 'Symbol', 'WeakRef']);

/**
 * Lazy-registry compaction: when a module's push brings the entry count to a
 * multiple of this, entries whose module is gone are dropped. After a
 * compaction the next one can come sooner than this many pushes.
 */
export const REGISTRY_COMPACT_EVERY = 1024;

/**
 * The per-module header (seam A). It runs once, after directives and any leading
 * annotated statements, and never throws: a faulty runtime leaves every guard
 * dormant. It reads only the globals in `HEADER_GLOBALS`. Its two functions are
 * the guards' own, and nothing it leaves in the registry reaches them, so the
 * registry doesn't keep the module's scope alive.
 *
 * - The two functions hold what every guard would otherwise repeat. A guard calls
 *   them only for a call that is observed. The first is a method: minifiers shorten
 *   `${M}` but not `enter`, so where a guarded function's text runs in another
 *   place, a guard can't take a function of that place for this one.
 * - The record's lists are one JSON string, which a bundler reads as a single value.
 *   Next.js's file tracing would also carry a literal record, or a new registry kept
 *   in a variable of its own, through every expression of the app.
 * - A runtime with a `module()` function registers the module, as before.
 * - With no runtime yet, the header creates a lazy registry
 *   `{ v: 2, modules: [], skipped: {} }` on the global symbol. A module with
 *   guarded functions pushes a `WeakRef` (the record itself where `WeakRef` is
 *   missing) to its record `{ id, file, sites, skipped, slots }`, all slots zero;
 *   the record lives as long as the module's guarded functions do. When that push
 *   brings `modules` to a multiple of `REGISTRY_COMPACT_EVERY`, the header drops
 *   dead entries. A module with skipped functions also stores the plain data
 *   `{ id, file, skipped }` under `skipped[id]`, strongly, so their reasons
 *   survive even when no guarded function keeps the record alive.
 * - A runtime installed later adopts the live records (`deref()`), attaches
 *   `enter`/`exit`, writes nonzero slots, and reads `skipped`. Guards call
 *   `enter` only for a nonzero slot.
 * - Any other value on the symbol leaves the module dormant.
 */
function header(
  moduleId: string,
  filename: string,
  sites: GuardSite[],
  skipped: SkippedFunction[]
): string {
  const table = siteTable(sites);
  const lists = `{"sites":${table.literal},"skipped":${jsonLiteral(skipped)},"slots":[${sites.map(() => 0)}]}`;
  // A newer copy of a module ID replaces the older copy's reasons, or clears them
  // when it has none.
  const recordSkipped =
    `if (typeof ${G}.skipped === "object" && ${G}.skipped !== null) ` +
    (skipped.length === 0
      ? `delete ${G}.skipped[${D}.id]; `
      : `${G}.skipped[${D}.id] = { id: ${D}.id, file: ${D}.file, skipped: ${D}.skipped }; `);
  const pushRecord =
    sites.length === 0
      ? ''
      : `var ${L} = ${G}.modules; ${L}.push(typeof WeakRef === "function" ? new WeakRef(${D}) : ${D}); ` +
        `if (${L}.length % ${REGISTRY_COMPACT_EVERY} === 0) { ` +
        `for (var ${I} = 0, ${J} = 0; ${I} < ${L}.length; ${I}++) { var ${Q} = ${L}[${I}]; ` +
        `if (${Q} === null || typeof ${Q} !== "object" || typeof ${Q}.deref !== "function" || ${Q}.deref() !== void 0) ${L}[${J}++] = ${Q}; } ` +
        `${L}.length = ${J}; ${Q} = void 0; } `;
  return (
    `${GUARD_MARKER}var ${H}, ${S}, ${M} = { enter(i, t, ...a) { var p = ${S}[i]; return typeof p === "object" ? p.enter() : ${H}.enter(i, t, a); } }; ` +
    `function ${X}(t, k, v) { try { ${H}.exit(t, k | 0, v); } catch {} } try { ` +
    `var ${Y} = Symbol.for(${jsonLiteral(RUNTIME_SYMBOL_KEY)}), ${G} = globalThis[${Y}]; ` +
    `if (${G} === void 0) ${G} = globalThis[${Y}] = { v: 2, modules: [], skipped: { __proto__: null } }; ` +
    `var ${D} = { id: ${jsonLiteral(moduleId)}, file: ${jsonLiteral(filename)}, ...globalThis.JSON.parse(${stringLiteral(lists)}) }; ` +
    table.expand +
    `if (typeof ${G} === "object" && ${G} !== null) { ` +
    `if (typeof ${G}.module === "function") ${H} = ${G}.module(${D}.id, ${D}.file, ${D}.sites, ${D}.skipped); ` +
    `else if (${G}.v === 2 && typeof ${G}.modules === "object" && ${G}.modules !== null) { ` +
    `${recordSkipped}${pushRecord}${H} = ${D}; } } ` +
    `${S} = typeof ${H} === "object" && ${H} !== null && typeof ${H}.slots === "object" && ${H}.slots !== null ? ${H}.slots : void 0; } ` +
    `catch (${LONG_LOCALS.error}) { ${H} = ${S} = void 0; } `
  );
}

/** An enum's members, from Babel's older (`members`) or newer (`body.members`) shape. */
function enumMembers(node: t.TSEnumDeclaration): t.TSEnumMember[] {
  const shape = node as unknown as {
    members?: t.TSEnumMember[];
    body?: { members?: t.TSEnumMember[] };
  };
  return shape.members ?? shape.body?.members ?? [];
}

/**
 * One guard's own names. Every guard numbers them, because a minifier that renames them compares
 * a name with every other function that declares it.
 */
function numbered({ token, kind, result, error }: CallLocals, slot: number): CallLocals {
  return { token: token + slot, kind: kind + slot, result: result + slot, error: error + slot };
}

/** `process.env`, which is never traced: a file that only reads it needs no tracing analysis. */
function isProcessEnv(node: t.Node): boolean {
  return (
    node.type === 'MemberExpression' &&
    !node.computed &&
    node.object.type === 'Identifier' &&
    node.object.name === 'process' &&
    node.property.type === 'Identifier' &&
    node.property.name === 'env'
  );
}

/**
 * Rejects reserved names; falls back to the long names if short ones could be observed.
 * `mayTrace` is false when nothing in the file can start a traced value (see `startsTracing`).
 */
function surveyNames(program: t.Program): { locals: CallLocals; mayTrace: boolean } | null {
  const stack: unknown[] = [program];
  let compact = true;
  let mayTrace = false;
  while (stack.length > 0) {
    const value = stack.pop();
    if (!value || typeof value !== 'object') continue;
    if (Array.isArray(value)) {
      for (const item of value) stack.push(item);
      continue;
    }
    const node = value as Record<string, unknown>;
    if (typeof node.type !== 'string' || isProcessEnv(value as t.Node)) continue;
    mayTrace ||= startsTracing(value as t.Node);
    if ((node.type === 'Identifier' || node.type === 'JSXIdentifier') && typeof node.name === 'string') {
      if (node.name.startsWith(RESERVED_PREFIX)) return null;
      if (compact && (SHORT_NAME.test(node.name) || node.name === 'eval')) compact = false;
    }
    for (const key of Object.keys(node)) {
      if (key === 'loc' || key === 'extra' || key === 'range') continue;
      const child = node[key];
      if (child && typeof child === 'object') stack.push(child);
    }
  }
  return { locals: compact ? SHORT_LOCALS : LONG_LOCALS, mayTrace };
}

/** The names the module scope binds at run time. */
function moduleScopeNames(program: t.Program): Set<string> {
  const names = new Set<string>();
  const declaration = (node: t.Node | null | undefined): void => {
    if (!node) return;
    switch (node.type) {
      case 'VariableDeclaration':
        for (const declarator of node.declarations) patternNames(declarator.id, names);
        break;
      case 'FunctionDeclaration':
      case 'ClassDeclaration':
      case 'TSEnumDeclaration':
        if (node.id && !('declare' in node && node.declare)) names.add(node.id.name);
        break;
      case 'TSImportEqualsDeclaration':
        if (node.importKind !== 'type') names.add(node.id.name);
        break;
      case 'TSModuleDeclaration':
        if (node.id.type === 'Identifier') names.add(node.id.name);
        break;
      case 'ImportDeclaration':
        // Type-only imports are erased: they bind nothing at run time.
        if (node.importKind === 'type' || node.importKind === 'typeof') break;
        for (const specifier of node.specifiers) {
          const kind = specifier.type === 'ImportSpecifier' ? specifier.importKind : null;
          if (kind !== 'type' && kind !== 'typeof') names.add(specifier.local.name);
        }
        break;
      case 'ExportNamedDeclaration':
      case 'ExportDefaultDeclaration':
        declaration(node.declaration);
        break;
      default:
        break;
    }
  };
  for (const statement of program.body) declaration(statement);
  // `var` anywhere outside functions is module-scoped too.
  collectVarNames(program.body, names);
  return names;
}

const ANNOTATION = /[@#]__(?:PURE|NO_SIDE_EFFECTS)__/;

/** True when an annotation comment sits directly in front of `start`. */
function annotated(source: string, comments: t.Comment[], start: number): boolean {
  let at = start;
  for (let i = comments.length - 1; i >= 0; i--) {
    const comment = comments[i]!;
    if (comment.start == null || comment.end == null || comment.end > at) continue;
    if (source.slice(comment.end, at).trim() !== '') return false;
    if (ANNOTATION.test(comment.value)) return true;
    at = comment.start;
  }
  return false;
}

/**
 * Where the module header goes, never adding a line:
 *
 * - after the directive prologue, on its last line, so `'use strict'` and
 *   `'use server'` stay directives;
 * - otherwise right before the first statement, after any hashbang and leading
 *   comments (which can hold pragmas);
 * - but after any leading statements carrying a `#__PURE__` or
 *   `#__NO_SIDE_EFFECTS__` annotation. Code put in front of such a comment on the
 *   same line turns it into that code's trailing comment, and the minifier then
 *   keeps the call. Those statements run before the header, so a guarded function
 *   they call runs unobserved, as in an import cycle.
 */
function headerPosition(
  source: string,
  comments: t.Comment[],
  program: t.Program
): { at: number; lead: string } | null {
  const lastDirective = program.directives[program.directives.length - 1];
  let at: number;
  let lead = '';
  if (lastDirective?.end != null) {
    at = lastDirective.end;
    if (source[at - 1] !== ';') lead = ';';
  } else if (program.body[0]?.start != null) {
    at = program.body[0].start;
  } else {
    return null;
  }
  for (const statement of program.body) {
    if (statement.start == null || statement.end == null || statement.start < at) continue;
    if (!annotated(source, comments, statement.start)) break;
    at = statement.end;
    lead = source[at - 1] === ';' ? '' : ';';
  }
  return { at, lead };
}

/**
 * Whether an import or re-export loads the module when the file runs, under
 * TypeScript's default elision: declaration-level `type` imports, and those whose
 * specifiers are all inline `type`, are erased. A side-effect import (no
 * specifiers) loads it. Under `verbatimModuleSyntax` an all-inline-type import
 * stays as an empty import; Struct still counts it as type-only.
 */
function loadsAtRunTime(
  node: t.ImportDeclaration | t.ExportNamedDeclaration | t.ExportAllDeclaration
): boolean {
  if (node.type === 'ImportDeclaration') {
    if (node.importKind === 'type' || node.importKind === 'typeof') return false;
    if (node.specifiers.length === 0) return true;
    return node.specifiers.some(
      (specifier) =>
        !(
          specifier.type === 'ImportSpecifier' &&
          (specifier.importKind === 'type' || specifier.importKind === 'typeof')
        )
    );
  }
  if (node.exportKind === 'type') return false;
  if (node.type === 'ExportAllDeclaration') return true;
  if (node.specifiers.length === 0) return true;
  return node.specifiers.some(
    (specifier) => !(specifier.type === 'ExportSpecifier' && specifier.exportKind === 'type')
  );
}

function prologue(slot: number, info: FunctionInfo, { token, kind, result }: CallLocals): string {
  const receiver = info.noThis ? 'void 0' : 'this';
  const args = info.node.params
    .flatMap((param) => paramName(param))
    .map((name) => `,${name ?? 'void 0'}`)
    .join('');
  return (
    `var ${token},${kind},${result};` +
    // The slot read sits inside the try too: a throwing slot (a getter, a Proxy)
    // must leave the body running, unobserved. `typeof` keeps a call cheap where the
    // slot array doesn't exist (a function's text run in another place). It compares with
    // "object", because minifiers turn a comparison with "undefined" into a read of the
    // array, which throws there.
    `try{typeof ${S}==="object"&&${S}[${slot}]&&(${token}=${M}.enter(${slot},${receiver}${args}))}catch{}try{`
  );
}

function epilogue({ token, kind, result, error }: CallLocals): string {
  return (
    `}catch(${error}){throw ${kind}=1,${result}=${error}}` +
    `finally{${token}&&${X}(${token},${kind},${result})}`
  );
}

/** Whether assigning `node` to a name would name it: an anonymous function, arrow or class. */
function takesName(node: t.Expression): boolean {
  const value = unwrap(node);
  return (
    value?.type === 'ArrowFunctionExpression' ||
    value?.type === 'FunctionExpression' ||
    value?.type === 'ClassExpression'
  );
}

function guardFunction(
  edits: MagicString,
  source: string,
  info: FunctionInfo,
  slot: number,
  locals: CallLocals
): void {
  const body = info.node.body;
  const head = prologue(slot, info, locals);
  const tail = epilogue(locals);
  if (body.type === 'BlockStatement') {
    const directives = body.directives;
    const last = directives[directives.length - 1];
    let at: number;
    let lead = ' ';
    if (last?.end != null) {
      at = last.end;
      if (source[at - 1] !== ';') lead = ';';
    } else {
      at = body.start! + 1;
    }
    // Falling through to the end resets the candidate, so a cancelled return never
    // reports its stale value.
    const closing = info.cancellableReturn ? `;${locals.result}=void 0;${tail}` : tail;
    if (at === body.end! - 1) {
      // An empty body (`{}`, or only directives): opening and closing go in at one
      // position, in that order.
      edits.appendRight(at, lead + head + closing);
    } else {
      edits.appendRight(at, lead + head);
      edits.prependLeft(body.end! - 1, closing);
    }
  } else {
    const start = (body.extra?.parenthesized ? (body.extra.parenStart as number) : body.start)!;
    const named = takesName(body);
    edits.appendRight(start, `{${head}return ${locals.result}=${named ? '(0,' : ''}`);
    edits.prependLeft(info.node.end!, `${named ? ')' : ''}${tail}}`);
  }
}

/**
 * Each return records its value as the candidate; the expression runs once. A
 * `(0, expr)` sequence keeps an anonymous function, arrow or class from taking
 * the candidate's name, as a direct assignment would.
 */
function recordReturn(
  edits: MagicString,
  source: string,
  node: t.ReturnStatement,
  result: string
): void {
  if (node.argument) {
    const open = takesName(node.argument) ? '(0,' : node.argument.type === 'SequenceExpression' ? '(' : '';
    edits.appendRight(node.argument.start!, `${result}=${open}`);
    if (open !== '') edits.prependLeft(node.argument.end!, ')');
  } else {
    // A bare return can end at a line break (automatic semicolon insertion):
    // `return` then `(1);` on the next line returns undefined. Close the inserted
    // assignment with its own `;` unless the statement already ends with one, so
    // the next line never becomes part of it (`void 0(1)`). One `;` only: a second
    // would end an `if` before its `else`.
    const closed = source[node.end! - 1] === ';';
    edits.appendRight(node.start! + 'return'.length, ` ${result}=void 0${closed ? '' : ';'}`);
  }
}

/**
 * When a `finally` block runs to its end, the return it interrupted goes on, so the candidate is
 * again what it was at the block's start. The error's name is free there: only the guard's own
 * `catch` uses it, outside the body.
 */
function restoreReturn(
  edits: MagicString,
  block: t.BlockStatement,
  { result, error: interrupted }: CallLocals
): void {
  edits.appendRight(block.start! + 1, `let ${interrupted}=${result};`);
  edits.prependLeft(block.end! - 1, `;${result}=${interrupted}`);
}
