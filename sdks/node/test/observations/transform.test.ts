import * as vm from 'node:vm';

import { parse } from '@babel/parser';
import { encode } from '@jridgewell/sourcemap-codec';
import { TraceMap, originalPositionFor } from '@jridgewell/trace-mapping';
import { transformSync } from 'esbuild';
import MagicString from 'magic-string';
import { afterEach, describe, expect, it } from 'vitest';

import {
  GUARD_MARKER,
  REGISTRY_COMPACT_EVERY,
  isMarked,
  transform,
} from '../../src/observations/transform/index.js';
import { analyzeFileTracingScopes } from '../../src/observations/transform/file-tracing-scopes.js';
import {
  endings,
  evaluate,
  evaluateScript,
  guard,
  installRuntime,
  options,
  RUNTIME_KEY,
  removeRuntime,
  run,
  settle,
  startRuntime,
  SUPERCLASS_COLLISION,
  WORKER_COLLISION,
} from './transform-harness.js';

afterEach(() => removeRuntime());

const symbols = (result: { sites: { symbol: string }[] }): string[] =>
  result.sites.map((site) => site.symbol);

const skippedAs = (result: { skipped: { symbol: string; reason: string; detail: string }[] }) =>
  Object.fromEntries(result.skipped.map((s) => [s.symbol, `${s.reason}:${s.detail}`]));

// ---------------------------------------------------------------------------

const ELIGIBILITY = `
export function makeTool(spec: { execute: (q: string) => unknown }) { return spec; }
export function run(a: number, b = 2) { return a + b; }
export const arrow = (x: number) => x * 2;
export const fexpr = function named(x: number) { return x; };
export class Worker {
  n: number;
  constructor(n: number) { this.n = n; }
  run(x: number) { return this.n + x; }
  static run(x: number) { return -x; }
  get size() { return 1; }
  set size(_v: number) {}
  *gen() { yield 1; }
  async *agen() { yield 1; }
  field = () => 1;
  static sfield = () => 2;
  #priv() { return 3; }
  'quoted'() { return 4; }
  ['comp' + 'uted']() { return 5; }
}
export function createAgent() {
  function validate(v: unknown) { return !!v; }
  const tools = { search: { execute(q: string) { return validate(q); } } };
  return tools;
}
export const agent = {
  tools: { search: { execute: async (q: string) => q, other: function () { return 1; } } },
  get g() { return 1; },
  *gen() { yield 1; },
};
export function* gen() { yield 1; }
export async function* agen() { yield 1; }
export const searchTool = makeTool({ execute: async (q: string) => q });
export default function () { return 'd'; }
export const $dollar = () => 1;
items(function unbound() { return 1; });
function items(cb: () => unknown) { return cb; }
`;

describe('which functions get a guard', () => {
  it('names every eligible function by its lexical path', () => {
    const result = guard(ELIGIBILITY);
    expect(symbols(result).sort()).toEqual(
      [
        'makeTool',
        'run',
        'arrow',
        'fexpr',
        'Worker.prototype.run',
        'Worker.run',
        'Worker.prototype.quoted',
        'createAgent',
        'createAgent.validate',
        'createAgent.tools.search.execute',
        'agent.tools.search.execute',
        'agent.tools.search.other',
        'searchTool.execute',
        'default',
        'items',
      ].sort()
    );
  });

  it('reports each excluded named function with its reason', () => {
    expect(skippedAs(guard(ELIGIBILITY))).toEqual({
      'Worker.prototype.constructor': 'unsupported_capability:constructor',
      'Worker.prototype.size': 'unsupported_capability:accessor',
      'Worker.prototype.gen': 'unsupported_capability:generator',
      'Worker.prototype.agen': 'unsupported_capability:generator',
      'Worker.prototype.field': 'unsupported_capability:class_field',
      'Worker.sfield': 'unsupported_capability:class_field',
      'agent.g': 'unsupported_capability:accessor',
      'agent.gen': 'unsupported_capability:generator',
      gen: 'unsupported_capability:generator',
      agen: 'unsupported_capability:generator',
      $dollar: 'unsupported_capability:symbol_grammar',
    });
  });

  it('records site metadata for the runtime', () => {
    const result = guard(ELIGIBILITY);
    const site = (symbol: string) => result.sites.find((s) => s.symbol === symbol)!;
    expect(site('run')).toEqual({
      symbol: 'run',
      line: 3,
      column: 7,
      params: ['a', 'b'],
      async: false,
      kind: 'function',
    });
    expect(site('arrow').kind).toBe('arrow');
    expect(site('Worker.prototype.run').kind).toBe('method');
    expect(site('agent.tools.search.execute')).toMatchObject({ async: true, kind: 'arrow' });
    expect(result.moduleId).toBe('@acme/agent/src/mod.ts');
  });

  it('runs every guarded form and reports one ending each', () => {
    const runtime = installRuntime();
    const m = run(ELIGIBILITY);
    // Module evaluation itself calls makeTool and items.
    expect(endings(runtime.calls).map((e) => e.symbol)).toEqual(['makeTool', 'items']);
    runtime.calls.length = 0;
    expect(m.run(1)).toBe(3);
    expect(m.arrow(4)).toBe(8);
    expect(m.fexpr(5)).toBe(5);
    const worker = new m.Worker(10);
    expect(worker.run(1)).toBe(11);
    expect(m.Worker.run(1)).toBe(-1);
    expect(worker.quoted()).toBe(4);
    expect(m.createAgent().search.execute('q')).toBe(true);
    expect(m.agent.tools.search.other()).toBe(1);
    expect(m.default()).toBe('d');
    expect([...worker.gen()]).toEqual([1]);
    expect([...m.gen()]).toEqual([1]);
    expect(worker.field()).toBe(1);
    expect(worker.size).toBe(1);
    const ends = endings(runtime.calls);
    expect(ends.map((e) => `${e.symbol}=${String(e.value)}`)).toEqual([
      'run=3',
      'arrow=8',
      'fexpr=5',
      'Worker.prototype.run=11',
      'Worker.run=-1',
      'Worker.prototype.quoted=4',
      'createAgent=[object Object]',
      'createAgent.validate=true',
      'createAgent.tools.search.execute=true',
      'agent.tools.search.other=1',
      'default=d',
    ]);
    expect(ends.every((e) => e.kind === 0)).toBe(true);
    const enters = runtime.calls.filter((c) => c.type === 'enter');
    expect(enters.map((c) => c.symbol)).toEqual([
      'run',
      'arrow',
      'fexpr',
      'Worker.prototype.run',
      'Worker.run',
      'Worker.prototype.quoted',
      'createAgent',
      'createAgent.tools.search.execute',
      'createAgent.validate',
      'agent.tools.search.other',
      'default',
    ]);
    const workerEnter = enters.find((c) => c.symbol === 'Worker.prototype.run')!;
    expect(workerEnter.thisValue).toBe(worker);
    expect(workerEnter.args).toEqual([1]);
    expect(enters.find((c) => c.symbol === 'Worker.run')!.thisValue).toBe(m.Worker);
    expect(enters.find((c) => c.symbol === 'arrow')!.thisValue).toBeUndefined();
  });

  it('guards async arrows in object literals named from the nearest binding', async () => {
    const runtime = installRuntime();
    const m = run(ELIGIBILITY);
    runtime.calls.length = 0;
    await expect(m.searchTool.execute('x')).resolves.toBe('x');
    await expect(m.agent.tools.search.execute('y')).resolves.toBe('y');
    expect(endings(runtime.calls).map((e) => [e.symbol, e.kind, e.value])).toEqual([
      ['searchTool.execute', 0, 'x'],
      ['agent.tools.search.execute', 0, 'y'],
    ]);
  });

  it.each([
    ['generator', 'export function* g() { yield 1; return 2; }', '{ yield 1; return 2; }', []],
    [
      'async generator',
      'export async function* g() { yield 1; return 2; }',
      '{ yield 1; return 2; }',
      [],
    ],
    [
      'class constructor',
      'export class C extends Object { constructor() { super(); return; } m() { return 1; } }',
      '{ super(); return; }',
      ['C.prototype.m'],
    ],
    [
      'getter and setter',
      'export const o = { get x() { return 1; }, set x(v) { void v; }, m() { return 1; } };',
      'get x() { return 1; }, set x(v) { void v; },',
      ['o.m'],
    ],
    [
      'class field initializer',
      'export class C { f = () => { return 1; }; m() { return 1; } }',
      'f = () => { return 1; };',
      ['C.prototype.m'],
    ],
  ])('leaves a %s unchanged', (_name, source, untouched, guarded) => {
    const result = guard(source);
    expect(result.code).toContain(untouched);
    expect(symbols(result)).toEqual(guarded);
    // A no-argument call still works with every slot bound.
    installRuntime();
    expect(() => evaluate(result.code, 'src/mod.ts')).not.toThrow();
  });
});

describe('symbols and ambiguity', () => {
  it.each([
    ['function declaration', 'export function run() { return 1; }', ['run']],
    ['instance method', 'export class Worker { run() { return 1; } }', ['Worker.prototype.run']],
    ['static method', 'export class Worker { static run() { return 1; } }', ['Worker.run']],
    [
      'static and instance with one name',
      'export class W { static run() { return 1; } run() { return 2; } }',
      ['W.run', 'W.prototype.run'],
    ],
    [
      'nested function',
      'export function createAgent() { function validate() { return 1; } return validate; }',
      ['createAgent', 'createAgent.validate'],
    ],
    [
      'object-literal property',
      'export const agent = { tools: { search: { execute() { return 1; } } } };',
      ['agent.tools.search.execute'],
    ],
    [
      'class expression bound to a name',
      'export const W = class Inner { run() { return 1; } };',
      ['W.prototype.run'],
    ],
    ['namespace', 'export namespace N { export function f() { return 1; } }', ['N.f']],
    ['assignment to a name', 'export let h: () => number; h = () => 1;', ['h']],
    [
      'prototype assignment',
      'export function W() {} W.prototype.run = function () { return 1; };',
      ['W', 'W.prototype.run'],
    ],
    ['default class', 'export default class { run() { return 1; } }', ['default.prototype.run']],
    ['default object', 'export default { fetch() { return 1; } };', ['default.fetch']],
    [
      'returned object in a named function',
      'export function make() { return { run() { return 1; } }; }',
      ['make', 'make.run'],
    ],
    ['unbound callback is skipped', 'export function f() { [1].map((x) => x); return 1; }', ['f']],
    [
      'unbound top-level object is skipped',
      'export const x = 1; register({ handle() { return 1; } }); function register(o: unknown) { return o; }',
      ['register'],
    ],
    [
      'functions inside an unnamed callback are skipped',
      'export const f = 1; [1].forEach(() => { function inner() { return 1; } inner(); }); export function g() { return 1; }',
      ['g'],
    ],
  ])('%s', (_name, source, expected) => {
    expect(symbols(guard(source))).toEqual(expected);
  });

  it('guards neither function when two share a symbol', () => {
    const source = [
      'export let handler = () => 1;',
      'handler = () => 2;',
      'export function f() { if (Math.random() > 2) { function inner() { return 1; } inner(); } else { function inner() { return 2; } inner(); } return 0; }',
      'export class A { run() { return 1; } }',
      'export const A2 = { run: () => 1 };',
    ].join('\n');
    const result = guard(source);
    expect(symbols(result)).toEqual(['f', 'A.prototype.run', 'A2.run']);
    expect(skippedAs(result)).toEqual({
      handler: 'operation_ambiguous:ambiguous_symbol',
      'f.inner': 'operation_ambiguous:ambiguous_symbol',
    });
  });

  it('counts two getters or two setters of one name as ambiguous', () => {
    const source = [
      'export const twoGetters = { get x() { return 1; }, get x() { return 2; } };',
      'export const twoSetters = { set y(v: number) { void v; }, set y(v: number) { void v; } };',
      'export const pairThenGetter = { get z() { return 1; }, set z(v: number) { void v; }, get z() { return 3; } };',
      'export const pair = { get w() { return 1; }, set w(v: number) { void v; } };',
      '',
    ].join('\n');
    const result = guard(source);
    expect(result.skipped.map((s) => `${s.symbol}=${s.reason}`)).toEqual([
      'twoGetters.x=operation_ambiguous',
      'twoGetters.x=operation_ambiguous',
      'twoSetters.y=operation_ambiguous',
      'twoSetters.y=operation_ambiguous',
      'pairThenGetter.z=operation_ambiguous',
      'pairThenGetter.z=operation_ambiguous',
      'pair.w=unsupported_capability',
    ]);
  });

  it('pairs a getter and setter within one object, but not across objects', () => {
    const source = [
      'export function f(c: boolean) {',
      '  if (c) { const o = { get x() { return 1; } }; return o; }',
      '  const o = { get x() { return 2; }, set x(v: number) { void v; } };',
      '  return o;',
      '}',
      'export const p = { get y() { return 1; }, set y(v: number) { void v; } };',
      '',
    ].join('\n');
    const result = guard(source);
    expect(result.skipped.map((s) => `${s.symbol}=${s.reason}`)).toEqual([
      'f.o.x=operation_ambiguous',
      'f.o.x=operation_ambiguous',
      'p.y=unsupported_capability',
    ]);
  });

  it('names default functions in destructuring after the name they land in', () => {
    const source = [
      'const options: { handler?: () => number; source?: () => number } = {};',
      'export const { handler = () => 1 } = options;',
      'export const { source: aliased = () => 2 } = options;',
      'export const [first = () => 3] = [] as (() => number)[];',
      'export const supplied = () => 9;',
      'export const { handler: kept = () => 4 } = { handler: supplied };',
      '',
    ].join('\n');
    const result = guard(source);
    expect(symbols(result)).toEqual(['handler', 'aliased', 'first', 'supplied', 'kept']);
    const original = evaluate(source, 'src/mod.ts');
    const runtime = installRuntime();
    const m = evaluate(result.code, 'src/mod.ts');
    // Absent properties take the guarded defaults; a supplied function keeps its identity.
    expect([m.handler(), m.aliased(), m.first()]).toEqual([
      original.handler(),
      original.aliased(),
      original.first(),
    ]);
    expect(m.kept).toBe(m.supplied);
    expect(m.kept()).toBe(9);
    expect(endings(runtime.calls).map((e) => [e.symbol, e.value])).toEqual([
      ['handler', 1],
      ['aliased', 2],
      ['first', 3],
      ['supplied', 9],
    ]);
  });

  it('names default functions in parameters under the function', () => {
    const source = [
      'export function run(handler = () => 1) { return handler(); }',
      'export function viaObject({ cb = () => 2 } = {}) { return cb(); }',
      'export function viaArray([first = () => 3] = []) { return first(); }',
      'export const order: string[] = [];',
      "export function ordered(a = order.push('a-default'), b = () => order.push('b-called')) { order.push('body'); return [a, b()]; }",
      '',
    ].join('\n');
    const result = guard(source);
    expect(symbols(result)).toEqual([
      'run',
      'run.handler',
      'viaObject',
      'viaObject.cb',
      'viaArray',
      'viaArray.first',
      'ordered',
      'ordered.b',
    ]);
    const original = evaluate(source, 'src/mod.ts');
    const runtime = installRuntime();
    const m = evaluate(result.code, 'src/mod.ts');
    // Omitted arguments take the guarded defaults; results match the original.
    expect([m.run(), m.viaObject(), m.viaArray()]).toEqual([
      original.run(),
      original.viaObject(),
      original.viaArray(),
    ]);
    expect(endings(runtime.calls).map((e) => [e.symbol, e.value])).toEqual([
      ['run.handler', 1],
      ['run', 1],
      ['viaObject.cb', 2],
      ['viaObject', 2],
      ['viaArray.first', 3],
      ['viaArray', 3],
    ]);
    // A supplied function is used as is.
    const supplied = () => 9;
    runtime.calls.length = 0;
    expect(m.run(supplied)).toBe(9);
    expect(m.viaObject({ cb: supplied })).toBe(9);
    expect(endings(runtime.calls).map((e) => e.symbol)).toEqual(['run', 'viaObject']);
    // Defaults still run before the body, in order.
    expect(m.ordered()).toEqual(original.ordered());
    expect(m.order).toEqual(original.order);
    expect(m.order).toEqual(['a-default', 'body', 'b-called']);
  });

  it('keeps a quoted key with a dot as one segment', () => {
    const source = [
      "export const o = { 'a.b'() { return 1; }, a: { b() { return 2; } } };",
      "export class C { 'a.b'() { return 3; } a() { return 4; } }",
      '',
    ].join('\n');
    const result = guard(source);
    expect(symbols(result)).toEqual(['o.a.b', 'C.prototype.a']);
    expect(skippedAs(result)).toEqual({
      'o."a.b"': 'unsupported_capability:symbol_grammar',
      'C.prototype."a.b"': 'unsupported_capability:symbol_grammar',
    });
    installRuntime();
    const m = evaluate(result.code, 'src/mod.ts');
    expect([m.o['a.b'](), m.o.a.b(), new m.C()['a.b'](), new m.C().a()]).toEqual([1, 2, 3, 4]);
  });

  it('skips the helpers SWC and Babel copy into compiled files, and reports each', () => {
    const swc = [
      "'use strict';",
      'function _export(target, all) { for (var name in all) Object.defineProperty(target, name, { get: all[name] }); }',
      'function _define_property(obj, key, value) { obj[key] = value; return obj; }',
      'function _getRequireWildcardCache(nodeInterop) { var a = new WeakMap(); return (_getRequireWildcardCache = function (n) { return a; })(nodeInterop); }',
      'function ownKeys(object, enumerableOnly) { return Object.keys(object); }',
      'function _object_spread_props(target, source) { ownKeys(source).forEach(function (key) { target[key] = source[key]; }); return target; }',
      'function _define_property1(obj) { return obj; }',
      'class Store { constructor() { _define_property(this, "items", []); } add(item) { return this.items.push(item); } }',
      'function run(x) { return _object_spread_props({}, x); }',
      '',
    ].join('\n');
    const result = guard(swc, 'lib/store.js');
    expect(symbols(result).sort()).toEqual(['Store.prototype.add', 'run']);
    expect(skippedAs(result)).toEqual({
      _export: 'unsupported_capability:compiler_helper',
      _define_property: 'unsupported_capability:compiler_helper',
      _getRequireWildcardCache: 'unsupported_capability:compiler_helper',
      ownKeys: 'unsupported_capability:compiler_helper',
      _object_spread_props: 'unsupported_capability:compiler_helper',
      _define_property1: 'unsupported_capability:compiler_helper',
      'Store.prototype.constructor': 'unsupported_capability:constructor',
    });
    const babel = [
      "'use strict';",
      'function asyncGeneratorStep(n, t, e, r, o, a, c) { return n; }',
      'function _asyncToGenerator(n) { return function () { return asyncGeneratorStep(n); }; }',
      'function _classCallCheck(a, n) { if (!(a instanceof n)) throw new TypeError(); }',
      'function _regeneratorDefine2(e, r, n, t) { return e; }',
      'function _myHelper(x) { return x; }',
      '',
    ].join('\n');
    expect(symbols(guard(babel, 'lib/babel.js'))).toEqual(['_myHelper']);
    const own = "'use strict';\nexport function ownKeys(o) { return Object.keys(o); }\n";
    expect(symbols(guard(own))).toEqual(['ownKeys']);
  });

  it.each(Object.getOwnPropertyNames(Object.prototype))(
    'guards a top-level function named %s, and the function next to it',
    (name) => {
      const source = `function ${name}(x) { return x + 1; }\nfunction next(x) { return x + 2; }\nexport const both = [${name}, next];\n`;
      const runtime = installRuntime();
      const { both } = run(source);
      expect(both.map((fn: (x: number) => number) => fn(1))).toEqual([2, 3]);
      expect(endings(runtime.calls).map((e) => `${e.symbol}=${String(e.value)}`)).toEqual([
        `${name}=2`,
        'next=3',
      ]);
    }
  );

  it('names CommonJS exports by the export name', () => {
    const source =
      "'use strict';\nexports.handler = async (event) => event;\nmodule.exports.other = function () { return 1; };\n";
    const result = guard(source, 'src/lambda.cjs');
    expect(symbols(result)).toEqual(['handler', 'other']);
  });

  it('names a class assigned to module.exports as a default export class', () => {
    const source = [
      "'use strict';",
      'module.exports = class Application { handle(x) { return x; } static create() { return 1; } };',
      'exports.Prop = class Prop { handle(x) { return x; } };',
      '',
    ].join('\n');
    expect(symbols(guard(source, 'lib/application.js')).sort()).toEqual(
      ['Application.create', 'Application.prototype.handle', 'Prop.prototype.handle'].sort()
    );
    const anonymous = "'use strict';\nmodule.exports = (class { handle(x) { return x; } });\n";
    expect(symbols(guard(anonymous, 'lib/anonymous.js'))).toEqual(['default.prototype.handle']);
    const members =
      "'use strict';\nmodule.exports = class Application { constructor() {} get size() { return 1; } handle(x) { const done = () => x; return done(); } };\n";
    const result = guard(members, 'lib/members.js');
    expect(symbols(result).sort()).toEqual([
      'Application.prototype.handle',
      'Application.prototype.handle.done',
    ]);
    expect(skippedAs(result)).toEqual({
      'Application.prototype.constructor': 'unsupported_capability:constructor',
      'Application.prototype.size': 'unsupported_capability:accessor',
    });
  });

  it('names the class assigned to module.exports default when another top-level name has its name', () => {
    const result = guard(WORKER_COLLISION, 'lib/worker.js');
    expect(result.sites.map((site) => [site.symbol, site.line])).toEqual([
      ['Worker.prototype.run', 3],
      ['default.prototype.run', 6],
      ['callInternal', 8],
    ]);
    expect(result.skipped).toEqual([]);
    const required =
      "'use strict';\nconst Worker = require('./base');\nmodule.exports = class Worker { run() {} };\n";
    expect(symbols(guard(required, 'lib/required.js'))).toEqual(['default.prototype.run']);
    const exported =
      "'use strict';\nexports.Worker = 1;\nmodule.exports = class Worker { run() {} };\n";
    expect(symbols(guard(exported, 'lib/exported.js'))).toEqual(['default.prototype.run']);
  });

  it('leaves the class assigned to module.exports unnamed when default is taken too', () => {
    const source =
      "'use strict';\nclass Worker { run() {} }\nexports.default = function () {};\nmodule.exports = class Worker { run() {} };\n";
    const result = guard(source, 'lib/taken.js');
    expect(symbols(result)).toEqual(['Worker.prototype.run', 'default']);
    expect(result.skipped).toEqual([]);
  });

  it('counts the superclass expression of a class assigned to module.exports as other code', () => {
    const result = guard(SUPERCLASS_COLLISION, 'lib/subclass.js');
    expect(result.sites.map((site) => [site.symbol, site.line])).toEqual([
      ['Worker.prototype.run', 2],
      ['default.prototype.run', 3],
    ]);
    expect(result.skipped).toEqual([]);
    const assigned =
      "'use strict';\nmodule.exports = class Worker extends ((Worker.prototype.run = function () {}), Object) { run() {} };\n";
    expect(symbols(guard(assigned, 'lib/assigned.js')).sort()).toEqual([
      'Worker.prototype.run',
      'default.prototype.run',
    ]);
  });

  it('counts module-scope var bindings in control flow, never bindings inside functions', () => {
    const hoisted =
      "'use strict';\nif (process.env.BASE) { var Worker = require('./base'); }\nmodule.exports = class Worker { run() {} };\n";
    expect(symbols(guard(hoisted, 'lib/hoisted.js'))).toEqual(['default.prototype.run']);
    const nested =
      "'use strict';\nfunction make() { var Worker = 1; return Worker; }\nmodule.exports = class Worker { run() {} };\n";
    expect(symbols(guard(nested, 'lib/nested.js')).sort()).toEqual(['Worker.prototype.run', 'make']);
    const conditional =
      "'use strict';\nif (process.env.LEGACY) { exports.Worker = require('./base'); }\nmodule.exports = class Worker { run() {} };\n";
    expect(symbols(guard(conditional, 'lib/conditional.js'))).toEqual(['default.prototype.run']);
  });

  it('counts an export made by a logical or compound assignment as a taken name', () => {
    const logical =
      "'use strict';\nexports.Worker ||= require('./base');\nmodule.exports = class Worker { run() {} };\n";
    expect(symbols(guard(logical, 'lib/logical.js'))).toEqual(['default.prototype.run']);
    const fallback =
      "'use strict';\nclass Worker { run() {} }\nexports.default ??= require('./base');\nmodule.exports = class Worker { run() {} };\n";
    const result = guard(fallback, 'lib/fallback.js');
    expect(symbols(result)).toEqual(['Worker.prototype.run']);
    expect(result.skipped).toEqual([]);
  });

  it('reports the methods of a class whose name is outside the symbol grammar', () => {
    const result = guard('export class $Store { load() { return 1; } }\n');
    expect(symbols(result)).toEqual([]);
    expect(skippedAs(result)).toEqual({
      '$Store.prototype.load': 'unsupported_capability:symbol_grammar',
    });
  });
});

