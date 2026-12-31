/**
 * Monotone lexical-scope fixed-point alias analysis for `preserveFileTracing`
 * (Node File Trace protection).
 *
 * Design invariant:
 * - Every scope-creating AST node (`Program`, function parameter/body scopes,
 *   `BlockStatement`, `SwitchStatement`, `CatchClause`, `For*`, `StaticBlock`,
 *   `TSModuleBlock`, named `ClassDeclaration` and `ClassExpression`) owns a persistent
 *   `ScopeFrame` keyed by AST node in `ScopeTable`.
 * - A bounded monotone (`OR`-only) fixed-point pass propagates traced Node API
 *   bitmasks across all declarations, assignments, defaults, loops, branches,
 *   `try`/`catch`/`finally`, static blocks, and sibling/nested functions until
 *   the module's alias graph stabilizes.
 * - Because transfers are monotone and never clear an established traced bit in
 *   the same binding, analysis is sound across arbitrary control flow, early
 *   `break`/`throw`, loops, and deferred function call orders, while remaining
 *   precise for distinct lexical shadows (`const`/`let`/`var`/parameter/`class`/
 *   `enum`/hoisted `function` bindings).
 * - `Walker` then reads the converged `ScopeTable` without mutating it.
 */
import type * as t from '@babel/types';

export const K_SHADOWED = 0;
export const K_FS = 1 << 0;
export const K_PATH = 1 << 1;
export const K_URL = 1 << 2;
export const K_MODULE = 1 << 3;
export const K_DIRECT = 1 << 4;
export const K_CREATE_REQUIRE = 1 << 5;
export const K_CUSTOM_REQUIRE = 1 << 6;
export const K_PROCESS = 1 << 7;
const K_MODULE_MASK = K_FS | K_PATH | K_URL | K_MODULE | K_PROCESS;
export const MAX_FIXPOINT_PASSES = 1024;

export type ScopeFrame = Map<string, number>;

export interface ScopeTable {
  program: ScopeFrame;
  paramFrames: WeakMap<t.Node, ScopeFrame>;
  bodyFrames: WeakMap<t.Node, ScopeFrame>;
  nodeFrames: WeakMap<t.Node, ScopeFrame>;
  /** True only if the monotone fixed-point pass hit its safety cap before converging. */
  exhausted: boolean;
}

const FS_MODULES = new Set(['fs', 'node:fs', 'fs/promises', 'node:fs/promises']);
const PATH_MODULES = new Set([
  'path',
  'node:path',
  'path/posix',
  'node:path/posix',
  'path/win32',
  'node:path/win32',
]);
const URL_MODULES = new Set(['url', 'node:url']);
const MODULE_MODULES = new Set(['module', 'node:module']);
const PROCESS_MODULES = new Set(['process', 'node:process']);

const FS_TRACED_METHODS = new Set([
  'readFile',
  'readFileSync',
  'readdir',
  'readdirSync',
  'stat',
  'statSync',
  'lstat',
  'lstatSync',
  'createReadStream',
  'open',
  'openSync',
  'access',
  'accessSync',
  'existsSync',
]);
const PATH_TRACED_METHODS = new Set(['join', 'resolve']);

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

export function unwrapTypeExpr(node: t.Node | null | undefined): t.Node | null | undefined {
  let current = node;
  while (
    current &&
    (current.type === 'TSAsExpression' ||
      current.type === 'TSSatisfiesExpression' ||
      current.type === 'TSNonNullExpression' ||
      current.type === 'TSTypeAssertion' ||
      current.type === 'TSInstantiationExpression' ||
      current.type === 'ParenthesizedExpression')
  ) {
    current = current.expression;
  }
  return current;
}

/**
 * The module specifier a `require()` or `import()` argument names, when it is
 * static: a string literal or a template literal with no substitutions, through
 * TypeScript wrappers (`'x' as string`, `<string>'x'`) and parentheses.
 */
export function staticSpecifier(node: t.Node | null | undefined): string | null {
  const inner = unwrapTypeExpr(node);
  if (!inner) return null;
  if (inner.type === 'StringLiteral') return inner.value;
  if (inner.type === 'TemplateLiteral' && inner.expressions.length === 0) {
    return inner.quasis[0]?.value.cooked ?? null;
  }
  return null;
}

export function patternNames(pattern: t.Node | null | undefined, names: Set<string>): void {
  if (!pattern) return;
  switch (pattern.type) {
    case 'Identifier':
      names.add(pattern.name);
      break;
    case 'ObjectPattern':
      for (const property of pattern.properties) {
        patternNames(property.type === 'RestElement' ? property.argument : property.value, names);
      }
      break;
    case 'ArrayPattern':
      for (const element of pattern.elements) patternNames(element, names);
      break;
    case 'AssignmentPattern':
      patternNames(pattern.left, names);
      break;
    case 'RestElement':
      patternNames(pattern.argument, names);
      break;
    case 'TSParameterProperty':
      patternNames(pattern.parameter, names);
      break;
    default:
      break;
  }
}

