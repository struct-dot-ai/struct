import { spawnSync } from 'node:child_process';
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  realpathSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import * as path from 'node:path';
import { pathToFileURL } from 'node:url';

import { rollup, watch, type OutputOptions, type RollupCache, type RollupOptions } from 'rollup';
import ts from 'typescript';
import { build, type InlineConfig } from 'vite';
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { createLoadHook } from '../../src/observations/load-hook.js';
import {
  GUARD_MARKER,
  clearPackageCache,
  clearUnchangedFiles,
  runObservationsLoader,
} from '../../src/observations/transform/index.js';
import { GUARD_PROPERTIES } from '../../src/observations/guard-properties.js';
import { unchangedFiles } from '../../src/observations/transform/unchanged-files.js';
import {
  chunkRunsStrict,
  guardPropertyConfig,
  isNodeServerEnvironment,
  structObservations,
} from '../../src/observations/vite.js';
import { OWN_NAMES, SHORTENED, expectOwnNames } from './transform-harness.js';

const root = realpathSync(mkdtempSync(path.join(tmpdir(), 'struct-obs-vite-')));

function write(file: string, text: string): string {
  const full = path.join(root, file);
  mkdirSync(path.dirname(full), { recursive: true });
  writeFileSync(full, text);
  return full;
}

const MATH = 'export function add(a: number, b: number): number {\n  return a + b;\n}\n';
const FAIL = 'export function fail(n: number): never {\n  throw new Error("fail " + n);\n}\n';
const MAIN = [
  'import { add } from "./math";',
  'import { fail } from "./fail";',
  'import { twice } from "./plain.mjs";',
  'import { depFn } from "dep";',
  'import mathText from "./math.ts?raw";',
  'const guarded = (fn: Function) => /__struct_obs_m[\\w$]*\\.enter\\(/.test(String(fn));',
  'let at = "";',
  'try { fail(3); } catch (e) { at = String((e as Error).stack).split("\\n")[1]!.trim(); }',
  'export const result = {',
  '  values: [add(1, 2), twice(4), depFn(10), mathText.length],',
  '  guarded: { add: guarded(add), twice: guarded(twice), depFn: guarded(depFn) },',
  '  at,',
  '};',
  'console.log("RESULT " + JSON.stringify(result));',
  '',
].join('\n');

/** A Vite app: `type` is its package.json "type", if any. */
function viteApp(name: string, type?: 'module') {
  const app = path.join(root, name);
  write(
    `${name}/package.json`,
    JSON.stringify({ name: `@acme/${name}`, private: true, ...(type ? { type } : {}) })
  );
  write(`${name}/src/math.ts`, MATH);
  write(`${name}/src/fail.ts`, FAIL);
  write(`${name}/src/plain.mjs`, 'export function twice(n) {\n  return n * 2;\n}\n');
  write(`${name}/src/main.ts`, MAIN);
  write(
    `${name}/node_modules/dep/package.json`,
    JSON.stringify({ name: 'dep', type: 'module', main: 'index.js' })
  );
  write(`${name}/node_modules/dep/index.js`, 'export function depFn(n) {\n  return n - 1;\n}\n');
  return app;
}

/** Text only a guarded module's header or a marked output holds. */
const UNGUARDED = /struct\.observations\.runtime\/1|struct-observations:guarded/;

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

/** Runs a built file with source maps on and returns what it logged after "RESULT ". */
function run(file: string, args: string[] = []) {
  const child = spawnSync(process.execPath, [...args, '--enable-source-maps', file], {
    encoding: 'utf8',
  });
  expect(child.status, child.stderr).toBe(0);
  const line = child.stdout.split('\n').find((l) => l.startsWith('RESULT '));
  return JSON.parse(line!.slice(7));
}

