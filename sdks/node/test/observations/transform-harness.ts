/**
 * Test harness for the guard transform: a fake guard runtime on the global
 * symbol, and a way to run a source file (original or transformed) as CommonJS.
 */
import * as vm from 'node:vm';

import ts from 'typescript';
import { expect } from 'vitest';

import {
  RUNTIME_SYMBOL_KEY,
  transform,
  type GuardSite,
  type SkippedFunction,
  type TransformOptions,
  type TransformResult,
} from '../../src/observations/transform/index.js';

export const RUNTIME_KEY = Symbol.for(RUNTIME_SYMBOL_KEY);

export interface Call {
  type: 'enter' | 'exit';
  symbol: string;
  token: number;
  thisValue?: unknown;
  args?: unknown[];
  kind?: number;
  value?: unknown;
}

export interface ModuleRegistration {
  moduleId: string;
  file: string;
  sites: GuardSite[];
  skipped: SkippedFunction[];
}

export interface FakeRuntimeOptions {
  /** Which symbols get a nonzero slot. Default: all. */
  bind?: (symbol: string) => boolean;
  enterThrows?: boolean;
  exitThrows?: boolean;
  /** Replace what `module()` returns, to test hostile runtimes. */
  moduleResult?: () => unknown;
}

export interface FakeRuntime {
  calls: Call[];
  modules: ModuleRegistration[];
}

export function installRuntime(options: FakeRuntimeOptions = {}): FakeRuntime {
  const calls: Call[] = [];
  const modules: ModuleRegistration[] = [];
  let next = 0;
  const runtime = {
    module(moduleId: string, file: string, sites: GuardSite[], skipped: SkippedFunction[]) {
      modules.push({ moduleId, file, sites, skipped });
      if (options.moduleResult) return options.moduleResult();
      const bind = options.bind ?? (() => true);
      const symbols = new Map<number, string>();
      return {
        slots: sites.map((site) => (bind(site.symbol) ? 1 : 0)),
        enter(slot: number, thisValue: unknown, args: unknown[]) {
          if (options.enterThrows) throw new Error('enter fault');
          const token = ++next;
          symbols.set(token, sites[slot]!.symbol);
          calls.push({ type: 'enter', symbol: sites[slot]!.symbol, token, thisValue, args });
          return token;
        },
        exit(token: number, kind: number, value: unknown) {
          calls.push({ type: 'exit', symbol: symbols.get(token) ?? '?', token, kind, value });
          if (options.exitThrows) throw new Error('exit fault');
        },
      };
    },
  };
  (globalThis as Record<symbol, unknown>)[RUNTIME_KEY] = runtime;
  return { calls, modules };
}

export function removeRuntime(): void {
  delete (globalThis as Record<symbol, unknown>)[RUNTIME_KEY];
}

/** Starts a runtime after modules loaded: it takes over the records in the lazy registry. */
export function startRuntime(): FakeRuntime {
  const global = globalThis as Record<symbol, any>;
  const records = global[RUNTIME_KEY].modules.map((ref: WeakRef<any>) => ref.deref());
  const runtime = installRuntime();
  for (const record of records) {
    const { id, file, sites, skipped } = record;
    const { slots, ...ends } = global[RUNTIME_KEY].module(id, file, sites, skipped);
    record.slots.splice(0, slots.length, ...slots);
    Object.assign(record, ends);
  }
  return runtime;
}

export function options(filename: string, extra: Partial<TransformOptions> = {}): TransformOptions {
  return { filename, packageName: '@acme/agent', pathInPackage: filename, ...extra };
}

export function guard(
  source: string,
  filename = 'src/mod.ts',
  extra: Partial<TransformOptions> = {}
): TransformResult {
  const result = transform(source, options(filename, extra));
  if ('unchanged' in result) {
    throw new Error(`expected a transform, got ${result.reason}: ${result.detail ?? ''}`);
  }
  expect(result.code.split('\n').length).toBe(source.split('\n').length);
  return result;
}

const fakeReact = {
  createElement: (tag: unknown, props: unknown, ...children: unknown[]) => ({
    tag,
    props,
    children,
  }),
};