export function collectVarNames(
  statements: (t.Node | null | undefined)[],
  names: Set<string>
): void {
  for (const statement of statements) {
    if (!statement) continue;
    switch (statement.type) {
      case 'VariableDeclaration':
        if (statement.kind === 'var') {
          for (const declarator of statement.declarations) patternNames(declarator.id, names);
        }
        break;
      case 'BlockStatement':
        collectVarNames(statement.body, names);
        break;
      case 'IfStatement':
        collectVarNames([statement.consequent, statement.alternate], names);
        break;
      case 'ForStatement':
        collectVarNames([statement.init, statement.body], names);
        break;
      case 'ForInStatement':
      case 'ForOfStatement':
        collectVarNames([statement.left, statement.body], names);
        break;
      case 'WhileStatement':
      case 'DoWhileStatement':
      case 'LabeledStatement':
      case 'WithStatement':
        collectVarNames([statement.body], names);
        break;
      case 'TryStatement':
        collectVarNames([statement.block, statement.handler?.body, statement.finalizer], names);
        break;
      case 'SwitchStatement':
        for (const switchCase of statement.cases) collectVarNames(switchCase.consequent, names);
        break;
      default:
        break;
    }
  }
}

function collectBlockDeclarations(statements: t.Statement[], names: Set<string>): void {
  for (const stmt of statements) {
    switch (stmt.type) {
      case 'VariableDeclaration':
        if (stmt.kind !== 'var') {
          for (const d of stmt.declarations) patternNames(d.id, names);
        }
        break;
      case 'FunctionDeclaration':
      case 'ClassDeclaration':
        if (stmt.id) names.add(stmt.id.name);
        break;
      case 'TSEnumDeclaration':
        if (!stmt.declare && stmt.id) names.add(stmt.id.name);
        break;
      default:
        break;
    }
  }
}

function createScopeFrame(shadowed?: Iterable<string>): ScopeFrame {
  const frame: ScopeFrame = new Map();
  if (shadowed) for (const name of shadowed) frame.set(name, K_SHADOWED);
  return frame;
}

function blockScopeFrame(body: t.Statement[]): ScopeFrame {
  const names = new Set<string>();
  collectBlockDeclarations(body, names);
  return createScopeFrame(names);
}

function switchScopeFrame(cases: t.SwitchCase[]): ScopeFrame {
  const names = new Set<string>();
  for (const switchCase of cases) collectBlockDeclarations(switchCase.consequent, names);
  return createScopeFrame(names);
}

function patternHasExpressions(pattern: t.Node | null | undefined): boolean {
  if (!pattern) return false;
  switch (pattern.type) {
    case 'AssignmentPattern':
      return true;
    case 'ObjectPattern':
      for (const prop of pattern.properties) {
        if (prop.type === 'RestElement') {
          if (patternHasExpressions(prop.argument)) return true;
        } else {
          if (prop.computed || patternHasExpressions(prop.value)) return true;
        }
      }
      return false;
    case 'ArrayPattern':
      return pattern.elements.some((el) => patternHasExpressions(el));
    case 'RestElement':
      return patternHasExpressions(pattern.argument);
    case 'TSParameterProperty':
      return patternHasExpressions(pattern.parameter);
    default:
      return false;
  }
}

function catchParamFrame(clause: t.CatchClause): ScopeFrame {
  const names = new Set<string>();
  patternNames(clause.param, names);
  return createScopeFrame(names);
}

function lexicalVarDeclFrame(decl: t.VariableDeclaration): ScopeFrame {
  const names = new Set<string>();
  for (const d of decl.declarations) patternNames(d.id, names);
  return createScopeFrame(names);
}

function staticBlockScopeFrame(body: t.Statement[]): ScopeFrame {
  const names = new Set<string>();
  collectVarNames(body, names);
  collectBlockDeclarations(body, names);
  return createScopeFrame(names);
}

function namespaceScopeFrame(body: t.Statement[]): ScopeFrame {
  const names = new Set<string>();
  const unwrapped: t.Statement[] = [];
  for (const stmt of body) {
    if (stmt.type === 'ExportNamedDeclaration' && stmt.declaration) {
      unwrapped.push(stmt.declaration);
      if (stmt.declaration.type === 'TSModuleDeclaration' && stmt.declaration.id.type === 'Identifier') {
        names.add(stmt.declaration.id.name);
      }
    } else {
      unwrapped.push(stmt);
      if (stmt.type === 'TSModuleDeclaration' && stmt.id.type === 'Identifier') {
        names.add(stmt.id.name);
      }
    }
  }
  collectVarNames(unwrapped, names);
  collectBlockDeclarations(unwrapped, names);
  return createScopeFrame(names);
}

