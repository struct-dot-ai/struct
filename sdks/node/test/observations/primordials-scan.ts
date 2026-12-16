/**
 * Static check for runtime access to built-ins: code the Observations runtime runs after the SDK has loaded
 * reaches built-ins only through `src/observations/runtime/primordials.ts`, which saves them at
 * load. Module-level code (it runs at load) is not checked. Inside any function it reports:
 *
 * - a call or `new` whose target is declared by the TypeScript standard library or `@types/node`
 *   (a built-in method, a global function or constructor, a `node:` module export);
 * - a read of a built-in prototype getter (`size`, a typed array's `length`, `byteLength`, ...);
 * - `for…of`, spread in an array or a call, and array destructuring (each runs the iterator);
 * - an element write on an ordinary array (an inherited setter could run), which `put` replaces;
 * - `instanceof` against a standard-library global;
 * - a read of a static property through a standard-library global (`Number.POSITIVE_INFINITY`,
 *   `Symbol.species`): the global itself can be replaced;
 * - an `await` whose operand isn't `safe(...)`: awaiting a promise with the original prototype
 *   reads `Promise.prototype.constructor` and, through `then`, `Promise[Symbol.species]`.
 *
 * A spot proven safe carries `// primordials: <reason>` on its line or the line above; the
 * reason is required, and the test lists every such spot.
 */
import * as path from 'node:path';

import ts from 'typescript';

export interface Finding {
  file: string;
  line: number;
  kind: string;
  text: string;
}

export interface Allowed extends Finding {
  reason: string;
}

/** Prototype getters on built-ins: a read runs the getter, which an app can replace. */
const GETTERS = new Set(['size', 'byteLength', 'byteOffset', 'buffer', 'source', 'flags', 'description', 'protocol', 'hostname', 'port', 'pathname', 'search', 'username', 'password', 'href', 'signal', 'aborted', 'exports', 'headers']);
/** Types whose `length` is a prototype getter (typed arrays and Node's `Buffer`). */
const LENGTH_GETTER_TYPES = /^(Uint8Array|Uint16Array|Uint32Array|Int8Array|Int16Array|Int32Array|Float32Array|Float64Array|BigInt64Array|BigUint64Array|Uint8ClampedArray|Buffer|ArrayBufferView)(<.*>)?$/;

function isBuiltinDeclaration(program: ts.Program, declaration: ts.Declaration): boolean {
  const file = declaration.getSourceFile();
  if (program.isSourceFileDefaultLibrary(file)) return true;
  const name = file.fileName.replace(/\\/g, '/');
  return name.includes('/node_modules/@types/node/') || /\/typescript\/lib\/lib\.[^/]*\.d\.ts$/.test(name);
}

function builtinSymbol(program: ts.Program, symbol: ts.Symbol | undefined, checker: ts.TypeChecker): boolean {
  if (symbol === undefined) return false;
  const resolved = symbol.flags & ts.SymbolFlags.Alias ? checker.getAliasedSymbol(symbol) : symbol;
  const declarations = resolved.declarations ?? [];
  return declarations.length > 0 && declarations.every((d) => isBuiltinDeclaration(program, d));
}

/** Whether `node` runs after load: inside a function, or in an instance field's initializer (it runs at construction). */
function insideFunction(node: ts.Node): boolean {
  for (let current = node.parent; current !== undefined; current = current.parent) {
    if (ts.isFunctionLike(current) && !ts.isConstructorTypeNode(current) && !ts.isFunctionTypeNode(current)) return true;
    if (ts.isPropertyDeclaration(current) && !(ts.getCombinedModifierFlags(current) & ts.ModifierFlags.Static)) return true;
    if (ts.isClassStaticBlockDeclaration(current)) return false;
  }
  return false;
}

function allowance(source: ts.SourceFile, line: number): string | undefined {
  const lines = source.text.split('\n');
  for (const index of [line - 1, line - 2]) {
    const match = /\/\/ primordials: (.+)$/.exec(lines[index] ?? '');
    if (match) return match[1].trim();
  }
  return undefined;
}

