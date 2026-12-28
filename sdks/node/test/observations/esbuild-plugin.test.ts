import { spawnSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import * as path from 'node:path';
import { pathToFileURL } from 'node:url';

import { build, type BuildOptions, type PluginBuild } from 'esbuild';
import { parse } from '@babel/parser';
import ts from 'typescript';
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import {
  GUARD_PROPERTIES,
  esbuildPlan,
  esbuildRefusal,
  outputModuleFormat,
  structObservations,
  type EsbuildOnLoadResultLike,
  type EsbuildPluginBuildLike,
} from '../../src/observations/esbuild.js';
import { createLoadHook } from '../../src/observations/load-hook.js';
import {
  GUARD_MARKER,
  clearPackageCache,
  clearUnchangedFiles,
  runObservationsLoader,
  transform,
  unchangedFiles,
} from '../../src/observations/transform/index.js';
import loader from '../../src/observations/transform/webpack-loader.js';
import { OWN_NAMES, SHORTENED, expectOwnNames } from './transform-harness.js';

const root = realpathSync(mkdtempSync(path.join(tmpdir(), 'struct-obs-esbuild-')));
const app = path.join(root, 'app');

function write(file: string, text: string): string {
  const full = path.join(root, file);
  mkdirSync(path.dirname(full), { recursive: true });
  writeFileSync(full, text);
  return full;
}

write('app/package.json', JSON.stringify({ name: '@acme/app', private: true }));
const moduleApp = path.join(root, 'module-app');
write('module-app/package.json', JSON.stringify({ name: '@acme/module-app', type: 'module' }));
const MATH = 'export function add(a: number, b: number): number {\n  return a + b;\n}\n';
const mathFile = write('app/src/math.ts', MATH);
write(
  'app/src/fail.ts',
  'export function fail(n: number): never {\n  throw new Error("fail " + n);\n}\n'
);
write('app/src/plain.mjs', 'export function twice(n) {\n  return n * 2;\n}\n');
write(
  'app/src/legacy.cjs',
  'function legacy(name) {\n  return "hello " + name;\n}\nmodule.exports = { legacy };\n'
);
write('app/node_modules/dep/package.json', JSON.stringify({ name: 'dep', main: 'index.js' }));
write('app/node_modules/dep/index.js', 'export function depFn(n) {\n  return n - 1;\n}\n');
write(
  'app/src/main.ts',
  [
    'import { add } from "./math";',
    'import { fail } from "./fail";',
    'import { twice } from "./plain.mjs";',
    'import { depFn } from "dep";',
    'import legacyModule from "./legacy.cjs";',
    "// esbuild renames each module's guard locals apart (__struct_obs_m2, ...) when it hoists them.",
    'const guarded = (fn: Function) => /__struct_obs_m\\d*\\.enter\\(/.test(String(fn));',
    'let at = "";',
    'try { fail(3); } catch (e) { at = String((e as Error).stack).split("\\n")[1]!.trim(); }',
    'console.log("RESULT " + JSON.stringify({',
    '  values: [add(1, 2), twice(4), depFn(10), legacyModule.legacy("x")],',
    '  guarded: { add: guarded(add), twice: guarded(twice), depFn: guarded(depFn), legacy: guarded(legacyModule.legacy) },',
    '  at,',
    '}));',
    '',
  ].join('\n')
);

afterAll(() => rmSync(root, { recursive: true, force: true }));
beforeEach(() => {
  clearPackageCache();
  clearUnchangedFiles();
  delete process.env.STRUCT_OBSERVATIONS;
});
afterEach(() => {
  vi.restoreAllMocks();
  delete process.env.STRUCT_OBSERVATIONS;
});

const INLINE_MAP = /\n\/\/# sourceMappingURL=data:application\/json;charset=utf-8;base64,\S+\n$/;

/** Options of an ES module bundle Node runs as one (an `.mjs` name). */
const esmBundle = () => ({
  platform: 'node',
  format: 'esm',
  bundle: true,
  absWorkingDir: app,
  outfile: path.join(app, 'dist/out.mjs'),
});

/** The plugin's onLoad callback, captured through a stand-in build object. */
function onLoadFor(initialOptions: EsbuildPluginBuildLike['initialOptions']) {
  let callback:
    | ((args: { path: string; namespace: string }) => EsbuildOnLoadResultLike | undefined)
    | undefined;
  structObservations().setup({
    initialOptions,
    onLoad: (_options, cb) => {
      callback = cb;
    },
  });
  return callback;
}

async function bundle(name: string, options: BuildOptions, plugin = true): Promise<string> {
  const outfile = path.join(app, 'dist', name);
  await build({
    entryPoints: [path.join(app, 'src/main.ts')],
    absWorkingDir: app,
    bundle: true,
    platform: 'node',
    sourcemap: 'inline',
    logLevel: 'silent',
    outfile,
    ...options,
    plugins: plugin ? [structObservations()] : [],
  });
  return outfile;
}

function run(file: string) {
  const child = spawnSync(process.execPath, ['--enable-source-maps', file], {
    cwd: app,
    encoding: 'utf8',
  });
  const line = child.stdout.split('\n').find((text) => text.startsWith('RESULT '));
  expect(child.status, child.stderr).toBe(0);
  return JSON.parse(line!.slice('RESULT '.length)) as {
    values: unknown[];
    guarded: Record<string, boolean>;
    at: string;
  };
}

describe('the esbuild plugin', () => {
  it('produces exactly what the Next.js loader and the load hook produce for the same source', () => {
    const onLoad = onLoadFor(esmBundle());
    const result = onLoad!({ path: mathFile, namespace: 'file' })!;
    expect(result.loader).toBe('ts');
    expect(result.contents).toMatch(INLINE_MAP);
    const code = result.contents.replace(INLINE_MAP, '');
    expect(code.startsWith(GUARD_MARKER)).toBe(true);
    expect(code).toContain('"@acme/app/src/math.ts"');

    const direct = runObservationsLoader({
      resourcePath: mathFile,
      rootContext: app,
      options: {},
      source: MATH,
    });
    expect(code).toBe(direct!.code);

    let fromWebpack: string | undefined;
    loader.call(
      {
        resourcePath: mathFile,
        rootContext: app,
        getOptions: () => ({}),
        callback: (_error, content) => {
          fromWebpack = String(content);
        },
      },
      MATH
    );
    expect(code).toBe(fromWebpack);

    // The load hook sees the same text as JavaScript; its guard is the same.
    const jsFile = path.join(app, 'src/plain.mjs');
    const jsSource = readFileSync(jsFile, 'utf8');
    const plugin = onLoad!({ path: jsFile, namespace: 'file' })!.contents.replace(INLINE_MAP, '');
    const hooked = createLoadHook({ rootDir: app })(
      pathToFileURL(jsFile).href,
      { format: 'module' },
      () => ({ format: 'module', source: jsSource })
    ).source as string;
    expect(plugin).toContain('file: "src/plain.mjs"');
    expect(hooked.replace(/\/\/# sourceMappingURL=data:\S+\n$/, '')).toBe(
      plugin.replace('file: "src/plain.mjs"', `file: ${JSON.stringify(realpathSync(jsFile))}`)
    );
  });

  it('keeps the build folder out of the bundle', async () => {
    const outfile = await bundle('paths.mjs', { format: 'esm', sourcemap: false });
    const code = readFileSync(outfile, 'utf8');
    expect(code).toContain('"@acme/app/src/math.ts"');
    expect(code).toContain('file: "src/math.ts"');
    expect(code).not.toContain(app);
  });

  it('leaves dependencies and sloppy files to esbuild', () => {
    const onLoad = onLoadFor(esmBundle());
    expect(
      onLoad!({ path: path.join(app, 'node_modules/dep/index.js'), namespace: 'file' })
    ).toBeUndefined();
    expect(onLoad!({ path: path.join(app, 'src/legacy.cjs'), namespace: 'file' })).toBeUndefined();
  });

  it.each([
    ['ES module output', { format: 'esm', outExtension: undefined }, 'esm.mjs'],
    [
      'CommonJS output with a "use strict" banner',
      { format: 'cjs', banner: { js: '"use strict";' } },
      'strict.cjs',
    ],
  ] as const)(
    'guards first-party code in a bundle with %s and keeps values and stack positions',
    async (_name, options, out) => {
      const plain = run(
        await bundle(
          `plain-${out}`,
          { format: options.format, ...('banner' in options ? { banner: options.banner } : {}) },
          false
        )
      );
      const guarded = run(
        await bundle(out, {
          format: options.format,
          ...('banner' in options ? { banner: options.banner } : {}),
        })
      );
      expect(guarded.values).toEqual(plain.values);
      expect(guarded.values).toEqual([3, 8, 9, 'hello x']);
      expect(guarded.guarded).toEqual({ add: true, twice: true, depFn: false, legacy: false });
      expect(plain.guarded).toEqual({ add: false, twice: false, depFn: false, legacy: false });
      expect(guarded.at).toContain('src/fail.ts:2:');
      expect(guarded.at).toBe(plain.at.replace(`plain-${out}`, out));
      // One module ID per source file, never the bundle's.
      const text = readFileSync(path.join(app, 'dist', out), 'utf8');
      expect(text).toContain('id: "@acme/app/src/math.ts"');
      expect(text).toContain('id: "@acme/app/src/plain.mjs"');
      expect(text).not.toContain(`id: "@acme/app/dist/${out}"`);
    }
  );

  it.each([
    [
      'CommonJS output without a "use strict" banner',
      { platform: 'node', format: 'cjs', bundle: true },
      /format "cjs" output runs in sloppy mode/,
    ],
    [
      'an ES module bundle Node may run as CommonJS',
      { platform: 'node', format: 'esm', bundle: true, absWorkingDir: app, outfile: 'dist/x.js' },
      /Node may run this ES module bundle as CommonJS/,
    ],
    [
      'an ES module bundle whose outfile is .cjs, whatever outExtension says',
      {
        platform: 'node',
        format: 'esm',
        bundle: true,
        outfile: 'dist/x.cjs',
        outExtension: { '.js': '.mjs' },
      },
      /Node may run this ES module bundle as CommonJS/,
    ],
    [
      'an ES module bundle named .js under "type": "module", which a nested package.json can undo',
      {
        platform: 'node',
        format: 'esm',
        bundle: true,
        absWorkingDir: moduleApp,
        outfile: 'dist/x.js',
      },
      /Node may run this ES module bundle as CommonJS/,
    ],
    [
      'unbundled ES module output named .js, which drops each file\'s own "use strict"',
      { platform: 'node', format: 'esm', absWorkingDir: moduleApp, outdir: 'dist' },
      /esbuild drops each file's own "use strict"/,
    ],
    [
      'a banner that is an expression, not a directive',
      { platform: 'node', format: 'cjs', bundle: true, banner: { js: "'use strict' + '';" } },
      /format "cjs" output runs in sloppy mode/,
    ],
    [
      'a directive banner with no semicolon, which the output could continue',
      { platform: 'node', format: 'cjs', bundle: true, banner: { js: "'use strict'" } },
      /format "cjs"/,
    ],
    [
      'an escaped "use strict", which is no directive',
      { platform: 'node', format: 'cjs', bundle: true, banner: { js: '"use\\x20strict";' } },
      /format "cjs"/,
    ],
    [
      'a commented-out directive',
      { platform: 'node', format: 'cjs', bundle: true, banner: { js: '// "use strict";' } },
      /format "cjs"/,
    ],
    [
      'a bundle with no format (CommonJS on Node)',
      { platform: 'node', bundle: true },
      /format "cjs"/,
    ],
    ['IIFE output', { platform: 'node', format: 'iife' }, /format "iife"/],
    [
      'IIFE output, not bundled',
      { platform: 'node', format: 'iife', bundle: false },
      /format "iife"/,
    ],
    ['a browser build', { platform: 'browser', format: 'esm' }, /platform is "browser"/],
    ['the default platform', { format: 'esm' }, /platform is "browser"/],
    ['a neutral build', { platform: 'neutral', format: 'esm' }, /platform is "neutral"/],
  ] as const)('adds nothing to %s and warns once with the reason', (_name, options, reason) => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    expect(onLoadFor(options)).toBeUndefined();
    expect(warn).toHaveBeenCalledTimes(1);
    expect(String(warn.mock.calls[0]![0])).toMatch(reason);
    expect(esbuildRefusal(options)).toMatch(reason);
  });

  it.each([
    [{ platform: 'node', format: 'esm', bundle: true, outfile: 'dist/server.mjs' }],
    [
      {
        platform: 'node',
        format: 'esm',
        bundle: true,
        outdir: 'dist',
        outExtension: { '.js': '.mjs' },
      },
    ],
    [
      {
        platform: 'node',
        format: 'esm',
        bundle: true,
        outfile: 'dist/server.mjs',
        outExtension: { '.js': '.cjs' },
      },
    ],
    [{ platform: 'node', format: 'esm', bundle: true, banner: { js: '"use strict";' } }],
    [{ platform: 'node', format: 'cjs', bundle: true, banner: { js: "'use strict';\n// built" } }],
    [
      {
        platform: 'node',
        format: 'cjs',
        bundle: true,
        banner: { js: "/* built */ 'use strict' ;" },
      },
    ],
    [{ platform: 'node', format: 'iife', banner: { js: '#!/usr/bin/env node\n"use strict";' } }],
    [{ platform: 'node', outdir: 'dist', outExtension: { '.js': '.mjs' } }],
  ])('guards every first-party file for %j', (options) => {
    expect(esbuildPlan(options)).toEqual({ refusal: null });
  });

  it.each([
    [{ platform: 'node', absWorkingDir: app }],
    [{ platform: 'node', format: 'cjs', absWorkingDir: moduleApp, outdir: 'dist' }],
    [
      {
        platform: 'node',
        absWorkingDir: moduleApp,
        outdir: 'dist',
        outExtension: { '.js': '.cjs' },
      },
    ],
  ])(
    'guards only files with their own "use strict" when the output may run as CommonJS: %j',
    (options) => {
      expect(esbuildPlan(options)).toMatchObject({
        refusal: null,
        fileFormat: 'commonjs',
        note: expect.stringMatching(/only files that start with "use strict"/),
      });
    }
  );

  it('takes only an output name as proof of an ES module, outfile first', () => {
    expect(outputModuleFormat({ outfile: 'dist/a.mjs' })).toBe('module');
    expect(outputModuleFormat({ outdir: 'dist', outExtension: { '.js': '.mjs' } })).toBe('module');
    // esbuild writes an outfile under its own name, whatever outExtension says.
    expect(outputModuleFormat({ outfile: 'dist/a.cjs', outExtension: { '.js': '.mjs' } })).toBe(
      'commonjs'
    );
    expect(outputModuleFormat({ outfile: 'dist/a.mjs', outExtension: { '.js': '.cjs' } })).toBe(
      'module'
    );
    // A package.json can say "type": "module" above the output and "commonjs" below it.
    expect(outputModuleFormat({ outdir: 'dist', absWorkingDir: moduleApp })).toBe('commonjs');
    expect(outputModuleFormat({ outfile: 'dist/a.js', absWorkingDir: moduleApp })).toBe('commonjs');
  });

  it('adds nothing with STRUCT_OBSERVATIONS=off at build time', async () => {
    process.env.STRUCT_OBSERVATIONS = 'off';
    expect(onLoadFor(esmBundle())).toBeUndefined();
    const result = run(await bundle('off.mjs', { format: 'esm' }));
    expect(result.guarded).toEqual({ add: false, twice: false, depFn: false, legacy: false });
  });

  it('applies include and exclude globs', () => {
    let callback:
      | ((args: { path: string; namespace: string }) => EsbuildOnLoadResultLike | undefined)
      | undefined;
    structObservations({ exclude: ['src/math.ts'] }).setup({
      initialOptions: esmBundle(),
      onLoad: (_options, cb) => {
        callback = cb;
      },
    });
    expect(callback!({ path: mathFile, namespace: 'file' })).toBeUndefined();
    expect(callback!({ path: path.join(app, 'src/plain.mjs'), namespace: 'file' })).toBeDefined();
  });

  it('never fails the build when reading a file fails', () => {
    const onLoad = onLoadFor(esmBundle());
    expect(onLoad!({ path: path.join(app, 'src/missing.ts'), namespace: 'file' })).toBeUndefined();
  });

  it('leaves a file whose only export is a type unguarded when Node runs its output as CommonJS', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => {});
    // esbuild drops the type export, so the output is a sloppy script: the inserted guard block
    // would separate `helper`'s declaration from its parameter and change the answer.
    const sloppy = write(
      'app/types/only-type.cts',
      [
        'export type T = number;',
        'function f(helper: unknown) {',
        '  function helper() {}',
        '  return arguments[0] === helper;',
        '}',
        'console.log("RESULT " + JSON.stringify({ values: [f(1)], guarded: {}, at: "" }));',
        '',
      ].join('\n')
    );
    const strict = write(
      'app/types/strict.cts',
      [
        '"use strict";',
        'export type T = number;',
        'function g(n: number) {',
        '  return n + 1;',
        '}',
        'console.log("RESULT " + JSON.stringify({ values: [g(1)], guarded: { g: /\\.enter\\(\\d/.test(String(g)) }, at: "" }));',
        '',
      ].join('\n')
    );
    const outputs: Record<string, ReturnType<typeof run>> = {};
    for (const plugin of [false, true]) {
      const outdir = path.join(app, 'dist', plugin ? 'types' : 'types-plain');
      await build({
        entryPoints: [sloppy, strict],
        absWorkingDir: app,
        platform: 'node',
        outdir,
        outExtension: { '.js': '.cjs' },
        logLevel: 'silent',
        plugins: plugin ? [structObservations()] : [],
      });
      outputs[`only-type-${plugin}`] = run(path.join(outdir, 'only-type.cjs'));
      outputs[`strict-${plugin}`] = run(path.join(outdir, 'strict.cjs'));
    }
    expect(outputs['only-type-false']!.values).toEqual([true]);
    expect(outputs['only-type-true']!.values).toEqual([true]);
    expect(readFileSync(path.join(app, 'dist/types/only-type.cjs'), 'utf8')).not.toMatch(
      /\.enter\(/
    );
    expect(outputs['strict-false']).toEqual({ values: [2], guarded: { g: false }, at: '' });
    expect(outputs['strict-true']).toEqual({ values: [2], guarded: { g: true }, at: '' });
  });

  it('adds no guards to a bundle whose banner only looks like "use strict"', async () => {
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    const banner = { js: "'use strict' + '';" };
    const plain = run(await bundle('fake-banner-plain.cjs', { format: 'cjs', banner }, false));
    const guarded = run(await bundle('fake-banner.cjs', { format: 'cjs', banner }));
    expect(guarded).toEqual(plain);
    expect(guarded.guarded).toEqual({ add: false, twice: false, depFn: false, legacy: false });
    expect(String(warn.mock.calls[0]![0])).toMatch(/output runs in sloppy mode/);
  });

  it("parses each file with the grammar esbuild's loader setting gives it", async () => {
    write('app/src/typed.js', 'export function typed(n: number): number {\n  return n + 1;\n}\n');
    write(
      'app/src/view.ts',
      [
        'export const h = (tag: string, _props: unknown, ...children: unknown[]) => ({ tag, children });',
        'export function view(n: number) {',
        '  return <b>{n}</b>;',
        '}',
        '',
      ].join('\n')
    );
    const entry = write(
      'app/src/grammar.ts',
      [
        'import { typed } from "./typed.js";',
        'import { view } from "./view";',
        'const guarded = (fn: Function) => /\\.enter\\(\\d/.test(String(fn));',
        'console.log("RESULT " + JSON.stringify({ values: [typed(1), view(2)], guarded: { typed: guarded(typed), view: guarded(view) }, at: "" }));',
        '',
      ].join('\n')
    );
    const outputs: Array<ReturnType<typeof run>> = [];
    let text = '';
    for (const plugin of [false, true]) {
      const outfile = path.join(app, 'dist', plugin ? 'grammar.mjs' : 'grammar-plain.mjs');
      await build({
        entryPoints: [entry],
        absWorkingDir: app,
        bundle: true,
        platform: 'node',
        format: 'esm',
        outfile,
        loader: { '.js': 'ts', '.ts': 'tsx' },
        jsxFactory: 'h',
        logLevel: 'silent',
        plugins: plugin ? [structObservations()] : [],
      });
      outputs.push(run(outfile));
      if (plugin) text = readFileSync(outfile, 'utf8');
    }
    expect(outputs[1]!.values).toEqual(outputs[0]!.values);
    expect(outputs[1]!.values).toEqual([2, { tag: 'b', children: [2] }]);
    expect(outputs[0]!.guarded).toEqual({ typed: false, view: false });
    expect(outputs[1]!.guarded).toEqual({ typed: true, view: true });
    expect(text).toContain('id: "@acme/app/src/typed.js"');
    expect(text).toContain('id: "@acme/app/src/view.ts"');
    expect(unchangedFiles().files).toEqual([]);
  });

  it("keeps compiled JavaScript's own source maps, external and inline", async () => {
    // Three lines of types the compiler drops, so original and compiled lines differ.
    const original = [
      'export interface Order {',
      '  id: number;',
      '}',
      'export function refuse(order: Order): never {',
      '  throw new Error("refused " + order.id);',
      '}',
      '',
    ].join('\n');
    for (const [name, inline] of [
      ['external', false],
      ['inline', true],
    ] as const) {
      const sourceFile = path.join(app, 'lib-src', `${name}.ts`);
      write(path.relative(root, sourceFile), original);
      const out = ts.transpileModule(original, {
        fileName: sourceFile,
        compilerOptions: {
          module: ts.ModuleKind.ESNext,
          target: ts.ScriptTarget.ES2022,
          sourceMap: true,
        },
      });
      const compiled = path.join(app, 'lib', `${name}.js`);
      const map = JSON.parse(out.sourceMapText!);
      map.sources = [path.relative(path.dirname(compiled), sourceFile)];
      const code = out.outputText.replace(/\n\/\/# sourceMappingURL=.*$/m, '');
      if (inline) {
        const data = Buffer.from(JSON.stringify(map)).toString('base64');
        write(
          path.relative(root, compiled),
          `${code}\n//# sourceMappingURL=data:application/json;base64,${data}\n`
        );
      } else {
        write(path.relative(root, `${compiled}.map`), JSON.stringify(map));
        write(path.relative(root, compiled), `${code}\n//# sourceMappingURL=${name}.js.map\n`);
      }
    }
    const entry = write(
      'app/src/maps.ts',
      [
        'import { refuse as external } from "../lib/external.js";',
        'import { refuse as inline } from "../lib/inline.js";',
        'const where = (fn: (o: { id: number }) => never) => { try { fn({ id: 1 }); } catch (e) { return String((e as Error).stack).split("\\n")[1]!.trim(); } return ""; };',
        'console.log("RESULT " + JSON.stringify({ values: [where(external), where(inline)], guarded: { external: /\\.enter\\(\\d/.test(String(external)) }, at: "" }));',
        '',
      ].join('\n')
    );
    const outputs: Array<ReturnType<typeof run>> = [];
    for (const plugin of [false, true]) {
      const outfile = path.join(app, 'dist', plugin ? 'maps.mjs' : 'maps-plain.mjs');
      await build({
        entryPoints: [entry],
        absWorkingDir: app,
        bundle: true,
        platform: 'node',
        format: 'esm',
        outfile,
        sourcemap: 'inline',
        logLevel: 'silent',
        plugins: plugin ? [structObservations()] : [],
      });
      outputs.push(run(outfile));
    }
    expect(outputs[1]!.guarded).toEqual({ external: true });
    expect(outputs[0]!.values[0]).toContain('lib-src/external.ts:5:');
    expect(outputs[0]!.values[1]).toContain('lib-src/inline.ts:5:');
    expect(outputs[1]!.values).toEqual(outputs[0]!.values);
  });

  it('marks its output so the load hook leaves it alone, minified or not', async () => {
    for (const minify of [false, true]) {
      const outfile = await bundle(minify ? 'marked-min.mjs' : 'marked.mjs', {
        format: 'esm',
        minify,
      });
      const text = readFileSync(outfile, 'utf8');
      expect(text.startsWith(GUARD_MARKER)).toBe(true);
      clearUnchangedFiles();
      const hooked = createLoadHook({ rootDir: app })(
        pathToFileURL(outfile).href,
        { format: 'module' },
        () => ({ format: 'module', source: text })
      );
      expect(hooked.source).toBe(text);
      expect(unchangedFiles().files).toEqual([]);
    }
    // A banner of the build's own stays first, so its directive still starts the output.
    const strict = readFileSync(
      await bundle('marked.cjs', { format: 'cjs', banner: { js: '"use strict";' } }),
      'utf8'
    );
    expect(strict.startsWith(`"use strict";\n${GUARD_MARKER}`)).toBe(true);
  });

  it.each([
    ['dist/conflict.cjs', { '.js': '.mjs' }, [true], false],
    ['dist/conflict.mjs', { '.js': '.cjs' }, [false], true],
  ] as const)(
    'reads an ES module bundle written as %s by its outfile, not outExtension %j',
    async (outName, outExtension, values, guards) => {
      const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
      const entry = write(
        'app/types/entry.cts',
        [
          'export type T = number;',
          'function f(helper: unknown) {',
          '  function helper() {}',
          '  return arguments[0] === helper;',
          '}',
          'console.log("RESULT " + JSON.stringify({ values: [f(1)], guarded: { f: /\\.enter\\(\\d/.test(String(f)) }, at: "" }));',
          '',
        ].join('\n')
      );
      const outputs: Array<ReturnType<typeof run>> = [];
      for (const plugin of [false, true]) {
        const outfile = path.join(
          app,
          plugin ? outName : outName.replace('conflict', 'conflict-plain')
        );
        await build({
          entryPoints: [entry],
          absWorkingDir: app,
          bundle: true,
          platform: 'node',
          format: 'esm',
          outfile,
          outExtension,
          logLevel: 'silent',
          plugins: plugin ? [structObservations()] : [],
        });
        outputs.push(run(outfile));
      }
      expect(outputs[0]).toEqual({ values, guarded: { f: false }, at: '' });
      expect(outputs[1]).toEqual({ values, guarded: { f: guards }, at: '' });
      if (!guards) expect(String(warn.mock.calls[0]![0])).toMatch(/as CommonJS/);
    }
  );

  it('guards no sloppy file when a nested package.json makes "type": "module" output CommonJS', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => {});
    const entry = write(
      'module-app/src/server.cts',
      [
        'export type T = number;',
        'function f(helper: unknown) {',
        '  function helper() {}',
        '  return arguments[0] === helper;',
        '}',
        'console.log("RESULT " + JSON.stringify({ values: [f(1)], guarded: { f: /\\.enter\\(\\d/.test(String(f)) }, at: "" }));',
        '',
      ].join('\n')
    );
    const outputs: Array<ReturnType<typeof run>> = [];
    for (const plugin of [false, true]) {
      const outdir = path.join(moduleApp, plugin ? 'dist' : 'dist-plain');
      write(
        path.relative(root, path.join(outdir, 'legacy', 'package.json')),
        '{ "type": "commonjs" }'
      );
      await build({
        entryPoints: [{ in: entry, out: 'legacy/server' }],
        absWorkingDir: moduleApp,
        platform: 'node',
        format: 'esm',
        outdir,
        logLevel: 'silent',
        plugins: plugin ? [structObservations()] : [],
      });
      outputs.push(run(path.join(outdir, 'legacy', 'server.js')));
    }
    expect(outputs[0]).toEqual({ values: [true], guarded: { f: false }, at: '' });
    expect(outputs[1]).toEqual(outputs[0]);
  });

  it("watches a compiled file's external source map", async () => {
    const original =
      'export interface O {\n  id: number;\n}\nexport function boom(o: O): never {\n  throw new Error("boom " + o.id);\n}\n';
    write('app/lib-src/watched.ts', original);
    write('app/lib-src/moved.ts', original);
    const out = ts.transpileModule(original, {
      fileName: path.join(app, 'lib-src/watched.ts'),
      compilerOptions: {
        module: ts.ModuleKind.ESNext,
        target: ts.ScriptTarget.ES2022,
        sourceMap: true,
      },
    });
    const map = JSON.parse(out.sourceMapText!);
    const mapFile = path.join(app, 'lib/watched.js.map');
    const writeMap = (source: string) =>
      write(path.relative(root, mapFile), JSON.stringify({ ...map, sources: [source] }));
    writeMap('../lib-src/watched.ts');
    write(
      'app/lib/watched.js',
      `${out.outputText.replace(/\n\/\/# sourceMappingURL=.*$/m, '')}\n//# sourceMappingURL=watched.js.map\n`
    );
    const entry = write(
      'app/src/watch.ts',
      [
        'import { boom } from "../lib/watched.js";',
        'let at = "";',
        'try { boom({ id: 1 }); } catch (e) { at = String((e as Error).stack).split("\\n")[1]!.trim(); }',
        'console.log("RESULT " + JSON.stringify({ values: [], guarded: { boom: /\\.enter\\(\\d/.test(String(boom)) }, at }));',
        '',
      ].join('\n')
    );
    const outfile = path.join(app, 'dist/watch.mjs');
    let builds = 0;
    let notify: () => void = () => {};
    const { context } = await import('esbuild');
    const ctx = await context({
      entryPoints: [entry],
      absWorkingDir: app,
      bundle: true,
      platform: 'node',
      format: 'esm',
      outfile,
      sourcemap: 'inline',
      logLevel: 'silent',
      plugins: [
        structObservations(),
        {
          name: 'count',
          setup: (b: PluginBuild) =>
            void b.onEnd(() => {
              builds++;
              notify();
            }),
        },
      ],
    });
    try {
      const rebuilt = (count: number) =>
        new Promise<void>((resolve, reject) => {
          const timer = setTimeout(
            () => reject(new Error('no rebuild after the map changed')),
            15_000
          );
          notify = () => {
            if (builds >= count) {
              clearTimeout(timer);
              resolve();
            }
          };
          notify();
        });
      await ctx.watch();
      await rebuilt(1);
      const first = run(outfile);
      expect(first.guarded).toEqual({ boom: true });
      expect(first.at).toContain('lib-src/watched.ts:5:');
      writeMap('../lib-src/moved.ts');
      await rebuilt(2);
      expect(run(outfile).at).toContain('lib-src/moved.ts:5:');
    } finally {
      await ctx.dispose();
    }
  }, 30_000);

  it('leaves imports with attributes to esbuild', async () => {
    const entry = write(
      'app/src/attributes.ts',
      [
        'import * as math from "./math";',
        'import text from "./math" with { type: "text" };',
        'import bytes from "./math" with { type: "bytes" };',
        'const guarded = (fn: Function) => /\\.enter\\(\\d/.test(String(fn));',
        'if (new TextDecoder().decode(bytes as Uint8Array) !== text) throw new Error("bytes differ from text");',
        'console.log("RESULT " + JSON.stringify({ values: [math.add(1, 2), text, Array.from(bytes as Uint8Array).length], guarded: { add: guarded(math.add) }, at: "" }));',
        '',
      ].join('\n')
    );
    const outputs: Array<ReturnType<typeof run>> = [];
    for (const plugin of [false, true]) {
      const outfile = path.join(app, 'dist', plugin ? 'attributes.mjs' : 'attributes-plain.mjs');
      await build({
        entryPoints: [entry],
        absWorkingDir: app,
        bundle: true,
        platform: 'node',
        // Node 22 and 24 have no Uint8Array.fromBase64, which esbuild uses for bytes by default.
        target: 'node22',
        format: 'esm',
        outfile,
        logLevel: 'silent',
        plugins: plugin ? [structObservations()] : [],
      });
      outputs.push(run(outfile));
    }
    expect(outputs[0]!.values).toEqual([3, MATH, Buffer.byteLength(MATH)]);
    expect(outputs[1]!.values).toEqual(outputs[0]!.values);
    expect(outputs[0]!.guarded).toEqual({ add: false });
    expect(outputs[1]!.guarded).toEqual({ add: true });
  });

  it('reserves every property name the guards use from mangleProps', async () => {
    const source = [
      'export function a(x) { return x; }',
      'export async function b(x) { await x; return x; }',
      'export function* c() { yield 1; }',
      'export async function* d() { yield 1; }',
      'export const e = (x) => x;',
      'export class G { m(x) { return x; } async n() {} static s() {} get g() { return 1; } }',
      'export const o = { p(x) { return x; }, async q() {} };',
      'export default function h() { throw new Error("x"); }',
      'export function u() { return eval("1"); }',
      'export function w(...rest) { return arguments.length + rest.length; }',
      'function dup() { return 1; }',
      'export const z = { dup() { return 2; } };',
      '',
    ].join('\n');
    const names = (code: string) => {
      const found = new Set<string>();
      const walk = (node: unknown): void => {
        if (!node || typeof node !== 'object') return;
        const n = node as Record<string, any>;
        if (Array.isArray(node)) return node.forEach(walk);
        if (typeof n.type !== 'string') return;
        if (/MemberExpression$/.test(n.type) && !n.computed && n.property.type === 'Identifier')
          found.add(n.property.name);
        if (/MemberExpression$/.test(n.type) && n.property.type === 'StringLiteral')
          found.add(n.property.value);
        if (/^Object(Property|Method)$/.test(n.type) && !n.computed && n.key.type === 'Identifier')
          found.add(n.key.name);
        // Quoted keys too: mangleQuoted renames those.
        if (/^Object(Property|Method)$/.test(n.type) && n.key.type === 'StringLiteral')
          found.add(n.key.value);
        for (const value of Object.values(n)) if (value && typeof value === 'object') walk(value);
      };
      walk(parse(code, { sourceType: 'module' }).program);
      return found;
    };
    const result = transform(source, {
      filename: path.join(app, 'src/shapes.mjs'),
      packageName: '@acme/app',
      pathInPackage: 'src/shapes.mjs',
    });
    expect('code' in result).toBe(true);
    const before = names(source);
    const added = [...names((result as { code: string }).code)].filter((name) => !before.has(name));
    expect(added.length).toBeGreaterThan(0);
    expect(added.filter((name) => !GUARD_PROPERTIES.includes(name))).toEqual([]);

    // A real build that mangles those names and its own: the guard calls keep theirs.
    const entry = write(
      'app/src/mangled.ts',
      [
        'import { add } from "./math";',
        'const box = { count_: 1, keepMe_: 2 };',
        'console.log("RESULT " + JSON.stringify({ values: [add(box.count_, box.keepMe_)], guarded: {}, at: "" }));',
        '',
      ].join('\n')
    );
    const outfile = path.join(app, 'dist/mangled.mjs');
    await build({
      entryPoints: [entry],
      absWorkingDir: app,
      bundle: true,
      platform: 'node',
      format: 'esm',
      outfile,
      mangleProps:
        /^(?:enter|exit|slots|modules|module|skipped|id|v|sites|file|symbol|params|kind|async|line|column|reason|detail)$|_$/,
      mangleQuoted: true,
      reserveProps: /^keepMe_$/,
      logLevel: 'silent',
      plugins: [structObservations()],
    });
    const text = readFileSync(outfile, 'utf8');
    expect(run(outfile).values).toEqual([3]);
    expect(text).toMatch(/\.enter\(\)/);
    expect(text).toMatch(/\.slots\b/);
    expect(text).toMatch(/"?symbol"?: ?"add"/);
    expect(text).toContain('keepMe_');
    expect(text).not.toContain('count_');
  });

  it.each([false, true])(
    "keeps an app's own JSON and parse as they are (mangleQuoted: %j)",
    async (mangleQuoted) => {
      const { outputFiles } = await build({
        entryPoints: [write('app/src/own-names.ts', OWN_NAMES)],
        absWorkingDir: app,
        bundle: true,
        platform: 'node',
        format: 'esm',
        outfile: path.join(app, 'dist/own-names.mjs'),
        write: false,
        mangleProps: SHORTENED,
        mangleQuoted,
        logLevel: 'silent',
        plugins: [structObservations()],
      });
      expectOwnNames(outputFiles[0]!.text);
    }
  );

  it('guards no file built one by one as ES modules, where esbuild drops "use strict"', async () => {
    vi.spyOn(console, 'warn').mockImplementation(() => {});
    const entry = write(
      'app/types/strict-esm.cts',
      [
        '"use strict";',
        'export type T = number;',
        'function f(helper: unknown) {',
        '  function helper() {}',
        '  return arguments[0] === helper;',
        '}',
        'console.log("RESULT " + JSON.stringify({ values: [f(1)], guarded: { f: /\\.enter\\(\\d/.test(String(f)) }, at: "" }));',
        '',
      ].join('\n')
    );
    const outputs: Array<ReturnType<typeof run>> = [];
    for (const plugin of [false, true]) {
      const outdir = path.join(app, 'dist', plugin ? 'strict-esm' : 'strict-esm-plain');
      await build({
        entryPoints: [entry],
        absWorkingDir: app,
        platform: 'node',
        format: 'esm',
        outdir,
        outExtension: { '.js': '.cjs' },
        logLevel: 'silent',
        plugins: plugin ? [structObservations()] : [],
      });
      const out = path.join(outdir, 'strict-esm.cjs');
      expect(readFileSync(out, 'utf8')).not.toContain('use strict');
      outputs.push(run(out));
    }
    expect(outputs[0]).toEqual({ values: [true], guarded: { f: false }, at: '' });
    expect(outputs[1]).toEqual(outputs[0]);
  });

  it.each([
    [undefined, 1, 1],
    [false, 1, 1],
    [true, 0, 1],
    ['function' as const, 0, 1],
    ['file' as const, 0, 0],
  ])(
    'honors preserveFileTracing=%j with helper/sibling guard counts %i/%i',
    async (mode, helperGuards, siblingGuards) => {
      const dataFile = write('app/ft-data.txt', 'hello-esbuild');
      const entry = write(
        'app/ft-entry.js',
        [
          'import { readFileSync } from "node:fs";',
          'export function helper(file) {',
          '  return readFileSync(file, "utf8");',
          '}',
          'export function sibling(n) {',
          '  return n + 1;',
          '}',
          `console.log("RESULT " + JSON.stringify({ values: [helper(${JSON.stringify(dataFile)}), sibling(41)], guarded: { helper: (String(helper).match(/\\.enter\\(\\d/g) ?? []).length, sibling: (String(sibling).match(/\\.enter\\(\\d/g) ?? []).length }, at: "" }));`,
          '',
        ].join('\n')
      );
      const out = path.join(app, 'dist', `ft-${String(mode)}.mjs`);
      await build({
        entryPoints: [entry],
        absWorkingDir: app,
        platform: 'node',
        format: 'esm',
        bundle: true,
        outfile: out,
        logLevel: 'silent',
        plugins: [structObservations(mode === undefined ? {} : { preserveFileTracing: mode })],
      });
      const result = run(out);
      expect(result.values).toEqual(['hello-esbuild', 42]);
      expect(result.guarded).toEqual({ helper: helperGuards, sibling: siblingGuards });
    }
  );
});