function moduleMaskFor(specifier: string | null): number {
  if (specifier === null) return 0;
  if (FS_MODULES.has(specifier)) return K_FS;
  if (PATH_MODULES.has(specifier)) return K_PATH;
  if (URL_MODULES.has(specifier)) return K_URL;
  if (MODULE_MODULES.has(specifier)) return K_MODULE;
  if (PROCESS_MODULES.has(specifier)) return K_PROCESS;
  return 0;
}

/** Names that start a traced value or are traced themselves, wherever nothing shadows them. */
const TRACED_NAMES = new Set(['process', 'require', 'fileURLToPath', '__dirname', '__filename']);

/**
 * Whether `node` can start what the analysis follows: one of those names, or a specifier of a
 * module it knows. In a program where no node does, every mask stays 0 and nothing is traced.
 */
export function startsTracing(node: t.Node): boolean {
  if (node.type === 'Identifier') return TRACED_NAMES.has(node.name);
  if (node.type === 'StringLiteral') return moduleMaskFor(node.value) !== 0;
  return node.type === 'TemplateElement' && moduleMaskFor(node.value.cooked ?? null) !== 0;
}

function staticPropertyName(property: t.Node, computed: boolean): string | null {
  if (!computed && property.type === 'Identifier') return property.name;
  return staticSpecifier(property);
}

function isTracedMemberMask(modMask: number, prop: string): boolean {
  if ((modMask & K_FS) !== 0 && FS_TRACED_METHODS.has(prop)) return true;
  if ((modMask & K_PATH) !== 0 && PATH_TRACED_METHODS.has(prop)) return true;
  if ((modMask & K_URL) !== 0 && prop === 'fileURLToPath') return true;
  if ((modMask & K_PROCESS) !== 0 && prop === 'cwd') return true;
  return false;
}

/** Shared module-member classification used by imports, destructuring, and member expressions. */
function classifyModuleMemberMask(
  modMask: number,
  key: string
): { mask: number; traced: boolean } {
  let mask = 0;
  let traced = false;
  if (key === 'default') mask |= modMask;
  if ((modMask & K_FS) !== 0 && key === 'promises') mask |= K_FS;
  if ((modMask & K_MODULE) !== 0 && key === 'createRequire') mask |= K_CREATE_REQUIRE;
  if (isTracedMemberMask(modMask, key)) {
    mask |= K_DIRECT;
    traced = true;
  }
  return { mask, traced };
}

export function isTracingAssignmentOperator(operator: string): boolean {
  return operator === '=' || operator === '??=' || operator === '||=' || operator === '&&=';
}

export function resolveInScopes(scopes: ScopeFrame[], name: string): number | null {
  for (let i = scopes.length - 1; i >= 0; i--) {
    const mask = scopes[i]!.get(name);
    if (mask !== undefined) return mask;
  }
  return null;
}

function findDeclaringFrameIndex(scopes: ScopeFrame[], name: string): number {
  for (let i = scopes.length - 1; i >= 0; i--) {
    if (scopes[i]!.has(name)) return i;
  }
  return -1;
}

interface ClassifyStats {
  classifyCalls: number;
  /** The names the current step of the analysis looked up. */
  names?: Set<string>;
}

/**
 * Single-pass O(subtree size) expression provenance classifier: visits each child
 * expression at most once per call and returns the bitmask of possible NFT module,
 * direct API, `process`, `createRequire`, and `require` origins.
 */