describe('declaration scope', () => {
  it.each([
    [
      'var and function with one name',
      'export function f() { var helper; function helper() { return 1; } return helper; }',
    ],
    [
      'nested var and function with one name',
      'export function f(x: boolean) { if (x) { for (var helper = 0; helper < 1; helper++) {} } function helper() { return 1; } return helper; }',
    ],
    [
      'duplicate function declarations',
      'export function f() { function a() { return 1; } function a() { return 2; } return a(); }',
    ],
  ])('leaves a body with %s unguarded and unchanged', (_name, source) => {
    const result = guard(source);
    expect(symbols(result).includes('f')).toBe(false);
    expect(skippedAs(result).f).toBe('unsupported_capability:declaration_scope');
    // Nothing is inserted at the top of the refused body (nested functions may still get guards).
    expect(result.code).toContain(source.slice(0, source.indexOf('{') + 10));
    // The unguarded original still runs exactly as before.
    installRuntime();
    expect(typeof evaluate(result.code, 'src/mod.ts').f(true)).toBe(
      typeof evaluate(source, 'src/mod.ts').f(true)
    );
  });

  it('guards a body whose function declarations keep their meaning', () => {
    const runtime = installRuntime();
    const m = run(
      'export function f(a: number) { const y = 2; function helper() { return a + y; } return helper(); }'
    );
    expect(m.f(1)).toBe(3);
    expect(endings(runtime.calls)).toEqual([
      { symbol: 'f.helper', kind: 0, value: 3 },
      { symbol: 'f', kind: 0, value: 3 },
    ]);
  });
});

// ---------------------------------------------------------------------------

const ENDINGS = `
export function finallyOverride() { try { return 'first'; } finally { return 'second'; } }
export function finallyThrows() { try { return 'pending'; } finally { throw new Error('from finally'); } }
export function breakCancels() { for (const i of [1, 2]) { try { return 'stale' + i; } finally { break; } } return 'after'; }
export function continueCancels() { for (let i = 0; i < 2; i++) { try { return 'stale' + i; } finally { continue; } } }
export function labeledBreak() { outer: for (;;) { for (;;) { try { return 'stale'; } finally { break outer; } } } }
export function bareReturnAfterCancel() { for (;;) { try { return 'stale'; } finally { break; } } return; }
export function closeThrows() { try { for (const x of { [Symbol.iterator]: () => ({ next: () => ({ done: false, value: 'stale' }), return() { throw new Error('close'); } }) }) return x; } catch {} }
const closing = { [Symbol.iterator]: () => ({ next: () => ({ done: false, value: 'stale' }), return() { throw new Error('close'); } }) };
export function closeThrowsInFinally() { try { return 'outer'; } finally { try { for (const x of closing) return x; } catch {} } }
export function closeThrowsThenBreaks() { try { return 'outer'; } finally { done: try { void 0; } finally { try { for (const x of closing) return x; } catch {} break done; } } }
export function closesInFinally() { try { return 'outer'; } finally { try { for (const x of ['inner']) return x; } catch {} } }
export function early(a: boolean) { if (a) return 'early'; return 'late'; }
export function fallThrough() { const x = 1; void x; }
export function throwsValue() { throw 'a string'; }
let count = 0;
function tick() { count++; return count; }
export function once() { return tick(); }
export function counted() { return count; }
export function thenable() { const t = { then() { throw new Error('then must not run'); } }; return t; }
export async function asyncValue() { return 1; }
export async function asyncThrowBefore() { throw new Error('before'); }
export async function asyncThrowAfter() { await null; throw new Error('after'); }
export async function asyncFinallyOverride() { try { await null; return 'first'; } finally { return 'second'; } }
export async function asyncCloseThrowsInFinally() { try { await null; return 'outer'; } finally { try { for await (const x of closing) return x; } catch {} } }
export async function asyncBreakCancels() { for (;;) { try { await null; return 'stale'; } finally { break; } } return 'after'; }
const shared = Promise.resolve('p');
export async function asyncReturnsPromise() { return shared; }
export function promiseOf() { return shared; }
export const exprArrow = (x: number) => (x > 0 ? x : -x);
export const asyncExprArrow = async (x: number) => x;
export const objectArrow = () => ({ ok: true });
export const throwingArrow = () => { throw new TypeError('arrow'); };
`;

describe('exactly one ending per call', () => {
  it.each([
    ['finallyOverride', [], { ok: true, value: 'second' }, { kind: 0, value: 'second' }],
    ['breakCancels', [], { ok: true, value: 'after' }, { kind: 0, value: 'after' }],
    ['continueCancels', [], { ok: true, value: undefined }, { kind: 0, value: undefined }],
    ['labeledBreak', [], { ok: true, value: undefined }, { kind: 0, value: undefined }],
    ['bareReturnAfterCancel', [], { ok: true, value: undefined }, { kind: 0, value: undefined }],
    ['closeThrows', [], { ok: true, value: undefined }, { kind: 0, value: undefined }],
    ['closeThrowsInFinally', [], { ok: true, value: 'outer' }, { kind: 0, value: 'outer' }],
    ['closeThrowsThenBreaks', [], { ok: true, value: 'outer' }, { kind: 0, value: 'outer' }],
    ['closesInFinally', [], { ok: true, value: 'inner' }, { kind: 0, value: 'inner' }],
    ['early', [true], { ok: true, value: 'early' }, { kind: 0, value: 'early' }],
    ['early', [false], { ok: true, value: 'late' }, { kind: 0, value: 'late' }],
    ['fallThrough', [], { ok: true, value: undefined }, { kind: 0, value: undefined }],
    ['throwsValue', [], { ok: false, error: 'a string' }, { kind: 1, value: 'a string' }],
    ['exprArrow', [-3], { ok: true, value: 3 }, { kind: 0, value: 3 }],
    ['objectArrow', [], { ok: true, value: { ok: true } }, { kind: 0, value: { ok: true } }],
  ] as const)('%s(%j)', async (name, args, outcome, ending) => {
    const runtime = installRuntime();
    const m = run(ENDINGS);
    const result = await settle(() => m[name](...args));
    expect(result).toEqual(outcome);
    expect(endings(runtime.calls)).toEqual([{ symbol: name, ...ending }]);
  });

  it('guards empty bodies and bodies holding only directives', () => {
    const source = [
      'export function noop() {}',
      "export function onlyDirective() { 'use strict' }",
      'export const arrow = () => {};',
      'export class C { m() {} }',
      'export function spaced() { }',
      '',
    ].join('\n');
    const result = guard(source);
    expect(() => parse(result.code, { sourceType: 'module' })).not.toThrow();
    const runtime = installRuntime();
    const m = evaluate(result.code, 'src/mod.ts');
    expect([m.noop(), m.onlyDirective(), m.arrow(), new m.C().m(), m.spaced()]).toEqual([
      undefined,
      undefined,
      undefined,
      undefined,
      undefined,
    ]);
    expect(endings(runtime.calls).map((e) => [e.symbol, e.kind, e.value])).toEqual([
      ['noop', 0, undefined],
      ['onlyDirective', 0, undefined],
      ['arrow', 0, undefined],
      ['C.prototype.m', 0, undefined],
      ['spaced', 0, undefined],
    ]);
  });

  it('leaves a function unguarded when a nested finally can cancel a return inside a finally', async () => {
    const source = [
      "export function nested() { try { return 'outer'; } finally { for (;;) { try { return 'inner'; } finally { break; } } } }",
      "export async function nestedAsync() { try { await null; return 'outer'; } finally { for (;;) { try { return 'inner'; } finally { break; } } } }",
      "export function override() { try { return 'first'; } finally { return 'second'; } }",
      '',
    ].join('\n');
    const result = guard(source);
    expect(skippedAs(result)).toEqual({
      nested: 'unsupported_capability:finally_return',
      nestedAsync: 'unsupported_capability:finally_return',
    });
    // A plain finally override has no nested try around its return: still guarded.
    expect(symbols(result)).toEqual(['override']);
    const original = evaluate(source, 'src/mod.ts');
    const runtime = installRuntime();
    const m = evaluate(result.code, 'src/mod.ts');
    expect(m.nested()).toBe('outer');
    expect(original.nested()).toBe('outer');
    await expect(m.nestedAsync()).resolves.toBe('outer');
    expect(m.override()).toBe('second');
    expect(endings(runtime.calls)).toEqual([{ symbol: 'override', kind: 0, value: 'second' }]);
  });

  it('keeps a bare return that ends at a line break from swallowing the next line', () => {
    // Plain CommonJS run as is, so automatic semicolon insertion applies exactly.
    const source = [
      "'use strict';",
      'let counter = 0;',
      'function bump() { counter++; return 1; }',
      'function paren() { return',
      '(bump()); }',
      'function bracket() { return',
      '[bump()]; }',
      'function unary() { return',
      '-bump(); }',
      'function commented() { return // done',
      '(bump()); }',
      'function withElse(x) { if (x) return; else return 2; }',
      'function count() { return counter; }',
      'module.exports = { paren, bracket, unary, commented, withElse, count };',
      '',
    ].join('\n');
    const original = evaluateScript(source, 'src/asi.cjs');
    const { code } = guard(source, 'src/asi.cjs');
    for (const withRuntime of [false, true]) {
      const runtime = withRuntime ? installRuntime() : null;
      const m = evaluateScript(code, 'src/asi.cjs');
      for (const name of ['paren', 'bracket', 'unary', 'commented']) {
        expect(m[name](), name).toBe(original[name]());
        expect(m[name](), name).toBeUndefined();
      }
      expect([m.withElse(true), m.withElse(false)]).toEqual([undefined, 2]);
      // The next line is unreachable, as in the original.
      expect(m.count()).toBe(0);
      if (runtime) {
        const ends = endings(runtime.calls).filter((e) => e.symbol !== 'count');
        expect(ends.slice(0, 8).map((e) => [e.symbol, e.kind, e.value])).toEqual([
          ['paren', 0, undefined],
          ['paren', 0, undefined],
          ['bracket', 0, undefined],
          ['bracket', 0, undefined],
          ['unary', 0, undefined],
          ['unary', 0, undefined],
          ['commented', 0, undefined],
          ['commented', 0, undefined],
        ]);
      }
    }
  });

  it('reports the argument passed for a parameter that a body function replaces', () => {
    // At entry the original binding is already the body function; the guard reads
    // the parameter before the body (and its function declarations) runs, so
    // `args` holds the value passed in. The body still sees the function.
    const source =
      'export function f(helper: unknown) { function helper() { return 1; } return helper; }\n';
    const runtime = installRuntime();
    const m = run(source);
    const result = m.f('passed');
    expect(typeof result).toBe('function');
    expect(result()).toBe(1);
    expect(runtime.calls.find((c) => c.type === 'enter')!.args).toEqual(['passed']);
  });

  it('reports a throw from finally after a pending return, with the same error', () => {
    const runtime = installRuntime();
    const m = run(ENDINGS);
    let thrown: unknown;
    try {
      m.finallyThrows();
    } catch (error) {
      thrown = error;
    }
    expect((thrown as Error).message).toBe('from finally');
    const [ending] = endings(runtime.calls);
    expect(ending!.kind).toBe(1);
    expect(ending!.value).toBe(thrown);
  });

  it('keeps the identity of a thrown error from an arrow', () => {
    const runtime = installRuntime();
    const m = run(ENDINGS);
    let thrown: unknown;
    try {
      m.throwingArrow();
    } catch (error) {
      thrown = error;
    }
    expect(thrown).toBeInstanceOf(TypeError);
    expect(endings(runtime.calls)).toEqual([{ symbol: 'throwingArrow', kind: 1, value: thrown }]);
  });

  it('reports the last value of a returned sequence', () => {
    const runtime = installRuntime();
    const m = run(
      [
        'let n = 0;',
        'export function bare() { return n++, n * 10; }',
        'export function wrapped() { return (n++, n * 10); }',
        'export const concise = () => (n++, n * 10);',
        '',
      ].join('\n')
    );
    expect([m.bare(), m.wrapped(), m.concise()]).toEqual([10, 20, 30]);
    expect(endings(runtime.calls).map((e) => e.value)).toEqual([10, 20, 30]);
  });

  it('evaluates each return expression exactly once', () => {
    installRuntime();
    const m = run(ENDINGS);
    expect(m.once()).toBe(1);
    expect(m.counted()).toBe(1);
  });

  it('reports the synchronous return of a non-async function, even a thenable', () => {
    const runtime = installRuntime();
    const m = run(ENDINGS);
    const value = m.thenable();
    expect(typeof value.then).toBe('function');
    const [ending] = endings(runtime.calls);
    expect(ending).toEqual({ symbol: 'thenable', kind: 0, value });
    const promise = m.promiseOf();
    expect(endings(runtime.calls)[1]!.value).toBe(promise);
  });

  it.each([
    ['asyncValue', { ok: true, value: 1 }, 0, 1],
    ['asyncFinallyOverride', { ok: true, value: 'second' }, 0, 'second'],
    ['asyncCloseThrowsInFinally', { ok: true, value: 'outer' }, 0, 'outer'],
    ['asyncBreakCancels', { ok: true, value: 'after' }, 0, 'after'],
    ['asyncExprArrow', { ok: true, value: 5 }, 0, 5],
  ] as const)('async %s', async (name, outcome, kind, value) => {
    const runtime = installRuntime();
    const m = run(ENDINGS);
    expect(await settle(() => m[name](5))).toEqual(outcome);
    expect(endings(runtime.calls)).toEqual([{ symbol: name, kind, value }]);
  });

  it.each([
    ['asyncThrowBefore', 'before'],
    ['asyncThrowAfter', 'after'],
  ])('reports %s as an unwind and rejects with the same error', async (name, message) => {
    const runtime = installRuntime();
    const m = run(ENDINGS);
    const promise = m[name]();
    expect(promise).toBeInstanceOf(Promise);
    const result = await settle(() => promise);
    expect(result.ok).toBe(false);
    const error = (result as { error: Error }).error;
    expect(error.message).toBe(message);
    expect(endings(runtime.calls)).toEqual([{ symbol: name, kind: 1, value: error }]);
  });

  it('passes a returned promise from an async function to the runtime as is', async () => {
    const runtime = installRuntime();
    const m = run(ENDINGS);
    await expect(m.asyncReturnsPromise()).resolves.toBe('p');
    const [ending] = endings(runtime.calls);
    expect(ending!.kind).toBe(0);
    expect(ending!.value).toBeInstanceOf(Promise);
    await expect(ending!.value).resolves.toBe('p');
  });

  it('guards async methods, static async methods and async arrows with block bodies', async () => {
    const runtime = installRuntime();
    const m = run(
      [
        'export class Store {',
        '  async get(key: string) { await null; return key.toUpperCase(); }',
        '  static async open() { await null; return new Store(); }',
        '}',
        "export const load = async (key: string) => { await null; if (!key) throw new Error('empty'); return key; };",
        '',
      ].join('\n')
    );
    const store = await m.Store.open();
    await expect(store.get('a')).resolves.toBe('A');
    await expect(m.load('k')).resolves.toBe('k');
    const rejected = await settle(() => m.load(''));
    expect(rejected.ok).toBe(false);
    expect(endings(runtime.calls).map((e) => [e.symbol, e.kind])).toEqual([
      ['Store.open', 0],
      ['Store.prototype.get', 0],
      ['load', 0],
      ['load', 1],
    ]);
    expect(runtime.calls.find((c) => c.symbol === 'Store.prototype.get')!.thisValue).toBe(store);
  });

  it('returns the same value as the original for every function', async () => {
    const original = evaluate(ENDINGS, 'src/mod.ts');
    installRuntime();
    const guarded = run(ENDINGS);
    for (const name of Object.keys(original)) {
      if (typeof original[name] !== 'function' || name === 'once') continue;
      const a = await settle(() => original[name](1));
      const b = await settle(() => guarded[name](1));
      expect(b, name).toEqual(a);
    }
  });
});

describe('what stays the same', () => {
  it('keeps the inferred name of returned anonymous functions, arrows and classes', () => {
    const source = [
      'export function arrow() { return () => 1; }',
      'export function fn() { return function () { return 1; }; }',
      'export function klass() { return class {}; }',
      'export function asyncArrow() { return async () => 1; }',
      'export const concise = () => () => 1;',
      'export const conciseClass = () => class {};',
      'export const parenthesized = () => (function () {});',
      'export function asserted() { return (() => 1) as () => number; }',
      'export const conciseAsserted = () => (class {}) as unknown as { name: string };',
      'export function named() { return function inner() {}; }',
      '',
    ].join('\n');
    const original = evaluate(source, 'src/names.ts');
    for (const withRuntime of [false, true]) {
      if (withRuntime) installRuntime();
      const guarded = run(source, 'src/names.ts');
      for (const name of Object.keys(original)) {
        expect(guarded[name]().name, name).toBe(original[name]().name);
      }
    }
    expect(original.arrow().name).toBe('');
    expect(original.named().name).toBe('inner');
  });

  const SOURCE = `
export function f(this: unknown, a: number, b = a + 1, { c } = { c: 3 }, ...rest: number[]) {
  return { self: this, argc: arguments.length, target: new.target === undefined ? 'call' : 'new', a, b, c, rest };
}
export class Base { run(x: number) { return x; } }
export class Derived extends Base { override run(x: number) { return super.run(x) + 1; } }
`;

  it('keeps name, length, this, arguments, new.target and defaults', () => {
    const original = evaluate(SOURCE, 'src/mod.ts');
    const runtime = installRuntime();
    const guarded = run(SOURCE);
    expect(guarded.f.name).toBe(original.f.name);
    expect(guarded.f.length).toBe(original.f.length);
    const self = { me: true };
    expect(guarded.f.call(self, 1)).toEqual(original.f.call(self, 1));
    expect(guarded.f.call(self, 1, 5, { c: 9 }, 7, 8)).toEqual(
      original.f.call(self, 1, 5, { c: 9 }, 7, 8)
    );
    expect(new guarded.f(2)).toEqual(new original.f(2));
    expect(new guarded.Derived().run(1)).toBe(2);
    const enters = runtime.calls.filter((c) => c.type === 'enter' && c.symbol === 'f');
    expect(enters[0]!.thisValue).toBe(self);
    // Parameter values after defaults apply; destructured and rest read as undefined.
    expect(enters[0]!.args).toEqual([1, 2, undefined, undefined]);
    expect(guard(SOURCE).sites.find((s) => s.symbol === 'f')!.params).toEqual([
      'a',
      'b',
      null,
      null,
    ]);
    expect(Object.getPrototypeOf(guarded.f)).toBe(Function.prototype);
  });

  it('keeps the directive prologue first', () => {
    const source =
      "'use strict';\n'use server';\nexport async function act(x) { 'use cache'; return x; }\nexport function g() {\n  'use strict'\n  return 1\n}\n";
    const { code } = guard(source, 'src/actions.js');
    const program = parse(code, { sourceType: 'module' }).program;
    expect(program.directives.map((d) => d.value.value)).toEqual(['use strict', 'use server']);
    const act = program.body.find((s) => s.type === 'ExportNamedDeclaration')!;
    const body = (act as any).declaration.body;
    expect(body.directives.map((d: any) => d.value.value)).toEqual(['use cache']);
    installRuntime();
    expect(evaluate(code, 'src/actions.js').g()).toBe(1);
  });

  const STRICT_BODY =
    'function leak() { undeclaredByTheTest = 1; return 1; }\n' +
    'function self() { return this; }\n' +
    'module.exports = { leak, self };\n';

  it.each([
    ['with a semicolon', "'use strict';\n", "'use strict';"],
    ['without a semicolon', "'use strict'\n", "'use strict';"],
    ['followed by a comment', "'use strict' // keep me\n", "'use strict';"],
    [
      'after comments',
      "// header comment\n/* block\n   comment */\n'use strict';\n",
      "// header comment\n/* block\n   comment */\n'use strict';",
    ],
    [
      'after a hashbang',
      "#!/usr/bin/env node\n'use strict';\n",
      "#!/usr/bin/env node\n'use strict';",
    ],
    ['with two directives', "'use strict';\n'use custom';\n", "'use strict';\n'use custom';"],
  ])('keeps a strict CommonJS file strict: directive %s', (_name, prologue, prefix) => {
    const source = prologue + STRICT_BODY;
    const result = guard(source, 'src/strict.cjs');
    expect(symbols(result)).toEqual(['leak', 'self']);
    // The prologue is untouched and still first; the header follows it on its last line.
    expect(result.code.startsWith(prefix)).toBe(true);
    const program = parse(result.code, {
      sourceType: 'script',
      allowReturnOutsideFunction: true,
    }).program;
    expect(program.directives.map((d) => d.value.value)).toEqual(
      prologue.includes('use custom') ? ['use strict', 'use custom'] : ['use strict']
    );
    expect(result.code.split('\n')[prefix.split('\n').length - 1]).toContain(GUARD_MARKER);
    // Strict semantics still hold, with and without a runtime. Call detached, so
    // `this` is what the mode gives a plain call: undefined when strict.
    for (const withRuntime of [false, true]) {
      if (withRuntime) installRuntime();
      const { leak, self } = evaluateScript(result.code, 'src/strict.cjs');
      expect(() => leak()).toThrow(ReferenceError);
      expect(self()).toBeUndefined();
    }
    expect('undeclaredByTheTest' in globalThis).toBe(false);
  });

  it('runs scripts in a way that tells strict from sloppy (control)', () => {
    const strict = `'use strict';\n${STRICT_BODY}`;
    // A statement before the directive turns it into a plain expression: sloppy mode.
    // This is what a header placed before the prologue would do.
    const demoted = `0;\n${strict}`;
    const strictModule = evaluateScript(strict, 'src/control.cjs');
    expect(() => strictModule.leak()).toThrow(ReferenceError);
    const sloppy = evaluateScript(demoted, 'src/control.cjs');
    const { self } = sloppy;
    try {
      expect(sloppy.leak()).toBe(1);
      expect('undeclaredByTheTest' in globalThis).toBe(true);
      expect(self()).toBe(globalThis);
    } finally {
      delete (globalThis as Record<string, unknown>).undeclaredByTheTest;
    }
    // And the transform's output is on the strict side of that line.
    const { leak } = evaluateScript(guard(strict, 'src/control.cjs').code, 'src/control.cjs');
    expect(() => leak()).toThrow(ReferenceError);
  });

  it("keeps 'use server' first in a Server Actions module", () => {
    const source =
      '"use server";\n\nexport async function save(form: unknown) {\n  return form;\n}\n';
    const result = guard(source, 'app/actions.ts');
    expect(result.code.startsWith('"use server";' + GUARD_MARKER)).toBe(true);
    const program = parse(result.code, { sourceType: 'module', plugins: ['typescript'] }).program;
    expect(program.directives.map((d) => d.value.value)).toEqual(['use server']);
    expect(symbols(result)).toEqual(['save']);
  });

  it('puts the header before the first statement when there is no prologue', () => {
    const source = '#!/usr/bin/env node\n// comment\nexport function main() { return 1; }\n';
    const result = guard(source, 'bin/cli.mjs');
    expect(result.code.startsWith('#!/usr/bin/env node\n// comment\n' + GUARD_MARKER)).toBe(true);
  });
});

