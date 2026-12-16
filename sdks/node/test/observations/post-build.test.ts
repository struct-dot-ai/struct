import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import {
  cpSync,
  existsSync,
  lstatSync,
  statSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  realpathSync,
  rmSync,
  symlinkSync,
  chmodSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import * as path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

import { decode } from '@jridgewell/sourcemap-codec';
import ts from 'typescript';
import { afterAll, afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

/** Failures the write tests switch on inside the command's own fs calls. */
const inject = vi.hoisted(() => ({ rename: false, partialWrite: false }));
vi.mock('node:fs', async (importOriginal) => {
  const fs = await importOriginal<typeof import('node:fs')>();
  const fail = (code: string) => Object.assign(new Error(`${code}: injected`), { code });
  const renameSync: typeof fs.renameSync = (from, to) => {
    if (inject.rename) throw fail('EACCES');
    return fs.renameSync(from, to);
  };
  const writeFileSync = ((target: unknown, data: unknown, options?: unknown) => {
    if (inject.partialWrite && typeof target === 'number') {
      fs.writeSync(target, String(data).slice(0, 16));
      throw fail('ENOSPC');
    }
    return (fs.writeFileSync as (...args: unknown[]) => void)(target, data, options);
  }) as typeof fs.writeFileSync;
  return { ...fs, default: { ...fs, renameSync, writeFileSync }, renameSync, writeFileSync };
});

import { createLoadHook } from '../../src/observations/load-hook.js';
import { relativeSourcePath } from '../../src/observations/load-transform.js';
import { runCli } from '../../src/observations/post-build-cli.js';
import {
  bundleReason,
  nodeFormat,
  transformCompiledOutput,
} from '../../src/observations/post-build.js';
import {
  GUARD_MARKER,
  clearPackageCache,
  clearUnchangedFiles,
} from '../../src/observations/transform/index.js';

const root = realpathSync(mkdtempSync(path.join(tmpdir(), 'struct-obs-post-build-')));
afterAll(() => rmSync(root, { recursive: true, force: true }));

function write(file: string, text: string): string {
  const full = path.join(root, file);
  mkdirSync(path.dirname(full), { recursive: true });
  writeFileSync(full, text);
  return full;
}

const PRICING = [
  'export function quote(items: number, unit: number): { total: number } {',
  '  return { total: items * unit };',
  '}',
  '',
  'export function fail(n: number): never {',
  '  throw new Error("no stock for " + n);',
  '}',
  '',
].join('\n');

/** Compiles TypeScript as tsc does, with an external or inline map, into `out`. */
function tsc(
  app: string,
  name: string,
  module: ts.ModuleKind,
  map: 'external' | 'inline' | 'none'
) {
  const sourceFile = path.join(app, 'src', `${name}.ts`);
  write(path.relative(root, sourceFile), PRICING);
  const outDir = path.join(app, 'dist');
  const result = ts.transpileModule(PRICING, {
    fileName: sourceFile,
    compilerOptions: {
      module,
      target: ts.ScriptTarget.ES2022,
      strict: true,
      sourceMap: map === 'external',
      inlineSourceMap: map === 'inline',
      outDir,
      rootDir: path.join(app, 'src'),
    },
  });
  // transpileModule leaves the map's sources relative to the source; place them as tsc does.
  const outFile = path.join(outDir, `${name}.js`);
  let code = result.outputText;
  if (map === 'external') {
    const parsed = JSON.parse(result.sourceMapText!);
    parsed.sources = [path.relative(outDir, sourceFile)];
    write(path.relative(root, `${outFile}.map`), JSON.stringify(parsed));
  }
  write(path.relative(root, outFile), code);
  return outFile;
}

const hash = (dir: string): string => {
  const h = createHash('sha256');
  const walk = (d: string) => {
    for (const e of readdirSync(d, { withFileTypes: true }).sort((a, b) =>
      a.name.localeCompare(b.name)
    )) {
      const f = path.join(d, e.name);
      if (e.isDirectory()) walk(f);
      else h.update(e.name).update(readFileSync(f));
    }
  };
  walk(dir);
  return h.digest('hex');
};

beforeEach(() => {
  clearPackageCache();
  clearUnchangedFiles();
});
afterEach(() => vi.restoreAllMocks());

/** Runs `m.quote(7, 6)` or `m.fail(3)` on `file` in a fresh Node, with source maps on. */
function runPricing(file: string, fn: 'quote' | 'fail') {
  const call = fn === 'quote' ? 'm.quote(7, 6)' : 'm.fail(3)';
  const script = `import(${JSON.stringify(pathToFileURL(file).href)}).then((m) => { let out; try { out = { value: ${call} }; } catch (e) { out = { at: String(e.stack).split("\\n")[1].trim() }; } out.guarded = /__struct_obs_m\\d*\\.enter\\(/.test(String(m.quote)); console.log("RESULT " + JSON.stringify(out)); });`;
  const child = spawnSync(process.execPath, ['--enable-source-maps', '-e', script], {
    encoding: 'utf8',
  });
  expect(child.status, child.stderr).toBe(0);
  return JSON.parse(
    child.stdout
      .split('\n')
      .find((l) => l.startsWith('RESULT '))!
      .slice(7)
  );
}

let fixtures = 0;

/**
 * A fresh, untransformed build tree for one test: tsc output for CommonJS (external, inline and
 * no map) and ES modules, a sloppy file, a test file, a dependency and two bundles.
 */
function compiledApps() {
  const base = `apps-${++fixtures}`;
  const cjsApp = path.join(root, base, 'cjs');
  const esmApp = path.join(root, base, 'esm');
  write(`${base}/cjs/package.json`, JSON.stringify({ name: '@acme/cjs' }));
  write(`${base}/esm/package.json`, JSON.stringify({ name: '@acme/esm', type: 'module' }));
  const cjsExternal = tsc(cjsApp, 'pricing', ts.ModuleKind.CommonJS, 'external');
  const cjsInline = tsc(cjsApp, 'inline', ts.ModuleKind.CommonJS, 'inline');
  const cjsNone = tsc(cjsApp, 'nomap', ts.ModuleKind.CommonJS, 'none');
  const esmExternal = tsc(esmApp, 'pricing', ts.ModuleKind.ESNext, 'external');
  write(
    `${base}/cjs/dist/sloppy.js`,
    'function legacy(name) {\n  return "hello " + name;\n}\nmodule.exports = { legacy };\n'
  );
  write(
    `${base}/cjs/dist/pricing.test.js`,
    '"use strict";\nfunction t() {\n  return 1;\n}\nexports.t = t;\n'
  );
  write(
    `${base}/cjs/dist/node_modules/dep/index.js`,
    '"use strict";\nfunction dep() {\n  return 1;\n}\nexports.dep = dep;\n'
  );
  const esbuildBundle = write(
    `${base}/cjs/dist/bundle.js`,
    '"use strict";\nvar __commonJS = (cb, mod) => function __require() { return mod; };\nfunction run() {\n  return 1;\n}\nexports.run = run;\n'
  );
  const mappedBundle = write(
    `${base}/cjs/dist/bundle2.js`,
    '"use strict";\nfunction a() {\n  return 1;\n}\nexports.a = a;\n//# sourceMappingURL=bundle2.js.map\n'
  );
  write(
    `${base}/cjs/dist/bundle2.js.map`,
    JSON.stringify({
      version: 3,
      sources: ['../src/a.ts', '../src/b.ts'],
      names: [],
      mappings: 'AAAA',
    })
  );
  const files = { cjsExternal, cjsInline, cjsNone, esmExternal };
  return {
    base: path.join(root, base),
    dists: [path.join(cjsApp, 'dist'), path.join(esmApp, 'dist')],
    files,
    originals: new Map(Object.values(files).map((file) => [file, readFileSync(file, 'utf8')])),
    esbuildBundle,
    mappedBundle,
  };
}

describe('the post-build command', () => {
  it('reads the module format as Node does', () => {
    const { base, files } = compiledApps();
    expect(nodeFormat(files.cjsExternal)).toBe('commonjs');
    expect(nodeFormat(files.esmExternal)).toBe('module');
    expect(nodeFormat(path.join(base, 'esm/dist/x.cjs'))).toBe('commonjs');
    expect(nodeFormat(path.join(base, 'cjs/dist/x.mjs'))).toBe('module');
  });

  it('guards compiled files, refuses bundles, and leaves the rest as they are', () => {
    const { base, dists, esbuildBundle, mappedBundle } = compiledApps();
    const report = transformCompiledOutput(dists, { rootDir: base });
    const by = Object.fromEntries(report.files.map((o) => [path.relative(base, o.file), o]));
    expect(by['cjs/dist/pricing.js']).toMatchObject({ result: 'guarded', map: 'composed' });
    expect(by['cjs/dist/inline.js']).toMatchObject({ result: 'guarded', map: 'composed' });
    expect(by['cjs/dist/nomap.js']).toMatchObject({ result: 'guarded', map: 'none' });
    expect(by['esm/dist/pricing.js']).toMatchObject({ result: 'guarded', map: 'composed' });
    expect(by['cjs/dist/sloppy.js']).toMatchObject({ result: 'unchanged' });
    expect(by['cjs/dist/pricing.test.js']).toMatchObject({ result: 'unchanged' });
    expect(by['cjs/dist/node_modules/dep/index.js']).toBeUndefined();
    expect(by['cjs/dist/bundle.js']).toMatchObject({
      result: 'bundle',
      reason: expect.stringMatching(/esbuild runtime/),
    });
    expect(by['cjs/dist/bundle2.js']).toMatchObject({
      result: 'bundle',
      reason: 'its source map lists 2 source files',
    });
    expect(report).toMatchObject({ guarded: 4, bundles: 2, failed: 0 });
    expect(readFileSync(esbuildBundle, 'utf8')).not.toContain(GUARD_MARKER);
    expect(readFileSync(mappedBundle, 'utf8')).not.toContain(GUARD_MARKER);
  });

  it('produces exactly the code the load hook produces for the same file', () => {
    const { base, dists, originals } = compiledApps();
    const hooked = new Map(
      [...originals].map(([file, original]) => {
        const format = nodeFormat(file);
        const hook = createLoadHook({ rootDir: base });
        return [
          file,
          hook(pathToFileURL(file).href, { format }, () => ({ format, source: original })),
        ];
      })
    );
    expect(transformCompiledOutput(dists, { rootDir: base })).toMatchObject({ guarded: 4 });
    for (const [file, result] of hooked) expectHookOutput(file, result.source as string);
  });

  it('keeps values, and stack positions through the source maps', () => {
    const { base, dists, files } = compiledApps();
    const before = Object.fromEntries(
      Object.entries(files).map(([name, file]) => [name, runPricing(file, 'fail').at as string])
    );
    expect(transformCompiledOutput(dists, { rootDir: base })).toMatchObject({ guarded: 4 });
    for (const [name, file] of Object.entries(files)) {
      expect(runPricing(file, 'quote')).toEqual({ value: { total: 42 }, guarded: true });
      const after = runPricing(file, 'fail').at;
      if (name === 'cjsNone')
        expect(after.split(':').at(-2)).toBe(before.cjsNone.split(':').at(-2));
      else {
        expect(after).toBe(before[name]);
        expect(after).toContain('src/');
      }
    }
  });

  it('changes nothing when run again', () => {
    const { base, dists } = compiledApps();
    expect(transformCompiledOutput(dists, { rootDir: base })).toMatchObject({ guarded: 4 });
    const hashes = dists.map(hash);
    const report = transformCompiledOutput(dists, { rootDir: base });
    expect(report).toMatchObject({ guarded: 0, alreadyGuarded: 4, bundles: 2, failed: 0 });
    expect(dists.map(hash)).toEqual(hashes);
  });

  it('names a bundle by its runtime or its source map', () => {
    expect(bundleReason('var x = __webpack_require__(1);', undefined)).toMatch(/webpack/);
    expect(bundleReason('__vite_ssr_import__("x")', undefined)).toMatch(/Vite/);
    expect(bundleReason('function f() {}', '{"version":3,"sources":["a.ts"]}')).toBeNull();
    expect(bundleReason('function f() {}', '{"version":3,"sources":["a.ts","b.ts","c.ts"]}')).toBe(
      'its source map lists 3 source files'
    );
    expect(bundleReason('var m = __esm(() => {});', undefined)).toMatch(/esbuild/);
    expect(bundleReason('const p = parcelRequire("a");', undefined)).toMatch(/Parcel/);
  });

  it('takes no string or comment that names a bundler runtime for one', () => {
    for (const text of [
      "export function marker() {\n  return '__webpack_require__';\n}\n",
      'export function marker() {\n  return `__toESM ${1}`;\n}\n',
      '// built without __vite_ssr_import__\nexport function f() {\n  return 1;\n}\n',
      'export const __esmLike = 1; /* __esm( */\n',
    ])
      expect(bundleReason(text, undefined)).toBeNull();
    write('marker/package.json', JSON.stringify({ name: '@acme/marker', type: 'module' }));
    const file = write(
      'marker/dist/marker.mjs',
      "export function marker() {\n  return '__webpack_require__';\n}\n"
    );
    expect(transformCompiledOutput([file], { rootDir: path.join(root, 'marker') })).toMatchObject({
      guarded: 1,
      bundles: 0,
    });
    expect(evaluate(file, 'm.marker()').value).toBe('__webpack_require__');
  });

  it('names a source on another Windows drive by file URL, not a relative path', () => {
    expect(relativeSourcePath('D:\\dist', 'C:\\src\\a.ts', path.win32)).toBeNull();
    expect(relativeSourcePath('D:\\dist', 'D:\\src\\we#ird.ts', path.win32)).toBe(
      '../src/we%23ird.ts'
    );
    expect(relativeSourcePath('/app/dist', '/app/src/a?b.ts', path.posix)).toBe('../src/a%3Fb.ts');
  });

  it('reports an unreadable source map without changing the file', () => {
    const file = write(
      'cjs2/dist/bad.js',
      '"use strict";\nfunction a() {\n  return 1;\n}\nexports.a = a;\n//# sourceMappingURL=bad.js.map\n'
    );
    write('cjs2/dist/bad.js.map', '{ not json');
    write('cjs2/package.json', JSON.stringify({ name: '@acme/cjs2' }));
    const report = transformCompiledOutput([path.join(root, 'cjs2/dist')]);
    expect(report.files[0]).toMatchObject({
      result: 'failed',
      reason: expect.stringMatching(/source map can't be read/),
    });
    expect(readFileSync(file, 'utf8')).not.toContain(GUARD_MARKER);
  });

  it('applies exclude globs', () => {
    write('glob/package.json', JSON.stringify({ name: '@acme/glob' }));
    const a = write(
      'glob/dist/a.js',
      '"use strict";\nfunction a() {\n  return 1;\n}\nexports.a = a;\n'
    );
    const b = write(
      'glob/dist/b.js',
      '"use strict";\nfunction b() {\n  return 1;\n}\nexports.b = b;\n'
    );
    const report = transformCompiledOutput([path.join(root, 'glob/dist')], {
      rootDir: path.join(root, 'glob'),
      exclude: ['dist/b.js'],
    });
    expect(report).toMatchObject({ guarded: 1, unchanged: 1 });
    expect(readFileSync(a, 'utf8')).toContain(GUARD_MARKER);
    expect(readFileSync(b, 'utf8')).not.toContain(GUARD_MARKER);
  });
});

/** A guarded file's code and its appended inline map. */
function splitMap(text: string): {
  code: string;
  map: { sources: string[] } & Record<string, unknown>;
} {
  const at = text.lastIndexOf('\n//# sourceMappingURL=data:');
  const url = text.slice(at).trim().slice('//# sourceMappingURL='.length);
  const map = JSON.parse(Buffer.from(url.slice(url.indexOf(',') + 1), 'base64').toString('utf8'));
  return { code: text.slice(0, at), map };
}

/** The file's path inside the package whose package.json is nearest above it. */
function pathInPackage(file: string): string {
  let dir = path.dirname(file);
  while (!existsSync(path.join(dir, 'package.json'))) dir = path.dirname(dir);
  return path.relative(dir, file).split(path.sep).join('/');
}

/**
 * The file holds the load hook's code and map for it. It records the file's path inside its
 * package where the hook records the absolute path, and its map names sources relative to the
 * file, so the build tree can move (the hook runs where the app runs and names them by URL).
 */
function expectHookOutput(file: string, hooked: string): void {
  const ours = splitMap(readFileSync(file, 'utf8'));
  const theirs = splitMap(hooked);
  const real = realpathSync(file);
  const absolute = `file: ${JSON.stringify(real)}`;
  const recorded = `file: ${JSON.stringify(pathInPackage(real))}`;
  expect(ours.code).toContain(recorded);
  expect(ours.code).not.toContain(path.dirname(real));
  expect(ours.code).toBe(theirs.code.replace(absolute, recorded));
  // The shorter path moves what follows it on its line; every mapping is otherwise the same.
  const at = theirs.code.indexOf(absolute);
  const line = theirs.code.slice(0, at).split('\n').length - 1;
  const column = at - (theirs.code.lastIndexOf('\n', at - 1) + 1);
  const moved = decode(theirs.map.mappings).map((segments, index) =>
    index !== line
      ? segments
      : segments.map(([generated, ...rest]) => [
          generated > column ? generated + recorded.length - absolute.length : generated,
          ...rest,
        ])
  );
  expect(decode(ours.map.mappings)).toEqual(moved);
  expect(ours.map.file).toBe(path.basename(file));
  expect(JSON.stringify(ours.map)).not.toContain(path.dirname(real));
  const rest = (map: Record<string, unknown>) => ({
    ...map,
    file: undefined,
    mappings: undefined,
    sources: undefined,
    sourceRoot: undefined,
  });
  expect(rest(ours.map)).toEqual(rest(theirs.map));
  // Each source resolved as Node resolves it: sourceRoot first, an absolute path as a path.
  const where = (map: { sources: string[]; sourceRoot?: unknown }) =>
    map.sources.map((s) => {
      const joined = (typeof map.sourceRoot === 'string' ? map.sourceRoot : '') + s;
      return path.isAbsolute(joined) ? joined : fileURLToPath(new URL(joined, pathToFileURL(file)));
    });
  expect(where(ours.map)).toEqual(where(theirs.map));
}

/** Runs \`expr\` in a fresh Node on the module \`file\` exports as \`m\`, with source maps on. */
function evaluate(file: string, expr: string): { value?: unknown; at?: string } {
  const script = `import(${JSON.stringify(pathToFileURL(file).href)}).then((m) => { let out; try { out = { value: ${expr} }; } catch (e) { out = { at: String(e.stack).split("\\n")[1].trim() }; } console.log("RESULT " + JSON.stringify(out)); });`;
  const child = spawnSync(process.execPath, ['--enable-source-maps', '-e', script], {
    encoding: 'utf8',
  });
  expect(child.status, child.stderr).toBe(0);
  return JSON.parse(
    child.stdout
      .split('\n')
      .find((l) => l.startsWith('RESULT '))!
      .slice(7)
  );
}

describe('compiled output the command must read as Node does', () => {
  write('edge/package.json', JSON.stringify({ name: '@acme/edge' }));
  const compiled = ts.transpileModule(PRICING, {
    fileName: path.join(root, 'edge/src/pricing.ts'),
    compilerOptions: {
      module: ts.ModuleKind.CommonJS,
      target: ts.ScriptTarget.ES2022,
      sourceMap: true,
    },
  });
  const code = compiled.outputText.replace(/\n\/\/# sourceMappingURL=.*\n?$/, '\n');
  /** A compiled copy named \`name\`, its map pointing at src/<name>.ts, written by \`shape\`. */
  function variant(name: string, shape: (code: string, mapFile: string) => string): string {
    write(`edge/src/${name}.ts`, PRICING);
    const mapFile = path.join(root, 'edge/dist', `${name}.js.map`);
    const map = JSON.parse(compiled.sourceMapText!);
    map.sources = [`../src/${name}.ts`];
    write(path.relative(root, mapFile), JSON.stringify(map));
    return write(`edge/dist/${name}.js`, shape(code, mapFile));
  }

  it('finds the map behind CRLF line ends, a same-line comment, footer lines and a file: URL', () => {
    const files = {
      crlf: variant('crlf', (c) => `${c}//# sourceMappingURL=crlf.js.map\n`.replace(/\n/g, '\r\n')),
      sameLine: variant(
        'same-line',
        (c) => `${c.trimEnd()} //# sourceMappingURL=same-line.js.map\n`
      ),
      footer: variant(
        'footer',
        (c) => `${c}//# sourceMappingURL=footer.js.map\n// one\n// two\nvoid 0;\n// three\n`
      ),
      fileUrl: variant(
        'file-url',
        (c, map) => `${c}//# sourceMappingURL=${pathToFileURL(map).href}\n`
      ),
    };
    const before = Object.fromEntries(
      Object.entries(files).map(([k, f]) => [k, evaluate(f, 'm.fail(3)').at])
    );
    const report = transformCompiledOutput([path.join(root, 'edge/dist')], { rootDir: root });
    for (const [key, file] of Object.entries(files)) {
      expect(report.files.find((o) => o.file === file)).toMatchObject({
        result: 'guarded',
        map: 'composed',
      });
      const at = evaluate(file, 'm.fail(3)').at!;
      // Node itself doesn't follow a file: URL map here; the composed inline map does.
      if (key !== 'fileUrl') expect(at).toBe(before[key]);
      expect(at).toMatch(/edge\/src\/[a-z-]+\.ts:6:9\)$/);
      expect(evaluate(file, 'm.quote(7, 6)').value).toEqual({ total: 42 });
    }
  });

  it('puts the composed map in place of a map comment that ends the file, adding no line', () => {
    const inline = (mapFile: string) =>
      `data:application/json;charset=utf-8;base64,${Buffer.from(readFileSync(mapFile, 'utf8')).toString('base64')}`;
    const ending = {
      external: variant('ends-external', (c) => `${c}//# sourceMappingURL=ends-external.js.map\n`),
      inline: variant('ends-inline', (c, map) => `${c}//# sourceMappingURL=${inline(map)}`),
      block: variant('ends-block', (c) => `${c}/*# sourceMappingURL=ends-block.js.map */\n\n`),
    };
    const footer = variant(
      'not-ending',
      (c) => `${c}//# sourceMappingURL=not-ending.js.map\n// footer\n`
    );
    const lines = (file: string) => readFileSync(file, 'utf8').split('\n').length;
    const before = Object.fromEntries(
      [...Object.values(ending), footer].map((file) => [file, lines(file)])
    );
    transformCompiledOutput([...Object.values(ending), footer], { rootDir: root });
    for (const file of Object.values(ending)) {
      const text = readFileSync(file, 'utf8');
      expect(lines(file), file).toBe(before[file]);
      expect(text.match(/sourceMappingURL=/g)).toHaveLength(1);
      expect(evaluate(file, 'm.fail(3)').at).toMatch(/edge\/src\/ends-[a-z]+\.ts:6:9\)$/);
    }
    expect(lines(footer)).toBe(before[footer]! + 1);
    expect(evaluate(footer, 'm.fail(3)').at).toMatch(/edge\/src\/not-ending\.ts:6:9\)$/);
  });

  it('leaves a sourceMappingURL line inside a template string alone', () => {
    const data = Buffer.from(
      JSON.stringify({ version: 3, sources: ['x.ts'], names: [], mappings: '' })
    ).toString('base64');
    const file = write(
      'edge/dist/template.js',
      `"use strict";\nObject.defineProperty(exports, "__esModule", { value: true });\nexports.banner = banner;\nfunction banner() {\n  return TEXT;\n}\nconst TEXT = \`top\n//# sourceMappingURL=data:application/json;base64,${data}\nend\`;\n`
    );
    const value = evaluate(file, 'm.banner()').value;
    const report = transformCompiledOutput([file], { rootDir: root });
    expect(report.files[0]).toMatchObject({ result: 'guarded', map: 'none' });
    expect(readFileSync(file, 'utf8')).toContain(GUARD_MARKER);
    expect(evaluate(file, 'm.banner()').value).toBe(value);
  });

  it('fails a file whose named map is missing and leaves it unchanged', () => {
    const file = write(
      'edge/dist/lost.js',
      '"use strict";\nfunction lost() {\n  return 1;\n}\nexports.lost = lost;\n//# sourceMappingURL=lost.js.map\n'
    );
    const original = readFileSync(file, 'utf8');
    expect(transformCompiledOutput([file]).files[0]).toMatchObject({
      result: 'failed',
      reason: "its source map can't be read",
    });
    expect(readFileSync(file, 'utf8')).toBe(original);
  });

  it('fails a file whose inline map is empty and leaves it unchanged', () => {
    const file = write(
      'edge/dist/empty-map.js',
      '"use strict";\nfunction empty() {\n  return 1;\n}\nexports.empty = empty;\n//# sourceMappingURL=data:application/json;base64,\n'
    );
    const original = readFileSync(file, 'utf8');
    expect(transformCompiledOutput([file]).files[0]).toMatchObject({
      result: 'failed',
      reason: "its source map can't be read",
    });
    expect(readFileSync(file, 'utf8')).toBe(original);
  });

  it('reads a .js with no package "type" as an ES module when it has module syntax', () => {
    write('amb/package.json', JSON.stringify({ name: '@acme/amb' }));
    const esm = write('amb/dist/m.js', 'export function twice(n) {\n  return n * 2;\n}\n');
    const cjs = write(
      'amb/dist/c.js',
      'function legacy(n) {\n  return n;\n}\nmodule.exports = { legacy };\n'
    );
    const typed = write(
      'typed/package.json',
      JSON.stringify({ name: '@acme/typed', type: 'commonjs' })
    );
    void typed;
    const explicit = write('typed/dist/m.js', 'export function twice(n) {\n  return n * 2;\n}\n');
    expect(nodeFormat(esm)).toBe('module');
    expect(nodeFormat(cjs)).toBe('commonjs');
    expect(nodeFormat(explicit)).toBe('commonjs');
    // Node detects these as ES modules too.
    const awaits = write(
      'amb/dist/tla.js',
      'await Promise.resolve();\nfunction f() {\n  return 1;\n}\nf();\n'
    );
    const shadow = write(
      'amb/dist/shadow.js',
      'const require = () => 1;\nfunction g() {\n  return require();\n}\ng();\n'
    );
    const nested = write(
      'amb/dist/nested.js',
      'function h() {\n  const require = 1;\n  return require;\n}\nmodule.exports = { h };\n'
    );
    write('other/package.json', JSON.stringify({ name: '@acme/other', type: 'other' }));
    const other = write('other/dist/m.js', 'export function twice(n) {\n  return n * 2;\n}\n');
    expect(nodeFormat(awaits)).toBe('module');
    expect(nodeFormat(shadow)).toBe('module');
    expect(nodeFormat(nested)).toBe('commonjs');
    expect(nodeFormat(other)).toBe('module');
    for (const file of [awaits, shadow, nested]) rmSync(file);
    const original = readFileSync(esm, 'utf8');
    const hooked = createLoadHook({ rootDir: root })(
      pathToFileURL(esm).href,
      { format: 'module' },
      () => ({
        format: 'module',
        source: original,
      })
    ).source;
    const report = transformCompiledOutput([path.join(root, 'amb/dist')], { rootDir: root });
    expect(report).toMatchObject({ guarded: 1, unchanged: 1 });
    expectHookOutput(esm, hooked as string);
    expect(evaluate(esm, 'm.twice(4)').value).toBe(8);
  });

  it('changes linked files where they really are and keeps the links', () => {
    write('linked/package.json', JSON.stringify({ name: '@acme/linked' }));
    write('linked/real/b.js', '"use strict";\nfunction b() {\n  return 2;\n}\nexports.b = b;\n');
    write(
      'linked/real/a.js',
      '"use strict";\nconst { b } = require("./b.js");\nfunction a() {\n  return b() + 1;\n}\nexports.a = a;\n'
    );
    const dirLink = path.join(root, 'linked/dist');
    const fileLink = path.join(root, 'linked/entry.js');
    symlinkSync(path.join(root, 'linked/real'), dirLink, 'dir');
    symlinkSync(path.join(root, 'linked/real/a.js'), fileLink);
    expect(transformCompiledOutput([fileLink], { rootDir: root })).toMatchObject({ guarded: 1 });
    expect(transformCompiledOutput([dirLink], { rootDir: root })).toMatchObject({
      guarded: 1,
      alreadyGuarded: 1,
    });
    expect(lstatSync(dirLink).isSymbolicLink()).toBe(true);
    expect(lstatSync(fileLink).isSymbolicLink()).toBe(true);
    expect(readFileSync(path.join(root, 'linked/real/a.js'), 'utf8')).toContain(GUARD_MARKER);
    expect(evaluate(fileLink, 'm.a()').value).toBe(3);
  });

  it.each([
    ['the rename', 'rename'],
    ['a partial write', 'partialWrite'],
  ] as const)(
    'leaves the original and no temporary file when %s fails, and a retry succeeds',
    (_name, failure) => {
      write('blocked/package.json', JSON.stringify({ name: '@acme/blocked' }));
      const file = write(
        `blocked/${failure}/a.js`,
        '"use strict";\nfunction a() {\n  return 1;\n}\nexports.a = a;\n'
      );
      const original = readFileSync(file, 'utf8');
      inject[failure] = true;
      let outcome;
      try {
        outcome = transformCompiledOutput([file], { rootDir: root }).files[0];
      } finally {
        inject[failure] = false;
      }
      expect(outcome).toMatchObject({
        result: 'failed',
        reason: expect.stringMatching(/injected/),
      });
      expect(readFileSync(file, 'utf8')).toBe(original);
      expect(readdirSync(path.dirname(file))).toEqual(['a.js']);
      expect(transformCompiledOutput([file], { rootDir: root }).files[0]).toMatchObject({
        result: 'guarded',
      });
      expect(evaluate(file, 'm.a()').value).toBe(1);
    }
  );

  it('never touches an existing file or link at a temporary-looking name', () => {
    write('collide/package.json', JSON.stringify({ name: '@acme/collide' }));
    const file = write(
      'collide/dist/a.js',
      '"use strict";\nfunction a() {\n  return 1;\n}\nexports.a = a;\n'
    );
    const sentinel = write('collide/sentinel.txt', 'keep me');
    const regular = write('collide/dist/a.js.struct-000000000000.tmp', 'keep me too');
    const link = `${file}.struct-${process.pid}.tmp`;
    symlinkSync(sentinel, link);
    expect(transformCompiledOutput([file], { rootDir: root }).files[0]).toMatchObject({
      result: 'guarded',
    });
    expect(readFileSync(sentinel, 'utf8')).toBe('keep me');
    expect(readFileSync(regular, 'utf8')).toBe('keep me too');
    expect(lstatSync(link).isSymbolicLink()).toBe(true);
    expect(lstatSync(file).isSymbolicLink()).toBe(false);
  });

  it("keeps a file's permission bits whatever the umask", () => {
    write('mode/package.json', JSON.stringify({ name: '@acme/mode' }));
    const file = write(
      'mode/dist/a.js',
      '"use strict";\nfunction a() {\n  return 1;\n}\nexports.a = a;\n'
    );
    chmodSync(file, 0o644);
    const previous = process.umask(0o077);
    try {
      expect(transformCompiledOutput([file], { rootDir: root }).files[0]).toMatchObject({
        result: 'guarded',
      });
    } finally {
      process.umask(previous);
    }
    expect(statSync(file).mode & 0o777).toBe(0o644);
  });

  it('names each file once when targets overlap', () => {
    write('overlap/package.json', JSON.stringify({ name: '@acme/overlap' }));
    write('overlap/dist/a.js', '"use strict";\nfunction a() {\n  return 1;\n}\nexports.a = a;\n');
    const bundle = write(
      'overlap/dist/bundle.js',
      '"use strict";\nvar m = __webpack_require__(1);\nexports.m = m;\n'
    );
    const report = transformCompiledOutput([path.join(root, 'overlap/dist'), bundle], {
      rootDir: root,
    });
    expect(report).toMatchObject({ guarded: 1, alreadyGuarded: 0, bundles: 1 });
    expect(report.files).toHaveLength(2);
  });

  it('still maps stack positions after the build tree moves', () => {
    for (const map of [
      'external',
      'none',
      'inline-absolute-root',
      'inline-relative-root',
    ] as const) {
      const from = path.join(root, `move-${map}`);
      write(`move-${map}/package.json`, JSON.stringify({ name: `@acme/move-${map}` }));
      const file = tsc(
        from,
        'pricing',
        ts.ModuleKind.CommonJS,
        map === 'none' ? 'none' : 'external'
      );
      if (map.startsWith('inline')) {
        // An inline map naming its sources through a sourceRoot, absolute or relative.
        const parsed = JSON.parse(readFileSync(`${file}.map`, 'utf8'));
        rmSync(`${file}.map`);
        parsed.sourceRoot =
          map === 'inline-absolute-root' ? `${path.join(from, 'src')}/` : '../src/';
        parsed.sources = ['pricing.ts'];
        const inline = Buffer.from(JSON.stringify(parsed)).toString('base64');
        writeFileSync(
          file,
          readFileSync(file, 'utf8').replace(
            /sourceMappingURL=.*$/m,
            `sourceMappingURL=data:application/json;base64,${inline}`
          )
        );
      }
      const plain = path.join(root, `moved-plain-${map}`);
      cpSync(from, plain, { recursive: true });
      expect(transformCompiledOutput([path.join(from, 'dist')], { rootDir: from })).toMatchObject({
        guarded: 1,
      });
      const moved = path.join(root, `moved-${map}`);
      cpSync(from, moved, { recursive: true });
      rmSync(from, { recursive: true });
      const at = evaluate(path.join(moved, 'dist/pricing.js'), 'm.fail(3)').at!;
      const baseline = evaluate(path.join(plain, 'dist/pricing.js'), 'm.fail(3)').at!;
      expect(at).toContain(path.join(moved, map === 'none' ? 'dist/pricing.js' : 'src/pricing.ts'));
      // An absolute root still names the first tree in the copy without guards.
      expect(at.replace(moved, 'ROOT')).toBe(baseline.replace(plain, 'ROOT').replace(from, 'ROOT'));
    }
  });

  it.each(['commonjs', 'module'] as const)(
    'keeps URL-special characters in %s file and source names, before and after the tree moves',
    (type) => {
      const name = 'we#ird?na%me';
      const from = path.join(root, `odd-${type}`);
      write(`odd-${type}/package.json`, JSON.stringify({ name: `@acme/odd-${type}`, type }));
      const module = type === 'module' ? ts.ModuleKind.ESNext : ts.ModuleKind.CommonJS;
      const file = tsc(from, name, module, 'external');
      // The map names its source by absolute path, which Node reads as a path, not a URL.
      const parsed = JSON.parse(readFileSync(`${file}.map`, 'utf8'));
      parsed.sources = [path.join(from, 'src', `${name}.ts`)];
      writeFileSync(`${file}.map`, JSON.stringify(parsed));
      // The map's URL escaped, so Node finds it without the guards too.
      writeFileSync(
        file,
        readFileSync(file, 'utf8').replace(
          /sourceMappingURL=.*$/m,
          `sourceMappingURL=${encodeURIComponent(name)}.js.map`
        )
      );
      const plain = path.join(root, `odd-plain-${type}`);
      cpSync(from, plain, { recursive: true });
      const baseline = evaluate(path.join(plain, 'dist', `${name}.js`), 'm.fail(3)').at!;
      expect(baseline).toContain(path.join(from, 'src', `${name}.ts`));
      expect(transformCompiledOutput([path.join(from, 'dist')], { rootDir: from })).toMatchObject({
        guarded: 1,
      });
      expect(evaluate(file, 'm.fail(3)').at).toBe(baseline);
      const moved = path.join(root, `odd-moved-${type}`);
      cpSync(from, moved, { recursive: true });
      rmSync(from, { recursive: true });
      const at = evaluate(path.join(moved, 'dist', `${name}.js`), 'm.fail(3)').at!;
      expect(at).toBe(baseline.replace(from, moved));
      expect(evaluate(path.join(moved, 'dist', `${name}.js`), 'm.quote(7, 6)').value).toEqual({
        total: 42,
      });
    }
  );

  it('reports map trouble only for files it would guard', () => {
    write('eligible/package.json', JSON.stringify({ name: '@acme/eligible' }));
    const missingMap = (name: string) =>
      write(
        `eligible/dist/${name}.js`,
        `"use strict";\nfunction f() {\n  return 1;\n}\nexports.f = f;\n//# sourceMappingURL=${name}.js.map\n`
      );
    missingMap('kept');
    missingMap('skipped');
    missingMap('kept.test');
    write(
      'eligible/dist/bundled.js',
      '"use strict";\nvar m = __webpack_require__(1);\nfunction b() {\n  return m;\n}\nexports.b = b;\n'
    );
    const report = transformCompiledOutput([path.join(root, 'eligible/dist')], {
      rootDir: path.join(root, 'eligible'),
      exclude: ['dist/skipped.js', 'dist/bundled.js'],
    });
    const by = Object.fromEntries(report.files.map((o) => [path.basename(o.file), o.result]));
    expect(by).toEqual({
      'bundled.js': 'unchanged',
      'kept.js': 'failed',
      'kept.test.js': 'unchanged',
      'skipped.js': 'unchanged',
    });
  });
});

describe('struct-sdk transform', () => {
  it('explains its usage and refuses bad arguments with exit 2', () => {
    const log = vi.spyOn(console, 'log').mockImplementation(() => {});
    const error = vi.spyOn(console, 'error').mockImplementation(() => {});
    expect(runCli([])).toBe(2);
    expect(runCli(['--help'])).toBe(0);
    expect(runCli(['bundle'])).toBe(2);
    expect(runCli(['transform'])).toBe(2);
    expect(runCli(['transform', '--include'])).toBe(2);
    write('args/package.json', JSON.stringify({ name: '@acme/args' }));
    const target = write(
      'args/dist/a.js',
      '"use strict";\nfunction a() {\n  return 1;\n}\nexports.a = a;\n'
    );
    // An option is never taken as a glob: the run stops before any file changes.
    expect(runCli(['transform', path.join(root, 'args/dist'), '--exclude', '--help'])).toBe(2);
    expect(String(error.mock.calls.at(-1)![0])).toMatch(/--exclude needs a value/);
    expect(readFileSync(target, 'utf8')).not.toContain(GUARD_MARKER);
    expect(runCli(['transform', '--frobnicate', 'dist'])).toBe(2);
    expect(runCli(['transform', path.join(root, 'missing')])).toBe(2);
    expect(String(error.mock.calls.at(-1)![0])).toMatch(/not found/);
    expect(String(log.mock.calls[0]![0])).toMatch(/Usage: struct-sdk transform/);
  });

  it('passes --include and --exclude to the transform', () => {
    write('fwd/package.json', JSON.stringify({ name: '@acme/fwd' }));
    const strictFile = (name: string) =>
      write(
        `fwd/dist/${name}.js`,
        `"use strict";\nfunction ${name}() {\n  return 1;\n}\nexports.${name} = ${name};\n`
      );
    const [a, b, c] = [strictFile('a'), strictFile('b'), strictFile('c')];
    vi.spyOn(console, 'log').mockImplementation(() => {});
    const dist = path.join(root, 'fwd/dist');
    expect(
      runCli([
        'transform',
        dist,
        '--include',
        '@acme/fwd/dist/a.js,@acme/fwd/dist/b.js',
        '--exclude',
        '@acme/fwd/dist/b.js',
      ])
    ).toBe(0);
    expect(readFileSync(a, 'utf8')).toContain(GUARD_MARKER);
    expect(readFileSync(b, 'utf8')).not.toContain(GUARD_MARKER);
    expect(readFileSync(c, 'utf8')).not.toContain(GUARD_MARKER);
  });

  it('adds nothing with STRUCT_OBSERVATIONS=off', () => {
    write('off/package.json', JSON.stringify({ name: '@acme/off' }));
    const a = write(
      'off/dist/a.js',
      '"use strict";\nfunction a() {\n  return 1;\n}\nexports.a = a;\n'
    );
    const log = vi.spyOn(console, 'log').mockImplementation(() => {});
    expect(runCli(['transform', path.join(root, 'off/dist')], { STRUCT_OBSERVATIONS: 'off' })).toBe(
      0
    );
    expect(readFileSync(a, 'utf8')).not.toContain(GUARD_MARKER);
    expect(String(log.mock.calls[0]![0])).toMatch(/no guards added/);
  });

  it('warns about a file it fails to change and still exits 0', () => {
    write('cli-fail/package.json', JSON.stringify({ name: '@acme/cli-fail' }));
    const file = write(
      'cli-fail/dist/a.js',
      '"use strict";\nfunction a() {\n  return 1;\n}\nexports.a = a;\n'
    );
    const log = vi.spyOn(console, 'log').mockImplementation(() => {});
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    inject.rename = true;
    let status;
    try {
      status = runCli(['transform', path.join(root, 'cli-fail/dist')], {});
    } finally {
      inject.rename = false;
    }
    expect(status).toBe(0);
    expect(warn).toHaveBeenCalledTimes(1);
    expect(String(warn.mock.calls[0]![0])).toMatch(/a\.js unchanged: EACCES: injected/);
    expect(String(log.mock.calls[0]![0])).toBe(
      'struct-sdk transform: 0 files guarded, 0 already guarded, 0 with nothing to guard, 0 bundles left unchanged, 1 failed.'
    );
    expect(readFileSync(file, 'utf8')).not.toContain(GUARD_MARKER);
  });

  it('warns about each bundle and prints a summary', () => {
    write('cli/package.json', JSON.stringify({ name: '@acme/cli' }));
    write('cli/dist/a.js', '"use strict";\nfunction a() {\n  return 1;\n}\nexports.a = a;\n');
    write(
      'cli/dist/bundle.js',
      '"use strict";\nvar m = __webpack_require__(1);\nfunction b() {\n  return m;\n}\nexports.b = b;\n'
    );
    const log = vi.spyOn(console, 'log').mockImplementation(() => {});
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => {});
    expect(runCli(['transform', path.join(root, 'cli/dist')], {})).toBe(0);
    expect(warn).toHaveBeenCalledTimes(1);
    expect(String(warn.mock.calls[0]![0])).toMatch(
      /bundle\.js unchanged: it looks like bundled output \(it contains the webpack runtime/
    );
    expect(String(warn.mock.calls[0]![0])).toMatch(/@struct-ai\/sdk\/esbuild/);
    expect(String(log.mock.calls[0]![0])).toBe(
      'struct-sdk transform: 1 file guarded, 0 already guarded, 0 with nothing to guard, 1 bundle left unchanged, 0 failed.'
    );
  });
});