function classifyValueMask(
  node: t.Node | null | undefined,
  scopes: ScopeFrame[],
  stats?: ClassifyStats
): number {
  if (!node) return 0;
  const inner = unwrapTypeExpr(node);
  if (!inner) return 0;
  if (stats) stats.classifyCalls++;
  switch (inner.type) {
    case 'Identifier': {
      stats?.names?.add(inner.name);
      const resolved = resolveInScopes(scopes, inner.name);
      if (resolved !== null) return resolved;
      if (inner.name === 'process') return K_PROCESS;
      if (inner.name === 'require') return K_CUSTOM_REQUIRE;
      if (inner.name === 'fileURLToPath') return K_DIRECT;
      return 0;
    }
    case 'SequenceExpression':
      return inner.expressions.length > 0
        ? classifyValueMask(inner.expressions[inner.expressions.length - 1], scopes, stats)
        : 0;
    case 'ConditionalExpression':
      return (
        classifyValueMask(inner.consequent, scopes, stats) |
        classifyValueMask(inner.alternate, scopes, stats)
      );
    case 'LogicalExpression':
      return (
        classifyValueMask(inner.left, scopes, stats) |
        classifyValueMask(inner.right, scopes, stats)
      );
    case 'AssignmentExpression':
      if (inner.operator === '=') return classifyValueMask(inner.right, scopes, stats);
      if (isTracingAssignmentOperator(inner.operator)) {
        return (
          classifyValueMask(inner.left, scopes, stats) |
          classifyValueMask(inner.right, scopes, stats)
        );
      }
      return 0;
    case 'AwaitExpression': {
      const arg = unwrapTypeExpr(inner.argument);
      if (arg?.type === 'ImportExpression') return moduleMaskFor(staticSpecifier(arg.source));
      if (arg?.type === 'CallExpression' && arg.callee.type === 'Import') {
        return moduleMaskFor(staticSpecifier(arg.arguments[0]));
      }
      return 0;
    }
    case 'CallExpression':
    case 'OptionalCallExpression': {
      const calleeMask = classifyValueMask(inner.callee, scopes, stats);
      let mask = 0;
      if ((calleeMask & K_CREATE_REQUIRE) !== 0) mask |= K_CUSTOM_REQUIRE;
      if ((calleeMask & K_CUSTOM_REQUIRE) !== 0) {
        mask |= moduleMaskFor(staticSpecifier(inner.arguments[0]));
      }
      return mask;
    }
    case 'MemberExpression':
    case 'OptionalMemberExpression': {
      const prop = staticPropertyName(inner.property, inner.computed);
      if (prop === null) return 0;
      if (prop === 'process') {
        const objInner = unwrapTypeExpr(inner.object);
        if (
          objInner?.type === 'Identifier' &&
          objInner.name === 'globalThis' &&
          resolveInScopes(scopes, 'globalThis') === null
        ) {
          stats?.names?.add('globalThis');
          return K_PROCESS;
        }
      }
      const objMask = classifyValueMask(inner.object, scopes, stats);
      let mask = 0;
      const modMask = objMask & K_MODULE_MASK;
      if (modMask !== 0) mask |= classifyModuleMemberMask(modMask, prop).mask;
      if ((objMask & K_CUSTOM_REQUIRE) !== 0 && prop === 'resolve') mask |= K_DIRECT;
      return mask;
    }
    default:
      return 0;
  }
}

export function isDirectTracedMemberExpr(
  node: t.Node | null | undefined,
  scopes: ScopeFrame[]
): boolean {
  const inner = unwrapTypeExpr(node);
  if (!inner || (inner.type !== 'MemberExpression' && inner.type !== 'OptionalMemberExpression')) {
    return false;
  }
  const prop = staticPropertyName(inner.property, inner.computed);
  if (prop === null) return false;
  const objMask = classifyValueMask(inner.object, scopes);
  if ((objMask & K_CUSTOM_REQUIRE) !== 0 && prop === 'resolve') return true;
  const modMask = objMask & K_MODULE_MASK;
  return modMask !== 0 && isTracedMemberMask(modMask, prop);
}

/** True when destructuring `id` from `init` directly extracts an NFT-traced API member. */
export function patternExtractsTracedApi(
  id: t.Node | null | undefined,
  init: t.Node | null | undefined,
  scopes: ScopeFrame[]
): boolean {
  if (!id || !init) return false;
  const mask = classifyValueMask(init, scopes);
  return patternExtractsFromMask(
    id,
    mask & K_MODULE_MASK,
    (mask & K_CUSTOM_REQUIRE) !== 0,
    scopes
  );
}

function patternExtractsFromMask(
  id: t.Node | null | undefined,
  modMask: number,
  req: boolean,
  scopes: ScopeFrame[]
): boolean {
  if (!id) return false;
  if (id.type === 'AssignmentPattern') {
    if (patternExtractsFromMask(id.left, modMask, req, scopes)) return true;
    return patternExtractsTracedApi(id.left, id.right, scopes);
  }
  if (id.type === 'TSParameterProperty') {
    return patternExtractsFromMask(id.parameter, modMask, req, scopes);
  }
  if (id.type === 'RestElement') {
    return patternExtractsFromMask(id.argument, 0, false, scopes);
  }
  if (id.type === 'ObjectPattern') {
    for (const prop of id.properties) {
      if (prop.type !== 'ObjectProperty') continue;
      const key = staticPropertyName(prop.key, prop.computed);
      let childModMask = 0;
      if (key !== null) {
        if (modMask !== 0) {
          const member = classifyModuleMemberMask(modMask, key);
          if (member.traced) return true;
          childModMask = member.mask & K_MODULE_MASK;
        }
        if (req && key === 'resolve') return true;
      }
      if (patternExtractsFromMask(prop.value, childModMask, false, scopes)) return true;
    }
    return false;
  }
  if (id.type === 'ArrayPattern') {
    for (const el of id.elements) {
      if (patternExtractsFromMask(el, 0, false, scopes)) return true;
    }
  }
  return false;
}