/** Scans `files` (absolute paths) with the package's compiler options. */
export function scan(files: string[], tsconfig: string): { findings: Finding[]; allowed: Allowed[] } {
  const config = ts.readConfigFile(tsconfig, ts.sys.readFile);
  const parsed = ts.parseJsonConfigFileContent(config.config, ts.sys, path.dirname(tsconfig));
  const program = ts.createProgram(files, { ...parsed.options, noEmit: true });
  const checker = program.getTypeChecker();
  const findings: Finding[] = [];
  const allowed: Allowed[] = [];
  for (const file of files) {
    const source = program.getSourceFile(file);
    if (source === undefined) throw new Error(`not in the program: ${file}`);
    const report = (node: ts.Node, kind: string): void => {
      const line = source.getLineAndCharacterOfPosition(node.getStart(source)).line + 1;
      const finding = { file: path.relative(path.dirname(tsconfig), file), line, kind, text: node.getText(source).split('\n')[0].slice(0, 120) };
      const reason = allowance(source, line);
      if (reason === undefined) findings.push(finding);
      else allowed.push({ ...finding, reason });
    };
    const visit = (node: ts.Node): void => {
      if (insideFunction(node)) {
        if (ts.isForOfStatement(node)) report(node, 'for…of');
        if (ts.isSpreadElement(node)) report(node, 'spread');
        if (ts.isArrayBindingPattern(node)) report(node, 'array destructuring');
        if (ts.isBinaryExpression(node) && node.operatorToken.kind === ts.SyntaxKind.EqualsToken && ts.isArrayLiteralExpression(node.left)) {
          report(node, 'array destructuring');
        }
        if (ts.isCallExpression(node) || ts.isNewExpression(node)) {
          const callee = node.expression;
          const symbol = checker.getSymbolAtLocation(ts.isPropertyAccessExpression(callee) ? callee.name : callee);
          if (callee.kind !== ts.SyntaxKind.SuperKeyword && builtinSymbol(program, symbol, checker)) {
            report(node, ts.isNewExpression(node) ? 'built-in constructor' : 'built-in call');
          }
        }
        if (ts.isPropertyAccessExpression(node) && !(ts.isCallExpression(node.parent) && node.parent.expression === node)) {
          const name = node.name.text;
          const symbol = checker.getSymbolAtLocation(node.name);
          if (builtinSymbol(program, symbol, checker)) {
            const receiver = checker.typeToString(checker.getTypeAtLocation(node.expression));
            if (GETTERS.has(name) || (name === 'length' && LENGTH_GETTER_TYPES.test(receiver))) report(node, 'built-in getter');
          }
        }
        if (
          ts.isBinaryExpression(node) &&
          node.operatorToken.kind === ts.SyntaxKind.EqualsToken &&
          ts.isElementAccessExpression(node.left) &&
          checker.isArrayType(checker.getTypeAtLocation(node.left.expression))
        ) {
          report(node, 'array element write');
        }
        if (
          ts.isPropertyAccessExpression(node) &&
          ts.isIdentifier(node.expression) &&
          !(ts.isCallExpression(node.parent) && node.parent.expression === node) &&
          builtinSymbol(program, checker.getSymbolAtLocation(node.expression), checker)
        ) {
          report(node, 'built-in static read');
        }
        if (ts.isAwaitExpression(node)) {
          let operand: ts.Expression = node.expression;
          while (ts.isParenthesizedExpression(operand)) operand = operand.expression;
          if (!(ts.isCallExpression(operand) && ts.isIdentifier(operand.expression) && operand.expression.text === 'safe')) {
            report(node, 'await without safe');
          }
        }
        if (ts.isBinaryExpression(node) && node.operatorToken.kind === ts.SyntaxKind.InstanceOfKeyword) {
          // Also through a saved alias: `instanceof` reads the constructor's `Symbol.hasInstance`.
          const constructorType = checker.getTypeAtLocation(node.right).getSymbol();
          if (builtinSymbol(program, checker.getSymbolAtLocation(node.right), checker) || builtinSymbol(program, constructorType, checker)) {
            report(node, 'instanceof a global');
          }
        }
      }
      ts.forEachChild(node, visit);
    };
    visit(source);
  }
  return { findings, allowed };
}