/** Compiles TypeScript/ESM syntax to CommonJS and runs it in this realm. */
export function evaluate(code: string, filename: string): Record<string, any> {
  const output = ts.transpileModule(code, {
    fileName: filename,
    reportDiagnostics: false,
    compilerOptions: {
      module: ts.ModuleKind.CommonJS,
      target: ts.ScriptTarget.ES2022,
      jsx: ts.JsxEmit.React,
      esModuleInterop: true,
      allowJs: true,
      experimentalDecorators: true,
    },
  }).outputText;
  const wrapper = vm.runInThisContext(
    `(function (exports, require, module, React) {${output}\n})`,
    { filename }
  ) as (exports: unknown, require: unknown, module: unknown, react: unknown) => void;
  const module = { exports: {} as Record<string, any> };
  const require = (id: string): unknown => {
    throw new Error(`unexpected require ${id}`);
  };
  wrapper(module.exports, require, module, fakeReact);
  return module.exports;
}

/**
 * Runs plain CommonJS JavaScript as is, with no compiler in between, so its own
 * directive prologue decides strict mode. A hashbang line is blanked, as Node does.
 */
export function evaluateScript(code: string, filename: string): Record<string, any> {
  const body = code.startsWith('#!') ? code.replace(/^#![^\n]*/, '') : code;
  const wrapper = vm.runInThisContext(`(function (exports, require, module) {${body}\n})`, {
    filename,
  }) as (exports: unknown, require: unknown, module: unknown) => void;
  const module = { exports: {} as Record<string, any> };
  wrapper(module.exports, undefined, module);
  return module.exports;
}

/** Transforms and runs a module. */
export function run(source: string, filename = 'src/mod.ts'): Record<string, any> {
  return evaluate(guard(source, filename).code, filename);
}

/** Enter/exit pairs: every enter has exactly one exit with the same token. */
export function endings(calls: Call[]): { symbol: string; kind: number; value: unknown }[] {
  const enters = calls.filter((c) => c.type === 'enter');
  const exits = calls.filter((c) => c.type === 'exit');
  for (const enter of enters) {
    expect(exits.filter((exit) => exit.token === enter.token)).toHaveLength(1);
  }
  expect(exits).toHaveLength(enters.length);
  return exits.map((exit) => ({ symbol: exit.symbol, kind: exit.kind!, value: exit.value }));
}

export async function settle<T>(
  fn: () => T | Promise<T>
): Promise<{ ok: true; value: T } | { ok: false; error: unknown }> {
  try {
    return { ok: true, value: await fn() };
  } catch (error) {
    return { ok: false, error };
  }
}

/** An app with its own `JSON` and `parse`, names the guards' header uses too, and a `count_`. */
export const OWN_NAMES = [
  "export function box() { return { JSON: 1, 'parse': 2, count_: 3 }; }",
  "export const sum = (b: ReturnType<typeof box>) => b.JSON + b['parse'] + b.count_;",
  '',
].join('\n');

/** A build option that asks to shorten those names and the ones guards use. */
export const SHORTENED =
  /^(?:JSON|parse|module|modules|enter|exit|sites|slots|skipped|id|v|symbol|kind|params|line|column)$|_$/;

/**
 * Checks a build of `OWN_NAMES` that shortens `SHORTENED`, with a runtime already running and with
 * one started later: `count_` alone is shortened, and each call is recorded.
 */
export function expectOwnNames(code: string): void {
  for (const running of [true, false]) {
    const early = running ? installRuntime() : null;
    const m = evaluate(code, 'out.js');
    const { calls } = early ?? startRuntime();
    removeRuntime();
    const box = m.box();
    expect(m.sum(box)).toBe(6);
    expect(Object.keys(box)).toEqual(['JSON', 'parse', expect.not.stringMatching('count_')]);
    expect(endings(calls)).toEqual([
      { symbol: 'box', kind: 0, value: box },
      { symbol: 'sum', kind: 0, value: 6 },
    ]);
  }
}

/** A class assigned to module.exports whose superclass expression exports a class as Worker. */
export const SUPERCLASS_COLLISION = [
  "'use strict';",
  "module.exports = class Worker extends (exports.Worker = class { run() { return 'base'; } }) {",
  '  run() { return `exported ${super.run()}`; }',
  '};',
  '',
].join('\n');

/** An internal class and a different class assigned to module.exports, both named Worker. */
export const WORKER_COLLISION = [
  "'use strict';",
  'class Worker {',
  '  run() { return "internal"; }',
  '}',
  'module.exports = class Worker {',
  '  run() { return "exported"; }',
  '};',
  'module.exports.callInternal = () => new Worker().run();',
  '',
].join('\n');