/** True when a parameter's own default directly destructures an NFT-traced API. */
export function parameterExtractsTracedApi(
  param: t.Node | null | undefined,
  scopes: ScopeFrame[]
): boolean {
  if (!param) return false;
  return patternExtractsFromMask(param, 0, false, scopes);
}

/**
 * Builds persistent lexical `ScopeFrame`s for every scope-creating AST node in `program` and
 * runs a bounded monotone (`OR`-only) fixed-point pass until all alias classifications stabilize.
 */
export function analyzeFileTracingScopes(
  program: t.Program,
  moduleNames: Set<string>,
  loadsAtRunTime: (node: t.ImportDeclaration) => boolean,
  stats: ClassifyStats = { classifyCalls: 0 }
): ScopeTable {
  const programFrame = createScopeFrame(moduleNames);
  const table: ScopeTable = {
    program: programFrame,
    paramFrames: new WeakMap(),
    bodyFrames: new WeakMap(),
    nodeFrames: new WeakMap(),
    exhausted: false,
  };
  /** Names whose initial parameter bitmask is copied into a split body `var` environment (ECMAScript 10.2.11). */
  const copiedParamVars = new WeakMap<t.Node, string[]>();

  // Seed module imports and TS `import x = require(...)` bindings.
  for (const stmt of program.body) {
    if (stmt.type === 'ImportDeclaration') {
      if (!loadsAtRunTime(stmt)) continue;
      const modMask = moduleMaskFor(stmt.source.value);
      if (modMask === 0) continue;
      for (const spec of stmt.specifiers) {
        if (spec.type === 'ImportDefaultSpecifier' || spec.type === 'ImportNamespaceSpecifier') {
          programFrame.set(spec.local.name, modMask);
        } else if (
          spec.type === 'ImportSpecifier' &&
          spec.importKind !== 'type' &&
          spec.importKind !== 'typeof'
        ) {
          const imported =
            spec.imported.type === 'Identifier' ? spec.imported.name : spec.imported.value;
          const { mask } = classifyModuleMemberMask(modMask, imported);
          if (mask !== 0) programFrame.set(spec.local.name, mask);
        }
      }
    } else if (
      stmt.type === 'TSImportEqualsDeclaration' &&
      stmt.importKind !== 'type' &&
      stmt.moduleReference.type === 'TSExternalModuleReference'
    ) {
      const modMask = moduleMaskFor(stmt.moduleReference.expression.value);
      if (modMask !== 0) programFrame.set(stmt.id.name, modMask);
    }
  }

  // Pass 1: allocate persistent ScopeFrames for every scope-creating AST node.
  const buildScopes = (node: t.Node | null | undefined): void => {
    if (!node) return;
    switch (node.type) {
      case 'FunctionDeclaration':
      case 'FunctionExpression':
      case 'ArrowFunctionExpression':
      case 'ObjectMethod':
      case 'ClassMethod':
      case 'ClassPrivateMethod': {
        if ('decorators' in node && node.decorators) {
          for (const d of node.decorators) buildScopes(d);
        }
        if ('key' in node && node.computed) buildScopes(node.key);
        const actualParamNames = new Set<string>();
        for (const p of node.params) patternNames(p, actualParamNames);
        const paramNames = new Set<string>(actualParamNames);
        if (node.type === 'FunctionExpression' && node.id) paramNames.add(node.id.name);
        const paramFrame = createScopeFrame(paramNames);
        table.paramFrames.set(node, paramFrame);
        if (node.body.type === 'BlockStatement') {
          const splitVarEnv = node.params.some((p) => patternHasExpressions(p));
          const bodyNames = new Set<string>();
          const vars = new Set<string>();
          collectVarNames(node.body.body, vars);
          // Hoisted body FunctionDeclarations replace same-named parameters in body scope.
          const hoistedFns = new Set<string>();
          for (const stmt of node.body.body) {
            if (stmt.type === 'FunctionDeclaration' && stmt.id) {
              hoistedFns.add(stmt.id.name);
              bodyNames.add(stmt.id.name);
            }
          }
          const copied: string[] = [];
          for (const v of vars) {
            if (splitVarEnv) {
              bodyNames.add(v);
              if (actualParamNames.has(v) && !hoistedFns.has(v)) copied.push(v);
            } else if (!paramFrame.has(v)) {
              bodyNames.add(v);
            }
          }
          if (copied.length > 0) copiedParamVars.set(node, copied);
          collectBlockDeclarations(node.body.body, bodyNames);
          table.bodyFrames.set(node, createScopeFrame(bodyNames));
          for (const p of node.params) buildScopes(p);
          for (const s of node.body.body) buildScopes(s);
        } else {
          for (const p of node.params) buildScopes(p);
          buildScopes(node.body);
        }
        return;
      }
      case 'BlockStatement':
        table.nodeFrames.set(node, blockScopeFrame(node.body));
        for (const s of node.body) buildScopes(s);
        return;
      case 'SwitchStatement':
        table.nodeFrames.set(node, switchScopeFrame(node.cases));
        buildScopes(node.discriminant);
        for (const c of node.cases) {
          buildScopes(c.test);
          for (const s of c.consequent) buildScopes(s);
        }
        return;
      case 'CatchClause':
        table.paramFrames.set(node, catchParamFrame(node));
        table.bodyFrames.set(node, blockScopeFrame(node.body.body));
        buildScopes(node.param);
        for (const s of node.body.body) buildScopes(s);
        return;
      case 'ForStatement':
        if (node.init?.type === 'VariableDeclaration' && node.init.kind !== 'var') {
          table.nodeFrames.set(node, lexicalVarDeclFrame(node.init));
        }
        buildScopes(node.init);
        buildScopes(node.test);
        buildScopes(node.update);
        buildScopes(node.body);
        return;
      case 'ForInStatement':
      case 'ForOfStatement':
        if (node.left.type === 'VariableDeclaration' && node.left.kind !== 'var') {
          table.nodeFrames.set(node, lexicalVarDeclFrame(node.left));
        }
        buildScopes(node.left);
        buildScopes(node.right);
        buildScopes(node.body);
        return;
      case 'StaticBlock':
        table.nodeFrames.set(node, staticBlockScopeFrame(node.body));
        for (const s of node.body) buildScopes(s);
        return;
      case 'TSModuleDeclaration':
        if (node.declare) return;
        if (node.body.type === 'TSModuleBlock') {
          table.nodeFrames.set(node.body, namespaceScopeFrame(node.body.body));
          for (const s of node.body.body) buildScopes(s);
        } else {
          buildScopes(node.body);
        }
        return;
      case 'ClassDeclaration':
      case 'ClassExpression':
        if (node.id) table.nodeFrames.set(node, createScopeFrame([node.id.name]));
        if (node.decorators) for (const d of node.decorators) buildScopes(d);
        buildScopes(node.superClass);
        for (const m of node.body.body) buildScopes(m);
        return;
      case 'TSDeclareFunction':
      case 'TSInterfaceDeclaration':
      case 'TSTypeAliasDeclaration':
      case 'ImportDeclaration':
        return;
      default: {
        for (const key of Object.keys(node)) {
          if (SKIP_KEYS.has(key)) continue;
          const val = (node as unknown as Record<string, unknown>)[key];
          if (Array.isArray(val)) {
            for (const item of val) {
              if (item && typeof (item as t.Node).type === 'string') buildScopes(item as t.Node);
            }
          } else if (val && typeof (val as t.Node).type === 'string') {
            buildScopes(val as t.Node);
          }
        }
      }
    }
  };
  for (const stmt of program.body) buildScopes(stmt);

  // Pass 2: monotone (`OR`-only) fixed-point alias propagation across the persistent scope tree.
  // The first pass walks the tree and keeps every step with the scopes it ran in. A later pass
  // repeats, in the same order, only the steps that use a name changed since they last ran. The
  // others would change nothing, so each pass ends as another walk of the whole tree would.
  let scopes: ScopeFrame[] = [programFrame];
  let varScopes: Array<{ bodyIdx: number; paramIdx: number }> = [{ bodyIdx: 0, paramIdx: -1 }];
  let simpleCatchParams: Array<{ name: string; frameIdx: number }> = [];
  let changed = false;
  let clock = 0;
  const changedAt = new Map<string, number>();
  const steps: {
    run: () => void;
    names: Set<string>;
    ranAt: number;
    scopes: typeof scopes;
    varScopes: typeof varScopes;
    simpleCatchParams: typeof simpleCatchParams;
  }[] = [];

  /** Runs one step of the first pass, and keeps it if it used a name that can still change. */
  const step = (run: () => void): void => {
    const names = (stats.names = new Set());
    const ranAt = ++clock;
    run();
    if (names.size === 0) return;
    steps.push({
      run,
      names,
      ranAt,
      scopes: [...scopes],
      varScopes: [...varScopes],
      simpleCatchParams: [...simpleCatchParams],
    });
  };

  const orWrite = (frame: ScopeFrame, name: string, mask: number): void => {
    stats.names!.add(name);
    if (mask === 0) return;
    const prev = frame.get(name) ?? K_SHADOWED;
    const next = prev | mask;
    if (next !== prev) {
      frame.set(name, next);
      changedAt.set(name, clock);
      changed = true;
    }
  };

  const resolveLeafTarget = (
    name: string,
    mode: 'lexical' | 'var' | 'assign'
  ): ScopeFrame | null => {
    if (mode === 'lexical') return scopes[scopes.length - 1]!;
    if (mode === 'var') {
      const currentVar = varScopes[varScopes.length - 1]!;
      for (let i = simpleCatchParams.length - 1; i >= 0; i--) {
        const entry = simpleCatchParams[i]!;
        if (entry.frameIdx <= currentVar.bodyIdx) break;
        if (entry.name === name) return scopes[entry.frameIdx]!;
      }
      if (
        currentVar.paramIdx !== -1 &&
        !scopes[currentVar.bodyIdx]!.has(name) &&
        scopes[currentVar.paramIdx]!.has(name)
      ) {
        return scopes[currentVar.paramIdx]!;
      }
      return scopes[currentVar.bodyIdx]!;
    }
    const idx = findDeclaringFrameIndex(scopes, name);
    return idx === -1 ? null : scopes[idx]!;
  };

  const propagatePatternMask = (
    id: t.Node | null | undefined,
    mask: number,
    req: boolean,
    mode: 'lexical' | 'var' | 'assign'
  ): void => {
    if (!id) return;
    if (id.type === 'Identifier') {
      if (mask === 0) return;
      stats.names!.add(id.name);
      const frame = resolveLeafTarget(id.name, mode);
      if (frame) orWrite(frame, id.name, mask);
      return;
    }
    if (id.type === 'TSParameterProperty') {
      propagatePatternMask(id.parameter, mask, req, mode);
      return;
    }
    if (id.type === 'RestElement') {
      propagatePatternMask(id.argument, 0, false, mode);
      return;
    }
    if (id.type === 'AssignmentPattern') {
      propagatePatternMask(id.left, mask, req, mode);
      propagateBinding(id.left, id.right, mode);
      return;
    }
    if (id.type === 'ObjectPattern') {
      const modMask = mask & K_MODULE_MASK;
      for (const prop of id.properties) {
        if (prop.type === 'RestElement') {
          propagatePatternMask(prop.argument, modMask, false, mode);
          continue;
        }
        const key = staticPropertyName(prop.key, prop.computed);
        let propMask = 0;
        if (key !== null) {
          if (modMask !== 0) propMask |= classifyModuleMemberMask(modMask, key).mask;
          if (req && key === 'resolve') propMask |= K_DIRECT;
        }
        propagatePatternMask(prop.value, propMask, false, mode);
      }
      return;
    }
    if (id.type === 'ArrayPattern') {
      for (const el of id.elements) propagatePatternMask(el, 0, false, mode);
    }
  };

  const propagateBinding = (
    id: t.Node | null | undefined,
    init: t.Node | null | undefined,
    mode: 'lexical' | 'var' | 'assign'
  ): void => {
    if (!id || !init) return;
    const mask = classifyValueMask(init, scopes, stats);
    propagatePatternMask(id, mask, (mask & K_CUSTOM_REQUIRE) !== 0, mode);
  };

  const propagate = (node: t.Node | null | undefined): void => {
    if (!node) return;
    switch (node.type) {
      case 'FunctionDeclaration':
      case 'FunctionExpression':
      case 'ArrowFunctionExpression':
      case 'ObjectMethod':
      case 'ClassMethod':
      case 'ClassPrivateMethod': {
        if ('decorators' in node && node.decorators) {
          for (const d of node.decorators) propagate(d);
        }
        if ('key' in node && node.computed) propagate(node.key);
        const paramFrame = table.paramFrames.get(node)!;
        const bodyFrame = table.bodyFrames.get(node);
        const paramIdx = scopes.length;
        scopes.push(paramFrame);
        for (const p of node.params) {
          propagate(p);
          step(() => propagatePatternMask(p, 0, false, 'lexical'));
        }
        if (bodyFrame && node.body.type === 'BlockStatement') {
          const copied = copiedParamVars.get(node);
          if (copied) {
            for (const name of copied) {
              step(() => orWrite(bodyFrame, name, paramFrame.get(name) ?? 0));
            }
          }
          varScopes.push({ bodyIdx: scopes.length, paramIdx });
          scopes.push(bodyFrame);
          for (const s of node.body.body) propagate(s);
          scopes.pop();
          varScopes.pop();
        } else {
          varScopes.push({ bodyIdx: paramIdx, paramIdx: -1 });
          propagate(node.body);
          varScopes.pop();
        }
        scopes.pop();
        return;
      }
      case 'BlockStatement': {
        scopes.push(table.nodeFrames.get(node)!);
        for (const s of node.body) propagate(s);
        scopes.pop();
        return;
      }
      case 'SwitchStatement': {
        propagate(node.discriminant);
        scopes.push(table.nodeFrames.get(node)!);
        for (const c of node.cases) {
          propagate(c.test);
          for (const s of c.consequent) propagate(s);
        }
        scopes.pop();
        return;
      }
      case 'CatchClause': {
        const catchParamIdx = scopes.length;
        const paramFrame = table.paramFrames.get(node)!;
        const bodyFrame = table.bodyFrames.get(node)!;
        scopes.push(paramFrame);
        const simpleParam = node.param?.type === 'Identifier' ? node.param.name : null;
        if (simpleParam !== null) {
          simpleCatchParams.push({ name: simpleParam, frameIdx: catchParamIdx });
        }
        propagate(node.param);
        step(() => propagatePatternMask(node.param, 0, false, 'lexical'));
        scopes.push(bodyFrame);
        for (const s of node.body.body) propagate(s);
        scopes.pop();
        if (simpleParam !== null) simpleCatchParams.pop();
        scopes.pop();
        return;
      }
      case 'ForStatement': {
        const frame = table.nodeFrames.get(node);
        if (frame) scopes.push(frame);
        propagate(node.init);
        propagate(node.test);
        propagate(node.update);
        propagate(node.body);
        if (frame) scopes.pop();
        return;
      }
      case 'ForInStatement':
      case 'ForOfStatement': {
        const frame = table.nodeFrames.get(node);
        if (frame) scopes.push(frame);
        propagate(node.left);
        if (node.left.type === 'ObjectPattern' || node.left.type === 'ArrayPattern') {
          step(() => propagatePatternMask(node.left, 0, false, 'assign'));
        }
        propagate(node.right);
        propagate(node.body);
        if (frame) scopes.pop();
        return;
      }
      case 'StaticBlock': {
        varScopes.push({ bodyIdx: scopes.length, paramIdx: -1 });
        scopes.push(table.nodeFrames.get(node)!);
        for (const s of node.body) propagate(s);
        scopes.pop();
        varScopes.pop();
        return;
      }
      case 'TSModuleDeclaration': {
        if (node.declare) return;
        if (node.body.type === 'TSModuleBlock') {
          varScopes.push({ bodyIdx: scopes.length, paramIdx: -1 });
          scopes.push(table.nodeFrames.get(node.body)!);
          for (const s of node.body.body) propagate(s);
          scopes.pop();
          varScopes.pop();
        } else {
          propagate(node.body);
        }
        return;
      }
      case 'ClassDeclaration':
      case 'ClassExpression': {
        if (node.decorators) for (const d of node.decorators) propagate(d);
        const frame = table.nodeFrames.get(node);
        if (frame) scopes.push(frame);
        propagate(node.superClass);
        for (const m of node.body.body) propagate(m);
        if (frame) scopes.pop();
        return;
      }
      case 'VariableDeclaration': {
        const mode = node.kind === 'var' ? 'var' : 'lexical';
        for (const d of node.declarations) {
          propagate(d.init);
          propagate(d.id);
          step(() =>
            d.init
              ? propagateBinding(d.id, d.init, mode)
              : propagatePatternMask(d.id, 0, false, mode)
          );
        }
        return;
      }
      case 'AssignmentExpression': {
        propagate(node.right);
        propagate(node.left);
        if (isTracingAssignmentOperator(node.operator)) {
          step(() => propagateBinding(node.left, node.right, 'assign'));
        }
        return;
      }
      case 'TSDeclareFunction':
      case 'TSInterfaceDeclaration':
      case 'TSTypeAliasDeclaration':
      case 'ImportDeclaration':
        return;
      default: {
        for (const key of Object.keys(node)) {
          if (SKIP_KEYS.has(key)) continue;
          const val = (node as unknown as Record<string, unknown>)[key];
          if (Array.isArray(val)) {
            for (const item of val) {
              if (item && typeof (item as t.Node).type === 'string') propagate(item as t.Node);
            }
          } else if (val && typeof (val as t.Node).type === 'string') {
            propagate(val as t.Node);
          }
        }
      }
    }
  };

  let converged = false;
  for (let pass = 0; pass < MAX_FIXPOINT_PASSES; pass++) {
    changed = false;
    if (pass === 0) for (const stmt of program.body) propagate(stmt);
    else {
      for (const kept of steps) {
        let stale = false;
        for (const name of kept.names) stale ||= (changedAt.get(name) ?? 0) >= kept.ranAt;
        if (!stale) continue;
        ({ scopes, varScopes, simpleCatchParams } = kept);
        stats.names = kept.names;
        kept.ranAt = ++clock;
        kept.run();
      }
    }
    if (!changed) {
      converged = true;
      break;
    }
  }
  table.exhausted = !converged;

  return table;
}