describe('dormant guards', () => {
  it('behave like the original with no runtime installed', async () => {
    const original = evaluate(ENDINGS, 'src/mod.ts');
    const guarded = run(ENDINGS);
    for (const name of Object.keys(original)) {
      if (typeof original[name] !== 'function' || name === 'once') continue;
      expect(await settle(() => guarded[name](1)), name).toEqual(
        await settle(() => original[name](1))
      );
    }
  });

  it('call nothing when no slot is bound', () => {
    const runtime = installRuntime({ bind: () => false });
    const m = run(ENDINGS);
    m.early(true);
    m.finallyOverride();
    expect(runtime.calls).toEqual([]);
    expect(runtime.modules).toHaveLength(1);
  });

  it('bind only the slots the runtime marks', () => {
    const runtime = installRuntime({ bind: (symbol) => symbol === 'early' });
    const m = run(ENDINGS);
    m.early(true);
    m.finallyOverride();
    expect(endings(runtime.calls)).toEqual([{ symbol: 'early', kind: 0, value: 'early' }]);
  });

  it('enters a prepared terminal without giving it the receiver or arguments', () => {
    const calls: unknown[][] = [];
    const slot = { enter(...args: unknown[]) { calls.push(args); return 7; } };
    installRuntime({ moduleResult: () => ({ slots: [slot], exit(...args: unknown[]) { calls.push(args); } }) });
    const m = run('export function work(value) { return value * 2; }');
    expect(m.work(5)).toBe(10);
    expect(calls).toEqual([[], [7, 0, 10]]);
  });

  it.each([
    [
      'module() throws',
      () => {
        throw new Error('boom');
      },
    ],
    ['module() returns null', () => null],
    ['slots is null', () => ({ slots: null })],
    ['slots is a number', () => ({ slots: 1 })],
    [
      'reading a slot throws (Proxy)',
      () => ({
        slots: new Proxy([], {
          get() {
            throw new Error('slot read');
          },
        }),
        enter: () => {
          throw new Error('enter must not run');
        },
      }),
    ],
    [
      'reading a slot throws (getter)',
      () => {
        const slots: number[] = [];
        for (let i = 0; i < 64; i++) {
          Object.defineProperty(slots, i, {
            get() {
              throw new Error('slot getter');
            },
          });
        }
        return { slots };
      },
    ],
  ])('stay dormant when %s', (_name, moduleResult) => {
    installRuntime({ moduleResult });
    const m = run(ENDINGS);
    expect(m.early(true)).toBe('early');
    expect(m.finallyOverride()).toBe('second');
  });

  it('keep the function result when enter or exit throws', () => {
    let runtime = installRuntime({ enterThrows: true });
    let m = run(ENDINGS);
    expect(m.early(false)).toBe('late');
    expect(runtime.calls).toEqual([]);
    runtime = installRuntime({ exitThrows: true });
    m = run(ENDINGS);
    expect(m.early(false)).toBe('late');
    expect(() => m.throwsValue()).toThrow();
    expect(runtime.calls.filter((c) => c.type === 'exit')).toHaveLength(2);
  });

  it('let a toString()-serialized function run elsewhere without throwing', () => {
    installRuntime();
    const m = run(ENDINGS);
    for (const name of ['early', 'finallyOverride', 'exprArrow']) {
      const text = m[name].toString();
      expect(text).toContain('__struct_obs_s');
      const copy = vm.runInNewContext(`(${text})`);
      expect(copy(-2)).toEqual(m[name](-2));
    }
  });

  it("let a throwing function's text throw its own error elsewhere", () => {
    installRuntime();
    const copy = vm.runInNewContext(`(${run(ENDINGS).throwsValue.toString()})`);
    let thrown: unknown;
    try {
      copy();
    } catch (error) {
      thrown = error;
    }
    expect(thrown).toBe('a string');
  });

  it("compare the slot array's type first, so that a function's text throws nothing elsewhere", () => {
    // Even a caught throw would add microseconds to every call there. The comparison is with
    // "object": SWC and Terser turn one with "undefined" into a plain read, which throws.
    installRuntime();
    const text: string = run(ENDINGS).early.toString();
    const first = text.indexOf('__struct_obs_') - 'typeof '.length;
    expect(text.slice(first)).toMatch(/^typeof __struct_obs_s ?=== ?"object"/);
  });

  it("let a minified function's text run elsewhere, where it reaches no runtime", async () => {
    const runtime = installRuntime();
    const minify = { loader: 'ts', format: 'cjs', minify: true } as const;
    const m = evaluateScript(transformSync(guard(ENDINGS).code, minify).code, 'src/mod.js');
    const names = ['early', 'finallyOverride', 'exprArrow', 'throwsValue'];
    for (const name of names) {
      expect(String(m[name])).not.toContain('__struct_obs_');
      const copy = vm.runInNewContext(`(${m[name]})`);
      expect(await settle(() => copy(-2)), name).toEqual(await settle(() => m[name](-2)));
    }
    // One ending each: the original's.
    expect(endings(runtime.calls).map((ending) => ending.symbol)).toEqual(names);
  });

  it('see an undefined slot array during an import cycle before the header runs', () => {
    // A hoisted function called before the module header ran (as in an ES module
    // import cycle) must run untouched: the slot array is a hoisted, still-undefined var.
    const { code } = guard('export function hoisted(a: number) { return a + 1; }\n');
    const runtime = installRuntime();
    const m = evaluate(`exports.early = hoisted(1);${code}`, 'src/mod.ts');
    expect(m.early).toBe(2);
    expect(runtime.calls).toEqual([]);
    expect(m.hoisted(1)).toBe(2);
    expect(endings(runtime.calls)).toEqual([{ symbol: 'hoisted', kind: 0, value: 2 }]);
  });
});

describe('compact guards', () => {
  it('keeps the emitted code small for many eligible functions', () => {
    const count = 1_000;
    const source = Array.from(
      { length: count },
      (_, index) => `export function f${index}(x) { return x + ${index}; }`
    ).join('\n');
    const result = guard(source, 'src/large.mjs');
    expect(result.sites).toHaveLength(count);
    expect(result.code.length - source.length).toBeLessThan(count * 250);
  });

  it.each([15, 16, 100])('preserves %i sites and separate empty parameter arrays', (count) => {
    const source = Array.from(
      { length: count },
      (_, index) => `export function f${index}() { return ${index}; }`
    ).join('\n');
    const result = guard(source, 'src/table.ts');
    const runtime = installRuntime({ bind: (symbol) => symbol === `f${count - 1}` });
    const mod = evaluate(result.code, 'src/table.ts');
    const { sites } = runtime.modules[0]!;
    expect(sites).toStrictEqual(result.sites);
    expect(sites).toHaveLength(count);
    expect(new Set(sites.map((site) => site.params)).size).toBe(count);
    expect(mod.f0()).toBe(0);
    expect(mod[`f${count - 1}`]()).toBe(count - 1);
    expect(endings(runtime.calls)).toEqual([{ symbol: `f${count - 1}`, kind: 0, value: count - 1 }]);
  });

  it('expands mixed sites before lazy CommonJS registration without calling module bindings', () => {
    const source = [
      "'use strict';",
      'const Object = null, JSON = null, Array = null;',
      ...Array.from({ length: 16 }, (_, index) => `function f${index}(x) { return x; }`),
      'const __proto__ = (constructor) => constructor;',
      'const prototype = async ({ x }, ...rest) => x;',
      'class Worker { constructor() {} run(first, second = 1) { return first + second; } }',
      'module.exports = { Worker, f0, f15 };',
    ].join('\n');
    const result = guard(source, 'src/worker.cjs');
    const mod = evaluateScript(result.code, 'src/worker.cjs');
    const global = (globalThis as Record<symbol, any>)[RUNTIME_KEY];
    const record = global.modules[0].deref();
    expect(record.sites).toStrictEqual(result.sites);
    expect(record.skipped).toStrictEqual(result.skipped);
    expect(record.slots).toEqual(Array(result.sites.length).fill(0));
    expect(record.sites).toContainEqual(
      expect.objectContaining({ symbol: '__proto__', params: ['constructor'] })
    );
    expect(record.sites).toContainEqual(
      expect.objectContaining({ symbol: 'prototype', params: [null, null], async: true, kind: 'arrow' })
    );
    expect(new mod.Worker().run(3)).toBe(4);
  });

  it('registers names with quotes, backslashes and line separators as they are', () => {
    const source = String.raw`export const o = { 'it\'s "\\" \n \u2028'() { return 1; }, plain(it) { return it; } };`;
    const result = guard(source);
    const { modules } = installRuntime();
    const m = evaluate(result.code, 'src/mod.ts');
    expect(m.o.plain(2)).toBe(2);
    expect(result.skipped[0]!.symbol).toContain('\u2028');
    expect(modules[0]).toMatchObject({ sites: result.sites, skipped: result.skipped });
  });

  it('does not shadow a compact name used through an escaped identifier', () => {
    const source = String.raw`const \u0024r0 = 7; export function run() { return \u0024r0; }`;
    const runtime = installRuntime();
    const guarded = run(source);
    expect(guarded.run()).toBe(evaluate(source, 'src/mod.ts').run());
    expect(endings(runtime.calls)).toEqual([{ symbol: 'run', kind: 0, value: 7 }]);
  });

  it('does not expose compact names to a direct eval of caller input', () => {
    const source = String.raw`export function run(code) { return \u0065val(code); }`;
    const runtime = installRuntime();
    const guarded = run(source);
    const expression = 'typeof $t0';
    expect(guarded.run(expression)).toBe(evaluate(source, 'src/mod.ts').run(expression));
    expect(endings(runtime.calls)).toEqual([{ symbol: 'run', kind: 0, value: 'undefined' }]);
  });
});