/** A Rollup plugin compiling TypeScript with source maps, after the Struct plugin. */
function typescriptPlugin() {
  return {
    name: 'ts',
    transform(code: string, id: string) {
      if (!id.endsWith('.ts')) return null;
      const out = ts.transpileModule(code, {
        fileName: id,
        compilerOptions: {
          module: ts.ModuleKind.ESNext,
          target: ts.ScriptTarget.ES2022,
          sourceMap: true,
        },
      });
      return {
        code: out.outputText.replace(/\/\/# sourceMappingURL=.*$/m, ''),
        map: out.sourceMapText!,
      };
    },
  };
}

/** Builds the app's server with Vite, with or without the plugin, into dist/<out>. */
async function viteBuild(app: string, out: string, plugin: boolean, extra: InlineConfig = {}) {
  const outDir = path.join(app, 'dist', out);
  await build({
    root: app,
    configFile: false,
    logLevel: 'silent',
    ...extra,
    build: { ssr: 'src/main.ts', outDir, sourcemap: true, minify: false, ...extra.build },
    plugins: [...(plugin ? [structObservations()] : []), ...(extra.plugins ?? [])],
  });
  const file = readdirSync(outDir).find((name) => /^main\.m?js$/.test(name))!;
  return path.join(outDir, file);
}

describe('the Vite plugin', () => {
  it('produces exactly what the Next.js loader and the load hook produce for the same source', () => {
    const app = viteApp('same');
    const plugin = structObservations();
    plugin.configResolved({ root: app });
    const context = {
      environment: { name: 'ssr', config: { consumer: 'server' } },
      getModuleInfo: () => null,
      error: (m: string): never => {
        throw new Error(m);
      },
    };
    plugin.buildStart.call(context);
    const mathFile = path.join(app, 'src/math.ts');
    const ours = plugin.transform.call(context, MATH, mathFile)!;
    const loader = runObservationsLoader({
      resourcePath: mathFile,
      rootContext: app,
      options: {},
      source: MATH,
      grammar: 'ts',
    })!;
    expect(ours.code).toBe(loader.code);
    expect(ours.code).toContain('id: "@acme/same/src/math.ts"');
    expect(ours.code).toContain('file: "src/math.ts"');
    expect(ours.code).not.toContain(app);
    const mjs = path.join(app, 'src/plain.mjs');
    const source = readFileSync(mjs, 'utf8');
    const hooked = createLoadHook({ rootDir: app })(
      pathToFileURL(mjs).href,
      { format: 'module' },
      () => ({ format: 'module', source })
    );
    const guardedMjs = plugin.transform.call(context, source, mjs)!;
    expect(
      String(hooked.source).startsWith(
        guardedMjs.code!.replace('file: "src/plain.mjs"', `file: ${JSON.stringify(mjs)}`)
      )
    ).toBe(true);
    expect(guardedMjs.meta).toMatchObject({ 'struct-observations': { guarded: true } });
  });

  it('keeps the guards when esbuild mangles properties, and reserves them from Terser', async () => {
    const app = viteApp('mangle', 'module');
    write(
      'mangle/src/props.ts',
      'export function bump(o: { count_: number }) {\n  return o.count_ + 1;\n}\n'
    );
    write(
      'mangle/src/main.ts',
      MAIN.replace(
        'export const result = {',
        'import { bump } from "./props";\nconst registry = (globalThis as any)[Symbol.for("struct.observations.runtime/1")];\nexport const result = {\n  ids: (registry?.modules ?? []).map((m: any) => (m.deref ? m.deref() : m).id).sort(),\n  bumped: bump({ count_: 1 }),'
      )
    );
    const esbuild = {
      mangleProps: /^(?:module|modules|enter|exit|sites|slots|id|v|symbol|kind)$|_$/,
    };
    const plain = run(await viteBuild(app, 'plain', false, { esbuild }));
    const file = await viteBuild(app, 'guarded', true, { esbuild });
    const guarded = run(file);
    expect(guarded.values).toEqual(plain.values);
    expect(guarded.bumped).toBe(2);
    expect(guarded.guarded).toEqual({ add: true, twice: true, depFn: false });
    expect(guarded.ids).toEqual([
      '@acme/mangle/src/fail.ts',
      '@acme/mangle/src/math.ts',
      '@acme/mangle/src/plain.mjs',
      '@acme/mangle/src/props.ts',
    ]);
    expect(readFileSync(file, 'utf8')).not.toMatch(/\.count_\b/);
    expect(
      guardPropertyConfig({
        build: { terserOptions: { mangle: { properties: { regex: /_$/, reserved: ['keep_'] } } } },
      })
    ).toEqual({
      build: {
        terserOptions: {
          mangle: { properties: { regex: /_$/, reserved: ['keep_', ...GUARD_PROPERTIES] } },
        },
      },
    });
    expect(guardPropertyConfig({ build: { terserOptions: { mangle: true } } })).toBeNull();
    // An environment's own Terser options get the same reservations.
    const environmentPlugin = structObservations();
    expect(
      environmentPlugin.configEnvironment('ssr', {
        build: { terserOptions: { mangle: { properties: { regex: /_$/, reserved: ['keep_'] } } } },
      })
    ).toEqual({
      build: {
        terserOptions: {
          mangle: { properties: { regex: /_$/, reserved: ['keep_', ...GUARD_PROPERTIES] } },
        },
      },
    });
    expect(environmentPlugin.configEnvironment('ssr', { build: { minify: 'terser' } })).toBeNull();
    expect(guardPropertyConfig({ esbuild: { mangleProps: /x/, reserveProps: /^keep_$/ } })).toEqual(
      {
        esbuild: { reserveProps: new RegExp(`(?:^keep_$)|^(?:${GUARD_PROPERTIES.join('|')})$`) },
      }
    );
  });

  it("keeps an app's own JSON and parse as they are when esbuild mangles properties", async () => {
    const app = viteApp('own-names', 'module');
    write('own-names/src/main.ts', OWN_NAMES);
    const file = await viteBuild(app, 'own', true, { esbuild: { mangleProps: SHORTENED } });
    expectOwnNames(readFileSync(file, 'utf8'));
  });

  it('maps guarded compiled JavaScript to its own original sources', async () => {
    const app = viteApp('maps', 'module');
    // Compiled JavaScript with an external map to a .ts with other line numbers, a .jsx with an
    // inline map, and a file whose map lists two sources.
    const compiled = ts.transpileModule(
      '\n\n\nexport function fail(n: number): never {\n  throw new Error("fail " + n);\n}\n',
      {
        fileName: path.join(app, 'orig/failing.ts'),
        compilerOptions: {
          module: ts.ModuleKind.ESNext,
          target: ts.ScriptTarget.ES2022,
          sourceMap: true,
        },
      }
    );
    const external = JSON.parse(compiled.sourceMapText!);
    external.sources = ['../orig/failing.ts'];
    write(
      'maps/lib/failing.js',
      compiled.outputText.replace(/sourceMappingURL=.*$/m, 'sourceMappingURL=failing.js.map')
    );
    write('maps/lib/failing.js.map', JSON.stringify(external));
    const jsx = ts.transpileModule(
      '\n\nexport function boom(n: number): never {\n  throw new Error("boom " + n);\n}\n',
      {
        fileName: path.join(app, 'orig/boom.tsx'),
        compilerOptions: {
          module: ts.ModuleKind.ESNext,
          target: ts.ScriptTarget.ES2022,
          sourceMap: true,
          jsx: ts.JsxEmit.Preserve,
        },
      }
    );
    const inline = JSON.parse(jsx.sourceMapText!);
    inline.sources = ['../orig/boom.tsx'];
    write(
      'maps/lib/boom.jsx',
      jsx.outputText.replace(
        /sourceMappingURL=.*$/m,
        `sourceMappingURL=data:application/json;base64,${Buffer.from(JSON.stringify(inline)).toString('base64')}`
      )
    );
    write(
      'maps/src/main.ts',
      [
        'import { fail } from "../lib/failing.js";',
        'import { boom } from "../lib/boom.jsx";',
        'const at = (fn: () => void) => { try { fn(); } catch (e) { return String((e as Error).stack).split("\\n")[1]!.trim(); } return ""; };',
        'export const done = true;',
        'console.log("RESULT " + JSON.stringify({ fail: at(() => fail(1)), boom: at(() => boom(2)), guarded: [fail, boom].map((f) => /\\.enter\\(/.test(String(f))) }));',
        '',
      ].join('\n')
    );
    for (const [name, build] of [
      ['vite', () => viteBuild(app, 'maps', true)],
      [
        'rollup',
        async () => {
          const bundle = await rollup({
            input: path.join(app, 'src/main.ts'),
            plugins: [structObservations(), typescriptPlugin()],
          });
          const { output } = await bundle.write({
            dir: path.join(app, 'dist/rollup-maps'),
            format: 'es',
            sourcemap: true,
          });
          await bundle.close();
          return path.join(app, 'dist/rollup-maps', output[0].fileName);
        },
      ],
    ] as const) {
      const result = run(await build());
      expect(result.guarded, name).toEqual([true, true]);
      expect(result.fail, name).toMatch(
        new RegExp(
          `\\(${path.join(app, 'orig/failing.ts').replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}:5:\\d+\\)$`
        )
      );
      expect(result.boom, name).toMatch(
        new RegExp(
          `\\(${path.join(app, 'orig/boom.tsx').replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}:4:\\d+\\)$`
        )
      );
    }
    // The directive the plugin consumed is blanked, so no later step reads the map again.
    const plugin = structObservations();
    plugin.configResolved({ root: app });
    const context = {
      environment: { name: 'ssr', config: { consumer: 'server' } },
      getModuleInfo: () => null,
      error: (m: string): never => {
        throw new Error(m);
      },
    };
    plugin.buildStart.call(context);
    const loaded = plugin.load.call(context, path.join(app, 'lib/boom.jsx'))!;
    expect(loaded.code).not.toContain('sourceMappingURL');
    expect(loaded.code.length).toBe(readFileSync(path.join(app, 'lib/boom.jsx'), 'utf8').length);
    expect(JSON.parse(loaded.map).sources).toEqual(['../orig/boom.tsx']);
    // An external map's sources, which resolve against the map file, are rebased onto the module.
    const rebased = plugin.load.call(context, path.join(app, 'lib/failing.js'))!;
    expect(JSON.parse(rebased.map).sources).toEqual(['../orig/failing.ts']);
  });

  it.each([
    ['no package type (Vite names the output .mjs)', undefined],
    ['"type": "module" (.js with import and export)', 'module'],
  ] as const)('guards first-party code in an SSR build with %s', async (_name, type) => {
    const app = viteApp(`ssr-${type ?? 'none'}`, type);
    const plain = run(await viteBuild(app, 'plain', false));
    const file = await viteBuild(app, 'guarded', true);
    expect(path.extname(file)).toBe(type ? '.js' : '.mjs');
    const guarded = run(file);
    expect(plain.guarded).toEqual({ add: false, twice: false, depFn: false });
    expect(guarded.guarded).toEqual({ add: true, twice: true, depFn: false });
    expect(guarded.values).toEqual(plain.values);
    expect(guarded.values[3]).toBe(MATH.length);
    expect(guarded.at).toBe(plain.at.replace('/plain/', '/guarded/'));
    expect(guarded.at).toContain('src/fail.ts:2:');
    const text = readFileSync(file, 'utf8');
    expect(text).toContain(GUARD_MARKER);
    expect(text).toContain(`id: "@acme/ssr-${type ?? 'none'}/src/math.ts"`);
    expect(text).toContain('file: "src/math.ts"');
    expect(text).not.toContain(app);
  });

  it('guards a minified SSR build and marks it so the load hook leaves it alone', async () => {
    const app = viteApp('minified', 'module');
    const plain = run(await viteBuild(app, 'plain', false, { build: { minify: true } }));
    const file = await viteBuild(app, 'guarded', true, { build: { minify: true } });
    const guarded = run(file);
    expect(guarded.values).toEqual(plain.values);
    expect(guarded.at).toBe(plain.at.replace('/plain/', '/guarded/'));
    const text = readFileSync(file, 'utf8');
    expect(text).toContain(GUARD_MARKER);
    expect(text).toMatch(/\.enter\(/);
    const hooked = createLoadHook({ rootDir: app })(
      pathToFileURL(file).href,
      { format: 'module' },
      () => ({ format: 'module', source: text })
    );
    expect(hooked.source).toBe(text);
  });

  it('adds nothing to browser builds, web worker SSR or server environments that run elsewhere', async () => {
    const app = viteApp('client', 'module');
    write('client/index.html', '<script type="module" src="/src/main.ts"></script>');
    const outDir = path.join(app, 'dist/client');
    await build({
      root: app,
      configFile: false,
      logLevel: 'silent',
      build: { outDir, minify: false },
      plugins: [structObservations()],
    });
    const assets = readdirSync(path.join(outDir, 'assets'));
    for (const asset of assets)
      expect(readFileSync(path.join(outDir, 'assets', asset), 'utf8')).not.toMatch(UNGUARDED);
    const file = await viteBuild(app, 'webworker', true, {
      ssr: { target: 'webworker', noExternal: true },
    });
    expect(readFileSync(file, 'utf8')).not.toMatch(UNGUARDED);
    expect(
      isNodeServerEnvironment({
        name: 'worker',
        config: { consumer: 'server', resolve: { conditions: ['workerd', 'worker', 'module'] } },
      })
    ).toBe(false);
    expect(
      isNodeServerEnvironment({
        name: 'ssr',
        config: { consumer: 'server', resolve: { conditions: ['module', 'node'] } },
      })
    ).toBe(true);
    expect(isNodeServerEnvironment({ name: 'client', config: { consumer: 'client' } })).toBe(false);
  });

  it('adds nothing with STRUCT_OBSERVATIONS=off at build time', async () => {
    const app = viteApp('off', 'module');
    process.env.STRUCT_OBSERVATIONS = 'off';
    const file = await viteBuild(app, 'off', true);
    expect(readFileSync(file, 'utf8')).not.toMatch(UNGUARDED);
  });

  it('applies include and exclude globs', async () => {
    const app = viteApp('globs', 'module');
    const outDir = path.join(app, 'dist/globs');
    await build({
      root: app,
      configFile: false,
      logLevel: 'silent',
      build: { ssr: 'src/main.ts', outDir, minify: false },
      plugins: [structObservations({ exclude: ['src/plain.mjs'] })],
    });
    expect(run(path.join(outDir, 'main.js')).guarded).toEqual({
      add: true,
      twice: false,
      depFn: false,
    });
  });
});

describe('the Rollup plugin', () => {
  const app = path.join(root, 'rollup');
  write('rollup/package.json', JSON.stringify({ name: '@acme/rollup', private: true }));
  write('rollup/src/math.js', 'export function add(a, b) {\n  return a + b;\n}\n');
  write(
    'rollup/src/script.js',
    [
      'import { add } from "./math.js";',
      'console.log("RESULT " + JSON.stringify({ values: [add(1, 2)], guarded: /\\.enter\\(/.test(String(add)) }));',
      '',
    ].join('\n')
  );
  write(
    'rollup/src/module.js',
    'import { add } from "./math.js";\nexport const sum = add(1, 2);\nconsole.log("RESULT " + JSON.stringify({ values: [sum], guarded: /\\.enter\\(/.test(String(add)) }));\n'
  );

  async function rollupBuild(
    input: string,
    output: OutputOptions,
    plugin = true,
    options: RollupOptions = {}
  ) {
    const bundle = await rollup({
      input: path.join(app, input),
      plugins: plugin ? [structObservations()] : [],
      onwarn: () => {},
      ...options,
    });
    try {
      const { output: chunks } = await bundle.write({
        dir: path.join(app, 'dist'),
        sourcemap: true,
        ...output,
      });
      return path.join(app, 'dist', chunks[0].fileName);
    } finally {
      await bundle.close();
    }
  }

  it.each([
    [
      'ES module output named .mjs',
      'src/script.js',
      { format: 'es', entryFileNames: 'script.mjs' },
    ],
    [
      'ES module output with import or export',
      'src/module.js',
      { format: 'es', entryFileNames: 'module.js' },
    ],
    [
      'CommonJS output (Rollup adds "use strict")',
      'src/script.js',
      { format: 'cjs', entryFileNames: 'script.cjs' },
    ],
  ] as const)('guards %s', async (_name, input, output) => {
    const file = await rollupBuild(input, output);
    const plain = run(
      await rollupBuild(
        input,
        { ...output, entryFileNames: `plain-${output.entryFileNames}` },
        false
      )
    );
    const guarded = run(file);
    expect(guarded.guarded).toBe(true);
    expect(guarded.values).toEqual(plain.values);
    expect(readFileSync(file, 'utf8')).toContain(GUARD_MARKER);
  });

  it.each([
    [
      'ES module output named .js with no import or export',
      { format: 'es', entryFileNames: 'sloppy.js' },
    ],
    [
      'CommonJS output with strict: false',
      { format: 'cjs', entryFileNames: 'sloppy.cjs', strict: false },
    ],
    ['IIFE output', { format: 'iife', entryFileNames: 'sloppy-iife.js' }],
  ] as const)('stops the build for %s, which Node may run sloppy', async (_name, output) => {
    await expect(rollupBuild('src/script.js', output)).rejects.toThrow(/may run in sloppy mode/);
    // Without guards the same build succeeds.
    await expect(rollupBuild('src/script.js', output, false)).resolves.toBeTruthy();
  });

  it('checks guards a cached build restores, and forgets guards a module no longer has', async () => {
    const input = path.join(app, 'src/cached.js');
    write('rollup/src/cached.js', 'export function cached(a) {\n  return a + 1;\n}\n');
    const first = await rollup({ input, plugins: [structObservations()] });
    const cache: RollupCache = first.cache!;
    await first.close();
    // A fresh plugin instance and the cache: transform doesn't run, the module's metadata does.
    const restored = await rollup({ input, cache, plugins: [structObservations()] });
    await expect(restored.generate({ format: 'cjs', strict: false })).rejects.toThrow(
      /may run in sloppy mode/
    );
    const { output } = await restored.generate({ format: 'es', entryFileNames: 'cached.js' });
    expect(output[0].code).toContain(GUARD_MARKER);
    await restored.close();
    // The same instance after the module becomes an unguarded script: no stale guard status.
    const plugin = structObservations();
    const before = await rollup({ input, plugins: [plugin] });
    await before.close();
    write(
      'rollup/src/cached.js',
      'function cached(a) {\n  return a + 1;\n}\nconsole.log(cached(1));\n'
    );
    const after = await rollup({ input, cache: before.cache, plugins: [plugin] });
    const sloppy = await after.generate({ format: 'es', entryFileNames: 'sloppy-cached.js' });
    expect(sloppy.output[0].code).not.toContain(GUARD_MARKER);
    await after.close();
  });

  it('checks and marks input a build step already guarded', async () => {
    const source = 'export function again(a) {\n  return a + 2;\n}\n';
    const guardedText = runObservationsLoader({
      resourcePath: path.join(app, 'src/again.js'),
      rootContext: app,
      options: {},
      source,
    })!.code;
    const input = write('rollup/src/again.js', guardedText);
    const bundle = await rollup({ input, plugins: [structObservations()] });
    await expect(bundle.generate({ format: 'cjs', strict: false })).rejects.toThrow(
      /may run in sloppy mode/
    );
    const { output } = await bundle.generate({ format: 'es' });
    expect(output[0].code.match(/\.enter\(\d/g)).toHaveLength(1);
    expect(output[0].code.trimEnd().endsWith(GUARD_MARKER)).toBe(true);
    await bundle.close();
    // The guards it already has stay checked when this build adds none: switched off or
    // excluded, with a fresh build or one restored from the guarded build's cache.
    const settings = [
      () => {
        process.env.STRUCT_OBSERVATIONS = 'off';
        return structObservations();
      },
      () => {
        delete process.env.STRUCT_OBSERVATIONS;
        return structObservations({ exclude: ['src/again.js'] });
      },
    ];
    for (const plugin of settings) {
      for (const cache of [undefined, bundle.cache]) {
        const rebuilt = await rollup({ input, cache, plugins: [plugin()] });
        await expect(rebuilt.generate({ format: 'cjs', strict: false })).rejects.toThrow(
          /may run in sloppy mode/
        );
        const strict = await rebuilt.generate({ format: 'es' });
        expect(strict.output[0].code.match(/\.enter\(\d/g)).toHaveLength(1);
        expect(strict.output[0].code.trimEnd().endsWith(GUARD_MARKER)).toBe(true);
        await rebuilt.close();
      }
    }
  });

  it('loads decorated TypeScript, blanks every directive and keeps every line terminator', () => {
    const plugin = structObservations();
    const context = {
      getModuleInfo: () => null,
      error: (m: string): never => {
        throw new Error(m);
      },
    };
    plugin.buildStart.call(context);
    const dataUrl = (sources: string[]) =>
      `data:application/json;base64,${Buffer.from(JSON.stringify({ version: 3, sources, names: [], mappings: 'AAAA' })).toString('base64')}`;
    const decorated = write(
      'rollup/lib/deco.ts',
      `function logged(_t: any, _k: string) {}\nexport class Svc {\n  @logged\n  run(): never {\n    throw new Error("x");\n  }\n}\n//# sourceMappingURL=${dataUrl(['../orig/deco.ts'])}\n`
    );
    // In a Vite build it loads; in a plain Rollup build a TypeScript plugin may own its loading.
    const vitePlugin = structObservations();
    vitePlugin.configResolved({ root: app });
    const viteContext = {
      ...context,
      environment: { name: 'ssr', config: { consumer: 'server' } },
    };
    vitePlugin.buildStart.call(viteContext);
    expect(vitePlugin.load.call(viteContext, decorated)).not.toBeNull();
    expect(plugin.load.call(context, decorated)).toBeNull();
    const text = `export function twice(n) {\n  return n * 2;\n}\n/*# sourceMappingURL=${dataUrl(['../orig/first.ts'])}\r*/\nexport const x = 1;\n/*# sourceMappingURL=${dataUrl(['../orig/last.ts'])}\u2028\u2029*/\n`;
    const two = write('rollup/lib/two.js', text);
    const loaded = plugin.load.call(context, two)!;
    expect(loaded.code).not.toContain('sourceMappingURL');
    expect(loaded.code.length).toBe(text.length);
    // The same line breaks as Node counts them, each one a \n that bundlers count too.
    expect(loaded.code.replace(/[^\n\r\u2028\u2029]/g, '')).toBe(
      text.replace(/[^\n\r\u2028\u2029]/g, '').replace(/[\r\u2028\u2029]/g, '\n')
    );
    expect(JSON.parse(loaded.map).sources).toEqual(['../orig/last.ts']);
    // A directive inside a string is not a comment and stays.
    const inString = write(
      'rollup/lib/in-string.js',
      `export const s = "\\n//# sourceMappingURL=x.map";\n//# sourceMappingURL=${dataUrl(['../orig/s.ts'])}\n`
    );
    expect(plugin.load.call(context, inString)!.code).toContain('"\\n//# sourceMappingURL=x.map"');
  });

  it('maps a file with two map directives through the last one, as Node does', async () => {
    const compiled = ts.transpileModule(
      '\n\n\n\n\nexport function late(n: number): never {\n  throw new Error("late " + n);\n}\n',
      {
        fileName: path.join(root, 'two/orig/late.tsx'),
        compilerOptions: {
          module: ts.ModuleKind.ESNext,
          target: ts.ScriptTarget.ES2022,
          sourceMap: true,
          jsx: ts.JsxEmit.Preserve,
        },
      }
    );
    const right = JSON.parse(compiled.sourceMapText!);
    right.sources = ['../orig/late.tsx'];
    const wrong = {
      version: 3,
      sources: ['../orig/wrong.ts'],
      names: [],
      mappings: 'AAAA;AACA;AACA',
    };
    const url = (map: object) =>
      `data:application/json;base64,${Buffer.from(JSON.stringify(map)).toString('base64')}`;
    const body = compiled.outputText.replace(/\/\/# sourceMappingURL=.*$/m, '');
    const text = `${body}/*# sourceMappingURL=${url(wrong)} */\n//# sourceMappingURL=${url(right)}\n`;
    const app = viteApp('two', 'module');
    write('two/lib/late.jsx', text);
    write('two/lib/late.ref.mjs', text);
    const frame =
      'const at = (fn: () => void) => { try { fn(); } catch (e) { const f = String((e as Error).stack).split("\\n")[1]!; return f.slice(f.indexOf("(") + 1, -1); } return ""; };';
    write(
      'two/src/main.ts',
      [
        'import { late } from "../lib/late.jsx";',
        frame,
        'export const done = true;',
        'console.log("RESULT " + JSON.stringify({ at: at(() => late(1)), layers: (String(late).match(/\\.enter\\(\\d/g) ?? []).length }));',
        '',
      ].join('\n')
    );
    write(
      'two/reference.mjs',
      [
        'import { late } from "./lib/late.ref.mjs";',
        frame.replace(' as Error', '').replace('(fn: () => void)', '(fn)').replace('!;', ';'),
        'console.log("RESULT " + JSON.stringify({ at: at(() => late(1)) }));',
        '',
      ].join('\n')
    );
    const reference = run(path.join(app, 'reference.mjs')).at;
    expect(reference).toBe(`${path.join(app, 'orig/late.tsx')}:7:9`);
    expect(run(await viteBuild(app, 'two', true))).toEqual({ at: reference, layers: 1 });
    const bundle = await rollup({
      input: path.join(app, 'src/main.ts'),
      plugins: [structObservations(), typescriptPlugin()],
    });
    const { output } = await bundle.write({
      dir: path.join(app, 'dist/rollup-two'),
      format: 'es',
      sourcemap: true,
    });
    await bundle.close();
    expect(run(path.join(app, 'dist/rollup-two', output[0].fileName))).toEqual({
      at: reference,
      layers: 1,
    });
  });

  it('maps own-map sources with # in their names, and directives with text after the URL', async () => {
    const app = viteApp('edge', 'module');
    const url = (map: object) =>
      `data:application/json;base64,${Buffer.from(JSON.stringify(map)).toString('base64')}`;
    const compile = (name: string, body: string, jsx = false) => {
      const out = ts.transpileModule(body, {
        fileName: path.join(app, 'orig', name),
        compilerOptions: {
          module: ts.ModuleKind.ESNext,
          target: ts.ScriptTarget.ES2022,
          sourceMap: true,
          ...(jsx ? { jsx: ts.JsxEmit.Preserve } : {}),
        },
      });
      return {
        code: out.outputText.replace(/\/\/# sourceMappingURL=.*$/m, ''),
        map: JSON.parse(out.sourceMapText!),
      };
    };
    // A source named `name#part.ts`, escaped in an external map and in an inline one.
    const hash = compile(
      'name#part.ts',
      '\n\nexport function hashed(n: number): never {\n  throw new Error("hashed " + n);\n}\n'
    );
    write('edge/lib/hash.js', `${hash.code}//# sourceMappingURL=hash.js.map\n`);
    write(
      'edge/lib/hash.js.map',
      JSON.stringify({ ...hash.map, sources: ['../orig/name%23part.ts'] })
    );
    write('edge/lib/hash.ref.mjs', `${hash.code}//# sourceMappingURL=hash.js.map\n`);
    const inline = compile(
      'inline#part.tsx',
      '\n\n\nexport function inlined(n: number): never {\n  throw new Error("inlined " + n);\n}\n',
      true
    );
    const inlineText = `${inline.code}//# sourceMappingURL=${url({ ...inline.map, sources: ['../orig/inline%23part.tsx'] })}\n`;
    write('edge/lib/inline.jsx', inlineText);
    write('edge/lib/inline.ref.mjs', inlineText);
    // An earlier directive with text after its URL, then the real one; and a lone one with text.
    const suffix = compile(
      'suffix.tsx',
      '\n\n\n\nexport function suffixed(n: number): never {\n  throw new Error("suffixed " + n);\n}\n',
      true
    );
    const wrong = {
      version: 3,
      sources: ['../orig/wrong.ts'],
      names: [],
      mappings: 'AAAA;AACA;AACA',
    };
    const suffixText = `${suffix.code}/*# sourceMappingURL=${url(wrong)} generated by compiler */\n//# sourceMappingURL=${url({ ...suffix.map, sources: ['../orig/suffix.tsx'] })}\n`;
    write('edge/lib/suffix.jsx', suffixText);
    write('edge/lib/suffix.ref.mjs', suffixText);
    const lone = compile(
      'lone.tsx',
      '\nexport function lone(n: number): never {\n  throw new Error("lone " + n);\n}\n',
      true
    );
    const loneText = `${lone.code}//# sourceMappingURL=${url({ ...lone.map, sources: ['../orig/lone.tsx'] })} generated by compiler\n`;
    write('edge/lib/lone.jsx', loneText);
    write('edge/lib/lone.ref.mjs', loneText);
    const frame =
      'const at = (fn) => { try { fn(); } catch (e) { const f = String(e.stack).split("\\n")[1]; return f.slice(f.indexOf("(") + 1, -1); } return ""; };';
    const fns = ['hashed', 'inlined', 'suffixed', 'lone'];
    const report = `console.log("RESULT " + JSON.stringify({ at: [${fns.map((f, i) => `at(() => ${f}(${i}))`).join(', ')}], layers: [${fns.join(', ')}].map((f) => (String(f).match(/\\.enter\\(\\d/g) ?? []).length) }));`;
    const imports = (ref: boolean) =>
      [
        `import { hashed } from "${ref ? './lib/hash.ref.mjs' : '../lib/hash.js'}";`,
        `import { inlined } from "${ref ? './lib/inline.ref.mjs' : '../lib/inline.jsx'}";`,
        `import { suffixed } from "${ref ? './lib/suffix.ref.mjs' : '../lib/suffix.jsx'}";`,
        `import { lone } from "${ref ? './lib/lone.ref.mjs' : '../lib/lone.jsx'}";`,
      ].join('\n');
    write('edge/reference.mjs', [imports(true), frame, report, ''].join('\n'));
    write(
      'edge/src/main.ts',
      ['// @ts-nocheck', imports(false), frame, 'export const done = true;', report, ''].join('\n')
    );
    const reference = run(path.join(app, 'reference.mjs')).at;
    expect(reference).toEqual([
      `${path.join(app, 'orig/name#part.ts')}:4:9`,
      `${path.join(app, 'orig/inline#part.tsx')}:5:9`,
      `${path.join(app, 'orig/suffix.tsx')}:6:9`,
      `${pathToFileURL(path.join(app, 'lib/lone.ref.mjs')).href}:2:11`,
    ]);
    // Node ignores a directive with text after its URL; esbuild, which compiles the file in a
    // Vite build without the plugin, reads it. The plugin reads it as esbuild does.
    const expected = [...reference.slice(0, 3), `${path.join(app, 'orig/lone.tsx')}:3:9`];
    expect(run(await viteBuild(app, 'edge', true))).toEqual({
      at: expected,
      layers: [1, 1, 1, 1],
    });
    const bundle = await rollup({
      input: path.join(app, 'src/main.ts'),
      plugins: [structObservations(), typescriptPlugin()],
    });
    const { output } = await bundle.write({
      dir: path.join(app, 'dist/rollup-edge'),
      format: 'es',
      sourcemap: true,
    });
    await bundle.close();
    expect(run(path.join(app, 'dist/rollup-edge', output[0].fileName))).toEqual({
      at: expected,
      layers: [1, 1, 1, 1],
    });
  });

  it('leaves a file whose own map is indexed, unreadable or names URL sources unguarded, with its directive', async () => {
    const app = viteApp('indexed', 'module');
    const compiled = ts.transpileModule(
      '\n\n\n\n\n\n\n\n\nexport function sectioned(n: number): never {\n  throw new Error("sectioned " + n);\n}\n',
      {
        fileName: path.join(app, 'orig/sectioned.tsx'),
        compilerOptions: {
          module: ts.ModuleKind.ESNext,
          target: ts.ScriptTarget.ES2022,
          sourceMap: true,
          jsx: ts.JsxEmit.Preserve,
        },
      }
    );
    const flat = { ...JSON.parse(compiled.sourceMapText!), sources: ['../orig/sectioned.tsx'] };
    const indexed = { version: 3, sections: [{ offset: { line: 0, column: 0 }, map: flat }] };
    const text = `${compiled.outputText.replace(/\/\/# sourceMappingURL=.*$/m, '')}//# sourceMappingURL=data:application/json;base64,${Buffer.from(JSON.stringify(indexed)).toString('base64')}\n`;
    const file = write('indexed/lib/sectioned.jsx', text);
    const lost = write(
      'indexed/lib/lost.js',
      'export function lost(n) {\n  return n;\n}\n//# sourceMappingURL=lost.js.map\n'
    );
    const urlMap = (source: string) => ({
      version: 3,
      sources: [source],
      names: [],
      mappings: 'AAAA;AACA;AACA',
    });
    const remote = write(
      'indexed/lib/remote.js',
      `export function remote(n) {\n  throw new Error("remote " + n);\n}\n//# sourceMappingURL=data:application/json;base64,${Buffer.from(JSON.stringify(urlMap('https://example.invalid/original.ts'))).toString('base64')}\n`
    );
    const packed = write(
      'indexed/lib/packed.js',
      'export function packed(n) {\n  return n + 1;\n}\n//# sourceMappingURL=packed.js.map\n'
    );
    write('indexed/lib/packed.js.map', JSON.stringify(urlMap('webpack:///src/original.ts')));
    // Maps whose five-field mappings name an entry of a missing or null `names`.
    const nameless = write(
      'indexed/lib/nameless.js',
      `export function nameless(n) {\n  return n + 2;\n}\n//# sourceMappingURL=data:application/json;base64,${Buffer.from(JSON.stringify({ version: 3, sources: ['../orig/nameless.ts'], mappings: 'AAAAA;AACA;AACA' })).toString('base64')}\n`
    );
    const nullNames = write(
      'indexed/lib/null-names.js',
      'export function nullNames(n) {\n  return n + 3;\n}\n//# sourceMappingURL=null-names.js.map\n'
    );
    write(
      'indexed/lib/null-names.js.map',
      JSON.stringify({
        version: 3,
        sources: ['../orig/null-names.ts'],
        names: null,
        mappings: 'AAAAA;AACA;AACA',
      })
    );
    write(
      'indexed/src/main.ts',
      [
        '// @ts-nocheck',
        'import { sectioned } from "../lib/sectioned.jsx";',
        'import { lost } from "../lib/lost.js";',
        'import { remote } from "../lib/remote.js";',
        'import { packed } from "../lib/packed.js";',
        'import { nameless } from "../lib/nameless.js";',
        'import { nullNames } from "../lib/null-names.js";',
        'let far = "";',
        'try { remote(1); } catch (e) { const f = String(e.stack).split("\\n")[1]; far = f.slice(f.indexOf("(") + 1, -1); }',
        'let at = "";',
        'try { sectioned(1); } catch (e) { const f = String(e.stack).split("\\n")[1]; at = f.slice(f.indexOf("(") + 1, -1); }',
        'export const done = true;',
        'console.log("RESULT " + JSON.stringify({ at, far, value: [lost(5), packed(6), nameless(1), nullNames(1)], layers: [sectioned, lost, remote, packed, nameless, nullNames].map((f) => (String(f).match(/\\.enter\\(\\d/g) ?? []).length) }));',
        '',
      ].join('\n')
    );
    const plugin = structObservations();
    const context = {
      getModuleInfo: () => null,
      error: (m: string): never => {
        throw new Error(m);
      },
    };
    plugin.buildStart.call(context);
    expect(plugin.load.call(context, file)).toBeNull();
    expect(plugin.load.call(context, lost)).toBeNull();
    expect(plugin.load.call(context, remote)).toBeNull();
    expect(plugin.load.call(context, packed)).toBeNull();
    expect(plugin.load.call(context, nameless)).toBeNull();
    expect(plugin.load.call(context, nullNames)).toBeNull();
    const plain = run(await viteBuild(app, 'plain', false));
    expect(run(await viteBuild(app, 'guarded', true))).toEqual({
      ...plain,
      layers: [0, 0, 0, 0, 0, 0],
    });
    const bundle = await rollup({
      input: path.join(app, 'src/main.ts'),
      plugins: [structObservations(), typescriptPlugin()],
    });
    const { output } = await bundle.write({
      dir: path.join(app, 'dist/rollup'),
      format: 'es',
      sourcemap: true,
    });
    await bundle.close();
    const mapped = JSON.parse(
      readFileSync(path.join(app, 'dist/rollup', `${output[0].fileName}.map`), 'utf8')
    );
    expect(mapped.sources.some((source: string) => /https?:|webpack:/.test(source))).toBe(false);
    expect(run(path.join(app, 'dist/rollup', output[0].fileName)).layers).toEqual([
      0, 0, 0, 0, 0, 0,
    ]);
  });

  it('leaves loading a TypeScript file with its own map to a TypeScript plugin in plain Rollup', async () => {
    write(
      'rollup/lib/typed.ts',
      `export function typed(n: number): number {\n  return n * 7;\n}\n//# sourceMappingURL=data:application/json;base64,${Buffer.from(JSON.stringify({ version: 3, sources: ['../orig/typed.ts'], names: [], mappings: 'AAAA;AACA;AACA' })).toString('base64')}\n`
    );
    const input = write(
      'rollup/src/typed-main.ts',
      'import { typed } from "../lib/typed.ts";\nexport function seven(): number {\n  return typed(1);\n}\n'
    );
    // Like @rollup/plugin-typescript, it compiles in `load`.
    const loadCompiler = {
      name: 'ts-load',
      load(id: string) {
        if (!id.endsWith('.ts')) return null;
        const out = ts.transpileModule(readFileSync(id, 'utf8'), {
          fileName: id,
          compilerOptions: {
            module: ts.ModuleKind.ESNext,
            target: ts.ScriptTarget.ES2022,
            sourceMap: true,
          },
        });
        return {
          code: out.outputText.replace(/\/\/# sourceMappingURL=.*$/m, ''),
          map: out.sourceMapText!,
        };
      },
    };
    const bundle = await rollup({ input, plugins: [structObservations(), loadCompiler] });
    const { output } = await bundle.generate({ format: 'es' });
    await bundle.close();
    expect(output[0].code).not.toContain(': number');
    expect(output[0].code).toContain('id: "@acme/rollup/src/typed-main.ts"');
    expect(output[0].code).not.toContain('id: "@acme/rollup/lib/typed.ts"');
  });

  it("keeps each environment's loaded maps when Vite builds environments at once with one plugin", () => {
    const dataUrl = (map: object) =>
      `data:application/json;base64,${Buffer.from(JSON.stringify(map)).toString('base64')}`;
    const flat = { version: 3, sources: ['../orig/s.ts'], names: [], mappings: 'AAAA;AACA;AACA' };
    const indexed = write(
      'rollup/lib/shared-indexed.jsx',
      `export function sectioned(n) {\n  return n;\n}\n//# sourceMappingURL=${dataUrl({ version: 3, sections: [{ offset: { line: 0, column: 0 }, map: flat }] })}\n`
    );
    const mapped = write(
      'rollup/lib/shared-mapped.js',
      `export function mapped(n) {\n  return n;\n}\n//# sourceMappingURL=${dataUrl(flat)}\n`
    );
    const plugin = structObservations();
    plugin.configResolved({ root: app });
    const environment = (name: string) => ({
      environment: { name, config: { consumer: 'server' } },
      getModuleInfo: () => null,
      error: (m: string): never => {
        throw new Error(m);
      },
    });
    const first = environment('ssr');
    const second = environment('api');
    clearUnchangedFiles();
    plugin.buildStart.call(first);
    expect(plugin.load.call(first, indexed)).toBeNull();
    const loaded = plugin.load.call(first, mapped)!;
    // The second environment starts while the first is between its loads and transforms.
    plugin.buildStart.call(second);
    const unguarded = plugin.transform.call(first, readFileSync(indexed, 'utf8'), indexed)!;
    expect(unguarded.code).toBeUndefined();
    expect(unguarded.meta['struct-observations'].guarded).toBe(false);
    expect(unchangedFiles().files).toContainEqual(
      expect.objectContaining({ file: indexed, reason: 'source_map_error' })
    );
    const guarded = plugin.transform.call(first, loaded.code, mapped)!;
    expect(guarded.meta['struct-observations'].guarded).toBe(true);
    expect(guarded.code!.match(/\.enter\(\d/g)).toHaveLength(1);
  });

  describe('with a build cache', () => {
    const policy = path.join(root, 'policy');
    const input = path.join(policy, 'src/policy.js');
    const guardCount = async (cache: RollupCache | undefined, plugin = structObservations()) => {
      const bundle = await rollup({ input, cache, plugins: [plugin] });
      const { output } = await bundle.generate({ format: 'es', sourcemap: true });
      await bundle.close();
      return {
        cache: bundle.cache!,
        guards: (output[0].code.match(/\.enter\(\d/g) ?? []).length,
        ids: [...output[0].code.matchAll(/id: "([^"]+)"/g)].map((m) => m[1]),
        sources: output[0].map!.sources.map((source) => path.basename(source)),
      };
    };
    beforeEach(() => {
      rmSync(policy, { recursive: true, force: true });
      write('policy/package.json', JSON.stringify({ name: '@acme/old-name', private: true }));
      write(
        'policy/lib/mapped.js',
        'export function mapped(a) {\n  return a * 2;\n}\n//# sourceMappingURL=mapped.js.map\n'
      );
      write(
        'policy/lib/mapped.js.map',
        JSON.stringify({
          version: 3,
          sources: ['../orig/a.ts'],
          names: [],
          mappings: 'AAAA;AACA;AACA',
        })
      );
      write(
        'policy/src/policy.js',
        'import { mapped } from "../lib/mapped.js";\nexport function p(a) {\n  return mapped(a) + 1;\n}\n'
      );
    });

    it('guards again when the off switch or the globs change', async () => {
      process.env.STRUCT_OBSERVATIONS = 'off';
      const off = await guardCount(undefined);
      expect(off.guards).toBe(0);
      delete process.env.STRUCT_OBSERVATIONS;
      const on = await guardCount(off.cache);
      expect(on.guards).toBe(2);
      process.env.STRUCT_OBSERVATIONS = 'off';
      expect((await guardCount(on.cache)).guards).toBe(0);
      delete process.env.STRUCT_OBSERVATIONS;
      expect(
        (
          await guardCount(
            on.cache,
            structObservations({ exclude: ['@acme/old-name/src/policy.js'] })
          )
        ).guards
      ).toBe(1);
      expect((await guardCount(on.cache)).guards).toBe(2);
    });

    it('guards again when the package manifest or the own map changes, and lists both as transform dependencies', async () => {
      const plugin = structObservations({ include: ['@acme/new-name/**'] });
      const before = await guardCount(undefined, plugin);
      expect(before.guards).toBe(0);
      write(
        'policy/package.json',
        JSON.stringify({ name: '@acme/new-name', version: '1.0.0', private: true })
      );
      const renamed = await guardCount(before.cache, plugin);
      expect(renamed.ids.sort()).toEqual([
        '@acme/new-name/lib/mapped.js',
        '@acme/new-name/src/policy.js',
      ]);
      expect(renamed.sources).toContain('a.ts');
      const mappedId = path.join(policy, 'lib/mapped.js');
      const dependencies = renamed.cache.modules.find(
        (m) => m.id === mappedId
      )!.transformDependencies;
      expect(dependencies).toEqual(
        expect.arrayContaining([
          path.join(policy, 'package.json'),
          path.join(policy, 'lib/mapped.js.map'),
        ])
      );
      write(
        'policy/lib/mapped.js.map',
        JSON.stringify({
          version: 3,
          sources: ['../orig/b.ts'],
          names: [],
          mappings: 'AAAA;AACA;AACA',
        })
      );
      const remapped = await guardCount(renamed.cache, plugin);
      expect(remapped.sources).toContain('b.ts');
      expect(remapped.sources).not.toContain('a.ts');
      expect(remapped.guards).toBe(2);
    });

    it("leaves a cached module to later plugins' cache checks when its own state is unchanged", async () => {
      let suffix = 'one';
      const calls: string[] = [];
      const second = {
        name: 'second',
        transform(code: string, id: string) {
          return id.endsWith('policy.js') ? `${code}\nexport const tag = "${suffix}";\n` : null;
        },
        shouldTransformCachedModule({ id }: { id: string }) {
          calls.push(path.basename(id));
          return suffix !== 'one';
        },
      };
      const build = async (cache?: RollupCache) => {
        const bundle = await rollup({ input, cache, plugins: [structObservations(), second] });
        const { output } = await bundle.generate({ format: 'es' });
        await bundle.close();
        return { cache: bundle.cache!, code: output[0].code };
      };
      const first = await build();
      expect(first.code).toContain('"one"');
      suffix = 'two';
      const again = await build(first.cache);
      expect(calls).toEqual(expect.arrayContaining(['policy.js', 'mapped.js']));
      expect(again.code).toContain('"two"');
      expect(again.code.match(/\.enter\(\d/g)).toHaveLength(2);
    });

    it('invalidates cached modules when preserveFileTracing changes and leaves unchanged settings to later plugins', async () => {
      const ftEntry = write(
        'policy/src/ft.js',
        [
          'import { readFileSync } from "node:fs";',
          'export function helper(file) {',
          '  return readFileSync(file, "utf8");',
          '}',
          'export function sibling(n) {',
          '  return n + 1;',
          '}',
          '',
        ].join('\n')
      );
      const countGuardsIn = (code: string, fnName: string): number => {
        const start = code.indexOf(`function ${fnName}(`);
        if (start === -1) return 0;
        const nextFn = code.indexOf('function ', start + 1);
        const slice = nextFn === -1 ? code.slice(start) : code.slice(start, nextFn);
        return (slice.match(/\.enter\(\d/g) ?? []).length;
      };
      const buildFt = async (
        cache: RollupCache | undefined,
        preserveFileTracing?: boolean | 'function' | 'file',
        extraPlugins: any[] = []
      ) => {
        const opts = preserveFileTracing === undefined ? {} : { preserveFileTracing };
        const bundle = await rollup({
          input: ftEntry,
          external: ['node:fs'],
          cache,
          plugins: [structObservations(opts), ...extraPlugins],
        });
        const { output } = await bundle.generate({ format: 'es' });
        await bundle.close();
        const code = output[0].code;
        return {
          cache: bundle.cache!,
          code,
          helper: countGuardsIn(code, 'helper'),
          sibling: countGuardsIn(code, 'sibling'),
        };
      };

      const step1 = await buildFt(undefined, false);
      expect([step1.helper, step1.sibling]).toEqual([1, 1]);

      const step2 = await buildFt(step1.cache, 'function');
      expect([step2.helper, step2.sibling]).toEqual([0, 1]);

      const step3 = await buildFt(step2.cache, 'file');
      expect([step3.helper, step3.sibling]).toEqual([0, 0]);

      const step4 = await buildFt(step3.cache, false);
      expect([step4.helper, step4.sibling]).toEqual([1, 1]);

      // Unchanged preserveFileTracing still returns null from shouldTransformCachedModule
      // so later plugins' cache checks run.
      const laterChecked: string[] = [];
      const later = {
        name: 'later-cache-check',
        shouldTransformCachedModule({ id }: { id: string }) {
          laterChecked.push(path.basename(id));
          return false;
        },
      };
      const step5 = await buildFt(step4.cache, false, [later]);
      expect(laterChecked).toContain('ft.js');
      expect([step5.helper, step5.sibling]).toEqual([1, 1]);
    });

    it('rebuilds in watch mode when only the own map or the manifest changes', async () => {
      const plugin = structObservations({ include: ['@acme/new-name/**'] });
      const watcher = watch({
        input,
        plugins: [plugin],
        output: { dir: path.join(policy, 'dist'), format: 'es', sourcemap: true },
        watch: { skipWrite: false, buildDelay: 50 },
      });
      const results: string[] = [];
      try {
        const built = () =>
          new Promise<string>((resolve, reject) => {
            const listener = (event: any) => {
              if (event.code === 'BUNDLE_END') {
                event.result.close();
                watcher.off('event', listener);
                resolve(
                  readFileSync(path.join(policy, 'dist/policy.js'), 'utf8') +
                    readFileSync(path.join(policy, 'dist/policy.js.map'), 'utf8')
                );
              } else if (event.code === 'ERROR') {
                watcher.off('event', listener);
                reject(event.error);
              }
            };
            watcher.on('event', listener);
          });
        results.push(await built());
        const next = built();
        await new Promise((r) => setTimeout(r, 300));
        write(
          'policy/package.json',
          JSON.stringify({ name: '@acme/new-name', version: '1.0.0', private: true })
        );
        results.push(await next);
        const last = built();
        await new Promise((r) => setTimeout(r, 300));
        write(
          'policy/lib/mapped.js.map',
          JSON.stringify({
            version: 3,
            sources: ['../orig/b.ts'],
            names: [],
            mappings: 'AAAA;AACA;AACA',
          })
        );
        results.push(await last);
        // Only the compiled file itself changes: loading it here must still watch it.
        const edited = built();
        await new Promise((r) => setTimeout(r, 300));
        write(
          'policy/lib/mapped.js',
          'export function mapped(a) {\n  return a * 3;\n}\n//# sourceMappingURL=mapped.js.map\n'
        );
        results.push(await edited);
      } finally {
        await watcher.close();
      }
      expect(results[0]).not.toMatch(/\.enter\(\d/);
      expect(results[1]).toContain('id: "@acme/new-name/src/policy.js"');
      expect(results[1]).toContain('orig/a.ts');
      expect(results[2]).toContain('orig/b.ts');
      expect(results[2]).not.toContain('orig/a.ts');
      expect(results[2].match(/\.enter\(\d/g)).toHaveLength(2);
      expect(results[3]).toContain('a * 3');
      expect(results[3].match(/\.enter\(\d/g)).toHaveLength(2);
    });
  });
});

describe('chunkRunsStrict', () => {
  it.each([
    ['a.mjs', 'function f() {}', true],
    ['a.js', 'import x from "x";\nf(x);', true],
    ['a.js', 'export const x = 1;', true],
    ['a.js', 'console.log(import.meta.url);', true],
    ['a.js', 'await Promise.resolve();', true],
    ['a.js', '"use strict";\nfunction f() {}', true],
    ['a.cjs', "/* banner */\n'use strict';\nf();", true],
    ['a.js', 'function f() {}', false],
    ['a.js', '"use\\x20strict";\nf();', false],
    ['a.js', 'f();\n"use strict";', false],
    ['a.js', '(function () { "use strict"; })();', false],
    ['a.js', 'const s = "import.meta";', false],
  ])('%s %j → %s', (fileName, code, strict) => {
    expect(chunkRunsStrict(fileName, code)).toBe(strict);
  });
});