describe('edits, not a reprint', () => {
  const SOURCE = [
    '// leading comment',
    "import { helper } from './helper';",
    '/** JSDoc for run */',
    'export function run(a: number) {',
    '  // inside comment',
    '  const lazy = import(/* webpackIgnore: true */ "./dynamic");',
    '  const other = import(/* turbopackIgnore: true */ "./other");',
    '  const made = /*#__PURE__*/ helper(a);',
    '  return made + a; // trailing',
    '}',
    'export const arrow = (b: number) =>',
    '  b + 1;',
    '',
  ].join('\n');

  it('keeps every comment', () => {
    const { code } = guard(SOURCE);
    for (const comment of [
      '// leading comment',
      '/** JSDoc for run */',
      '// inside comment',
      '/* webpackIgnore: true */',
      '/* turbopackIgnore: true */',
      '/*#__PURE__*/ helper(a)',
      '// trailing',
    ]) {
      expect(code).toContain(comment);
    }
  });

  it('keeps every original token on its original line', () => {
    const { code } = guard(SOURCE);
    const before = SOURCE.split('\n');
    const after = code.split('\n');
    expect(after).toHaveLength(before.length);
    before.forEach((line, i) => {
      for (const token of line.match(/[A-Za-z_$][\w$]*|\/\/.*$|\/\*.*?\*\//g) ?? []) {
        expect(after[i]).toContain(token);
      }
    });
  });

  it('maps sample positions back through the source map', () => {
    const { code, map } = guard(SOURCE);
    const traced = new TraceMap(map as any);
    for (const token of ['helper(a)', 'made + a', 'lazy', 'b + 1', 'export const arrow']) {
      const from = position(SOURCE, token);
      const to = position(code, token);
      const original = originalPositionFor(traced, { line: to.line, column: to.column });
      expect({ token, line: original.line, column: original.column }).toEqual({ token, ...from });
      expect(original.source).toBe('src/mod.ts');
    }
  });

  it('keeps gaps in an incoming source map unmapped', () => {
    // Line 1 of the input: columns 0-9 map to the original, 10-19 are unmapped
    // (generated code), 20 onward map again.
    const input =
      'const a1 = 1, a2 = 2, a3 = 3;\nexport function f() {\n  return a1 + a2 + a3;\n}\n';
    const incoming = {
      version: 3,
      sources: ['src/original.ts'],
      names: [],
      mappings: encode([
        [[0, 0, 0, 0], [10], [20, 0, 0, 20]],
        [[0, 0, 1, 0]],
        [[0, 0, 2, 0]],
        [[0, 0, 3, 0]],
      ]),
    };
    const { code, map } = guard(input, 'src/mod.ts', { sourceMap: incoming });
    const traced = new TraceMap(map as any);
    const at = (token: string) => {
      const to = position(code, token);
      return originalPositionFor(traced, { line: to.line, column: to.column });
    };
    expect(at('a2 = 2')).toMatchObject({ source: null, line: null, column: null });
    expect(at('a3 = 3')).toMatchObject({ source: 'src/original.ts', line: 1, column: 20 });
    expect(at('const a1')).toMatchObject({ source: 'src/original.ts', line: 1, column: 0 });
  });

  it('composes with an incoming source map', () => {
    // An earlier step renamed a word on line 9 and prepended a comment to line 1.
    const earlier = new MagicString(SOURCE);
    earlier.prepend('/* banner */ ');
    const at = SOURCE.indexOf('made + a');
    earlier.overwrite(at, at + 4, 'madeValue');
    const step1 = earlier.toString();
    const step1Map = earlier.generateMap({
      hires: true,
      source: 'src/original.ts',
      includeContent: true,
    });
    const { code, map } = guard(step1, 'src/mod.ts', {
      sourceMap: JSON.parse(step1Map.toString()),
    });
    const traced = new TraceMap(map as any);
    expect(map.sources).toEqual(['src/original.ts']);
    for (const [inOutput, inOriginal] of [
      ['helper(a)', 'helper(a)'],
      ['// trailing', '// trailing'],
      ['b + 1', 'b + 1'],
    ] as const) {
      const to = position(code, inOutput);
      const original = originalPositionFor(traced, { line: to.line, column: to.column });
      expect({ line: original.line, column: original.column }).toEqual(
        position(SOURCE, inOriginal)
      );
    }
  });

  it('keeps a pure annotation on the first statement next to its call', () => {
    const source = [
      '/** @jsxImportSource custom-jsx */',
      '/*#__PURE__*/ setup();',
      'export function f() { return 1; }',
      'function setup() { return 0; }',
      '',
    ].join('\n');
    const { code } = guard(source);
    // Nothing is put in front of the annotation: the pragma, the annotation and
    // its call keep their lines, and the header follows the annotated statement.
    const lines = code.split('\n');
    expect(lines[0]).toBe('/** @jsxImportSource custom-jsx */');
    expect(lines[1]!.startsWith('/*#__PURE__*/ setup();' + GUARD_MARKER)).toBe(true);
  });

  it.each([
    [
      'without a semicolon',
      '/*#__PURE__*/ setup()\nexport function f() { return 1; }\nfunction setup() {}\n',
      '/*#__PURE__*/ setup();',
    ],
    [
      'two on one line',
      '/*#__PURE__*/ a(); /*@__PURE__*/ b();\nexport function f() { return 1; }\nfunction a() {}\nfunction b() {}\n',
      '/*#__PURE__*/ a(); /*@__PURE__*/ b();',
    ],
    [
      'after a directive',
      "'use strict'; /*#__PURE__*/ a();\nfunction a() {}\nmodule.exports = { a };\n",
      "'use strict'; /*#__PURE__*/ a();",
    ],
  ])('places the header after annotated leading calls: %s', (_name, source, prefix) => {
    const { code } = guard(source, 'src/pure.cjs');
    expect(code.startsWith(prefix + GUARD_MARKER)).toBe(true);
    expect(() => parse(code, { sourceType: 'unambiguous' })).not.toThrow();
  });

  it('marks its output and never transforms it twice', () => {
    const { code } = guard(SOURCE);
    expect(isMarked(code)).toBe(true);
    expect(code.split(GUARD_MARKER)).toHaveLength(2);
    expect(transform(code, options('src/mod.ts'))).toEqual({
      unchanged: true,
      reason: 'already_marked',
    });
  });
});

function position(text: string, token: string): { line: number; column: number } {
  const index = text.indexOf(token);
  expect(index, token).toBeGreaterThanOrEqual(0);
  const before = text.slice(0, index).split('\n');
  return { line: before.length, column: before[before.length - 1]!.length };
}

describe('TypeScript and JSX', () => {
  it('transforms TypeScript-only syntax and keeps it for the compiler', () => {
    const source = [
      'export enum Color { Red, Green }',
      'export interface Shape { area(): number }',
      'export type Fn = (x: number) => number;',
      'export abstract class Base { abstract area(): number; describe(this: Base): string { return `area ${this.area()}`; } }',
      'export class Square extends Base { constructor(private side: number) { super(); } area(): number { return this.side ** 2; } }',
      'export function first<T>(items: readonly T[]): T | undefined { return items[0] as T | undefined; }',
      'export const sized = ((n: number) => n satisfies number) as (n: number) => number;',
      'export function overload(x: string): string;',
      'export function overload(x: number): number;',
      'export function overload(x: unknown) { return x!; }',
      'declare function ambient(): void;',
      '',
    ].join('\n');
    const runtime = installRuntime();
    const result = guard(source);
    expect(symbols(result)).toEqual([
      'Base.prototype.describe',
      'Square.prototype.area',
      'first',
      'sized',
      'overload',
    ]);
    const m = evaluate(result.code, 'src/mod.ts');
    expect(new m.Square(3).describe()).toBe('area 9');
    expect(m.first([4, 5])).toBe(4);
    expect(m.sized(2)).toBe(2);
    expect(m.overload('x')).toBe('x');
    expect(endings(runtime.calls).map((e) => e.symbol)).toEqual([
      'Square.prototype.area',
      'Base.prototype.describe',
      'first',
      'sized',
      'overload',
    ]);
  });

  it('transforms a JSX component', () => {
    const source = [
      'export function Card({ title }: { title: string }) {',
      '  return <div className="card">{title}</div>;',
      '}',
      'export const List = (props: { items: string[] }) => <ul>{props.items.map((i) => <li key={i}>{i}</li>)}</ul>;',
      '',
    ].join('\n');
    const runtime = installRuntime();
    const m = run(source, 'src/card.tsx');
    expect(m.Card({ title: 't' })).toMatchObject({ tag: 'div', children: ['t'] });
    expect(m.List({ items: ['a'] })).toMatchObject({ tag: 'ul' });
    expect(endings(runtime.calls).map((e) => e.symbol)).toEqual(['Card', 'List']);
  });

  it('parses JSX in .js files', () => {
    expect(symbols(guard('export function C() { return <b>x</b>; }', 'src/c.jsx'))).toEqual(['C']);
    expect(symbols(guard('export function C() { return <b>x</b>; }', 'src/c.js'))).toEqual(['C']);
  });
});

describe('files that stay unchanged', () => {
  it.each([
    ['malformed source', 'src/bad.ts', 'export function (', 'parse_error'],
    [
      'sloppy-mode script',
      'src/legacy.js',
      'function f() { return 1; }\nmodule.exports = f;\n',
      'sloppy_mode',
    ],
    [
      'TypeScript file with no module syntax',
      'src/script.ts',
      'function f() { return 1; }\n',
      'sloppy_mode',
    ],
    [
      "'use client' file",
      'src/button.tsx',
      "'use client';\nexport function Button() { return 1; }\n",
      'use_client',
    ],
    [
      'Temporal workflow file',
      'src/workflows.ts',
      "import { proxyActivities } from '@temporalio/workflow';\nexport async function wf() { return proxyActivities; }\n",
      'temporal_workflow',
    ],
    [
      'Temporal workflow via require',
      'src/wf.cjs',
      "'use strict';\nconst wf = require('@temporalio/workflow/lib/x');\nexports.run = function () { return wf; };\n",
      'temporal_workflow',
    ],
    ['*.test.* file', 'src/run.test.ts', 'export function f() { return 1; }', 'test_file'],
    ['*.spec.* file', 'src/run.spec.tsx', 'export function f() { return 1; }', 'test_file'],
    ['__tests__ file', 'src/__tests__/run.ts', 'export function f() { return 1; }', 'test_file'],
    [
      'file in node_modules',
      '/app/node_modules/lib/index.js',
      'export function f() { return 1; }',
      'node_modules',
    ],
    [
      'Next.js output',
      '/app/.next/server/chunks/1.js',
      'export function f() { return 1; }',
      'next_output',
    ],
    [
      'declaration file',
      'src/types.d.ts',
      'export declare function f(): void;',
      'declaration_file',
    ],
    ['non-source file', 'src/data.json', '{}', 'unsupported_extension'],
    ['file with no named functions', 'src/consts.ts', 'export const a = 1;', 'no_functions'],
    [
      'Temporal workflow via a template-literal require',
      'src/wf.ts',
      'const wf = require(`@temporalio/workflow`);\nexport function f() { return wf; }\n',
      'temporal_workflow',
    ],
    [
      'Temporal workflow via a template-literal import()',
      'src/wf.ts',
      'export async function f() { return import(`@temporalio/workflow`); }\n',
      'temporal_workflow',
    ],
    [
      'Temporal workflow via a TypeScript-wrapped require',
      'src/wf.ts',
      "const wf = require('@temporalio/workflow' as string);\nexport function f() { return wf; }\n",
      'temporal_workflow',
    ],
    [
      'Temporal workflow via import-equals',
      'src/wf.ts',
      "import wf = require('@temporalio/workflow');\nexport function f() { return wf; }\n",
      'temporal_workflow',
    ],
    [
      'local binding with the reserved prefix',
      'src/r.ts',
      'export function f() { const __struct_obs_r = 1; return __struct_obs_r; }',
      'reserved_identifier',
    ],
    [
      'module binding with the reserved prefix',
      'src/r.ts',
      'const __struct_obs_s = 1;\nexport function f() { return __struct_obs_s; }',
      'reserved_identifier',
    ],
    [
      'parameter with the reserved prefix',
      'src/r.ts',
      'export function f(__struct_obs_t: number) { return __struct_obs_t; }',
      'reserved_identifier',
    ],
  ])('%s', (_name, filename, source, reason) => {
    const result = transform(source, options(filename));
    expect(result).toMatchObject({ unchanged: true, reason });
  });

  it('would have broken a file with a reserved name, which is why it is refused', () => {
    // The same source still runs as written, since the transform leaves it alone.
    const source = 'export function f() { const __struct_obs_r = 1; return __struct_obs_r; }';
    expect(evaluate(source, 'src/r.ts').f()).toBe(1);
  });

  it.each([
    [
      'an escaped parameter',
      'export function f(\\u005f_struct_obs_t: number) { return \\u005f_struct_obs_t; }',
      9,
    ],
    [
      'an escaped module declaration',
      'const \\u005f_struct_obs_s = 5;\nexport function f() { return \\u005f_struct_obs_s; }',
      5,
    ],
    [
      'an escaped name in a nested reference',
      'export function f() { const g = () => { const _\\u005fstruct_obs_r = 3; return _\\u005fstruct_obs_r; }; return g(); }',
      3,
    ],
  ])('refuses %s spelled with a Unicode escape, which runs as written', (_name, source, value) => {
    expect(source.includes('__struct_obs_')).toBe(false);
    expect(transform(source, options('src/escaped.ts'))).toEqual({
      unchanged: true,
      reason: 'reserved_identifier',
    });
    expect(evaluate(source, 'src/escaped.ts').f(9)).toBe(value);
  });

  it.each([
    [
      'an inline type-only import',
      "import { type WorkflowInfo } from '@temporalio/workflow';\nexport function f(i: WorkflowInfo) { return i; }\n",
      true,
    ],
    [
      'an inline type-only re-export',
      "export { type WorkflowInfo } from '@temporalio/workflow';\nexport function f() { return 1; }\n",
      true,
    ],
    [
      'a declaration-level type-only re-export',
      "export type { WorkflowInfo } from '@temporalio/workflow';\nexport function f() { return 1; }\n",
      true,
    ],
    [
      'a mixed value and type import',
      "import { type WorkflowInfo, proxyActivities } from '@temporalio/workflow';\nexport function f(i: WorkflowInfo) { return [i, proxyActivities]; }\n",
      false,
    ],
    [
      'a mixed value and type re-export',
      "export { type WorkflowInfo, proxyActivities } from '@temporalio/workflow';\nexport function f() { return 1; }\n",
      false,
    ],
    [
      'a side-effect import',
      "import '@temporalio/workflow';\nexport function f() { return 1; }\n",
      false,
    ],
  ])('Temporal policy: %s (stays eligible: %s)', (_name, source, eligible) => {
    const result = transform(source, options('src/types.ts'));
    if (eligible) expect(symbols(guard(source, 'src/types.ts'))).toEqual(['f']);
    else expect(result).toEqual({ unchanged: true, reason: 'temporal_workflow' });
  });

  it('sees a workflow load inside an enum initializer, which runs at load time', () => {
    const workflow =
      "enum E { A = require('@temporalio/workflow') ? 1 : 0 }\nexport function run() { return E.A; }\n";
    expect(transform(workflow, options('src/enum.ts'))).toEqual({
      unchanged: true,
      reason: 'temporal_workflow',
    });
    const control = 'enum E { A = 1, B = A + 1 }\nexport function run() { return E.B; }\n';
    expect(symbols(guard(control))).toEqual(['run']);
    expect(run(control).run()).toBe(2);
    // An ambient enum is erased: nothing in it runs.
    const ambient =
      "declare enum D { X = require('@temporalio/workflow') }\nexport function f() { return 1; }\n";
    expect(symbols(guard(ambient))).toEqual(['f']);
  });

  it('treats a type-only import-equals of the workflow package as ordinary code', () => {
    const source =
      "import type wf = require('@temporalio/workflow');\nexport function f(x: wf.WorkflowInfo) { return x; }\n";
    expect(symbols(guard(source))).toEqual(['f']);
  });

  it('treats type-only workflow imports as ordinary code', () => {
    const source =
      "import type { WorkflowInfo } from '@temporalio/workflow';\nexport function f(i: WorkflowInfo) { return i; }\n";
    expect(symbols(guard(source))).toEqual(['f']);
  });

  it("treats a script as strict when it says 'use strict' or the caller knows it is ESM", () => {
    expect(
      symbols(
        guard("'use strict';\nfunction f() { return 1; }\nmodule.exports = { f };\n", 'src/a.js')
      )
    ).toEqual(['f']);
    expect(
      symbols(guard('function f() { return 1; }\n', 'src/a.js', { format: 'module' }))
    ).toEqual(['f']);
    expect(symbols(guard('function f() { return 1; }\n', 'src/a.mjs'))).toEqual(['f']);
  });

  it('never throws, even on hostile input', () => {
    const deep = `export function f() { return ${'('.repeat(20000)}1${')'.repeat(20000)}; }`;
    const result = transform(deep, options('src/deep.ts'));
    expect('unchanged' in result ? result.reason : 'transformed').toMatch(
      /parse_error|transform_error|transformed/
    );
    expect(
      transform('export function f() {}', { ...options('src/a.ts'), sourceMap: '{not json' })
    ).toMatchObject({
      unchanged: true,
      reason: 'source_map_error',
    });
  });
});

describe('module header', () => {
  it('registers the module once with its ID, file and sites', () => {
    const runtime = installRuntime();
    const result = guard(
      'export function a() { return 1; }\nexport class C { get x() { return 1; } }\n',
      'src/planner.ts',
      {
        pathInPackage: 'src/planner.ts',
      }
    );
    evaluate(result.code, 'src/planner.ts');
    expect(runtime.modules).toEqual([
      {
        moduleId: '@acme/agent/src/planner.ts',
        file: 'src/planner.ts',
        sites: result.sites,
        skipped: [
          {
            symbol: 'C.prototype.x',
            reason: 'unsupported_capability',
            detail: 'accessor',
            line: 2,
            column: 17,
          },
        ],
      },
    ]);
    // A runtime with module() keeps the registry out of the way.
    expect((globalThis as Record<symbol, unknown>)[RUNTIME_KEY]).not.toHaveProperty('modules');
  });

  const LAZY = 'export function a(x: number) { return x + 1; }\nexport const b = () => 2;\n';

  interface LazyRecord {
    id: string;
    file: string;
    sites: { symbol: string }[];
    skipped: unknown[];
    slots: number[];
    enter?: (slot: number, self: unknown, args: unknown[]) => number;
    exit?: (token: number, kind: number, value: unknown) => void;
  }

  interface Registry {
    v: number;
    modules: { deref(): LazyRecord | undefined }[];
    skipped: Record<
      string,
      { id: string; file: string; skipped: { symbol: string; reason: string }[] }
    >;
  }

  const registry = () => (globalThis as Record<symbol, unknown>)[RUNTIME_KEY] as Registry;
  const live = () => registry().modules.map((ref) => ref.deref()!);

  it('registers a module evaluated before any runtime in a lazy registry', () => {
    const result = guard(LAZY, 'src/early.ts');
    const m = evaluate(result.code, 'src/early.ts');
    expect(m.a(1)).toBe(2);
    expect(registry()).toMatchObject({ v: 2, skipped: {} });
    // The registry holds no function, so nothing in it keeps a module's scope alive.
    expect(Object.values(registry()).some((value) => typeof value === 'function')).toBe(false);
    // Entries are weak references to the records.
    expect(registry().modules[0]).toBeInstanceOf(WeakRef);
    expect(live()).toEqual([
      {
        id: '@acme/agent/src/early.ts',
        file: 'src/early.ts',
        sites: result.sites,
        skipped: [],
        slots: [0, 0],
      },
    ]);
    // A second module joins the same registry.
    evaluate(guard(LAZY, 'src/second.ts').code, 'src/second.ts');
    expect(live().map((record) => record.id)).toEqual([
      '@acme/agent/src/early.ts',
      '@acme/agent/src/second.ts',
    ]);
  });

  it('lets a runtime installed later adopt the records and activate a slot', () => {
    const m = evaluate(guard(LAZY, 'src/early.ts').code, 'src/early.ts');
    const [record] = live();
    const calls: unknown[][] = [];
    // What the runtime does on adoption: attach enter/exit, then write a nonzero slot.
    record!.enter = (slot, self, args) => {
      calls.push(['enter', record!.sites[slot]!.symbol, self, args]);
      return 7;
    };
    record!.exit = (token, kind, value) => {
      calls.push(['exit', token, kind, value]);
    };
    expect(m.b()).toBe(2);
    expect(calls).toEqual([]);
    record!.slots[0] = 1;
    expect(m.a(1)).toBe(2);
    expect(m.b()).toBe(2);
    expect(calls).toEqual([
      ['enter', 'a', m, [1]],
      ['exit', 7, 0, 2],
    ]);
  });

  it('clears the skip reasons of a module ID when a newer copy has none', () => {
    evaluate(guard('export function* gen() { yield 1; }\n', 'src/swap.ts').code, 'src/swap.ts');
    expect(registry().skipped['@acme/agent/src/swap.ts']).toBeDefined();
    const replaced = evaluate(
      guard('export function gen() { return 1; }\n', 'src/swap.ts').code,
      'src/swap.ts'
    );
    expect(registry().skipped['@acme/agent/src/swap.ts']).toBeUndefined();
    expect(replaced.gen()).toBe(1);
    expect(live().map((record) => record.sites.map((site) => site.symbol))).toEqual([['gen']]);
  });

  it('keeps the skip reasons of modules with no guarded function, as plain data', () => {
    const generatorOnly = 'export function* gen() { yield 1; }\n';
    const ambiguousOnly =
      'export let handler = function () { return 1; };\nhandler = function () { return 2; };\n';
    const a = evaluate(guard(generatorOnly, 'src/gen.ts').code, 'src/gen.ts');
    const b = evaluate(guard(ambiguousOnly, 'src/amb.ts').code, 'src/amb.ts');
    expect([...a.gen()]).toEqual([1]);
    expect(b.handler()).toBe(2);
    // No record to adopt: they have no guarded function.
    expect(registry().modules).toHaveLength(0);
    const skipped = registry().skipped;
    expect(skipped['@acme/agent/src/gen.ts']!.skipped.map((s) => [s.symbol, s.reason])).toEqual([
      ['gen', 'unsupported_capability'],
    ]);
    expect(skipped['@acme/agent/src/amb.ts']!.skipped.map((s) => [s.symbol, s.reason])).toEqual([
      ['handler', 'operation_ambiguous'],
      ['handler', 'operation_ambiguous'],
    ]);
    // Plain data: no record, no slots, nothing that refers back to the module.
    expect(Object.keys(skipped['@acme/agent/src/gen.ts']!).sort()).toEqual([
      'file',
      'id',
      'skipped',
    ]);
  });

  it('drops entries of modules that are gone every REGISTRY_COMPACT_EVERY adds', () => {
    const code = guard(LAZY, 'src/early.ts').code;
    const first = evaluate(code, 'src/early.ts');
    // Stand-ins for weak entries whose module was garbage-collected.
    for (let i = 0; i < REGISTRY_COMPACT_EVERY - 2; i++)
      registry().modules.push({ deref: () => undefined });
    expect(registry().modules).toHaveLength(REGISTRY_COMPACT_EVERY - 1);
    const second = evaluate(code, 'src/early.ts');
    // The add that reached the step compacted: only the two live modules remain.
    expect(registry().modules).toHaveLength(2);
    expect(live()).toHaveLength(2);
    expect(first.a(1) + second.a(1)).toBe(4);
  });

  it.each([
    ['a string', () => 'not a runtime'],
    ['a number', () => 42],
    ['null', () => null],
    ['an object with neither module() nor modules', () => ({ v: 2 })],
    ['a registry of another version', () => ({ v: 1, modules: [] })],
    ['a registry whose modules list is frozen', () => ({ v: 2, modules: Object.freeze([]) })],
    ['a module() that is not a function', () => ({ module: 1 })],
  ])('stays dormant and loads when the global holds %s', (_name, value) => {
    (globalThis as Record<symbol, unknown>)[RUNTIME_KEY] = value();
    const m = evaluate(guard(LAZY, 'src/hostile.ts').code, 'src/hostile.ts');
    expect(m.a(1)).toBe(2);
    expect(m.b()).toBe(2);
  });

  it.each([
    [15, 'already running'],
    [16, 'already running'],
    [15, 'started later'],
    [16, 'started later'],
  ])(
    'leaves a file of %i functions unobserved when JSON.parse throws as it loads, with a runtime %s',
    async (count, state) => {
      const source = [
        "'use strict';",
        "function fail() { throw 'app error'; }",
        ...Array.from({ length: count - 1 }, (_, i) => `function f${i}(x) { return x + ${i}; }`),
        'module.exports = { f0, fail };',
      ].join('\n');
      const broken = guard(source, 'src/broken.cjs').code;
      const next = guard(source, 'src/next.cjs').code;
      const running = state === 'already running' ? installRuntime() : null;
      const { parse } = JSON;
      const loaded: Record<string, any>[] = [];
      try {
        JSON.parse = () => {
          throw new Error('replaced by the app');
        };
        loaded.push(evaluateScript(broken, 'src/broken.cjs'));
      } finally {
        JSON.parse = parse;
      }
      loaded.push(evaluateScript(next, 'src/next.cjs'));
      const runtime = running ?? startRuntime();
      for (const m of loaded) {
        expect(m.f0(1)).toBe(1);
        expect(await settle(() => m.fail())).toEqual({ ok: false, error: 'app error' });
      }
      // Only the file loaded after JSON.parse was back is known, and its two calls recorded.
      expect(runtime.modules.map((module) => module.file)).toEqual(['src/next.cjs']);
      expect(endings(runtime.calls)).toEqual([
        { symbol: 'f0', kind: 0, value: 1 },
        { symbol: 'fail', kind: 1, value: 'app error' },
      ]);
    }
  );

  it('stays dormant and loads when reading the global throws', () => {
    Object.defineProperty(globalThis, RUNTIME_KEY, {
      configurable: true,
      get() {
        throw new Error('hostile getter');
      },
    });
    const m = evaluate(guard(LAZY, 'src/hostile.ts').code, 'src/hostile.ts');
    expect(m.a(1)).toBe(2);
  });
});

describe('globals the header reads', () => {
  it('never calls module bindings named like other globals', () => {
    // The header used to call `new Array(n)` and `Object.defineProperty`; it now
    // reads only globalThis, Symbol and WeakRef.
    // Plain CommonJS run as is: a compiler's own helpers would call `Object` too.
    const source = [
      "'use strict';",
      'let calls = 0;',
      'function Array(n) { calls++; return [n]; }',
      'function Object() { calls++; }',
      'function f() { return calls; }',
      'module.exports = { f, keep: [Array, Object] };',
      '',
    ].join('\n');
    const { code } = guard(source, 'src/globals.cjs');
    for (const withRuntime of [false, true]) {
      if (withRuntime) installRuntime();
      expect(evaluateScript(code, 'src/globals.cjs').f()).toBe(0);
    }
  });

  it.each([
    [
      'a local Symbol',
      'const Symbol = { for: () => 1 };\nexport function f() { return Symbol; }\n',
    ],
    [
      'an imported Symbol',
      "import { Symbol } from './shim';\nexport function f() { return Symbol; }\n",
    ],
    ['a hoisted WeakRef function', 'export function f() { return 1; }\nfunction WeakRef() {}\n'],
    [
      'a nested var globalThis',
      'if (true) { var globalThis = {}; }\nexport function f() { return 1; }\n',
    ],
    ['an exported class Symbol', 'export class Symbol {}\nexport function f() { return 1; }\n'],
  ])('refuses a file with %s', (_name, source) => {
    expect(transform(source, options('src/globals.ts'))).toEqual({
      unchanged: true,
      reason: 'shadowed_global',
    });
  });

  it.each([
    [
      'a type-only import',
      "import type { Symbol } from './types';\nexport function f() { return 1; }\n",
    ],
    [
      'an inline type-only import',
      "import { type Symbol } from './types';\nexport function f() { return 1; }\n",
    ],
    ['an ambient declaration', 'declare class WeakRef {}\nexport function f() { return 1; }\n'],
  ])('keeps guards with %s, which binds nothing at run time', (_name, source) => {
    expect(symbols(guard(source))).toEqual(['f']);
  });

  it('allows the same names inside functions', () => {
    const source =
      'export function f() { const Symbol = 1; const WeakRef = 2; return Symbol + WeakRef; }\n';
    installRuntime();
    expect(run(source, 'src/globals.ts').f()).toBe(3);
  });
});

describe("'use server' Server Actions", () => {
  it("emits void 0 instead of this for every function in a file-level 'use server' module", async () => {
    const source = [
      "'use server';",
      '',
      'function format(name: string) {',
      '  return `hello ${name}`;',
      '}',
      'export async function greet(name: string) {',
      '  return format(name);',
      '}',
      'export const greetExpr = async function (name: string) {',
      '  return format(name);',
      '};',
      '',
    ].join('\n');
    const result = guard(source, 'src/actions.ts');
    expect(symbols(result)).toEqual(['format', 'greet', 'greetExpr']);
    expect(result.code).not.toContain(',this,');
    expect(result.code).toContain(',void 0,');
    const program = parse(result.code, { sourceType: 'module', plugins: ['typescript'] }).program;
    expect(program.directives.map((d) => d.value.value)).toEqual(['use server']);

    const rt = installRuntime();
    const mod = evaluate(result.code, 'src/actions.ts');
    expect(await mod.greet('struct')).toBe('hello struct');
    expect(await mod.greetExpr('world')).toBe('hello world');
    const enters = rt.calls.filter((c) => c.type === 'enter');
    expect(enters.map((c) => c.symbol)).toEqual(['greet', 'format', 'greetExpr', 'format']);
    for (const enter of enters) expect(enter.thisValue).toBeUndefined();
  });

  it("emits void 0 for function-level inline 'use server' actions while keeping non-action functions on this", async () => {
    const source = [
      'export function makePage() {',
      '  async function inlineAction(name: string) {',
      "    'use server';",
      '    return `saved:${name}`;',
      '  }',
      '  const inlineExpr = async function (name: string) {',
      "    'use server';",
      '    return `expr:${name}`;',
      '  };',
      '  return { inlineAction, inlineExpr };',
      '}',
      '',
    ].join('\n');
    const result = guard(source, 'src/page.ts');
    expect(symbols(result)).toEqual([
      'makePage',
      'makePage.inlineAction',
      'makePage.inlineExpr',
    ]);
    // makePage uses `this`; inline Server Actions use `void 0`.
    expect(result.code).toContain('.enter(0,this)');
    expect(result.code).toContain('.enter(1,void 0,name)');
    expect(result.code).toContain('.enter(2,void 0,name)');

    // Directives stay valid inside the inline action bodies.
    const ast = parse(result.code, { sourceType: 'module', plugins: ['typescript'] }).program;
    const makePageDecl = ast.body.find(
      (s) => s.type === 'ExportNamedDeclaration' && s.declaration?.type === 'FunctionDeclaration'
    );
    expect(makePageDecl).toBeDefined();

    const rt = installRuntime();
    const mod = evaluate(result.code, 'src/page.ts');
    const obj = { makePage: mod.makePage };
    const { inlineAction, inlineExpr } = obj.makePage();
    expect(await inlineAction('a')).toBe('saved:a');
    expect(await inlineExpr('b')).toBe('expr:b');
    const enters = rt.calls.filter((c) => c.type === 'enter');
    expect(enters.map((c) => [c.symbol, c.thisValue])).toEqual([
      ['makePage', obj],
      ['makePage.inlineAction', undefined],
      ['makePage.inlineExpr', undefined],
    ]);
  });
});

describe('preserveFileTracing (NFT file-tracing protection)', () => {
  it('guards NFT-traced functions by default when preserveFileTracing is omitted or false', () => {
    const source = [
      "import { readFileSync } from 'node:fs';",
      "import path from 'node:path';",
      'export function load(name: string) {',
      "  return readFileSync(path.join(process.cwd(), 'data', name), 'utf8');",
      '}',
      '',
    ].join('\n');
    expect(symbols(guard(source, 'src/load.ts'))).toEqual(['load']);
    expect(symbols(guard(source, 'src/load.ts', { preserveFileTracing: false }))).toEqual(['load']);
  });

  it.each([true, 'function'] as const)(
    'in %j mode, skips only functions calling or referencing NFT-traced Node APIs and keeps siblings guarded',
    (mode) => {
      const source = [
        "import fs, { readFileSync, existsSync as hasFile, promises as fsp } from 'node:fs';",
        "import { readFile, stat, lstat, open, access, readdir } from 'node:fs/promises';",
        "import path, { join, resolve as resolvePath } from 'node:path';",
        "import { fileURLToPath } from 'node:url';",
        "import { createRequire } from 'node:module';",
        '',
        'const customReq = createRequire(import.meta.url);',
        '',
        'export function useReadFileSync(p: string) { return readFileSync(p, "utf8"); }',
        'export function useExistsAlias(p: string) { return hasFile(p); }',
        'export function useFsMember(p: string) { return fs.readdirSync(p); }',
        'export function useFsStatSync(p: string) { return fs.statSync(p); }',
        'export function useFsLstatSync(p: string) { return fs.lstatSync(p); }',
        'export function useFsStream(p: string) { return fs.createReadStream(p); }',
        'export function useFsOpenSync(p: string) { return fs.openSync(p, "r"); }',
        'export function useFsAccessSync(p: string) { return fs.accessSync(p); }',
        'export function useFsPromisesNs(p: string) { return fs.promises.readFile(p, "utf8"); }',
        'export function useFspAlias(p: string) { return fsp.readdir(p); }',
        'export function usePromisesImports(p: string) { return Promise.all([readFile(p), stat(p), lstat(p), open(p), access(p), readdir(p)]); }',
        'export function usePathJoin(a: string) { return path.join("data", a); }',
        'export function usePathJoinNamed(a: string) { return join("data", a); }',
        'export function usePathResolve(a: string) { return resolvePath("data", a); }',
        'export function useProcessCwd() { return process.cwd(); }',
        'export function useGlobalProcessCwd() { return globalThis.process.cwd(); }',
        'export function useDirname() { return __dirname; }',
        'export function useFilename() { return __filename; }',
        'export function useRequireResolve() { return require.resolve("next"); }',
        'export function useCustomRequireResolve() { return customReq.resolve("next"); }',
        'export function useFileURLToPath(u: string) { return fileURLToPath(u); }',
        'export function useInlineRequire(p: string) { return require("node:fs").readFileSync(p, "utf8"); }',
        'export function useLocalRequire(p: string) { const localFs = require("fs"); return localFs.existsSync(p); }',
        'export async function useDynamicImport(p: string) { const { readFile: rf } = await import("node:fs/promises"); return rf(p, "utf8"); }',
        'export function useRefOnly() { return fs.readFileSync; }',
        'export function useDefaultParam(dir = process.cwd()) { return dir; }',
        'export function useInCallback(names: string[]) { return names.map((n) => readFileSync(n, "utf8")); }',
        '',
        '// Sibling functions that do NOT call NFT-traced APIs stay guarded:',
        'export async function GET() { return { ok: true, data: useReadFileSync("a") }; }',
        'export function writeOnly(p: string, d: string) { return fs.writeFileSync(p, d); }',
        'export function basenameOnly(p: string) { return path.basename(p); }',
        'export function pureMath(a: number, b: number) { return a + b; }',
        '',
      ].join('\n');

      const result = guard(source, 'src/route.ts', { preserveFileTracing: mode });
      expect(symbols(result)).toEqual(['GET', 'writeOnly', 'basenameOnly', 'pureMath']);
      const skipped = skippedAs(result);
      expect(Object.keys(skipped)).toHaveLength(27);
      for (const detail of Object.values(skipped)) {
        expect(detail).toBe('unsupported_capability:file_tracing');
      }
      // Header records skipped entries so binding reports unsupported_capability cleanly.
      expect(result.code).toContain('"detail":"file_tracing"');
    }
  );

  it('does not false-positive on shadowed names, property keys, or unrelated methods', () => {
    const source = [
      "import path, { join, resolve } from 'node:path';",
      "import { open, stat, access, readFile } from 'node:fs/promises';",
      "import { fileURLToPath } from './local-url-helper';",
      '',
      'export function waitMs(ms: number) {',
      '  return new Promise((resolve) => setTimeout(resolve, ms));',
      '}',
      'export function arrayJoin(items: string[]) {',
      '  const path = items;',
      "  return path.join(',');",
      '}',
      'export function promiseResolve(v: number) {',
      '  return Promise.resolve(v);',
      '}',
      'export function shadowedLocals() {',
      '  const join = (a: string) => a;',
      '  const open = () => 1;',
      '  const stat = () => 2;',
      '  const access = () => 3;',
      '  const readFile = () => 4;',
      '  const __dirname = "/virtual";',
      '  const process = { cwd: () => "/virtual" };',
      '  return [join("a"), open(), stat(), access(), readFile(), __dirname, process.cwd()];',
      '}',
      'export function nonReferenceKeys(obj: any) {',
      '  const meta = { readFile: 1, __dirname: 2, __filename: 3 };',
      '  return [obj.readFile, obj.__dirname, obj.open(), obj.stat(), obj.access(), meta];',
      '}',
      'export function localUrlHelper(u: string) {',
      '  return fileURLToPath(u);',
      '}',
      'export function realTraced(name: string) {',
      '  return [path.join("a", name), join("b", name), resolve(name), open(name), stat(name), access(name), readFile(name)];',
      '}',
      '',
    ].join('\n');

    const result = guard(source, 'src/no-fp.ts', { preserveFileTracing: 'function' });
    expect(symbols(result)).toEqual([
      'waitMs',
      'arrayJoin',
      'promiseResolve',
      'shadowedLocals',
      'shadowedLocals.join',
      'shadowedLocals.open',
      'shadowedLocals.stat',
      'shadowedLocals.access',
      'shadowedLocals.readFile',
      'shadowedLocals.process.cwd',
      'nonReferenceKeys',
      'localUrlHelper',
    ]);
    expect(skippedAs(result)).toEqual({
      realTraced: 'unsupported_capability:file_tracing',
    });
  });

  it('skips only a named nested function calling NFT APIs while keeping the outer function guarded', () => {
    const source = [
      "import { readFileSync } from 'node:fs';",
      'export function handler(name: string) {',
      '  function loadInner() { return readFileSync(name, "utf8"); }',
      '  return loadInner();',
      '}',
      '',
    ].join('\n');
    const result = guard(source, 'src/nested.ts', { preserveFileTracing: 'function' });
    expect(symbols(result)).toEqual(['handler']);
    expect(skippedAs(result)).toEqual({
      'handler.loadInner': 'unsupported_capability:file_tracing',
    });
  });

  it("in 'file' mode, leaves the entire file unchanged when any NFT-traced API is used", () => {
    const withFunctionUse = [
      "import path from 'node:path';",
      'export function dir(name: string) { return path.join(process.cwd(), name); }',
      'export function sibling() { return 42; }',
      '',
    ].join('\n');
    const res1 = transform(withFunctionUse, options('src/file-mode.ts', { preserveFileTracing: 'file' }));
    expect(res1).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
      skipped: [
        expect.objectContaining({ symbol: 'dir', reason: 'unsupported_capability', detail: 'file_tracing' }),
        expect.objectContaining({ symbol: 'sibling', reason: 'unsupported_capability', detail: 'file_tracing' }),
      ],
    });

    const withTopLevelUse = [
      "import path from 'node:path';",
      "const ROOT = path.join(process.cwd(), 'data');",
      'export function getRoot() { return ROOT; }',
      '',
    ].join('\n');
    const res2 = transform(withTopLevelUse, options('src/top-level.ts', { preserveFileTracing: 'file' }));
    expect(res2).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });

    const withoutTracedUse = [
      "import path from 'node:path';",
      'export function base(p: string) { return path.basename(p); }',
      '',
    ].join('\n');
    expect(symbols(guard(withoutTracedUse, 'src/clean.ts', { preserveFileTracing: 'file' }))).toEqual(['base']);
  });

  it('checks the scope of synchronous require() while keeping awaited import() classified', () => {
    const source = [
      'export function shadowedRequire(require: (id: string) => any) {',
      "  return require('fs').readFileSync('x');",
      '}',
      'export function genuineRequire() {',
      "  return require('fs').readFileSync('x');",
      '}',
      'export async function awaitedImportWithShadowedRequire(require: (id: string) => any) {',
      "  void require('custom');",
      "  const mod = await import('node:fs');",
      "  return mod.readFileSync('x');",
      '}',
      '',
    ].join('\n');
    const result = guard(source, 'src/scoped-require.ts', { preserveFileTracing: 'function' });
    expect(symbols(result)).toEqual(['shadowedRequire']);
    expect(skippedAs(result)).toEqual({
      genuineRequire: 'unsupported_capability:file_tracing',
      awaitedImportWithShadowedRequire: 'unsupported_capability:file_tracing',
    });
  });

  it('propagates traced API kinds through identifier aliases and destructuring assignments monotonically within a binding', () => {
    const aliasSource = [
      "import { readFileSync } from 'node:fs';",
      'const rf = readFileSync;',
      "export function load() { return rf('data/sample.txt', 'utf8'); }",
      'export function sibling() { return 42; }',
      '',
    ].join('\n');
    const aliasResult = guard(aliasSource, 'src/alias.ts', { preserveFileTracing: 'function' });
    expect(symbols(aliasResult)).toEqual(['sibling']);
    expect(skippedAs(aliasResult)).toEqual({
      load: 'unsupported_capability:file_tracing',
    });

    // Monotone flow-insensitive invariant: once a binding holds a traced API in its
    // lexical scope, all references to that binding stay classified as traced rather
    // than clearing on later mock overwrites, while distinct lexical bindings stay guarded.
    const assignSource = [
      "import fs from 'node:fs';",
      'let rf: any;',
      '({ readFileSync: rf } = fs);',
      "export function loadAfterDestructure() { return rf('data/sample.txt', 'utf8'); }",
      "rf = () => 'safe';",
      "export function loadAfterReassign() { return rf('x'); }",
      "const safeRf = () => 'safe';",
      "export function distinctBinding() { return safeRf(); }",
      'export function sibling() { return 7; }',
      '',
    ].join('\n');
    const assignResult = guard(assignSource, 'src/destructure-assign.ts', {
      preserveFileTracing: 'function',
    });
    expect(symbols(assignResult)).toEqual(['rf', 'safeRf', 'distinctBinding', 'sibling']);
    expect(skippedAs(assignResult)).toEqual({
      loadAfterDestructure: 'unsupported_capability:file_tracing',
      loadAfterReassign: 'unsupported_capability:file_tracing',
    });
  });

  it('binds var aliases in their owning function or module scope across nested blocks', () => {
    const source = [
      'export function load() {',
      "  { var fs = require('fs'); }",
      "  return fs.readFileSync('data/sample.txt', 'utf8');",
      '}',
      'export function sibling() { return 1; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/var-block.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({
      load: 'unsupported_capability:file_tracing',
    });

    const fileMode = transform(source, options('src/var-block.ts', { preserveFileTracing: 'file' }));
    expect(fileMode).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });

    // let/const remain block-scoped and do not leak out of their block.
    const blockConstSource = [
      'export function safeOuter(fs: { readFileSync(p: string): string }) {',
      "  { const fs = require('fs'); void fs; }",
      "  return fs.readFileSync('x');",
      '}',
      '',
    ].join('\n');
    expect(symbols(guard(blockConstSource, 'src/const-block.ts', { preserveFileTracing: 'function' }))).toEqual([
      'safeOuter',
    ]);
  });

  it('scopes switch case lexical bindings to the switch body without affecting the discriminant or code after it', () => {
    const source = [
      "import path from 'node:path';",
      'export function shadowedInSwitch(v: number) {',
      '  switch (v) {',
      '    case 1:',
      "      const path = ['x'];",
      "      return path.join(',');",
      '    default:',
      "      return '';",
      '  }',
      '}',
      'export function importedAfterSwitch(v: number) {',
      '  switch (v) {',
      '    case 1: {',
      "      const path = ['x'];",
      "      void path.join(',');",
      '      break;',
      '    }',
      '    default:',
      '      break;',
      '  }',
      "  return path.join('data', 'sample.txt');",
      '}',
      'export function importedInDiscriminant() {',
      "  switch (path.join('a', 'b')) {",
      "    case 'a/b':",
      "      const path = ['y'];",
      "      return path.join(',');",
      '    default:',
      "      return '';",
      '  }',
      '}',
      '',
    ].join('\n');
    const result = guard(source, 'src/switch-scope.ts', { preserveFileTracing: 'function' });
    expect(symbols(result)).toEqual(['shadowedInSwitch']);
    expect(skippedAs(result)).toEqual({
      importedAfterSwitch: 'unsupported_capability:file_tracing',
      importedInDiscriminant: 'unsupported_capability:file_tracing',
    });
  });

  it('tracks top-level declarators after intervening assignments', () => {
    const source = [
      'let fs: any;',
      "fs = require('node:fs');",
      'const alias = fs;',
      "export function load() { return alias.readFileSync('data/sample.txt', 'utf8'); }",
      'export function sibling() { return 1; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/late-alias.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({ load: 'unsupported_capability:file_tracing' });

    const fileMode = transform(source, options('src/late-alias.ts', { preserveFileTracing: 'file' }));
    expect(fileMode).toMatchObject({ unchanged: true, reason: 'file_tracing' });
  });

  it('resolves closure references in nested functions declared before their local Node dependency', () => {
    const source = [
      'export function load() {',
      "  function read() { return fs.readFileSync('data/sample.txt', 'utf8'); }",
      "  const fs = require('node:fs');",
      '  return read();',
      '}',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/hoisted-nested.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['load']);
    expect(skippedAs(fnMode)).toEqual({ 'load.read': 'unsupported_capability:file_tracing' });

    const fileMode = transform(source, options('src/hoisted-nested.ts', { preserveFileTracing: 'file' }));
    expect(fileMode).toMatchObject({ unchanged: true, reason: 'file_tracing' });
  });

  it('retains traced classifications monotonically across conditional reassignments while keeping lexical shadows guarded', () => {
    const source = [
      'export function maybeMock(mock: boolean, mockFs: any) {',
      "  let fs = require('node:fs');",
      '  if (mock) fs = mockFs;',
      "  return fs.readFileSync('data/sample.txt', 'utf8');",
      '}',
      'export function alwaysMockBothBranches(mock: boolean, a: any, b: any) {',
      "  let fs = require('node:fs');",
      '  if (mock) { fs = a; } else { fs = b; }',
      "  return fs.readFileSync('data/sample.txt', 'utf8');",
      '}',
      'export function lexicalMockControl(mockFs: any) {',
      '  const fs = mockFs;',
      "  return fs.readFileSync('data/sample.txt', 'utf8');",
      '}',
      'export function logicalConditional(mock: boolean, mockFs: any) {',
      "  let fs = require('node:fs');",
      '  mock && (fs = mockFs);',
      "  return fs.readFileSync('data/sample.txt', 'utf8');",
      '}',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/conditional-reassign.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['lexicalMockControl']);
    expect(skippedAs(fnMode)).toEqual({
      maybeMock: 'unsupported_capability:file_tracing',
      alwaysMockBothBranches: 'unsupported_capability:file_tracing',
      logicalConditional: 'unsupported_capability:file_tracing',
    });

    const singleMaybe = [
      'export function maybeMock(mock: boolean, mockFs: any) {',
      "  let fs = require('node:fs');",
      '  if (mock) fs = mockFs;',
      "  return fs.readFileSync('data/sample.txt', 'utf8');",
      '}',
      '',
    ].join('\n');
    expect(transform(singleMaybe, options('src/maybe.ts', { preserveFileTracing: 'file' }))).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });
  });

  it('binds named class expression self-names locally without shadowing sibling references', () => {
    const source = [
      "import path from 'node:path';",
      'export const C = class path {',
      "  static join() { return 'safe'; }",
      '  run() { return path.join(); }',
      '};',
      "export function sibling() { return path.join('data', 'sample.txt'); }",
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/named-class-expr.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['C.join', 'C.prototype.run']);
    expect(skippedAs(fnMode)).toEqual({ sibling: 'unsupported_capability:file_tracing' });
  });

  it('recognizes a createRequire() handle named require for both .resolve() and require("node:fs")', () => {
    const source = [
      "import { createRequire } from 'node:module';",
      'const require = createRequire(import.meta.url);',
      "export function resolveMod() { return require.resolve('node:fs'); }",
      "export function readViaRequire(p: string) { return require('node:fs').readFileSync(p, 'utf8'); }",
      'export function sibling() { return 1; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/esm-create-require.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({
      resolveMod: 'unsupported_capability:file_tracing',
      readViaRequire: 'unsupported_capability:file_tracing',
    });

    const fileMode = transform(source, options('src/esm-create-require.ts', { preserveFileTracing: 'file' }));
    expect(fileMode).toMatchObject({ unchanged: true, reason: 'file_tracing' });
  });

  it('preserves every possible traced kind when merging branches regardless of branch order', () => {
    const source = [
      "import fs from 'node:fs';",
      "import path from 'node:path';",
      'export function pathThenFs(usePath: boolean, file: string) {',
      '  let reader: any;',
      '  if (usePath) reader = path;',
      '  else reader = fs;',
      "  return usePath ? reader.basename(file) : reader.readFileSync(file, 'utf8');",
      '}',
      'export function fsThenPath(useFs: boolean, file: string) {',
      '  let reader: any;',
      '  if (useFs) reader = fs;',
      '  else reader = path;',
      "  return useFs ? reader.readFileSync(file, 'utf8') : reader.basename(file);",
      '}',
      'export function sibling() { return 2; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/branch-union.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({
      pathThenFs: 'unsupported_capability:file_tracing',
      fsThenPath: 'unsupported_capability:file_tracing',
    });

    const singleOrder = [
      "import fs from 'node:fs';",
      "import path from 'node:path';",
      'export function pathThenFs(usePath: boolean, file: string) {',
      '  let reader: any;',
      '  if (usePath) reader = path;',
      '  else reader = fs;',
      "  return usePath ? reader.basename(file) : reader.readFileSync(file, 'utf8');",
      '}',
      '',
    ].join('\n');
    expect(transform(singleOrder, options('src/branch-union-file.ts', { preserveFileTracing: 'file' }))).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });
  });

  it('does not let an uncalled sibling function overwrite enclosing traced bindings', () => {
    const source = [
      "let reader: any = require('node:fs');",
      "export function change() { reader = require('node:path'); }",
      "export function load() { return reader.readFileSync('data/sample.txt', 'utf8'); }",
      'export function sibling() { return 3; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/uncalled-writer.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['change', 'sibling']);
    expect(skippedAs(fnMode)).toEqual({ load: 'unsupported_capability:file_tracing' });

    const fileMode = transform(source, options('src/uncalled-writer.ts', { preserveFileTracing: 'file' }));
    expect(fileMode).toMatchObject({ unchanged: true, reason: 'file_tracing' });
  });

  it('honors nested lexical bindings in blocks, catch, switch, and loops during alias precollection', () => {
    const source = [
      "import fs from 'node:fs';",
      "import path from 'node:path';",
      'export function load() {',
      "  function read() { return reader.readFileSync('data/sample.txt', 'utf8'); }",
      '  const reader = fs;',
      '  { let reader: any; reader = path; void reader; }',
      '  return read();',
      '}',
      'export function sibling() { return 4; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/precollect-nested-shadow.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['load', 'sibling']);
    expect(skippedAs(fnMode)).toEqual({ 'load.read': 'unsupported_capability:file_tracing' });

    const fileMode = transform(source, options('src/precollect-nested-shadow.ts', { preserveFileTracing: 'file' }));
    expect(fileMode).toMatchObject({ unchanged: true, reason: 'file_tracing' });
  });

  it('gives class static blocks their own lexical and var scope', () => {
    const source = [
      "import path from 'node:path';",
      'export function makeConst() {',
      '  class C {',
      "    static value = '';",
      "    static { const path = ['x', 'y']; this.value = path.join(','); }",
      '  }',
      '  return C.value;',
      '}',
      'export function makeVar() {',
      '  class C {',
      "    static value = '';",
      "    static { var path = ['x', 'y']; this.value = path.join(','); }",
      '  }',
      '  return C.value;',
      '}',
      "export function genuineSibling(name: string) { return path.join('data', name); }",
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/static-block-scope.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['makeConst', 'makeVar']);
    expect(skippedAs(fnMode)).toEqual({ genuineSibling: 'unsupported_capability:file_tracing' });
  });

  it('unions possible module kinds across conditional and logical initializers', () => {
    const source = [
      "import fs from 'node:fs';",
      "import path from 'node:path';",
      'export function loadConditionalInit(useFs: boolean, file: string) {',
      '  const reader: any = useFs ? fs : path;',
      "  return useFs ? reader.readFileSync(file, 'utf8') : reader.basename(file);",
      '}',
      'export function loadLogicalInit(custom: any, file: string) {',
      '  const reader: any = custom || fs;',
      "  return reader.readFileSync(file, 'utf8');",
      '}',
      'export function sibling() { return 5; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/cond-init.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadConditionalInit: 'unsupported_capability:file_tracing',
      loadLogicalInit: 'unsupported_capability:file_tracing',
    });

    const fileMode = transform(source, options('src/cond-init.ts', { preserveFileTracing: 'file' }));
    expect(fileMode).toMatchObject({ unchanged: true, reason: 'file_tracing' });
  });

  it('preserves prior possible kinds when loop or switch var initializers run conditionally', () => {
    const source = [
      'export function loadWhileVar(usePath: boolean, file: string) {',
      "  var reader: any = require('node:fs');",
      '  while (usePath) {',
      "    var reader: any = require('node:path');",
      '    break;',
      '  }',
      "  return usePath ? reader.basename(file) : reader.readFileSync(file, 'utf8');",
      '}',
      'export function loadSwitchVar(usePath: boolean, file: string) {',
      "  var reader: any = require('node:fs');",
      '  switch (usePath) {',
      '    case true:',
      "      var reader: any = require('node:path');",
      '      break;',
      '  }',
      "  return usePath ? reader.basename(file) : reader.readFileSync(file, 'utf8');",
      '}',
      'export function sibling() { return 6; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/cond-var.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadWhileVar: 'unsupported_capability:file_tracing',
      loadSwitchVar: 'unsupported_capability:file_tracing',
    });

    const fileMode = transform(source, options('src/cond-var.ts', { preserveFileTracing: 'file' }));
    expect(fileMode).toMatchObject({ unchanged: true, reason: 'file_tracing' });
  });

  it('retains traced classifications across try/catch/finally blocks without flow-sensitive clearing', () => {
    const source = [
      "import fs from 'node:fs';",
      "import path from 'node:path';",
      'export function loadTryCatch(useFs: boolean, file: string) {',
      '  let reader: any = fs;',
      '  try {',
      "    if (useFs) throw new Error('expected');",
      '    reader = path;',
      '  } catch {}',
      "  return useFs ? reader.readFileSync(file, 'utf8') : reader.basename(file);",
      '}',
      'export function loadFinallyOverwrite(useFs: boolean, mockFs: any, file: string) {',
      '  let reader: any = fs;',
      '  try {',
      "    if (useFs) throw new Error('expected');",
      '  } catch {} finally {',
      '    reader = mockFs;',
      '  }',
      "  return reader.readFileSync(file, 'utf8');",
      '}',
      'export function sibling() { return 7; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/try-catch-finally.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadTryCatch: 'unsupported_capability:file_tracing',
      loadFinallyOverwrite: 'unsupported_capability:file_tracing',
    });

    const tryOnly = [
      "import fs from 'node:fs';",
      "import path from 'node:path';",
      'export function loadTryCatch(useFs: boolean, file: string) {',
      '  let reader: any = fs;',
      '  try {',
      "    if (useFs) throw new Error('expected');",
      '    reader = path;',
      '  } catch {}',
      "  return useFs ? reader.readFileSync(file, 'utf8') : reader.basename(file);",
      '}',
      '',
    ].join('\n');
    expect(transform(tryOnly, options('src/try-only.ts', { preserveFileTracing: 'file' }))).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });
  });

  it('recognizes direct createRequire(...).resolve() calls while respecting shadows', () => {
    const source = [
      "import { createRequire } from 'node:module';",
      'export function resolveDirect(file: string) {',
      '  return createRequire(import.meta.url).resolve(file);',
      '}',
      'export function shadowedCreateRequire(createRequire: (u: string) => any, file: string) {',
      '  return createRequire(import.meta.url).resolve(file);',
      '}',
      'export function sibling() { return 8; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/direct-create-require.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['shadowedCreateRequire', 'sibling']);
    expect(skippedAs(fnMode)).toEqual({
      resolveDirect: 'unsupported_capability:file_tracing',
    });

    const fileMode = transform(
      source,
      options('src/direct-create-require.ts', { preserveFileTracing: 'file' })
    );
    expect(fileMode).toMatchObject({ unchanged: true, reason: 'file_tracing' });
  });

  it('propagates alias kinds through parameter defaults in parameter scope without leaking body declarations', () => {
    const source = [
      "import fs from 'node:fs';",
      'export function loadWithDefault(file: string, reader: any = fs) {',
      '  const fs = "body-shadow";',
      '  void fs;',
      "  return reader.readFileSync(file, 'utf8');",
      '}',
      'export function loadChainedDefault(file: string, a: any = fs, b: any = a) {',
      "  return b.readFileSync(file, 'utf8');",
      '}',
      'export function shadowedParam(file: string, fs: any) {',
      "  return fs.readFileSync(file, 'utf8');",
      '}',
      'export function sibling() { return 9; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/param-default.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['shadowedParam', 'sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadWithDefault: 'unsupported_capability:file_tracing',
      loadChainedDefault: 'unsupported_capability:file_tracing',
    });

    const fileMode = transform(
      source,
      options('src/param-default.ts', { preserveFileTracing: 'file' })
    );
    expect(fileMode).toMatchObject({ unchanged: true, reason: 'file_tracing' });
  });

  it('analyzes do...while in execution order (mandatory first iteration before test)', () => {
    const source = [
      "import fs from 'node:fs';",
      "import path from 'node:path';",
      'export function loadDoWhile(file: string) {',
      '  let reader: any = fs;',
      "  let text = '';",
      '  do {',
      "    text = reader.readFileSync(file, 'utf8');",
      '  } while (((reader = path), false));',
      '  return text;',
      '}',
      'export function sibling() { return 1; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/do-while.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({ loadDoWhile: 'unsupported_capability:file_tracing' });

    const fileMode = transform(source, options('src/do-while.ts', { preserveFileTracing: 'file' }));
    expect(fileMode).toMatchObject({ unchanged: true, reason: 'file_tracing' });
  });

  it('preserves whole-pattern default aliases when traversing nested parameter patterns', () => {
    const source = [
      "import fs from 'node:fs';",
      'export async function loadDestructuredDefault(file: string, { promises: reader }: any = fs) {',
      "  return reader.readFile(file, 'utf8');",
      '}',
      'export function sibling() { return 2; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/nested-param-default.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadDestructuredDefault: 'unsupported_capability:file_tracing',
    });

    const fileMode = transform(
      source,
      options('src/nested-param-default.ts', { preserveFileTracing: 'file' })
    );
    expect(fileMode).toMatchObject({ unchanged: true, reason: 'file_tracing' });
  });

  it('transfers alias classifications from ordinary destructuring defaults', () => {
    const source = [
      "import fs from 'node:fs';",
      'export function loadObjDefault(opts: { reader?: any }, file: string) {',
      '  const { reader = fs } = opts;',
      "  return reader.readFileSync(file, 'utf8');",
      '}',
      'export function loadOrdinaryDefault(opts: { reader?: any }, mock: any, file: string) {',
      '  const { reader = mock } = opts;',
      "  return reader.readFileSync(file, 'utf8');",
      '}',
      'export function sibling() { return 3; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/obj-destructure-default.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['loadOrdinaryDefault', 'sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadObjDefault: 'unsupported_capability:file_tracing',
    });

    const single = [
      "import fs from 'node:fs';",
      'export function loadObjDefault(opts: { reader?: any }, file: string) {',
      '  const { reader = fs } = opts;',
      "  return reader.readFileSync(file, 'utf8');",
      '}',
      '',
    ].join('\n');
    expect(transform(single, options('src/obj-default-file.ts', { preserveFileTracing: 'file' }))).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });
  });

  it('retains intermediate exceptional states inside try blocks monotonically', () => {
    const source = [
      "import fs from 'node:fs';",
      "import path from 'node:path';",
      'export function loadIntermediateThrow(useFs: boolean, file: string) {',
      '  let reader: any = path;',
      '  try {',
      '    reader = fs;',
      "    if (useFs) throw new Error('expected');",
      '    reader = path;',
      '  } catch {}',
      "  return useFs ? reader.readFileSync(file, 'utf8') : reader.basename(file);",
      '}',
      'export function loadIntermediateFinallyOverwrite(useFs: boolean, mock: any, file: string) {',
      '  let reader: any = path;',
      '  try {',
      '    reader = fs;',
      "    if (useFs) throw new Error('expected');",
      '    reader = path;',
      '  } catch {} finally {',
      '    reader = mock;',
      '  }',
      "  return reader.readFileSync(file, 'utf8');",
      '}',
      'export function sibling() { return 4; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/try-intermediate.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadIntermediateThrow: 'unsupported_capability:file_tracing',
      loadIntermediateFinallyOverwrite: 'unsupported_capability:file_tracing',
    });

    const throwOnly = [
      "import fs from 'node:fs';",
      "import path from 'node:path';",
      'export function loadIntermediateThrow(useFs: boolean, file: string) {',
      '  let reader: any = path;',
      '  try {',
      '    reader = fs;',
      "    if (useFs) throw new Error('expected');",
      '    reader = path;',
      '  } catch {}',
      "  return useFs ? reader.readFileSync(file, 'utf8') : reader.basename(file);",
      '}',
      '',
    ].join('\n');
    expect(transform(throwOnly, options('src/try-intermediate-file.ts', { preserveFileTracing: 'file' }))).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });
  });

  it('gives TypeScript namespaces their own lexical and var ownership frames', () => {
    const source = [
      "import path from 'node:path';",
      'export namespace Helpers {',
      "  const path = require('node:fs');",
      '  void path;',
      '  export function ping() { return 1; }',
      '}',
      'export namespace ArrayShadow {',
      "  var path = ['ns', 'arr'];",
      "  export function joined() { return path.join('-'); }",
      '}',
      "export function dir(name: string) { return path.join('data', name); }",
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/ns-scope.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['Helpers.ping', 'ArrayShadow.joined']);
    expect(skippedAs(fnMode)).toEqual({
      dir: 'unsupported_capability:file_tracing',
    });

    const fileMode = transform(source, options('src/ns-scope.ts', { preserveFileTracing: 'file' }));
    expect(fileMode).toMatchObject({ unchanged: true, reason: 'file_tracing' });
  });

  it('retains traced classifications monotonically across repeated var declarations', () => {
    const source = [
      "import fs from 'node:fs';",
      'export function repeatedVarReinit(mock: any, file: string) {',
      '  var reader: any = fs;',
      '  var reader: any = mock;',
      "  return reader.readFileSync(file, 'utf8');",
      '}',
      'export function noInitVarKeepsFs(file: string) {',
      '  var reader: any = fs;',
      '  var reader: any;',
      "  return reader.readFileSync(file, 'utf8');",
      '}',
      'export function pureMockVar(mock: any, file: string) {',
      '  var reader: any = mock;',
      "  return reader.readFileSync(file, 'utf8');",
      '}',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/var-reinit.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['pureMockVar']);
    expect(skippedAs(fnMode)).toEqual({
      repeatedVarReinit: 'unsupported_capability:file_tracing',
      noInitVarKeepsFs: 'unsupported_capability:file_tracing',
    });
  });

  it('reserves later parameter names before inspecting earlier default closures and resolves later defaults', () => {
    const source = [
      "import fs from 'node:fs';",
      "export function shadowedLaterParam(callback = () => process.cwd(), process = { cwd: () => 'mock' }) {",
      '  return callback();',
      '}',
      "export function forwardFsLaterParam(file: string, callback = () => reader.readFileSync(file, 'utf8'), reader: any = fs) {",
      '  return callback();',
      '}',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/later-param-shadow.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual([
      'shadowedLaterParam',
      'shadowedLaterParam.callback',
      'shadowedLaterParam.process.cwd',
      'forwardFsLaterParam',
    ]);
    expect(skippedAs(fnMode)).toEqual({
      'forwardFsLaterParam.callback': 'unsupported_capability:file_tracing',
    });
  });

  it('gives each walker pass a fresh tracing frame during CommonJS class-name collision re-walks', () => {
    const source = [
      "'use strict';",
      'var reader;',
      "function load(file) { return reader.readFileSync(file, 'utf8'); }",
      "reader = require('node:fs');",
      'const Worker = 1;',
      'module.exports = class Worker {',
      '  run(file) { return load(file); }',
      '};',
      'reader = { readFileSync: () => "mock" };',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/cjs-collision.cjs', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['default.prototype.run', 'reader.readFileSync']);
    expect(skippedAs(fnMode)).toEqual({
      load: 'unsupported_capability:file_tracing',
    });

    const fileMode = transform(
      source,
      options('src/cjs-collision.cjs', { preserveFileTracing: 'file' })
    );
    expect(fileMode).toMatchObject({ unchanged: true, reason: 'file_tracing' });
  });

  it('transfers tracing classifications across logical assignments (??=, ||=, &&=)', () => {
    const source = [
      "import fs from 'node:fs';",
      'export function loadNullish(reader: any, file: string) {',
      '  reader ??= fs;',
      "  return reader.readFileSync(file, 'utf8');",
      '}',
      'export function loadOr(reader: any, file: string) {',
      '  reader ||= fs;',
      "  return reader.readFileSync(file, 'utf8');",
      '}',
      'export function loadAnd(reader: any, file: string) {',
      '  reader &&= fs;',
      "  return reader.readFileSync(file, 'utf8');",
      '}',
      'export function sibling() { return 1; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/logical-assign.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadNullish: 'unsupported_capability:file_tracing',
      loadOr: 'unsupported_capability:file_tracing',
      loadAnd: 'unsupported_capability:file_tracing',
    });

    const fileMode = transform(
      source,
      options('src/logical-assign.ts', { preserveFileTracing: 'file' })
    );
    expect(fileMode).toMatchObject({ unchanged: true, reason: 'file_tracing' });
  });

  it('retains later enclosing aliases for deferred function bodies after an ordinary initializer', () => {
    const source = [
      "import fs from 'node:fs';",
      'let reader: any = null;',
      "export function load(file: string) { return reader.readFileSync(file, 'utf8'); }",
      'reader = fs;',
      'export function sibling() { return 2; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/deferred-after-null.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({
      load: 'unsupported_capability:file_tracing',
    });

    const fileMode = transform(
      source,
      options('src/deferred-after-null.ts', { preserveFileTracing: 'file' })
    );
    expect(fileMode).toMatchObject({ unchanged: true, reason: 'file_tracing' });
  });

  it('detects filesystem reads reachable on subsequent do...while iterations without duplicating symbols', () => {
    const source = [
      "import fs from 'node:fs';",
      'export function loadTwoIter(mock: any, file: string) {',
      '  let reader: any = mock;',
      '  let iteration = 0;',
      "  let text = '';",
      '  do {',
      "    text = reader.readFileSync(file, 'utf8');",
      '  } while (((reader = fs), ++iteration < 2));',
      '  return text;',
      '}',
      'export function sibling() { return 3; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/do-while-two-iter.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadTwoIter: 'unsupported_capability:file_tracing',
    });

    const fileMode = transform(
      source,
      options('src/do-while-two-iter.ts', { preserveFileTracing: 'file' })
    );
    expect(fileMode).toMatchObject({ unchanged: true, reason: 'file_tracing' });
  });

  it('classifies sequence expressions by their final expression for aliases and direct member calls', () => {
    const source = [
      "import fs from 'node:fs';",
      'const reader = (0, fs);',
      "export function loadAlias(file: string) { return reader.readFileSync(file, 'utf8'); }",
      "export function loadDirect(file: string) { return (0, fs).readFileSync(file, 'utf8'); }",
      'export function sibling() { return 4; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/sequence-expr.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadAlias: 'unsupported_capability:file_tracing',
      loadDirect: 'unsupported_capability:file_tracing',
    });

    const fileMode = transform(
      source,
      options('src/sequence-expr.ts', { preserveFileTracing: 'file' })
    );
    expect(fileMode).toMatchObject({ unchanged: true, reason: 'file_tracing' });
  });

  it('transfers module provenance through default imports and dynamic-import default destructuring', () => {
    const source = [
      "import { default as fsDefault } from 'node:fs';",
      "import { default as localDefault } from './local-helper';",
      "export function loadNamedDefault(file: string) { return fsDefault.readFileSync(file, 'utf8'); }",
      'export async function loadDynamicDefault(file: string) {',
      "  const { default: reader } = await import('node:fs');",
      "  return reader.readFileSync(file, 'utf8');",
      '}',
      'export function loadLocalDefault(x: string) { return localDefault.readFileSync(x); }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/default-binding.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['loadLocalDefault']);
    expect(skippedAs(fnMode)).toEqual({
      loadNamedDefault: 'unsupported_capability:file_tracing',
      loadDynamicDefault: 'unsupported_capability:file_tracing',
    });

    const fileMode = transform(
      source,
      options('src/default-binding.ts', { preserveFileTracing: 'file' })
    );
    expect(fileMode).toMatchObject({ unchanged: true, reason: 'file_tracing' });
  });

  it('installs named class expression self-name scope before inspecting superclass heritage closures', () => {
    const source = [
      "import path from 'node:path';",
      'function heritageBase(getCb: () => string) {',
      '  return class Base {',
      '    invoke() { return getCb(); }',
      '  };',
      '}',
      'export function makeHeritageClass() {',
      '  const C = class path extends heritageBase(() => path.join()) {',
      "    static join() { return 'heritage-safe'; }",
      '  };',
      '  return new C().invoke();',
      '}',
      "export function genuinePath(name: string) { return path.join('data', name); }",
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/heritage-self-name.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual([
      'heritageBase',
      'makeHeritageClass',
      'makeHeritageClass.C.join',
    ]);
    expect(skippedAs(fnMode)).toEqual({
      genuinePath: 'unsupported_capability:file_tracing',
    });
  });

  it('classifies AssignmentExpression return values for = and logical assignments', () => {
    const source = [
      "import fs from 'node:fs';",
      'export function loadNullishExpr(reader: any, file: string) {',
      "  return (reader ??= require('node:fs')).readFileSync(file, 'utf8');",
      '}',
      'export function loadAssignExpr(file: string) {',
      '  let other: any;',
      '  const reader = (other = fs);',
      '  void other;',
      "  return reader.readFileSync(file, 'utf8');",
      '}',
      'export function sibling() { return 1; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/assign-expr-val.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadNullishExpr: 'unsupported_capability:file_tracing',
      loadAssignExpr: 'unsupported_capability:file_tracing',
    });

    const fileMode = transform(
      source,
      options('src/assign-expr-val.ts', { preserveFileTracing: 'file' })
    );
    expect(fileMode).toMatchObject({ unchanged: true, reason: 'file_tracing' });
  });

  it('scans loop conditions and for-update expressions on back-edge when post-iteration scopes gain traced bits', () => {
    const source = [
      "import fs from 'node:fs';",
      'export function loadWhileCond(mock: any, file: string) {',
      '  let reader: any = mock;',
      '  let iteration = 0;',
      '  let found = false;',
      '  while (reader.existsSync(file) && iteration++ < 2) {',
      '    found = true;',
      '    reader = fs;',
      '  }',
      '  return found;',
      '}',
      'export function loadForCond(mock: any, file: string) {',
      '  let reader: any = mock;',
      '  let count = 0;',
      '  for (let i = 0; i < 2 && reader.existsSync(file); i++, reader = fs) {',
      '    count++;',
      '  }',
      '  return count;',
      '}',
      'export function sibling() { return 2; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/loop-cond-backedge.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadWhileCond: 'unsupported_capability:file_tracing',
      loadForCond: 'unsupported_capability:file_tracing',
    });

    const fileMode = transform(
      source,
      options('src/loop-cond-backedge.ts', { preserveFileTracing: 'file' })
    );
    expect(fileMode).toMatchObject({ unchanged: true, reason: 'file_tracing' });
  });

  it('collects future assignments inside condition expressions for deferred functions', () => {
    const source = [
      "import fs from 'node:fs';",
      'let reader: any = null;',
      "export function load(file: string) { return reader.readFileSync(file, 'utf8'); }",
      'if ((reader = fs)) {}',
      'export function sibling() { return 3; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/cond-future-write.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({
      load: 'unsupported_capability:file_tracing',
    });

    const fileMode = transform(
      source,
      options('src/cond-future-write.ts', { preserveFileTracing: 'file' })
    );
    expect(fileMode).toMatchObject({ unchanged: true, reason: 'file_tracing' });
  });

  it('collects enclosing writes from sibling functions regardless of declaration order', () => {
    const loadFirst = [
      "import fs from 'node:fs';",
      'let reader: any = null;',
      "export function load(file: string) { return reader.readFileSync(file, 'utf8'); }",
      'function setup() { reader = fs; }',
      'setup();',
      'export function sibling() { return 4; }',
      '',
    ].join('\n');
    const fn1 = guard(loadFirst, 'src/sibling-order-1.ts', { preserveFileTracing: 'function' });
    expect(symbols(fn1)).toEqual(['setup', 'sibling']);
    expect(skippedAs(fn1)).toEqual({ load: 'unsupported_capability:file_tracing' });
    expect(transform(loadFirst, options('src/sibling-order-1.ts', { preserveFileTracing: 'file' }))).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });

    const setupFirst = [
      "import fs from 'node:fs';",
      'let reader: any = null;',
      'function setup() { reader = fs; }',
      'setup();',
      "export function load(file: string) { return reader.readFileSync(file, 'utf8'); }",
      'export function sibling() { return 4; }',
      '',
    ].join('\n');
    const fn2 = guard(setupFirst, 'src/sibling-order-2.ts', { preserveFileTracing: 'function' });
    expect(symbols(fn2)).toEqual(['setup', 'sibling']);
    expect(skippedAs(fn2)).toEqual({ load: 'unsupported_capability:file_tracing' });
    expect(transform(setupFirst, options('src/sibling-order-2.ts', { preserveFileTracing: 'file' }))).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });
  });

  it('clears parameter tracing kind when a hoisted body function declaration replaces the parameter while keeping default closures on the parameter', () => {
    const source = [
      "import nodePath from 'node:path';",
      'export function replacedByHoistedFn(path: any = nodePath) {',
      '  function path() {}',
      "  (path as any).join = () => 'mock';",
      '  return (path as any).join();',
      '}',
      "export function defaultClosureKeepsParam(path: any = nodePath, cb = () => path.join('data', 'a')) {",
      '  function path() {}',
      '  void path;',
      '  return cb();',
      '}',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/hoisted-fn-param.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual([
      'replacedByHoistedFn',
      'replacedByHoistedFn.path',
      'defaultClosureKeepsParam',
      'defaultClosureKeepsParam.path',
    ]);
    expect(skippedAs(fnMode)).toEqual({
      'defaultClosureKeepsParam.cb': 'unsupported_capability:file_tracing',
    });

    const safeOnly = [
      "import nodePath from 'node:path';",
      'export function replacedByHoistedFn(path: any = nodePath) {',
      '  function path() {}',
      "  (path as any).join = () => 'mock';",
      '  return (path as any).join();',
      '}',
      '',
    ].join('\n');
    expect(symbols(guard(safeOnly, 'src/hoisted-fn-safe.ts', { preserveFileTracing: 'file' }))).toEqual([
      'replacedByHoistedFn',
      'replacedByHoistedFn.path',
    ]);
  });

  it('evaluates declarator initializer side effects before classifying the declared alias', () => {
    const source = [
      "import fs from 'node:fs';",
      'export function loadSeqInit(mock: any, file: string) {',
      '  let reader: any = mock;',
      '  const alias = ((reader = fs), reader);',
      '  void reader;',
      "  return alias.readFileSync(file, 'utf8');",
      '}',
      'export function sibling() { return 1; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/seq-init-side-effect.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({ loadSeqInit: 'unsupported_capability:file_tracing' });
    expect(transform(source, options('src/seq-init-side-effect.ts', { preserveFileTracing: 'file' }))).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });
  });

  it('runs back-edge analysis for non-block and braced for...of and for...in loops', () => {
    const source = [
      "import fs from 'node:fs';",
      'export function loadForOfNonBlock(mock: any, file: string) {',
      '  let reader: any = mock;',
      "  let text = '';",
      "  for (const item of [1, 2]) ((text = reader.readFileSync(file, 'utf8')), (reader = fs), void item);",
      '  return text;',
      '}',
      'export function loadForInNonBlock(mock: any, file: string) {',
      '  let reader: any = mock;',
      "  let text = '';",
      "  for (const k in { a: 1, b: 2 }) ((text = reader.readFileSync(file, 'utf8')), (reader = fs), void k);",
      '  return text;',
      '}',
      'export function loadForOfBracedMock(mock: any, file: string) {',
      '  let reader: any = mock;',
      "  let text = '';",
      '  for (const item of [1, 2]) {',
      '    void item;',
      "    text = reader.readFileSync(file, 'utf8');",
      '  }',
      '  return text;',
      '}',
      'export function sibling() { return 2; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/for-of-in-backedge.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['loadForOfBracedMock', 'sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadForOfNonBlock: 'unsupported_capability:file_tracing',
      loadForInNonBlock: 'unsupported_capability:file_tracing',
    });

    const nonBlockOnly = [
      "import fs from 'node:fs';",
      'export function loadForOfNonBlock(mock: any, file: string) {',
      '  let reader: any = mock;',
      "  let text = '';",
      "  for (const item of [1, 2]) ((text = reader.readFileSync(file, 'utf8')), (reader = fs), void item);",
      '  return text;',
      '}',
      '',
    ].join('\n');
    expect(transform(nonBlockOnly, options('src/for-of-file.ts', { preserveFileTracing: 'file' }))).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });
  });

  it('propagates chained multi-iteration aliases across do, while, and for loops', () => {
    const source = [
      "import fs from 'node:fs';",
      'export function loadDoChain(mock: any, file: string) {',
      '  let a: any = mock, b: any = mock, i = 0;',
      "  let text = '';",
      "  do ((text = a.readFileSync(file, 'utf8')), (a = b), (b = fs)); while (++i < 3);",
      '  return text;',
      '}',
      'export function loadWhileChain(mock: any, file: string) {',
      '  let a: any = mock, b: any = mock, i = 0;',
      "  let text = '';",
      "  while (i++ < 3) ((text = a.readFileSync(file, 'utf8')), (a = b), (b = fs));",
      '  return text;',
      '}',
      'export function loadForChain(mock: any, file: string) {',
      '  let a: any = mock, b: any = mock;',
      "  let text = '';",
      "  for (let i = 0; i < 3; i++) ((text = a.readFileSync(file, 'utf8')), (a = b), (b = fs));",
      '  return text;',
      '}',
      'export function lexicalMockControl(mock: any, file: string) {',
      '  const a: any = mock;',
      "  return a.readFileSync(file, 'utf8');",
      '}',
      'export function sibling() { return 3; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/loop-chain.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['lexicalMockControl', 'sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadDoChain: 'unsupported_capability:file_tracing',
      loadWhileChain: 'unsupported_capability:file_tracing',
      loadForChain: 'unsupported_capability:file_tracing',
    });

    const chainOnly = [
      "import fs from 'node:fs';",
      'export function loadDoChain(mock: any, file: string) {',
      '  let a: any = mock, b: any = mock, i = 0;',
      "  let text = '';",
      "  do ((text = a.readFileSync(file, 'utf8')), (a = b), (b = fs)); while (++i < 3);",
      '  return text;',
      '}',
      '',
    ].join('\n');
    expect(transform(chainOnly, options('src/loop-chain-file.ts', { preserveFileTracing: 'file' }))).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });
  });

  it('recursively transfers module provenance through nested destructuring declarations, assignments, and parameter defaults', () => {
    const source = [
      "import fs from 'node:fs';",
      'const { promises: { readFile: nestedDecl } } = fs;',
      "export async function loadNestedDecl(file: string) { return nestedDecl(file, 'utf8'); }",
      'let nestedAssign: any;',
      '({ promises: { readFile: nestedAssign } } = fs);',
      "export async function loadNestedAssign(file: string) { return nestedAssign(file, 'utf8'); }",
      'export async function loadNestedParam(file: string, { promises: { readFile: rf } }: any = fs) {',
      "  return rf(file, 'utf8');",
      '}',
      'export async function loadNestedMockControl(file: string, { promises: { readFile: rf } }: any) {',
      "  return rf(file, 'utf8');",
      '}',
      'export function sibling() { return 4; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/nested-destructure.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['loadNestedMockControl', 'sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadNestedDecl: 'unsupported_capability:file_tracing',
      loadNestedAssign: 'unsupported_capability:file_tracing',
      loadNestedParam: 'unsupported_capability:file_tracing',
    });

    const single = [
      "import fs from 'node:fs';",
      'const { promises: { readFile: nestedDecl } } = fs;',
      "export async function loadNestedDecl(file: string) { return nestedDecl(file, 'utf8'); }",
      '',
    ].join('\n');
    expect(transform(single, options('src/nested-destructure-file.ts', { preserveFileTracing: 'file' }))).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });
  });

  it('resolves chained sibling-write aliases declared after setup via fixed-point precollection', () => {
    const source = [
      'let reader: any = null;',
      "export function load(file: string) { return reader.readFileSync(file, 'utf8'); }",
      'function setup() { reader = dep; }',
      "const dep = require('node:fs');",
      'setup();',
      'export function sibling() { return 5; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/sibling-late-dep.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['setup', 'sibling']);
    expect(skippedAs(fnMode)).toEqual({ load: 'unsupported_capability:file_tracing' });
    expect(transform(source, options('src/sibling-late-dep.ts', { preserveFileTracing: 'file' }))).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });
  });

  it('precollects enclosing writes made via local aliases inside class static blocks', () => {
    const source = [
      'let reader: any = null;',
      "export function load(file: string) { return reader.readFileSync(file, 'utf8'); }",
      'class C {',
      '  static {',
      "    const localFs = require('node:fs');",
      '    reader = localFs;',
      '  }',
      '}',
      'void C;',
      'export function sibling() { return 6; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/static-block-future.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({ load: 'unsupported_capability:file_tracing' });
    expect(transform(source, options('src/static-block-future.ts', { preserveFileTracing: 'file' }))).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });
  });

  it('routes same-named var initializers inside simple catch(e) to the catch binding rather than the outer var', () => {
    const source = [
      "import fs from 'node:fs';",
      'export function loadCatchVarShadow(mock: any, file: string) {',
      '  var reader: any = fs;',
      '  try {',
      "    throw new Error('expected');",
      '  } catch (reader) {',
      '    var reader: any = mock;',
      '    void reader;',
      '  }',
      "  return reader.readFileSync(file, 'utf8');",
      '}',
      'export function loadCatchDestructuredVarShadow(mock: any, file: string) {',
      '  var reader: any = fs;',
      '  try {',
      "    throw new Error('expected');",
      '  } catch (reader) {',
      '    var { reader } = { reader: mock };',
      '    void reader;',
      '  }',
      "  return reader.readFileSync(file, 'utf8');",
      '}',
      'export function sibling() { return 7; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/catch-var-shadow.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadCatchVarShadow: 'unsupported_capability:file_tracing',
      loadCatchDestructuredVarShadow: 'unsupported_capability:file_tracing',
    });
    expect(transform(source, options('src/catch-var-shadow.ts', { preserveFileTracing: 'file' }))).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });
  });

  it('handles quoted and computed string destructuring keys on traced modules', () => {
    const source = [
      "import fs from 'node:fs';",
      'export function loadQuotedKey(file: string) {',
      "  const { 'readFileSync': rf } = fs;",
      "  return rf(file, 'utf8');",
      '}',
      'export function loadComputedKey(file: string) {',
      "  const { ['readFileSync']: rf } = fs;",
      "  return rf(file, 'utf8');",
      '}',
      'export function loadQuotedMock(mock: any, file: string) {',
      "  const { 'readFileSync': rf } = mock;",
      "  return rf(file, 'utf8');",
      '}',
      'export function sibling() { return 1; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/quoted-destructure.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['loadQuotedMock', 'sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadQuotedKey: 'unsupported_capability:file_tracing',
      loadComputedKey: 'unsupported_capability:file_tracing',
    });
    expect(transform(source, options('src/quoted-destructure.ts', { preserveFileTracing: 'file' }))).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });
  });

  it('classifies destructuring defaults and receiver expressions that read bindings assigned in RHS or sequence side effects', () => {
    const source = [
      "import fs from 'node:fs';",
      'export function loadDeclDefaultAfterRhs(mock: any, file: string) {',
      '  let reader: any = mock;',
      "  const { value = reader.readFileSync(file, 'utf8') } = ((reader = fs), {});",
      '  return value;',
      '}',
      'export function loadAssignDefaultAfterRhs(mock: any, file: string) {',
      '  let reader: any = mock;',
      "  let value = '';",
      "  ({ value = reader.readFileSync(file, 'utf8') } = ((reader = fs), {}));",
      '  return value;',
      '}',
      'export function loadReceiverSideEffect(mock: any, file: string) {',
      '  let reader: any = mock;',
      "  return ((reader = fs), reader).readFileSync(file, 'utf8');",
      '}',
      'export function sibling() { return 2; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/rhs-side-effects.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadDeclDefaultAfterRhs: 'unsupported_capability:file_tracing',
      loadAssignDefaultAfterRhs: 'unsupported_capability:file_tracing',
      loadReceiverSideEffect: 'unsupported_capability:file_tracing',
    });
    expect(transform(source, options('src/rhs-side-effects.ts', { preserveFileTracing: 'file' }))).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });
  });

  it('propagates deferred outer writes through local reassignments, parameter defaults, nested closures, and class-expression self names', () => {
    const source = [
      "import fs from 'node:fs';",
      "import path from 'node:path';",
      'let readerLocal: any = null;',
      "export function loadFromLocal(file: string) { return readerLocal.readFileSync(file, 'utf8'); }",
      'export function setupLocal() {',
      '  let local: any = null;',
      '  local = fs;',
      '  readerLocal = local;',
      '}',
      'let readerParam: any = null;',
      "export function loadFromParamDefault(file: string) { return readerParam.readFileSync(file, 'utf8'); }",
      'export function setupParamDefault(local: any = fs) {',
      '  readerParam = local;',
      '}',
      'let readerMockParam: any = null;',
      "export function loadFromMockParam(file: string) { return readerMockParam.readFileSync(file, 'utf8'); }",
      'export function setupMockParam(local: any) {',
      '  readerMockParam = local;',
      '}',
      'let readerNested: any = null;',
      "export function loadFromNested(file: string) { return readerNested.readFileSync(file, 'utf8'); }",
      'export function setupNested() {',
      '  function apply() { readerNested = local; }',
      '  const local = fs;',
      '  apply();',
      '}',
      'let pathHolder: any = null;',
      "export function useShadowedClassPath() { return pathHolder.join('a', 'b'); }",
      'export const SelfClass = class path {',
      "  static join(a: string, b: string) { return `${a}:${b}`; }",
      '  static setup() { pathHolder = path; }',
      '};',
      'void path;',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/deferred-scopes.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual([
      'setupLocal',
      'setupParamDefault',
      'loadFromMockParam',
      'setupMockParam',
      'setupNested',
      'setupNested.apply',
      'useShadowedClassPath',
      'SelfClass.join',
      'SelfClass.setup',
    ]);
    expect(skippedAs(fnMode)).toEqual({
      loadFromLocal: 'unsupported_capability:file_tracing',
      loadFromParamDefault: 'unsupported_capability:file_tracing',
      loadFromNested: 'unsupported_capability:file_tracing',
    });
  });

  it('retains traced classifications across do...while break exits and reused for...of targets while guarding lexical for...of shadows', () => {
    const source = [
      "import fs from 'node:fs';",
      'export function loadDoBreak(stop: boolean, mock: any, file: string) {',
      '  let reader: any = fs;',
      '  do {',
      '    if (stop) break;',
      '    reader = mock;',
      '  } while (false);',
      "  return reader.readFileSync(file, 'utf8');",
      '}',
      'export function loadReusedForOf(mock: any, file: string) {',
      '  let reader: any = fs;',
      "  let text = '';",
      '  for (reader of [mock]) {',
      "    text = reader.readFileSync(file, 'utf8');",
      '  }',
      '  return text;',
      '}',
      'export function loadLexicalForOfShadow(mock: any, file: string) {',
      "  let text = '';",
      '  for (const fs of [mock]) {',
      "    text = fs.readFileSync(file, 'utf8');",
      '  }',
      '  return text;',
      '}',
      'export function sibling() { return 3; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/do-break-for-of.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['loadLexicalForOfShadow', 'sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadDoBreak: 'unsupported_capability:file_tracing',
      loadReusedForOf: 'unsupported_capability:file_tracing',
    });
  });

  it('respects local TypeScript enum shadows across function, block, and switch scopes', () => {
    const source = [
      "import path from 'node:path';",
      'export function enumInFunction() {',
      '  enum path { join = 1 }',
      '  return path.join;',
      '}',
      'export function enumInBlock() {',
      '  {',
      '    enum path { join = 2 }',
      '    return path.join;',
      '  }',
      '}',
      'export function enumInSwitch(kind: number) {',
      '  switch (kind) {',
      '    case 1:',
      '      enum path { join = 3 }',
      '      return path.join;',
      '    default:',
      '      return 0;',
      '  }',
      '}',
      "export function realPath(file: string) { return path.join('data', file); }",
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/enum-shadow.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['enumInFunction', 'enumInBlock', 'enumInSwitch']);
    expect(skippedAs(fnMode)).toEqual({
      realPath: 'unsupported_capability:file_tracing',
    });
  });

  it('converges alias chains longer than eight links in both function and file modes', () => {
    const source = [
      "import fs from 'node:fs';",
      'let a1: any, a2: any, a3: any, a4: any, a5: any, a6: any, a7: any, a8: any, a9: any;',
      'export function setup() {',
      '  a1 = a2; a2 = a3; a3 = a4; a4 = a5; a5 = a6; a6 = a7; a7 = a8; a8 = a9; a9 = fs;',
      '}',
      "export function loadNineLink(file: string) { return a1.readFileSync(file, 'utf8'); }",
      'export function sibling() { return 9; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/nine-link.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['setup', 'sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadNineLink: 'unsupported_capability:file_tracing',
    });
    expect(transform(source, options('src/nine-link.ts', { preserveFileTracing: 'file' }))).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });
  });

  it('evaluates catch-parameter defaults outside catch-body lexical shadows in both modes', () => {
    const source = [
      "import path from 'node:path';",
      'export function loadCatchDefaultBeforeBodyShadow(mock: any) {',
      '  try {',
      '    throw {};',
      "  } catch ({ value = path.join('data', 'asset.txt') }: any) {",
      '    const path = mock;',
      '    void path;',
      '    return value;',
      '  }',
      '}',
      'export function sibling() { return 10; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/catch-default-scope.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadCatchDefaultBeforeBodyShadow: 'unsupported_capability:file_tracing',
    });
    expect(
      transform(source, options('src/catch-default-scope.ts', { preserveFileTracing: 'file' }))
    ).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });
  });

  it('splits parameter and body var environments when parameters have expressions while copying initial parameter classifications', () => {
    const mockOnlySource = [
      "import fs from 'node:fs';",
      'export function splitParamVarMock(',
      '  mock: any,',
      '  file: string,',
      '  reader: any = mock,',
      "  callback = () => reader.readFileSync(file, 'utf8')",
      ') {',
      '  var reader: any = fs;',
      '  void reader;',
      '  return callback();',
      '}',
      'export function sibling() { return 11; }',
      '',
    ].join('\n');
    const mockFnMode = guard(mockOnlySource, 'src/split-param-var-mock.ts', {
      preserveFileTracing: 'function',
    });
    expect(symbols(mockFnMode)).toEqual([
      'splitParamVarMock',
      'splitParamVarMock.callback',
      'sibling',
    ]);
    expect(skippedAs(mockFnMode)).toEqual({});
    const mockFileMode = guard(mockOnlySource, 'src/split-param-var-mock.ts', {
      preserveFileTracing: 'file',
    });
    expect(symbols(mockFileMode)).toEqual([
      'splitParamVarMock',
      'splitParamVarMock.callback',
      'sibling',
    ]);

    const realParamSource = [
      "import fs from 'node:fs';",
      'export function splitParamVarReal(file: string, reader: any = fs) {',
      '  var reader: any;',
      "  return reader.readFileSync(file, 'utf8');",
      '}',
      'export function sibling() { return 12; }',
      '',
    ].join('\n');
    const realFnMode = guard(realParamSource, 'src/split-param-var-real.ts', {
      preserveFileTracing: 'function',
    });
    expect(symbols(realFnMode)).toEqual(['sibling']);
    expect(skippedAs(realFnMode)).toEqual({
      splitParamVarReal: 'unsupported_capability:file_tracing',
    });
    expect(
      transform(realParamSource, options('src/split-param-var-real.ts', { preserveFileTracing: 'file' }))
    ).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });
  });

  it('detects conditional and logical process and require receivers while preserving lexical shadows', () => {
    const source = [
      'export function condProcess(choose: boolean, mock: any) {',
      '  return (choose ? process : mock).cwd();',
      '}',
      'export function logicalProcess(choose: boolean) {',
      '  return (choose && process).cwd();',
      '}',
      'export function condRequire(choose: boolean, mock: any) {',
      "  return (choose ? require : mock).resolve('./asset');",
      '}',
      'export function logicalRequire(choose: boolean) {',
      "  return (choose && require).resolve('./asset');",
      '}',
      'export function shadowedCondProcess(choose: boolean, process: any, mock: any) {',
      '  return (choose ? process : mock).cwd();',
      '}',
      'export function shadowedCondRequire(choose: boolean, require: any, mock: any) {',
      "  return (choose ? require : mock).resolve('./asset');",
      '}',
      'export function sibling() { return 13; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/cond-process-require.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['shadowedCondProcess', 'shadowedCondRequire', 'sibling']);
    expect(skippedAs(fnMode)).toEqual({
      condProcess: 'unsupported_capability:file_tracing',
      logicalProcess: 'unsupported_capability:file_tracing',
      condRequire: 'unsupported_capability:file_tracing',
      logicalRequire: 'unsupported_capability:file_tracing',
    });

    for (const snippet of [
      'export function f(c: boolean, m: any) { return (c ? process : m).cwd(); }',
      'export function f(c: boolean) { return (c && process).cwd(); }',
      "export function f(c: boolean, m: any) { return (c ? require : m).resolve('./a'); }",
      "export function f(c: boolean) { return (c && require).resolve('./a'); }",
    ]) {
      expect(
        transform(snippet, options('src/cond-pr-file.ts', { preserveFileTracing: 'file' }))
      ).toMatchObject({
        unchanged: true,
        reason: 'file_tracing',
      });
    }
  });

  it('preserves independent process, require, and module origins across mixed-origin destructuring declarations and assignments', () => {
    const source = [
      "import fs from 'node:fs';",
      'const procOrFs: any = true ? process : fs;',
      'const { cwd: declProcFsCwd } = procOrFs;',
      'export function loadDeclProcFs() { return declProcFsCwd(); }',
      'let assignProcFsCwd: any;',
      '({ cwd: assignProcFsCwd } = procOrFs);',
      'export function loadAssignProcFs() { return assignProcFsCwd(); }',
      'const reqOrFs: any = true ? require : fs;',
      'const { resolve: declReqFsResolve } = reqOrFs;',
      "export function loadDeclReqFs(id: string) { return declReqFsResolve(id); }",
      'let assignReqFsResolve: any;',
      '({ resolve: assignReqFsResolve } = reqOrFs);',
      "export function loadAssignReqFs(id: string) { return assignReqFsResolve(id); }",
      'const procOrReq: any = true ? require : process;',
      'const { resolve: declProcReqResolve, cwd: declProcReqCwd } = procOrReq;',
      "export function loadDeclProcReqResolve(id: string) { return declProcReqResolve(id); }",
      'export function loadDeclProcReqCwd() { return declProcReqCwd(); }',
      'let assignProcReqResolve: any;',
      '({ resolve: assignProcReqResolve } = procOrReq);',
      "export function loadAssignProcReqResolve(id: string) { return assignProcReqResolve(id); }",
      'export function shadowedMixedOrigin(process: any, require: any, fs: any) {',
      '  const { cwd } = true ? process : fs;',
      '  const { resolve } = true ? require : process;',
      "  return `${cwd()}:${resolve('x')}`;",
      '}',
      'export function sibling() { return 14; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/mixed-origin-destructure.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['shadowedMixedOrigin', 'sibling']);
    expect(skippedAs(fnMode)).toEqual({
      loadDeclProcFs: 'unsupported_capability:file_tracing',
      loadAssignProcFs: 'unsupported_capability:file_tracing',
      loadDeclReqFs: 'unsupported_capability:file_tracing',
      loadAssignReqFs: 'unsupported_capability:file_tracing',
      loadDeclProcReqResolve: 'unsupported_capability:file_tracing',
      loadDeclProcReqCwd: 'unsupported_capability:file_tracing',
      loadAssignProcReqResolve: 'unsupported_capability:file_tracing',
    });

    for (const snippet of [
      "import fs from 'node:fs'; const r: any = true ? process : fs; const { cwd } = r; export function f() { return cwd(); }",
      "import fs from 'node:fs'; const r: any = true ? process : fs; let cwd: any; ({ cwd } = r); export function f() { return cwd(); }",
      "import fs from 'node:fs'; const r: any = true ? require : fs; const { resolve } = r; export function f(id: string) { return resolve(id); }",
      "import fs from 'node:fs'; const r: any = true ? require : fs; let resolve: any; ({ resolve } = r); export function f(id: string) { return resolve(id); }",
      "const r: any = true ? require : process; const { resolve } = r; export function f(id: string) { return resolve(id); }",
      "const r: any = true ? require : process; let resolve: any; ({ resolve } = r); export function f(id: string) { return resolve(id); }",
    ]) {
      expect(
        transform(snippet, options('src/mixed-origin-file.ts', { preserveFileTracing: 'file' }))
      ).toMatchObject({
        unchanged: true,
        reason: 'file_tracing',
      });
    }
  });

  it('conservatively skips all named functions when fixed-point alias propagation exhausts MAX_FIXPOINT_PASSES', () => {
    const count = 1025;
    const decls = Array.from({ length: count }, (_, i) => `a${i}: any`).join(', ');
    const shifts = Array.from({ length: count - 1 }, (_, i) => `a${i} = a${i + 1};`).join(' ');
    const source = [
      "import fs from 'node:fs';",
      `let ${decls};`,
      `export function setup() { ${shifts} a${count - 1} = fs; }`,
      `export function loadExhausted(file: string) { return a0.readFileSync(file, 'utf8'); }`,
      'export function exhaustedSibling() { return 15; }',
      '',
    ].join('\n');

    const fnMode = guard(source, 'src/budget-exhausted.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual([]);
    expect(skippedAs(fnMode)).toEqual({
      setup: 'unsupported_capability:file_tracing',
      loadExhausted: 'unsupported_capability:file_tracing',
      exhaustedSibling: 'unsupported_capability:file_tracing',
    });

    expect(
      transform(source, options('src/budget-exhausted.ts', { preserveFileTracing: 'file' }))
    ).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });

    const offMode = guard(source, 'src/budget-exhausted.ts', { preserveFileTracing: false });
    expect(symbols(offMode)).toEqual(['setup', 'loadExhausted', 'exhaustedSibling']);
    expect(skippedAs(offMode)).toEqual({});
  });

  it('repeats only the steps that can still change while the alias graph settles', () => {
    // Each pass carries `process` one name further, against the order of the statements.
    const measure = (count: number): { calls: number; exhausted: boolean; first: number } => {
      const shifts = Array.from({ length: count }, (_, i) => `a${i} = a${i + 1};`).join(' ');
      const names = Array.from({ length: count + 1 }, (_, i) => `a${i}`);
      const ast = parse(`let ${names.join(', ')}; ${shifts} a${count} = process;`, { sourceType: 'module' });
      const stats = { classifyCalls: 0 };
      const table = analyzeFileTracingScopes(ast.program, new Set(names), () => true, stats);
      return { calls: stats.classifyCalls, exhausted: table.exhausted, first: table.program.get('a0')! };
    };
    const settled = measure(1022);
    expect(settled).toMatchObject({ exhausted: false, first: measure(1).first });
    expect(settled.first).not.toBe(0);
    expect(settled.calls).toBeLessThan(1022 * 5);
    expect(measure(1024)).toMatchObject({ exhausted: true });
  });

  it('finds a traced API however its module or name is spelled', () => {
    for (const body of [
      String.raw`return globalThis['pro\u0063ess'].cwd();`,
      String.raw`return pro\u0063ess.cwd();`,
      String.raw`return require('f\s').readFileSync('a');`,
      'const { readFileSync } = require(`fs`); return readFileSync("a");',
      'const env = process; return env.cwd();',
      'return [process.env.HOME, process.cwd()];',
      'return __dirname;',
    ]) {
      const result = guard(`export function f() { ${body} }\nexport function g() { return process.env.HOME; }\n`, 'src/spelled.ts', {
        preserveFileTracing: 'function',
      });
      expect(symbols(result), body).toEqual(['g']);
      expect(skippedAs(result), body).toEqual({ f: 'unsupported_capability:file_tracing' });
    }
  });

  it('ignores noncomputed property keys in assignment loop patterns while still checking computed keys and defaults', () => {
    const pureSource = [
      "import { readFileSync } from 'node:fs';",
      'export function sumLoopPattern(items: Array<{ readFileSync: number }>) {',
      '  let value = 0;',
      '  for ({ readFileSync: value } of items) {}',
      '  return value;',
      '}',
      'export function sibling() { return 16; }',
      '',
    ].join('\n');
    const fnMode = guard(pureSource, 'src/loop-pattern-key.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['sumLoopPattern', 'sibling']);
    expect(skippedAs(fnMode)).toEqual({});
    const fileMode = guard(pureSource, 'src/loop-pattern-key.ts', { preserveFileTracing: 'file' });
    expect(symbols(fileMode)).toEqual(['sumLoopPattern', 'sibling']);

    const defaultSource = [
      "import { readFileSync } from 'node:fs';",
      'export function loopPatternDefault(items: Array<{ x?: any }>, file: string) {',
      '  let value: any;',
      "  for ({ x: value = readFileSync(file, 'utf8') } of items) {}",
      '  return value;',
      '}',
      'export function sibling() { return 17; }',
      '',
    ].join('\n');
    const defFnMode = guard(defaultSource, 'src/loop-pattern-default.ts', {
      preserveFileTracing: 'function',
    });
    expect(symbols(defFnMode)).toEqual(['sibling']);
    expect(skippedAs(defFnMode)).toEqual({
      loopPatternDefault: 'unsupported_capability:file_tracing',
    });
    expect(
      transform(defaultSource, options('src/loop-pattern-default.ts', { preserveFileTracing: 'file' }))
    ).toMatchObject({
      unchanged: true,
      reason: 'file_tracing',
    });
  });

  it('keeps named class declarations bound to their immutable internal self-name when reassigned externally', () => {
    const source = [
      "import fs from 'node:fs';",
      'class C {',
      "  static readFileSync() { return 'mock'; }",
      '  run() { return C.readFileSync(); }',
      '}',
      'const Original = C;',
      'C = fs;',
      'export function runOriginal() { return new Original().run(); }',
      'export function sibling() { return 18; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/class-decl-self.js', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['C.readFileSync', 'C.prototype.run', 'runOriginal', 'sibling']);
    expect(skippedAs(fnMode)).toEqual({});
    const fileMode = guard(source, 'src/class-decl-self.js', { preserveFileTracing: 'file' });
    expect(symbols(fileMode)).toEqual(['C.readFileSync', 'C.prototype.run', 'runOriginal', 'sibling']);
  });

  it('unwraps TypeScript casts on globalThis.process receivers directly and through aliases while preserving shadows', () => {
    const source = [
      'export function wrappedDirect() {',
      '  return (globalThis as any).process.cwd();',
      '}',
      'export function wrappedAlias() {',
      '  const proc = (globalThis as any).process;',
      '  return proc.cwd();',
      '}',
      'export function shadowedWrappedGlobalThis(globalThis: any) {',
      '  return (globalThis as any).process.cwd();',
      '}',
      'export function sibling() { return 19; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/wrapped-globalthis.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['shadowedWrappedGlobalThis', 'sibling']);
    expect(skippedAs(fnMode)).toEqual({
      wrappedDirect: 'unsupported_capability:file_tracing',
      wrappedAlias: 'unsupported_capability:file_tracing',
    });

    for (const snippet of [
      'export function wrappedDirect() { return (globalThis as any).process.cwd(); }',
      'export function wrappedAlias() { const proc = (globalThis as any).process; return proc.cwd(); }',
    ]) {
      expect(
        transform(snippet, options('src/wrapped-globalthis-file.ts', { preserveFileTracing: 'file' }))
      ).toMatchObject({
        unchanged: true,
        reason: 'file_tracing',
      });
    }

    const shadowOnly = [
      'export function shadowedWrappedGlobalThis(globalThis: any) {',
      '  return (globalThis as any).process.cwd();',
      '}',
      '',
    ].join('\n');
    expect(symbols(guard(shadowOnly, 'src/wrapped-globalthis-shadow.ts', { preserveFileTracing: 'file' }))).toEqual([
      'shadowedWrappedGlobalThis',
    ]);
  });

  it('tracks imported and required node:process bindings across default, namespace, named, aliased, and destructured forms while preserving shadows', () => {
    const source = [
      "import process from 'node:process';",
      "import * as procNs from 'node:process';",
      "import { cwd as namedCwd } from 'node:process';",
      "import type { ProcessEnv } from 'node:process';",
      'const procAlias = process;',
      'const { cwd: destructuredCwd } = procNs;',
      'export function fromDefault() { return process.cwd(); }',
      'export function fromNamespace() { return procNs.cwd(); }',
      'export function fromNamespaceDefault() { return procNs.default.cwd(); }',
      'export function fromNamed() { return namedCwd(); }',
      'export function fromAlias() { return procAlias.cwd(); }',
      'export function fromDestructured() { return destructuredCwd(); }',
      "export function fromRequire() { const p = require('node:process'); return p.cwd(); }",
      "export function fromRequireDestructured() { const { cwd } = require('node:process'); return cwd(); }",
      'export function shadowedDefault(process: { cwd(): string }) { return process.cwd(); }',
      'export function shadowedNamed(namedCwd: () => string) { return namedCwd(); }',
      'export function typeOnlyControl(env: ProcessEnv) { return Object.keys(env).length; }',
      'export function sibling() { return 20; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/process-imports.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual([
      'shadowedDefault',
      'shadowedNamed',
      'typeOnlyControl',
      'sibling',
    ]);
    expect(skippedAs(fnMode)).toEqual({
      fromDefault: 'unsupported_capability:file_tracing',
      fromNamespace: 'unsupported_capability:file_tracing',
      fromNamespaceDefault: 'unsupported_capability:file_tracing',
      fromNamed: 'unsupported_capability:file_tracing',
      fromAlias: 'unsupported_capability:file_tracing',
      fromDestructured: 'unsupported_capability:file_tracing',
      fromRequire: 'unsupported_capability:file_tracing',
      fromRequireDestructured: 'unsupported_capability:file_tracing',
    });

    for (const snippet of [
      "import process from 'node:process'; export function dir() { return process.cwd(); }",
      "import * as procNs from 'node:process'; export function dir() { return procNs.cwd(); }",
      "import { cwd } from 'node:process'; export function dir() { return cwd(); }",
      "export function dir() { const p = require('node:process'); return p.cwd(); }",
    ]) {
      expect(
        transform(snippet, options('src/process-import-file.ts', { preserveFileTracing: 'file' }))
      ).toMatchObject({
        unchanged: true,
        reason: 'file_tracing',
      });
    }

    const shadowOnly = [
      "import process from 'node:process';",
      "import type { ProcessEnv } from 'node:process';",
      'export function shadowed(process: { cwd(): string }, env: ProcessEnv) {',
      '  void env;',
      '  return process.cwd();',
      '}',
      '',
    ].join('\n');
    expect(symbols(guard(shadowOnly, 'src/process-import-shadow.ts', { preserveFileTracing: 'file' }))).toEqual([
      'shadowed',
    ]);
  });

  it('tracks createRequire calls invoked through sequence expressions while preserving lexical shadows', () => {
    const source = [
      "import * as mod from 'node:module';",
      'export function resolveSeq(baseFile: string, target: string) {',
      '  const req = (0, mod.createRequire)(baseFile);',
      '  return req.resolve(target);',
      '}',
      'export function resolveSeqDirect(baseFile: string, target: string) {',
      '  return (0, mod.createRequire)(baseFile).resolve(target);',
      '}',
      'export function shadowedSeqCreateRequire(mod: any, baseFile: string, target: string) {',
      '  const req = (0, mod.createRequire)(baseFile);',
      '  return req.resolve(target);',
      '}',
      'export function sibling() { return 21; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/seq-create-require.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['shadowedSeqCreateRequire', 'sibling']);
    expect(skippedAs(fnMode)).toEqual({
      resolveSeq: 'unsupported_capability:file_tracing',
      resolveSeqDirect: 'unsupported_capability:file_tracing',
    });

    for (const snippet of [
      "import * as mod from 'node:module'; export function r(b: string, t: string) { const req = (0, mod.createRequire)(b); return req.resolve(t); }",
      "import * as mod from 'node:module'; export function r(b: string, t: string) { return (0, mod.createRequire)(b).resolve(t); }",
    ]) {
      expect(
        transform(snippet, options('src/seq-create-require-file.ts', { preserveFileTracing: 'file' }))
      ).toMatchObject({
        unchanged: true,
        reason: 'file_tracing',
      });
    }
  });

  it('classifies deeply nested call chains in strictly linear time without exponential blowup', () => {
    const measure = (depth: number): number => {
      const chain = `factory${'()'.repeat(depth)}`;
      const src = `const factory: any = () => factory;\nexport function run() { const out = ${chain}; return out === factory; }\n`;
      const ast = parse(src, { sourceType: 'module', plugins: ['typescript'] });
      const stats = { classifyCalls: 0 };
      analyzeFileTracingScopes(ast.program, new Set(['factory', 'run']), () => true, stats);
      return stats.classifyCalls;
    };

    const c10 = measure(10);
    const c20 = measure(20);
    const c40 = measure(40);
    const c80 = measure(80);
    expect(c20 - c10).toBe(10);
    expect(c40 - c20).toBe(20);
    expect(c80 - c40).toBe(40);

    // Transform an 80-deep self-returning factory cleanly in both preservation modes.
    const deepSource = [
      'const factory: any = () => factory;',
      `export function runDeep() { const out = factory${'()'.repeat(80)}; return out === factory; }`,
      'export function sibling() { return 22; }',
      '',
    ].join('\n');
    expect(symbols(guard(deepSource, 'src/deep-factory.ts', { preserveFileTracing: 'function' }))).toEqual([
      'factory',
      'runDeep',
      'sibling',
    ]);
    expect(symbols(guard(deepSource, 'src/deep-factory.ts', { preserveFileTracing: 'file' }))).toEqual([
      'factory',
      'runDeep',
      'sibling',
    ]);
  });

  it('propagates default provenance inside rest-parameter patterns while preserving lexical shadows', () => {
    const source = [
      'export function restDefault(...[p = process]: any[]) {',
      '  return p.cwd();',
      '}',
      'export function restDestructured(...[{ cwd } = process]: any[]) {',
      '  return cwd();',
      '}',
      'export function restShadowed(process: { cwd(): string }, ...[p = process]: any[]) {',
      '  return p.cwd();',
      '}',
      'export function sibling() { return 23; }',
      '',
    ].join('\n');
    const fnMode = guard(source, 'src/rest-param-default.ts', { preserveFileTracing: 'function' });
    expect(symbols(fnMode)).toEqual(['restShadowed', 'sibling']);
    expect(skippedAs(fnMode)).toEqual({
      restDefault: 'unsupported_capability:file_tracing',
      restDestructured: 'unsupported_capability:file_tracing',
    });

    for (const snippet of [
      'export function f(...[p = process]: any[]) { return p.cwd(); }',
      'export function f(...[{ cwd } = process]: any[]) { return cwd(); }',
    ]) {
      expect(
        transform(snippet, options('src/rest-param-file.ts', { preserveFileTracing: 'file' }))
      ).toMatchObject({
        unchanged: true,
        reason: 'file_tracing',
      });
    }

    const shadowOnly = [
      'export function restShadowed(process: { cwd(): string }, ...[p = process]: any[]) {',
      '  return p.cwd();',
      '}',
      '',
    ].join('\n');
    expect(symbols(guard(shadowOnly, 'src/rest-param-shadow.ts', { preserveFileTracing: 'file' }))).toEqual([
      'restShadowed',
    ]);
  });
});

describe('/* struct-observations:ignore */ pragma', () => {
  it.each([
    [
      'before imports',
      "/* struct-observations:ignore */\nimport { x } from './x';\nexport function a() { return x; }\nexport function b() { return 2; }\n",
    ],
    [
      'at top of file with a blank line before the first function',
      '/* struct-observations:ignore */\n\nexport function a() { return 1; }\nexport function b() { return 2; }\n',
    ],
    [
      "before 'use server' directive",
      "/* struct-observations:ignore */\n'use server';\nexport async function a() { return 1; }\nexport async function b() { return 2; }\n",
    ],
    [
      "after 'use server' directive with blank line",
      "'use server';\n/* struct-observations:ignore */\n\nexport async function a() { return 1; }\nexport async function b() { return 2; }\n",
    ],
    [
      'before a non-function top-level statement',
      "/* struct-observations:ignore */\nconst DIR = 'templates';\nexport function a() { return DIR; }\nexport function b() { return 2; }\n",
    ],
  ])('leaves the whole file unchanged when file-level pragma sits %s', (_name, source) => {
    expect(transform(source, options('src/ignored.ts'))).toEqual({
      unchanged: true,
      reason: 'ignored',
    });
  });

  it('skips only the annotated function at function level across declaration forms', () => {
    const source = [
      "import { x } from './x';",
      '',
      '/* struct-observations:ignore */',
      'export function customPathHelper() {',
      '  function nestedInsideIgnored() { return "templates"; }',
      '  return nestedInsideIgnored();',
      '}',
      '',
      'export function observedSibling() { return x; }',
      '',
      '/* struct-observations:ignore */',
      'export const arrowHelper = () => "data";',
      '',
      'export const inlineIgnored = /* struct-observations:ignore */ () => "inline";',
      '',
      'export class Paths {',
      '  /* struct-observations:ignore */',
      '  dir() { return "dir"; }',
      '  observedMethod() { return 1; }',
      '}',
      '',
      'export const obj = {',
      '  /* struct-observations:ignore */',
      '  method() { return "m"; },',
      '  /* struct-observations:ignore */',
      '  prop: () => "p",',
      '  kept() { return 2; },',
      '};',
      '',
      'export function stringNotAPragma() {',
      '  return "/* struct-observations:ignore */";',
      '}',
      '',
    ].join('\n');

    const result = guard(source, 'src/helpers.ts');
    expect(symbols(result)).toEqual([
      'observedSibling',
      'Paths.prototype.observedMethod',
      'obj.kept',
      'stringNotAPragma',
    ]);
    expect(skippedAs(result)).toEqual({
      customPathHelper: 'unsupported_capability:ignored',
      arrowHelper: 'unsupported_capability:ignored',
      inlineIgnored: 'unsupported_capability:ignored',
      'Paths.prototype.dir': 'unsupported_capability:ignored',
      'obj.method': 'unsupported_capability:ignored',
      'obj.prop': 'unsupported_capability:ignored',
    });
  });

  it('treats a pragma directly above the first function (no blank line, no imports) as function-level', () => {
    const source = [
      '/* struct-observations:ignore */',
      'export function helper() { return "templates"; }',
      'export function handler() { return helper(); }',
      '',
    ].join('\n');
    const result = guard(source, 'src/top-fn.ts');
    expect(symbols(result)).toEqual(['handler']);
    expect(skippedAs(result)).toEqual({
      helper: 'unsupported_capability:ignored',
    });
  });

  it('leaves descendants of ignored classes, constructors, accessors, and class-field functions unguarded while preserving unannotated exclusions', () => {
    const source = [
      '/* struct-observations:ignore */',
      'export class IgnoredAll {',
      '  constructor() {',
      '    function ctorHelper() { return "data"; }',
      '    ctorHelper();',
      '  }',
      '  get val() {',
      '    function getterHelper() { return 1; }',
      '    return getterHelper();',
      '  }',
      '  set val(_v: number) {',
      '    function setterHelper() { return 2; }',
      '    setterHelper();',
      '  }',
      '  field = () => {',
      '    function fieldHelper() { return 3; }',
      '    return fieldHelper();',
      '  };',
      '  method() {',
      '    function methodHelper() { return 4; }',
      '    return methodHelper();',
      '  }',
      '}',
      '',
      'export class Mixed {',
      '  /* struct-observations:ignore */',
      '  constructor() {',
      '    function ignoredCtorHelper() { return 1; }',
      '    ignoredCtorHelper();',
      '  }',
      '  /* struct-observations:ignore */',
      '  get ignoredGet() {',
      '    function ignoredGetHelper() { return 2; }',
      '    return ignoredGetHelper();',
      '  }',
      '  /* struct-observations:ignore */',
      '  ignoredField = () => {',
      '    function ignoredFieldHelper() { return 3; }',
      '    return ignoredFieldHelper();',
      '  };',
      '  get observedGet() {',
      '    function observedGetHelper() { return 4; }',
      '    return observedGetHelper();',
      '  }',
      '  kept() { return 5; }',
      '}',
      '',
      'export const obj = {',
      '  /* struct-observations:ignore */',
      '  get g() {',
      '    function objGetHelper() { return 6; }',
      '    return objGetHelper();',
      '  },',
      '  kept() { return 7; },',
      '};',
      '',
    ].join('\n');

    const result = guard(source, 'src/ignored-subtrees.ts');
    expect(symbols(result)).toEqual([
      'Mixed.prototype.observedGet.observedGetHelper',
      'Mixed.prototype.kept',
      'obj.kept',
    ]);
    expect(skippedAs(result)).toEqual({
      'IgnoredAll.prototype.constructor': 'unsupported_capability:constructor',
      'IgnoredAll.prototype.val': 'unsupported_capability:accessor',
      'IgnoredAll.prototype.field': 'unsupported_capability:class_field',
      'IgnoredAll.prototype.method': 'unsupported_capability:ignored',
      'Mixed.prototype.constructor': 'unsupported_capability:constructor',
      'Mixed.prototype.ignoredGet': 'unsupported_capability:accessor',
      'Mixed.prototype.ignoredField': 'unsupported_capability:class_field',
      'Mixed.prototype.observedGet': 'unsupported_capability:accessor',
      'obj.g': 'unsupported_capability:accessor',
    });
  });

  it('propagates ignore state through destructuring patterns, superclass expressions, and object spreads', () => {
    const source = [
      "import { mixin } from './mixin';",
      '',
      '/* struct-observations:ignore */',
      "export const { handler = () => 'templates' } = {} as { handler?: () => string };",
      '',
      "export const { keptDefault = () => 'kept' } = {} as { keptDefault?: () => string };",
      '',
      'export function outer() {',
      '  /* struct-observations:ignore */',
      "  class C extends mixin({ helper() { return 'data'; } }) {}",
      '  return C;',
      '}',
      '',
      'export function withSpread() {',
      '  /* struct-observations:ignore */',
      "  const spreadObj = { ...({ spreadHelper() { return 'data'; } }) };",
      '  return spreadObj;',
      '}',
      '',
      'export function sibling() { return 1; }',
      '',
    ].join('\n');

    const result = guard(source, 'src/ignore-propagation.ts');
    expect(symbols(result)).toEqual(['keptDefault', 'outer', 'withSpread', 'sibling']);
    expect(skippedAs(result)).toEqual({
      handler: 'unsupported_capability:ignored',
      'outer.helper': 'unsupported_capability:ignored',
      'withSpread.spreadHelper': 'unsupported_capability:ignored',
    });
  });

  it('propagates ignore state through exported TypeScript namespaces and dotted namespaces', () => {
    const source = [
      "import { x } from './x';",
      '',
      '/* struct-observations:ignore */',
      'export namespace Helpers {',
      "  export function dir() { return 'data'; }",
      '}',
      '',
      '/* struct-observations:ignore */',
      'export namespace Outer.Inner {',
      "  export function leaf() { return 'leaf'; }",
      '}',
      '',
      'export namespace Observed {',
      '  export function keep() { return x; }',
      '}',
      '',
      'export function sibling() { return 1; }',
      '',
    ].join('\n');

    const result = guard(source, 'src/ignored-namespace.ts');
    expect(symbols(result)).toEqual(['Observed.keep', 'sibling']);
    expect(skippedAs(result)).toEqual({
      'Helpers.dir': 'unsupported_capability:ignored',
      'Outer.Inner.leaf': 'unsupported_capability:ignored',
    });
  });
});
