/**
 * The load-time entry, `node --import @struct-ai/sdk/observations`.
 *
 * Unit tests drive the hook with a fake `nextLoad`. The process tests spawn Node with
 * the built package as a preload and run small apps: ESM, CommonJS, TypeScript through
 * Node's type stripping, a symlinked workspace package, a node_modules package, a file
 * the build step already marked, `.next/` output, the off switch, include/exclude, a
 * file with a syntax error, stack traces, other hooks before and after ours, and a
 * runtime installed after the guarded modules loaded.
 *
 * Process tests need Node 22.22.3+, 24.13.1+ or 26; on any other Node only the refusal runs.
 */
import { execFileSync, spawnSync } from 'node:child_process';
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  realpathSync,
  rmSync,
  statSync,
  symlinkSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import * as path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

import { decode, encode } from '@jridgewell/sourcemap-codec';
import { afterAll, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';

import {
  LOAD_HOOK_STATUS_KEY,
  createLoadHook,
  installLoadHook,
  loadHookStatus,
  parseGlobList,
  supportsLoadTimeTransform,
  usesTransformThread,
  type LoadHook,
  type LoadResult,
  type NextLoad,
} from '../../src/observations/load-hook.js';
import { observationsSwitchedOff } from '../../src/observations/options.js';
import { createTransformThread } from '../../src/observations/transform-thread.js';
import {
  GUARD_MARKER,
  clearPackageCache,
  clearUnchangedFiles,
  transform,
  unchangedFiles,
} from '../../src/observations/transform/index.js';

const packageDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const root = realpathSync(mkdtempSync(path.join(tmpdir(), 'struct-obs-load-hook-')));
afterAll(() => rmSync(root, { recursive: true, force: true }));

function write(file: string, text: string): string {
  const full = path.join(root, file);
  mkdirSync(path.dirname(full), { recursive: true });
  writeFileSync(full, text);
  return full;
}

const holder = globalThis as Record<symbol, unknown>;

// Lets a test see whether the hook asked for a transform thread; it still gets the real one.
vi.mock('../../src/observations/transform-thread.js', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../../src/observations/transform-thread.js')>();
  return { ...actual, createTransformThread: vi.fn(actual.createTransformThread) };
});

describe('which Node versions install the hook', () => {
  it.each([
    ['22.15.0', false],
    ['22.22.2', false],
    ['22.22.3', true],
    ['22.23.5', true],
    ['23.11.0', false],
    ['24.13.0', false],
    ['24.12.9', false],
    ['24.13.1', true],
    ['v24.14.0', true],
    ['24.22.3', true],
    ['25.2.0', false],
    ['26.0.0', true],
    ['26.13.1', true],
    ['27.0.0', false],
    ['not a version', false],
  ])('%s -> %s', (version, expected) => {
    expect(supportsLoadTimeTransform(version)).toBe(expected);
  });
});

describe('settings', () => {
  it('reads the off switch', () => {
    for (const value of ['off', 'OFF', ' off ', 'false', '0']) {
      expect(observationsSwitchedOff(value)).toBe(true);
    }
    for (const value of [undefined, '', 'on', '1', 'true', 'offline']) {
      expect(observationsSwitchedOff(value)).toBe(false);
    }
  });

  it('splits glob lists on commas outside braces', () => {
    expect(parseGlobList(undefined)).toEqual([]);
    expect(parseGlobList('')).toEqual([]);
    expect(parseGlobList('src/**, lib/*.ts ,,')).toEqual(['src/**', 'lib/*.ts']);
    expect(parseGlobList('src/{a,b}/**,test/**')).toEqual(['src/{a,b}/**', 'test/**']);
    expect(parseGlobList('{x,{y,z}}.ts,w')).toEqual(['{x,{y,z}}.ts', 'w']);
  });
});

describe('installLoadHook', () => {
  beforeEach(() => {
    delete holder[LOAD_HOOK_STATUS_KEY];
  });
  afterAll(() => {
    delete holder[LOAD_HOOK_STATUS_KEY];
  });

  it('installs one load hook on Node 22.23.5', () => {
    const registerHooks = vi.fn();
    const status = installLoadHook({ env: {}, nodeVersion: '22.23.5', registerHooks });
    expect(registerHooks).toHaveBeenCalledTimes(1);
    expect(status).toEqual({ installed: true, nodeVersion: '22.23.5', include: [], exclude: [] });
    expect(loadHookStatus()).toBe(status);
  });

  it.each([
    ['22.22.3', 0],
    ['22.23.5', 0],
    ['24.13.1', 1],
    ['v24.22.3', 1],
    ['26.0.0', 1],
  ])('on Node %s the installed hook starts %i transform threads', (nodeVersion, threads) => {
    // On 22 the hook transforms in this thread: there the worker added startup cost without a
    // measured memory benefit.
    expect(usesTransformThread(nodeVersion)).toBe(threads === 1);
    const requests: unknown[] = [];
    // mockReset drops a fake left unused by a case that started no thread.
    vi.mocked(createTransformThread)
      .mockReset()
      .mockImplementationOnce(() => ({
        transform: (request) => {
          requests.push(request);
          return null;
        },
      }));
    const registerHooks = vi.fn();
    const gateRoot = path.join(root, 'gate');
    write('gate/package.json', JSON.stringify({ name: '@acme/gate' }));
    const file = write('gate/src/f.mjs', 'export function f(n) { return n + 1; }\n');
    const status = installLoadHook({ env: {}, nodeVersion, registerHooks, rootDir: gateRoot });
    expect(status).toMatchObject({ installed: true });
    const { load } = registerHooks.mock.calls[0]![0] as { load: LoadHook };
    const result = load(
      pathToFileURL(file).href,
      { format: 'module', conditions: ['node', 'import'] },
      () => ({ format: 'module', source: readFileSync(file), shortCircuit: true })
    );
    // Guarded either way: a thread that answers null leaves the module to this thread.
    expect((result.source as string).startsWith(GUARD_MARKER)).toBe(true);
    expect(vi.mocked(createTransformThread)).toHaveBeenCalledTimes(threads);
    expect(requests).toHaveLength(threads);
  });

  it('installs nothing on Node 22.22.2 and records that the build-time transform is needed', () => {
    const registerHooks = vi.fn();
    const status = installLoadHook({ env: {}, nodeVersion: '22.22.2', registerHooks });
    expect(registerHooks).not.toHaveBeenCalled();
    expect(status).toMatchObject({ installed: false, reason: 'unsupported_node' });
    expect(status.installed === false && status.message).toMatch(
      /needs Node 22\.22\.3\+, 24\.13\.1\+ or 26/
    );
    expect(status.installed === false && status.message).toMatch(/build-time transform/);
    expect(loadHookStatus()).toEqual(status);
  });

  it('installs nothing when STRUCT_OBSERVATIONS=off', () => {
    const registerHooks = vi.fn();
    const status = installLoadHook({
      env: { STRUCT_OBSERVATIONS: 'off' },
      nodeVersion: '24.22.3',
      registerHooks,
    });
    expect(registerHooks).not.toHaveBeenCalled();
    expect(status).toMatchObject({ installed: false, reason: 'disabled' });
  });

  it('registers one load hook, and only once per process', () => {
    const registerHooks = vi.fn();
    const env = { STRUCT_OBSERVATIONS_INCLUDE: 'src/**', STRUCT_OBSERVATIONS_EXCLUDE: 'a,b' };
    const first = installLoadHook({ env, nodeVersion: '26.0.0', registerHooks });
    const second = installLoadHook({ env, nodeVersion: '26.0.0', registerHooks });
    expect(registerHooks).toHaveBeenCalledTimes(1);
    const hooks = registerHooks.mock.calls[0]![0] as Record<string, unknown>;
    expect(Object.keys(hooks)).toEqual(['load']);
    expect(typeof hooks.load).toBe('function');
    expect(first).toEqual({
      installed: true,
      nodeVersion: '26.0.0',
      include: ['src/**'],
      exclude: ['a', 'b'],
    });
    expect(second).toBe(first);
  });

  it('records, and never throws, when registering fails or is missing', () => {
    const failing = installLoadHook({
      env: {},
      nodeVersion: '24.13.1',
      registerHooks: () => {
        throw new Error('no hooks today');
      },
    });
    expect(failing).toMatchObject({ installed: false, reason: 'install_error' });
    expect(failing.installed === false && failing.message).toMatch(/no hooks today/);
    delete holder[LOAD_HOOK_STATUS_KEY];
    const missing = installLoadHook({
      env: {},
      nodeVersion: '24.13.1',
      registerHooks: 'nope' as unknown as never,
    });
    expect(missing).toMatchObject({ installed: false, reason: 'unavailable' });
  });

  /** Errors whose text itself can't be read: String() or the message getter throws. */
  const unprintable = (): unknown[] => {
    const withThrowingMessage = new Error('x');
    Object.defineProperty(withThrowingMessage, 'message', {
      get() {
        throw new Error('message getter');
      },
    });
    return [Object.create(null), withThrowingMessage];
  };

  it('records a failure whose error text itself throws, without throwing', () => {
    for (const thrown of unprintable()) {
      delete holder[LOAD_HOOK_STATUS_KEY];
      const status = installLoadHook({
        env: {},
        nodeVersion: '24.13.1',
        registerHooks: () => {
          throw thrown;
        },
      });
      expect(status).toMatchObject({
        installed: false,
        reason: 'install_error',
        message: expect.stringContaining('(unprintable value)'),
      });
    }
  });

  it.each([
    [
      'a throwing getter on the status symbol',
      () =>
        Object.defineProperty(globalThis, LOAD_HOOK_STATUS_KEY, {
          configurable: true,
          get() {
            throw new Error('status getter');
          },
        }),
    ],
    [
      'a status whose installed getter throws',
      () => {
        holder[LOAD_HOOK_STATUS_KEY] = {
          get installed() {
            throw new Error('installed getter');
          },
        };
      },
    ],
  ])('refuses without registering when an earlier status has %s', (_name, plant) => {
    plant();
    const registerHooks = vi.fn();
    const status = installLoadHook({ env: {}, nodeVersion: '26.0.0', registerHooks });
    expect(registerHooks).not.toHaveBeenCalled();
    expect(status).toMatchObject({
      installed: false,
      reason: 'install_error',
      message: expect.stringContaining('getter'),
    });
  });
});

describe('CommonJS by extension, with no format from Node (the build-time loader)', () => {
  const at = (file: string, source: string) =>
    transform(source, {
      filename: path.join(root, 'build', file),
      packageName: '@acme/build',
      pathInPackage: file,
    });

  it('guards a .cts with a value export: a compiler turns it into strict CommonJS', () => {
    const result = at('src/calc.cts', 'export function f(n: number) { return n + 1; }\n');
    expect(result).toMatchObject({ sites: [expect.objectContaining({ symbol: 'f' })] });
  });

  it.each([
    [
      'a type-only export',
      'export type T = number;\nfunction f(n: T) { return n + 1; }\nmodule.exports = { f };\n',
    ],
    ['export =', 'function f(n: number) { return n + 1; }\nexport = { f };\n'],
    [
      'import = require()',
      "import nodePath = require('node:path');\nfunction f(p: string) { return nodePath.basename(p); }\nmodule.exports = { f };\n",
    ],
  ])(
    'guards a .cts with %s: TypeScript compiles any module to strict CommonJS',
    (_name, source) => {
      const result = at('src/typed.cts', source);
      expect(result).toMatchObject({ sites: [expect.objectContaining({ symbol: 'f' })] });
    }
  );

  it("leaves Node's type-stripped CommonJS with a type-only export sloppy", () => {
    const result = transform(
      'export type T = number;\nfunction f(n: T) { return n + 1; }\nmodule.exports = { f };\n',
      {
        filename: path.join(root, 'build', 'src/typed.cts'),
        packageName: '@acme/build',
        pathInPackage: 'src/typed.cts',
        format: 'commonjs',
        typescript: true,
      }
    );
    // Unchanged, naming its functions so the module can register them as skipped.
    expect(result).toMatchObject({ unchanged: true, reason: 'sloppy_mode' });
  });

  it("still lets Node's explicit CommonJS format win over a value export", () => {
    const result = transform('export function f(n: number) { return n + 1; }\n', {
      filename: path.join(root, 'build', 'src/calc.cts'),
      packageName: '@acme/build',
      pathInPackage: 'src/calc.cts',
      format: 'commonjs',
    });
    // Unchanged, naming its functions so the module can register them as skipped.
    expect(result).toMatchObject({ unchanged: true, reason: 'sloppy_mode' });
  });
});

describe('installLoadHook when the status cannot be stored', () => {
  afterAll(() => {
    delete holder[LOAD_HOOK_STATUS_KEY];
  });

  it.each([
    [
      'a read-only status property holding undefined',
      () =>
        Object.defineProperty(globalThis, LOAD_HOOK_STATUS_KEY, {
          configurable: true,
          writable: false,
          value: undefined,
        }),
    ],
    [
      'a setter that drops writes',
      () =>
        Object.defineProperty(globalThis, LOAD_HOOK_STATUS_KEY, {
          configurable: true,
          get: () => undefined,
          set: () => {},
        }),
    ],
    ...(['freeze', 'seal', 'preventExtensions'] as const).map(
      (lock) =>
        [
          `a setter that keeps the same object but calls Object.${lock} on it`,
          () => {
            let stored: unknown;
            Object.defineProperty(globalThis, LOAD_HOOK_STATUS_KEY, {
              configurable: true,
              get: () => stored,
              set: (value: object) => {
                stored = Object[lock](value);
              },
            });
          },
        ] as const
    ),
  ])('registers nothing with %s', (_name, plant) => {
    delete holder[LOAD_HOOK_STATUS_KEY];
    plant();
    const registerHooks = vi.fn();
    const first = installLoadHook({ env: {}, nodeVersion: '24.22.3', registerHooks });
    const second = installLoadHook({ env: {}, nodeVersion: '24.22.3', registerHooks });
    expect(registerHooks).not.toHaveBeenCalled();
    for (const status of [first, second]) {
      expect(status).toMatchObject({
        installed: false,
        reason: 'install_error',
        message: expect.stringContaining('could not be stored'),
      });
    }
    delete holder[LOAD_HOOK_STATUS_KEY];
  });
});

describe('the load hook', () => {
  const unitRoot = path.join(root, 'unit');
  write('unit/package.json', JSON.stringify({ name: '@acme/unit' }));
  const file = write('unit/src/mod.mjs', 'export function add(a, b) { return a + b; }\n');
  const url = pathToFileURL(file).href;
  const SOURCE = readFileSync(file, 'utf8');

  beforeEach(() => {
    clearPackageCache();
    clearUnchangedFiles();
  });

  const next = (result: LoadResult) => vi.fn<NextLoad>(() => result);

  function inlineMap(code: string): {
    sources: string[];
    sourcesContent?: unknown;
    mappings: string;
  } {
    const match =
      /\/\/# sourceMappingURL=data:application\/json;charset=utf-8;base64,(\S+)\s*$/.exec(code);
    expect(match).not.toBeNull();
    return JSON.parse(Buffer.from(match![1]!, 'base64').toString('utf8'));
  }

  it('calls nextLoad first and guards what the chain produced', () => {
    const hook = createLoadHook({ rootDir: unitRoot });
    const context = { format: 'module', conditions: ['node', 'import'] };
    const nextLoad = next({ format: 'module', source: Buffer.from(SOURCE), shortCircuit: true });
    const result = hook(url, context, nextLoad);
    expect(nextLoad).toHaveBeenCalledWith(url, context);
    expect(result.format).toBe('module');
    expect(result.shortCircuit).toBe(true);
    const code = result.source as string;
    expect(code.startsWith(GUARD_MARKER)).toBe(true);
    // Lines are unchanged: the whole function is still on line 1, and the map follows it.
    expect(code.split('\n').slice(0, 2)).toEqual([
      expect.stringContaining('export function add(a, b) {'),
      expect.stringMatching(/^\/\/# sourceMappingURL=data:/),
    ]);
    const map = inlineMap(code);
    expect(map.sources).toEqual([url]);
    expect(map.sourcesContent).toBeUndefined();
  });

  it('decodes Uint8Array sources and keeps the CommonJS format', () => {
    const cjs = write(
      'unit/src/strict.cjs',
      "'use strict';\nfunction f(a) { return a; }\nmodule.exports = { f };\n"
    );
    const hook = createLoadHook({ rootDir: unitRoot });
    const result = hook(
      pathToFileURL(cjs).href,
      {},
      next({ format: 'commonjs', source: new TextEncoder().encode(readFileSync(cjs, 'utf8')) })
    );
    expect(result.format).toBe('commonjs');
    expect(result.source as string).toContain('__struct_obs_');
  });

  it.each([
    ['a non-file URL', 'node:fs', { format: 'builtin', source: null }],
    ['JSON', url, { format: 'json', source: '{"a":1}' }],
    ['wasm', url, { format: 'wasm', source: new Uint8Array([0, 97, 115, 109]) }],
    ['a missing source', url, { format: 'commonjs', source: null }],
  ])('passes %s through untouched', (_name, target, loaded) => {
    const result = createLoadHook({ rootDir: unitRoot })(target, {}, next(loaded as LoadResult));
    expect(result).toBe(loaded);
  });

  it('lets nextLoad errors propagate unchanged', () => {
    const error = new Error('ENOENT');
    expect(() =>
      createLoadHook({ rootDir: unitRoot })(url, {}, () => {
        throw error;
      })
    ).toThrow(error);
  });

  it('returns the chain result and records a failure when reading it throws', () => {
    const hostile = {
      format: 'module',
      get source(): string {
        throw new Error('hostile source');
      },
    };
    const result = createLoadHook({ rootDir: unitRoot })(url, {}, next(hostile));
    expect(result).toBe(hostile);
    expect(unchangedFiles().files).toEqual([
      { file, reason: 'loader_error', detail: 'hostile source' },
    ]);
  });

  it('records a failure whose error text itself throws, and still returns the chain result', () => {
    const shapes: unknown[] = [Object.create(null)];
    const withThrowingMessage = new Error('x');
    Object.defineProperty(withThrowingMessage, 'message', {
      get() {
        throw new Error('message getter');
      },
    });
    shapes.push(withThrowingMessage);
    for (const thrown of shapes) {
      clearUnchangedFiles();
      const hostile = {
        format: 'module',
        get source(): string {
          throw thrown;
        },
      };
      const result = createLoadHook({ rootDir: unitRoot })(url, {}, next(hostile));
      expect(result).toBe(hostile);
      expect(unchangedFiles().files).toEqual([
        { file, reason: 'loader_error', detail: '(unprintable value)' },
      ]);
    }
  });

  it('composes an inline source map from an earlier hook', () => {
    // The earlier step maps each generated line N to line N + 10 of original.ts.
    const lines = SOURCE.split('\n').length;
    const earlier = {
      version: 3,
      sources: ['original.ts'],
      sourcesContent: ['// original'],
      names: [],
      mappings: encode(Array.from({ length: lines }, (_, i) => [[0, 0, i + 10, 0]])),
    };
    const withMap =
      SOURCE +
      `//# sourceMappingURL=data:application/json;base64,${Buffer.from(JSON.stringify(earlier)).toString('base64')}\n`;
    const result = createLoadHook({ rootDir: unitRoot })(
      url,
      {},
      next({ format: 'module', source: withMap })
    );
    const code = result.source as string;
    const map = inlineMap(code);
    expect(map.sources).toEqual(['original.ts']);
    expect(map.sourcesContent).toEqual(['// original']);
    expect(decode(map.mappings)[0]!.every((segment) => segment[2] === 10)).toBe(true);
  });

  it('keeps an unreadable earlier map reference and adds none of its own', () => {
    const withRef = SOURCE + '//# sourceMappingURL=missing.js.map\n';
    const result = createLoadHook({ rootDir: unitRoot })(
      url,
      {},
      next({ format: 'module', source: withRef })
    );
    const code = result.source as string;
    expect(code).toContain('__struct_obs_');
    expect(code.match(/sourceMappingURL=/g)).toHaveLength(1);
    expect(code.trimEnd().endsWith('//# sourceMappingURL=missing.js.map')).toBe(true);
  });

  /** A map from `lines` generated lines to the same columns, `offset` lines down in `source`. */
  function shiftedMap(lines: number, offset: number, extra: Record<string, unknown> = {}) {
    return {
      version: 3,
      names: [],
      mappings: encode(
        Array.from({ length: lines }, (_, line) =>
          Array.from(
            { length: 120 },
            (_, column) => [column, 0, line + offset, column] as [number, number, number, number]
          )
        )
      ),
      ...extra,
    };
  }

  it('resolves relative sources of an external map file before moving it inline', () => {
    const compiled = 'export function run(n) { return n + 1; }\n';
    const cases = [
      { name: 'app.mjs', map: { sources: ['../../src/app.ts'] } },
      { name: 'rooted.mjs', map: { sourceRoot: '../../src/', sources: ['app.ts'] } },
    ];
    for (const { name, map } of cases) {
      const target = write(
        `unit/dist/${name}`,
        `${compiled}//# sourceMappingURL=maps/${name}.map\n`
      );
      write(`unit/dist/maps/${name}.map`, JSON.stringify(shiftedMap(2, 2, map)));
      const result = createLoadHook({ rootDir: unitRoot })(
        pathToFileURL(target).href,
        {},
        next({ format: 'module', source: readFileSync(target, 'utf8') })
      );
      const inline = inlineMap(result.source as string);
      expect(inline.sources).toEqual([pathToFileURL(path.join(unitRoot, 'src/app.ts')).href]);
      expect(inline).not.toHaveProperty('sourceRoot');
      expect(decode(inline.mappings)[0]![0]![2]).toBe(2);
    }
  });

  it('turns absolute source paths into file URLs, keeping # in the name', () => {
    const compiled = 'export function run(n) { return n + 1; }\n';
    const original = path.join(unitRoot, 'src/name#part.ts');
    const cases = [
      { name: 'absolute.mjs', map: { sources: [original] } },
      {
        name: 'absolute-root.mjs',
        map: { sourceRoot: `${path.join(unitRoot, 'src')}${path.sep}`, sources: ['name#part.ts'] },
      },
    ];
    for (const { name, map } of cases) {
      const target = write(
        `unit/dist/${name}`,
        `${compiled}//# sourceMappingURL=maps/${name}.map\n`
      );
      write(`unit/dist/maps/${name}.map`, JSON.stringify(shiftedMap(2, 2, map)));
      const result = createLoadHook({ rootDir: unitRoot })(
        pathToFileURL(target).href,
        {},
        next({ format: 'module', source: readFileSync(target, 'utf8') })
      );
      const [source] = inlineMap(result.source as string).sources;
      expect(source).toBe(pathToFileURL(original).href);
      expect(source).toContain('name%23part.ts');
    }
  });

  it('reads the directive from a real trailing comment, not from template text', () => {
    const earlier = shiftedMap(3, 10, { sources: ['original.ts'] });
    const encoded = Buffer.from(JSON.stringify(earlier)).toString('base64');
    const trailing =
      'export function f() { return 1; }\n' +
      `export const g = () => 2; //# sourceMappingURL=data:application/json;base64,${encoded}\n`;
    const composed = createLoadHook({ rootDir: unitRoot })(
      url,
      {},
      next({ format: 'module', source: trailing })
    );
    expect(inlineMap(composed.source as string).sources).toEqual(['original.ts']);

    // A line inside a template that looks like a directive names package.json, which is
    // no source map; it must neither block the guards nor replace the module's own map.
    const template =
      'export const text = `first\n//# sourceMappingURL=../package.json\nlast`;\n' +
      'export function h() { return text; }\n';
    const guarded = createLoadHook({ rootDir: unitRoot })(
      url,
      {},
      next({ format: 'module', source: template })
    );
    expect(guarded.source as string).toContain('__struct_obs_');
    expect(inlineMap(guarded.source as string).sources).toEqual([url]);
    expect(unchangedFiles().files).toEqual([]);
  });

  it('ignores a sourceMappingURL inside a string', () => {
    const tricky =
      'export const s = "//# sourceMappingURL=nowhere.map";\nexport function f() { return s; }\n';
    const result = createLoadHook({ rootDir: unitRoot })(
      url,
      {},
      next({ format: 'module', source: tricky })
    );
    expect(inlineMap(result.source as string).sources).toEqual([url]);
  });

  it('parses a module-format .js file without import/export as a module', () => {
    const js = write('unit/src/plain.js', 'function f(a) { return a; }\nglobalThis.f = f;\n');
    const result = createLoadHook({ rootDir: unitRoot })(
      pathToFileURL(js).href,
      {},
      next({ format: 'module', source: readFileSync(js, 'utf8') })
    );
    // ES modules are strict, so the function gets a guard without 'use strict'.
    expect(result.source as string).toContain('__struct_obs_');
  });
});

// ---------------------------------------------------------------------------
// Child processes against the built package

const supported = supportsLoadTimeTransform(process.versions.node);
const usesThread = usesTransformThread(process.versions.node);

function newestMtime(dir: string): number {
  let newest = 0;
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    newest = Math.max(newest, entry.isDirectory() ? newestMtime(full) : statSync(full).mtimeMs);
  }
  return newest;
}

/** Builds the package when its preload output is missing or older than the sources. */
function ensureBuilt(): void {
  const outputs = ['dist/esm/observations/preload.js', 'dist/commonjs/observations/preload.js'].map(
    (file) => path.join(packageDir, file)
  );
  const sources = Math.max(
    newestMtime(path.join(packageDir, 'src')),
    statSync(path.join(packageDir, 'package.json')).mtimeMs
  );
  if (outputs.every((file) => existsSync(file) && statSync(file).mtimeMs >= sources)) return;
  execFileSync('npm', ['run', 'build'], { cwd: packageDir, stdio: 'pipe' });
}

const PROBE = `'use strict';
const RUNTIME = Symbol.for('struct.observations.runtime/1');
// The lazy registry holds WeakRefs to module records.
exports.records = () => {
  const g = globalThis[RUNTIME];
  const list = g && Array.isArray(g.modules) ? g.modules : [];
  return list.map((r) => (r && typeof r.deref === 'function' ? r.deref() : r)).filter(Boolean);
};
exports.guarded = (fn) => String(fn).includes('__struct_obs_');
exports.guards = (fn) => String(fn).split('__struct_obs_m.enter(').length - 1;
exports.registry = () => {
  const g = globalThis[RUNTIME];
  return g && Array.isArray(g.modules) ? exports.records().map((record) => record.id) : null;
};
exports.skipped = () => {
  const g = globalThis[RUNTIME];
  return g && g.skipped && typeof g.skipped === 'object' ? Object.values(g.skipped) : null;
};
exports.status = () => globalThis[Symbol.for('struct.observations.load-hook/1')] || null;
exports.unchanged = () => globalThis[Symbol.for('@struct-ai/sdk.state/1')]?.observations?.unchangedFiles || null;
exports.report = (value) => process.stdout.write('\\nRESULT ' + JSON.stringify(value) + '\\n');
`;

const app = path.join(root, 'app');
let appPrepared = false;

function prepareApp(): void {
  if (appPrepared) return;
  ensureBuilt();
  writeApps();
  appPrepared = true;
}

function writeApps(): void {
  symlinkSync(packageDir, path.join(mkdirP('node_modules/@struct-ai'), 'sdk'));
  write('app/package.json', JSON.stringify({ name: '@acme/app' }));
  write(
    'app/node_modules/probe/package.json',
    JSON.stringify({ name: 'probe', main: 'index.cjs' })
  );
  write('app/node_modules/probe/index.cjs', PROBE);
  write(
    'app/node_modules/dep/package.json',
    JSON.stringify({ name: 'dep', type: 'module', exports: './index.js' })
  );
  write('app/node_modules/dep/index.js', "export function depFn() { return 'dep'; }\n");
  write(
    'packages/shared/package.json',
    JSON.stringify({ name: '@acme/shared', type: 'module', exports: './index.js' })
  );
  write(
    'packages/shared/index.js',
    "export function sharedFn() { return 'shared'; }\n" +
      "export function sharedBoom(n) { if (n > 0) throw new Error('shared boom'); return n; }\n"
  );
  write(
    'packages/shared-cjs/package.json',
    JSON.stringify({ name: '@acme/shared-cjs', main: 'index.cjs' })
  );
  write(
    'packages/shared-cjs/index.cjs',
    "'use strict';\nfunction cjsBoom(n) { if (n > 0) throw new Error('cjs boom'); return n; }\nmodule.exports = { cjsBoom };\n"
  );
  symlinkSync(
    path.join(root, 'packages/shared'),
    path.join(mkdirP('app/node_modules/@acme'), 'shared')
  );
  symlinkSync(
    path.join(root, 'packages/shared-cjs'),
    path.join(app, 'node_modules/@acme/shared-cjs')
  );
  // Throws in symlinked workspace packages, to compare stack filenames with symlinks kept.
  write(
    'app/src/symlink-main.mjs',
    `import probe from 'probe';
import { createRequire } from 'node:module';
import { sharedBoom } from '@acme/shared';
const { cjsBoom } = createRequire(import.meta.url)('@acme/shared-cjs');
function where(fn) {
  try { fn(1); } catch (error) {
    const line = error.stack.split('\\n')[1];
    return { message: error.message, at: /\\(?([^()\\s]+:\\d+:\\d+)\\)?$/.exec(line)[1].replace(/^file:\\/\\//, '') };
  }
}
probe.report({ esm: where(sharedBoom), cjs: where(cjsBoom), guarded: [probe.guarded(sharedBoom), probe.guarded(cjsBoom)] });
`
  );

  write('app/src/esm.mjs', 'export function add(a, b) { return a + b; }\n');
  write(
    'app/src/typed.mts',
    [
      'interface Point { x: number }',
      'type Id = string;',
      'export function tsAdd(a: number, b: number): number { const p: Point = { x: a }; return p.x + b; }',
      'export const label = (id: Id): Id => id;',
      '',
    ].join('\n')
  );
  write('app/src/typed-plain/package.json', JSON.stringify({ type: 'module' }));
  write('app/src/typed-plain/plain.ts', 'export const tsPlain = (n: number): number => n * 10;\n');
  write(
    'app/src/typed.cts',
    "'use strict';\nfunction ctsFn(n: number): number { return n * 2; }\nmodule.exports = { ctsFn };\n"
  );
  write(
    'app/src/strict.cjs',
    "'use strict';\nfunction strictFn(n) { return n + 100; }\nmodule.exports = { strictFn };\n"
  );
  write(
    'app/src/sloppy.cjs',
    'function sloppyFn(n) { return n - 1; }\nmodule.exports = { sloppyFn };\n'
  );
  write('app/src/inc/keep.mjs', "export function inc() { return 'inc'; }\n");
  write('app/src/inc/skip-me.mjs', "export function skipFn() { return 'skip'; }\n");
  write('app/.next/server/page.mjs', "export function pageFn() { return 'page'; }\n");
  const prebuilt = 'export function prebuilt(n) { return n + 7; }\n';
  const built = transform(prebuilt, {
    filename: path.join(app, 'src/prebuilt.mjs'),
    packageName: '@acme/app',
    pathInPackage: 'src/prebuilt.mjs',
  });
  if ('unchanged' in built) throw new Error(`prebuilt: ${built.reason}`);
  write('app/src/prebuilt.mjs', built.code);

  write(
    'app/src/main.mjs',
    `import probe from 'probe';
import { createRequire } from 'node:module';
import { add } from './esm.mjs';
import { tsAdd, label } from './typed.mts';
import { tsPlain } from './typed-plain/plain.ts';
import { sharedFn } from '@acme/shared';
import { depFn } from 'dep';
import { pageFn } from '../.next/server/page.mjs';
import { prebuilt } from './prebuilt.mjs';
const require = createRequire(import.meta.url);
const { strictFn } = require('./strict.cjs');
const { sloppyFn } = require('./sloppy.cjs');
const { ctsFn } = require('./typed.cts');
const { inc } = await import('./inc/keep.mjs');
const { skipFn } = await import('./inc/skip-me.mjs');
const fns = { add, tsAdd, label, tsPlain, sharedFn, depFn, pageFn, prebuilt, strictFn, sloppyFn, ctsFn, inc, skipFn };
probe.report({
  values: [add(1, 2), tsAdd(2, 3), label('x'), tsPlain(1), sharedFn(), depFn(), pageFn(), prebuilt(1), strictFn(1), sloppyFn(1), ctsFn(2), inc(), skipFn()],
  guarded: Object.fromEntries(Object.entries(fns).map(([name, fn]) => [name, probe.guarded(fn)])),
  prebuiltGuards: probe.guards(prebuilt),
  registry: probe.registry(),
  skipped: probe.skipped(),
  status: probe.status(),
  unchanged: probe.unchanged(),
  appThreadBabel: Object.keys(require.cache).some((key) => key.includes('@babel')),
});
`
  );
  write(
    'app/src/exit-main.mjs',
    `import probe from 'probe';
import { add } from './esm.mjs';
const end = performance.now();
process.on('exit', () => probe.report({ guarded: probe.guarded(add), gap: performance.now() - end }));
`
  );
  // Counts worker threads from before the hook installs (a --require preload runs before both
  // preload forms, and node_modules is never transformed); the transform thread is the only one.
  write(
    'app/node_modules/worker-probe/index.cjs',
    `'use strict';
let starts = 0;
let exits = 0;
process.on('worker', (worker) => {
  starts++;
  worker.on('exit', () => exits++);
});
globalThis.__workerCounts = () => ({ starts, exits });
// Counts the app-thread ends of the channels opened after this preload, and how many were closed
// explicitly. Node closes ports itself when a worker exits; those calls aren't counted here.
const threads = require('node:worker_threads');
const appEnds = new Set();
const closed = new Set();
const close = threads.MessagePort.prototype.close;
threads.MessagePort.prototype.close = function () {
  if (appEnds.has(this)) closed.add(this);
  return close.call(this);
};
threads.MessageChannel = class extends threads.MessageChannel {
  constructor() {
    super();
    appEnds.add(this.port1);
  }
};
require('node:module').syncBuiltinESMExports();
globalThis.__portCounts = () => ({ opened: appEnds.size, closed: closed.size });
`
  );
  write('app/src/lazy/a.mjs', 'export function lazyA(n) { return n + 1; }\n');
  write('app/src/lazy/b.mts', 'export function lazyB(n: number): number { return n * 2; }\n');
  write('app/src/lazy/strict.cjs', "'use strict';\nfunction lazyStrict(n) { return n - 1; }\nmodule.exports = { lazyStrict };\n");
  write('app/src/lazy/loose.cjs', 'function lazyLoose(n) { return n; }\nmodule.exports = { lazyLoose };\n');
  write('app/src/lazy/reserved.mjs', 'export function lazyReserved() { return typeof __struct_obs_x; }\n');
  write('app/src/lazy/c.mjs', 'export function lazyC(n) { return n + 3; }\n');
  write(
    'app/src/lazy/mapped.mjs',
    'export function lazyMapped(n) { return n * 3; }\n//# sourceMappingURL=maps/missing.map\n'
  );
  write(
    'app/src/lazy-main.mjs',
    `import probe from 'probe';
import http from 'node:http';
import { createRequire } from 'node:module';
const require = createRequire(import.meta.url);
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
// Open the stdio handles up front, so the handle lists compare only what the bursts leave open.
process.stdout;
process.stderr;

// Capture: every guarded lazy function, once registered, reports its calls, as a runtime would.
const captured = new Set();
const activated = new Set();
function activate() {
  for (const record of probe.records()) {
    if (!record.id.includes('/lazy/') || activated.has(record)) continue;
    activated.add(record);
    const pending = new Map();
    record.enter = (slot, self, args) => {
      const token = pending.size + 1;
      pending.set(token, [record.sites[slot].symbol, [...args]]);
      return token;
    };
    record.exit = (token, kind, value) => {
      const call = pending.get(token);
      pending.delete(token);
      if (call) captured.add(JSON.stringify([...call, kind, value]));
    };
    for (let i = 0; i < record.slots.length; i++) record.slots[i] = 1;
  }
}

// Traffic: a server whose handler calls every lazy function loaded so far, and a client that
// sends one request after another, 5 ms apart, for the whole run.
const fns = {};
const server = http.createServer((req, res) => res.end(JSON.stringify(Object.values(fns).map((fn) => fn(2)))));
await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
const port = server.address().port;
const stats = { requests: 0, errors: 0, slowestMs: 0 };
let running = true;
const client = (async () => {
  while (running) {
    const begun = performance.now();
    try {
      const body = await new Promise((resolve, reject) => {
        http.get({ port, host: '127.0.0.1', agent: false }, (res) => {
          let text = '';
          res.on('data', (chunk) => (text += chunk));
          res.on('end', () => (res.statusCode === 200 ? resolve(text) : reject(new Error(String(res.statusCode)))));
        }).on('error', reject);
      });
      JSON.parse(body);
      stats.requests++;
    } catch {
      stats.errors++;
    }
    stats.slowestMs = Math.max(stats.slowestMs, performance.now() - begun);
    await sleep(5);
  }
})();

const bursts = [];
async function burst(load) {
  const begun = performance.now();
  Object.assign(fns, await load());
  const importMs = performance.now() - begun;
  activate();
  // Longer than the thread's 2 s idle: the next burst starts a new thread.
  await sleep(2600);
  bursts.push({
    importMs,
    rssMiB: process.memoryUsage().rss / 2 ** 20,
    workers: globalThis.__workerCounts(),
    ports: globalThis.__portCounts(),
  });
}
await burst(async () => import('./lazy/a.mjs'));
await burst(async () => ({
  ...(await import('./lazy/b.mts')),
  ...require('./lazy/strict.cjs'),
  ...require('./lazy/loose.cjs'),
}));
await burst(async () => ({
  ...(await import('./lazy/reserved.mjs')),
  ...(await import('./lazy/c.mjs')),
  ...(await import('./lazy/mapped.mjs')),
}));
running = false;
await client;
await new Promise((resolve) => server.close(resolve));
const duringTraffic = [...captured].sort();
const { lazyA, lazyB, lazyStrict, lazyLoose, lazyReserved, lazyC, lazyMapped } = fns;
probe.report({
  values: [lazyA(1), lazyB(2), lazyStrict(3), lazyLoose(4), lazyReserved(), lazyC(1), lazyMapped(2)],
  guarded: Object.fromEntries(Object.entries(fns).map(([name, fn]) => [name, probe.guards(fn) > 0])),
  captured: duringTraffic,
  registry: probe.registry(),
  skipped: probe.skipped(),
  unchanged: probe.unchanged(),
  appThreadBabel: Object.keys(require.cache).some((key) => key.includes('@babel')),
  workers: globalThis.__workerCounts(),
  resources: process.getActiveResourcesInfo().sort(),
  traffic: { ...stats, bursts },
});
`
  );
  write(
    'app/preload-probe.cjs',
    `'use strict';
const { isMainThread } = require('node:worker_threads');
require('node:fs').appendFileSync(process.env.PRELOAD_LOG, isMainThread ? 'main\\n' : 'worker\\n');
`
  );
  write(
    'app/src/require-main.cjs',
    `'use strict';
const probe = require('probe');
const { strictFn } = require('./strict.cjs');
probe.report({ value: strictFn(1), guarded: probe.guarded(strictFn), status: probe.status() });
`
  );

  // Stack traces: the throw sits on the line the guard prologue goes on, so its column moves.
  write(
    'app/src/boom.mjs',
    "export function boom(n) { if (n > 0) throw new Error('boom'); return n; }\n"
  );
  write(
    'app/src/boom-ts.mts',
    "export function boomTs(n: number): number { if (n > 0) throw new Error('boom'); return n; }\n"
  );
  write(
    'app/src/stack.mjs',
    `import probe from 'probe';
import { boom } from './boom.mjs';
import { boomTs } from './boom-ts.mts';
function frame(fn, file) {
  try { fn(1); } catch (error) {
    const line = error.stack.split('\\n').find((text) => text.includes(file));
    return /:(\\d+):(\\d+)\\)?$/.exec(line).slice(1).join(':');
  }
}
probe.report({ mjs: frame(boom, 'boom.mjs'), ts: frame(boomTs, 'boom-ts.mts'), guarded: probe.guarded(boom) && probe.guarded(boomTs) });
`
  );

  write('app/src/broken.mjs', 'export function broken( {\n');
  write(
    'app/src/load-broken.mjs',
    `import probe from 'probe';
let error;
try { await import('./broken.mjs'); } catch (e) { error = e.name; }
probe.report({ error, unchanged: probe.unchanged() });
`
  );

  // Other hooks, chained before (registered earlier) and after (registered later) ours.
  write(
    'app/node_modules/chain-hooks/before.mjs',
    `import { registerHooks } from 'node:module';
registerHooks({ load(url, context, nextLoad) {
  const result = nextLoad(url, context);
  if (!url.includes('/chain/')) return result;
  const text = typeof result.source === 'string' ? result.source : new TextDecoder().decode(result.source);
  return { ...result, source: text.replace('__BEFORE__', '"before"') };
} });
`
  );
  write(
    'app/node_modules/chain-hooks/after.mjs',
    `import { registerHooks } from 'node:module';
globalThis.afterSaw = [];
registerHooks({ load(url, context, nextLoad) {
  const result = nextLoad(url, context);
  if (!url.includes('/chain/')) return result;
  const text = typeof result.source === 'string' ? result.source : new TextDecoder().decode(result.source);
  globalThis.afterSaw.push(text.includes('__struct_obs_'));
  return { ...result, source: text.replace('__AFTER__', '"after"') };
} });
`
  );
  write(
    'app/src/chain/target.mjs',
    'export function chained() { return [__BEFORE__, __AFTER__]; }\n'
  );
  write(
    'app/src/chain-main.mjs',
    `import probe from 'probe';
const { chained } = await import('./chain/target.mjs');
probe.report({ value: chained(), guarded: probe.guarded(chained), afterSaw: globalThis.afterSaw || null });
`
  );

  // CommonJS TypeScript with a type-only export: the parser sees module syntax, but
  // Node erases it and runs the file as sloppy CommonJS. In sloppy mode a function
  // declaration that shares a parameter's name rebinds the parameter (and arguments[0]),
  // so a guard's block would change the result.
  const sloppyTypes = [
    'export type Shape = { a: number };',
    'function f(helper: unknown) { function helper() {} return arguments[0] === helper; }',
    'module.exports = { f };',
    '',
  ].join('\n');
  write('app/src/cts/sloppy-types.cts', sloppyTypes);
  write('app/src/cjs-type/package.json', JSON.stringify({ type: 'commonjs' }));
  write('app/src/cjs-type/sloppy-types.ts', sloppyTypes);
  write(
    'app/src/cts/strict-types.cts',
    "'use strict';\nexport type T = number;\nfunction g(n: T): T { return n * 3; }\nmodule.exports = { g };\n"
  );
  write(
    'app/src/types-main.mjs',
    `import probe from 'probe';
import { createRequire } from 'node:module';
const require = createRequire(import.meta.url);
const a = require('./cts/sloppy-types.cts');
const b = require('./cjs-type/sloppy-types.ts');
const c = require('./cts/strict-types.cts');
probe.report({ values: [a.f(null), b.f(null), c.g(2)], guarded: [probe.guarded(a.f), probe.guarded(b.f), probe.guarded(c.g)] });
`
  );

  // Compiled output with external maps in a nested folder, one with a sourceRoot. The
  // throw sits on the guarded line, so a wrong map shows in the column too.
  const compiled =
    "export function compiled(n) { if (n > 0) throw new Error('compiled'); return n; }\n";
  const shifted = (extra: Record<string, unknown>) =>
    JSON.stringify({
      version: 3,
      names: [],
      mappings: encode(
        Array.from({ length: 2 }, (_, line) =>
          Array.from(
            { length: 100 },
            (_, column) => [column, 0, line + 2, column] as [number, number, number, number]
          )
        )
      ),
      ...extra,
    });
  write('app/dist/app.mjs', `${compiled}//# sourceMappingURL=maps/app.mjs.map\n`);
  write('app/dist/maps/app.mjs.map', shifted({ sources: ['../../src/compiled.ts'] }));
  write('app/dist/rooted.mjs', `${compiled}//# sourceMappingURL=maps/rooted.mjs.map\n`);
  write(
    'app/dist/maps/rooted.mjs.map',
    shifted({ sourceRoot: '../../src/', sources: ['compiled.ts'] })
  );
  write('app/dist/absolute.mjs', `${compiled}//# sourceMappingURL=maps/absolute.mjs.map\n`);
  write(
    'app/dist/maps/absolute.mjs.map',
    shifted({ sources: [path.join(app, 'src/name#part.ts')] })
  );
  write(
    'app/dist/absolute-root.mjs',
    `${compiled}//# sourceMappingURL=maps/absolute-root.mjs.map\n`
  );
  write(
    'app/dist/maps/absolute-root.mjs.map',
    shifted({ sourceRoot: `${path.join(app, 'src')}${path.sep}`, sources: ['name#part.ts'] })
  );
  write(
    'app/src/map-main.mjs',
    `import probe from 'probe';
import { compiled } from '../dist/app.mjs';
import { compiled as rooted } from '../dist/rooted.mjs';
import { compiled as absolute } from '../dist/absolute.mjs';
import { compiled as absoluteRoot } from '../dist/absolute-root.mjs';
function where(fn) {
  try { fn(1); } catch (error) {
    const line = error.stack.split('\\n')[1];
    return /\\(?([^()\\s]+:\\d+:\\d+)\\)?$/.exec(line)[1];
  }
}
probe.report({ app: where(compiled), rooted: where(rooted), absolute: where(absolute), absoluteRoot: where(absoluteRoot), guarded: [compiled, rooted, absolute, absoluteRoot].every(probe.guarded) });
`
  );

  // An earlier hook that overrides the format: CommonJS for .mjs URLs, ESM for a .cjs
  // URL. Node honors both through require(); the format Node runs must win.
  write(
    'app/node_modules/chain-hooks/as-cjs.mjs',
    `import { registerHooks } from 'node:module';
registerHooks({ load(url, context, nextLoad) {
  const format = url.includes('/as-cjs/') ? 'commonjs' : url.includes('/as-esm/') ? 'module' : null;
  if (!format) return nextLoad(url, context);
  return { ...nextLoad(url, { ...context, format }), format };
} });
`
  );
  write('app/src/as-esm/mod.cjs', 'export function h(n) { return n + 1; }\n');
  write(
    'app/src/as-cjs/sloppy.mjs',
    'function f(helper) { function helper() {} return arguments[0] === helper; }\nmodule.exports = { f };\n'
  );
  write(
    'app/src/as-cjs/strict.mjs',
    "'use strict';\nfunction g(n) { return n * 3; }\nmodule.exports = { g };\n"
  );
  write(
    'app/src/format-main.cjs',
    `'use strict';
const probe = require('probe');
const sloppy = require('./as-cjs/sloppy.mjs');
const strict = require('./as-cjs/strict.mjs');
const { h } = require('./as-esm/mod.cjs');
probe.report({ values: [sloppy.f(null), strict.g(2), h(1)], guarded: [probe.guarded(sloppy.f), probe.guarded(strict.g), probe.guarded(h)] });
`
  );

  // Counts registerHooks() calls, and optionally breaks the shared status before any
  // copy of the entry runs. Loaded with --require, so it runs first.
  write(
    'app/node_modules/chain-hooks/plant.cjs',
    `'use strict';
const nodeModule = require('node:module');
const original = nodeModule.registerHooks;
globalThis.registrations = 0;
nodeModule.registerHooks = function (hooks) { globalThis.registrations++; return original.call(this, hooks); };
nodeModule.syncBuiltinESMExports();
const key = Symbol.for('struct.observations.load-hook/1');
if (process.env.PLANT === 'read-only') {
  Object.defineProperty(globalThis, key, { configurable: true, writable: false, value: undefined });
} else if (process.env.PLANT === 'drop-writes') {
  Object.defineProperty(globalThis, key, { configurable: true, get: () => undefined, set: () => {} });
} else if (process.env.PLANT === 'freeze' || process.env.PLANT === 'seal') {
  let stored;
  Object.defineProperty(globalThis, key, { configurable: true, get: () => stored, set: (value) => { stored = Object[process.env.PLANT](value); } });
}
`
  );
  write(
    'app/src/install-main.mjs',
    `import probe from 'probe';
import { add } from './esm.mjs';
const status = probe.status();
probe.report({ registrations: globalThis.registrations, guarded: probe.guarded(add), value: add(1, 2), installed: Boolean(status && status.installed) });
`
  );

  // JavaScript only, so it runs on every Node the SDK supports.
  write(
    'app/src/refusal-main.mjs',
    `import probe from 'probe';
import { createRequire } from 'node:module';
import { add } from './esm.mjs';
import { sharedFn } from '@acme/shared';
import { depFn } from 'dep';
import { prebuilt } from './prebuilt.mjs';
const require = createRequire(import.meta.url);
const { strictFn } = require('./strict.cjs');
const fns = { add, sharedFn, depFn, prebuilt, strictFn };
probe.report({
  values: [add(1, 2), sharedFn(), depFn(), prebuilt(1), strictFn(1)],
  guarded: Object.fromEntries(Object.entries(fns).map(([name, fn]) => [name, probe.guarded(fn)])),
  status: probe.status(),
});
`
  );

  // An earlier hook returns annotated TypeScript for first-party .js URLs as
  // `module-typescript` or `commonjs-typescript`, with its own inline map (10 lines down
  // in original-<name>.ts). Node strips the types after the hooks.
  const asTs: Record<string, string> = {
    'mod.js':
      'export function add(a: number, b: number): number { return a + b; }\n' +
      "export function boom(n: number): number { if (n > 0) throw new Error('boom ts'); return n; }\n",
    'strict.js':
      "'use strict';\nfunction g(n: number): number { return n * 3; }\nmodule.exports = { g };\n",
    'sloppy.js':
      'function f(helper: unknown) { function helper() {} return arguments[0] === helper; }\nmodule.exports = { f };\n',
  };
  const asTsMaps: Record<string, string> = {};
  for (const [name, text] of Object.entries(asTs)) {
    write(`app/src/as-ts/${name}`, text);
    asTsMaps[name] = JSON.stringify({
      version: 3,
      names: [],
      sources: [`original-${name.replace('.js', '.ts')}`],
      mappings: encode(
        text
          .split('\n')
          .map((line, index) =>
            Array.from(
              { length: line.length + 1 },
              (_, column) => [column, 0, index + 10, column] as [number, number, number, number]
            )
          )
      ),
    });
  }
  write(
    'app/node_modules/chain-hooks/as-ts.mjs',
    `import { registerHooks } from 'node:module';
const MAPS = ${JSON.stringify(asTsMaps)};
registerHooks({ load(url, context, nextLoad) {
  const match = /\\/as-ts\\/([a-z]+\\.js)$/.exec(url);
  if (!match) return nextLoad(url, context);
  const format = match[1] === 'mod.js' ? 'module-typescript' : 'commonjs-typescript';
  const loaded = nextLoad(url, { ...context, format });
  const text = typeof loaded.source === 'string' ? loaded.source : new TextDecoder().decode(loaded.source);
  const map = Buffer.from(MAPS[match[1]]).toString('base64');
  return { ...loaded, format, source: text + '//# sourceMappingURL=data:application/json;base64,' + map + '\\n' };
} });
`
  );
  write(
    'app/src/ts-main.cjs',
    `'use strict';
const probe = require('probe');
const mod = require('./as-ts/mod.js');
const strict = require('./as-ts/strict.js');
const sloppy = require('./as-ts/sloppy.js');
const calls = {};
const registry = globalThis[Symbol.for('struct.observations.runtime/1')];
for (const record of probe.records()) {
  if (!record.id.includes('/as-ts/')) continue;
  let next = 0;
  const names = new Map();
  record.enter = (slot) => { const s = record.sites[slot].symbol; calls[s] = calls[s] || [0, 0]; calls[s][0]++; names.set(++next, s); return next; };
  record.exit = (token) => { calls[names.get(token)][1]++; };
  record.slots.fill(1);
}
let error;
try { mod.boom(1); } catch (e) { error = { message: e.message, at: /\\(?([^()\\s]+:\\d+:\\d+)\\)?$/.exec(e.stack.split('\\n')[1])[1] }; }
probe.report({ values: [mod.add(1, 2), strict.g(2), sloppy.f(null)], error, guarded: [probe.guarded(mod.add), probe.guarded(strict.g), probe.guarded(sloppy.f)], calls });
`
  );

  // A runtime installed after the guarded modules were evaluated adopts their records.
  write('app/src/runtime/target.mjs', 'export function work(a, b) { return a * b; }\n');
  write(
    'app/src/runtime/target-cjs.cjs',
    "'use strict';\nfunction workCjs(a) { return a + 1; }\nmodule.exports = { workCjs };\n"
  );
  write(
    'app/src/runtime-main.mjs',
    `import probe from 'probe';
import { createRequire } from 'node:module';
import { work } from './runtime/target.mjs';
const { workCjs } = createRequire(import.meta.url)('./runtime/target-cjs.cjs');
const before = [work(2, 3), workCjs(0)];
const registry = globalThis[Symbol.for('struct.observations.runtime/1')];
const calls = [];
for (const record of probe.records()) {
  if (!record.id.includes('/runtime/')) continue;
  record.enter = (slot, self, args) => { calls.push(['enter', record.sites[slot].symbol, args]); return calls.length; };
  record.exit = (token, kind, value) => { calls.push(['exit', kind, value]); };
  record.slots[0] = 1;
}
const after = [work(4, 5), workCjs(1)];
probe.report({ before, after, calls, ids: probe.records().map((record) => record.id) });
`
  );
}

function mkdirP(dir: string): string {
  const full = path.join(root, dir);
  mkdirSync(full, { recursive: true });
  return full;
}

interface Run {
  status: number | null;
  stdout: string;
  stderr: string;
  result: any;
}

function node(args: string[], env: Record<string, string> = {}): Run {
  const base: Record<string, string> = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (value === undefined || key === 'NODE_OPTIONS' || key.startsWith('STRUCT_OBSERVATIONS'))
      continue;
    base[key] = value;
  }
  const child = spawnSync(process.execPath, ['--no-warnings', ...args], {
    cwd: app,
    env: { ...base, ...env },
    encoding: 'utf8',
    timeout: 30_000,
  });
  const line = child.stdout.split('\n').find((text) => text.startsWith('RESULT '));
  return {
    status: child.status,
    stdout: child.stdout,
    stderr: child.stderr,
    result: line ? JSON.parse(line.slice('RESULT '.length)) : null,
  };
}

const PRELOAD = ['--import', '@struct-ai/sdk/observations'];

const VALUES = [3, 5, 'x', 10, 'shared', 'dep', 'page', 8, 101, 0, 4, 'inc', 'skip'];

/** Only the file the build step already transformed carries a guard. */
const NONE_AT_LOAD_TIME = {
  add: false,
  tsAdd: false,
  label: false,
  tsPlain: false,
  sharedFn: false,
  depFn: false,
  pageFn: false,
  prebuilt: true,
  strictFn: false,
  sloppyFn: false,
  ctsFn: false,
  inc: false,
  skipFn: false,
};

const ALL_FIRST_PARTY = {
  add: true,
  tsAdd: true,
  label: true,
  tsPlain: true,
  sharedFn: true,
  depFn: false,
  pageFn: false,
  prebuilt: true,
  strictFn: true,
  sloppyFn: false,
  ctsFn: true,
  inc: true,
  skipFn: true,
};

describe.runIf(supported)(`the preload on Node ${process.versions.node}`, () => {
  beforeAll(prepareApp, 180_000);

  it('runs without the preload as the baseline', () => {
    const run = node(['src/main.mjs']);
    expect(run.status, run.stderr).toBe(0);
    expect(run.result.values).toEqual(VALUES);
    expect(run.result.guarded).toEqual(NONE_AT_LOAD_TIME);
    expect(run.result.status).toBeNull();
  });

  it('guards first-party ESM, CommonJS and TypeScript, and leaves the rest alone', () => {
    const run = node([...PRELOAD, 'src/main.mjs']);
    expect(run.status, run.stderr).toBe(0);
    expect(run.result.values).toEqual(VALUES);
    expect(run.result.guarded).toEqual(ALL_FIRST_PARTY);
    // The build step's mark means the file is guarded exactly once.
    expect(run.result.prebuiltGuards).toBe(1);
    const ids: string[] = run.result.registry;
    expect(ids.filter((id) => id === '@acme/app/src/prebuilt.mjs')).toHaveLength(1);
    // The workspace package is first-party through its symlink, under its own name.
    expect(ids).toContain('@acme/shared/index.js');
    expect(ids).toContain('@acme/app/src/typed.mts');
    expect(ids).toContain('@acme/app/src/typed.cts');
    expect(ids).toContain('@acme/app/src/typed-plain/plain.ts');
    expect(ids.some((id) => id.includes('node_modules') || id.includes('.next'))).toBe(false);
    // The SDK itself and the probe in node_modules are never guarded.
    expect(ids.some((id) => id.startsWith('@struct-ai/sdk') || id.startsWith('probe'))).toBe(false);
    expect(run.result.status).toMatchObject({ installed: true, include: [], exclude: [] });
    // A sloppy-mode file stays unguarded, but its module registers what it left out and why, so
    // a definition naming its function reports `unsupported_capability`, not a pending import.
    const sloppy = (run.result.skipped as { id: string; skipped: unknown[] }[]).find(
      (entry) => entry.id === '@acme/app/src/sloppy.cjs'
    );
    expect(sloppy?.skipped).toEqual([
      expect.objectContaining({ symbol: 'sloppyFn', reason: 'unsupported_capability', detail: 'sloppy_mode' }),
    ]);
    expect(ids).not.toContain('@acme/app/src/sloppy.cjs');
  });

  it('runs a prebuilt entry without loading a parser or starting a worker', () => {
    const run = node([
      '--require',
      './node_modules/worker-probe/index.cjs',
      ...PRELOAD,
      '--input-type=module',
      '-e',
      `import { prebuilt } from './src/prebuilt.mjs';
        import probe from 'probe';
        import { createRequire } from 'node:module';
        await new Promise(resolve => setImmediate(resolve));
        probe.report({ value: prebuilt(2), guarded: probe.guarded(prebuilt),
          workers: globalThis.__workerCounts(), babel: Object.keys(createRequire(import.meta.url).cache).some(s => s.includes('@babel/parser')) });`,
    ]);
    expect(run.status, run.stderr).toBe(0);
    expect(run.result).toEqual({
      value: 9,
      guarded: true,
      workers: { starts: 0, exits: 0 },
      babel: false,
    });
  });

  it.runIf(usesThread)('starts the worker for ordinary code after a prebuilt import', () => {
    const run = node([
      '--require',
      './node_modules/worker-probe/index.cjs',
      ...PRELOAD,
      '--input-type=module',
      '-e',
      `import { prebuilt } from './src/prebuilt.mjs';
        import probe from 'probe';
        await new Promise(resolve => setImmediate(resolve));
        const before = globalThis.__workerCounts().starts;
        const { add } = await import('./src/esm.mjs');
        await new Promise(resolve => setImmediate(resolve));
        probe.report({ before, after: globalThis.__workerCounts().starts,
          value: add(prebuilt(2), 1), guards: [probe.guards(prebuilt), probe.guards(add)] });`,
    ]);
    expect(run.status, run.stderr).toBe(0);
    expect(run.result).toEqual({ before: 0, after: 1, value: 10, guards: [1, 1] });
  });

  it.runIf(usesThread)("runs the transform in a worker thread, so Babel never loads in the app's thread", () => {
    const run = node([...PRELOAD, 'src/main.mjs']);
    expect(run.status, run.stderr).toBe(0);
    expect(run.result.guarded).toEqual(ALL_FIRST_PARTY);
    expect(run.result.appThreadBabel).toBe(false);
  });

  it.runIf(usesThread)('runs no preload in the transform thread', () => {
    const log = path.join(root, 'preload-probe.log');
    writeFileSync(log, '');
    const run = node(['src/main.mjs'], {
      NODE_OPTIONS: `--require ${path.join(app, 'preload-probe.cjs')} --import @struct-ai/sdk/observations`,
      PRELOAD_LOG: log,
    });
    expect(run.status, run.stderr).toBe(0);
    expect(run.result.guarded).toEqual(ALL_FIRST_PARTY);
    expect(run.result.appThreadBabel).toBe(false);
    expect(readFileSync(log, 'utf8')).toBe('main\n');
  });

  it.runIf(!usesThread)("transforms in the app's thread on Node 22, starting no thread", () => {
    const run = node(['--require', './node_modules/worker-probe/index.cjs', ...PRELOAD, 'src/lazy-main.mjs']);
    expect(run.status, run.stderr).toBe(0);
    expect(run.result.values).toEqual([2, 4, 2, 4, 'undefined', 4, 6]);
    expect(run.result.guarded).toMatchObject({ lazyA: true, lazyB: true, lazyLoose: false });
    expect(run.result.appThreadBabel).toBe(true);
    expect(run.result.workers).toEqual({ starts: 0, exits: 0 });
    expect(run.result.traffic.bursts.at(-1).ports).toEqual({ opened: 0, closed: 0 });
  });

  it('never keeps the process alive for the transform thread', () => {
    const run = node([...PRELOAD, 'src/exit-main.mjs']);
    expect(run.status, run.stderr).toBe(0);
    expect(run.result.guarded).toBe(true);
    // The thread stops 2 s after its last module; the process must not wait for that.
    expect(run.result.gap).toBeLessThan(1_000);
  });

  it.runIf(usesThread)('gets the same results in the app\'s thread when worker threads are not allowed', () => {
    const threaded = node([...PRELOAD, 'src/main.mjs']);
    const inApp = node(['--permission', '--allow-fs-read=*', ...PRELOAD, 'src/main.mjs']);
    expect(threaded.status, threaded.stderr).toBe(0);
    expect(inApp.status, inApp.stderr).toBe(0);
    expect(inApp.stderr).toBe('');
    expect(threaded.result.appThreadBabel).toBe(false);
    expect(inApp.result.appThreadBabel).toBe(true);
    expect({ ...inApp.result, appThreadBabel: false }).toEqual(threaded.result);
  });

  it.runIf(usesThread).each(['--import', '--require'])(
    'starts a new transform thread after each idle stop (%s preload), with the same results as the app thread',
    (form) => {
      const probe = ['--require', './node_modules/worker-probe/index.cjs'];
      const preload = [form, '@struct-ai/sdk/observations'];
      const threaded = node([...probe, ...preload, 'src/lazy-main.mjs']);
      const allowNet = process.allowedNodeEnvironmentFlags.has('--allow-net') ? ['--allow-net'] : [];
      const inApp = node([...probe, '--permission', '--allow-fs-read=*', ...allowNet, ...preload, 'src/lazy-main.mjs']);
      expect(threaded.status, threaded.stderr).toBe(0);
      expect(inApp.status, inApp.stderr).toBe(0);
      expect(threaded.result.values).toEqual([2, 4, 2, 4, 'undefined', 4, 6]);
      // Requests kept flowing through every burst and idle stop, and capture saw each guarded
      // function's calls once its module registered.
      expect(threaded.result.traffic.errors).toBe(0);
      expect(threaded.result.traffic.requests).toBeGreaterThan(100);
      expect(threaded.result.captured).toEqual(
        [
          ['lazyA', [2], 0, 3],
          ['lazyB', [2], 0, 4],
          ['lazyStrict', [2], 0, 1],
          ['lazyC', [2], 0, 5],
          ['lazyMapped', [2], 0, 6],
        ]
          .map((call) => JSON.stringify(call))
          .sort()
      );
      // After each burst the thread that served it stopped and its port was closed.
      expect(
        threaded.result.traffic.bursts.map(({ workers, ports }: { workers: unknown; ports: unknown }) => [
          workers,
          ports,
        ])
      ).toEqual([
        [{ starts: 1, exits: 1 }, { opened: 1, closed: 1 }],
        [{ starts: 2, exits: 2 }, { opened: 2, closed: 2 }],
        [{ starts: 3, exits: 3 }, { opened: 3, closed: 3 }],
      ]);
      expect(threaded.result.guarded).toEqual({
        lazyA: true,
        lazyB: true,
        lazyStrict: true,
        lazyLoose: false,
        lazyReserved: false,
        lazyC: true,
        lazyMapped: true,
      });
      // Three bursts more than 2 s apart: three threads, each stopped; nothing of them is left.
      expect(threaded.result.workers).toEqual({ starts: 3, exits: 3 });
      expect(threaded.result.appThreadBabel).toBe(false);
      expect(threaded.result.unchanged.files).toEqual([
        expect.objectContaining({ reason: 'reserved_identifier' }),
      ]);
      expect(inApp.result.workers).toEqual({ starts: 0, exits: 0 });
      // The one channel opened for a thread that couldn't start was closed.
      expect(inApp.result.traffic.bursts.at(-1).ports).toEqual({ opened: 1, closed: 1 });
      const { workers, appThreadBabel, traffic, ...same } = threaded.result;
      const { workers: none, appThreadBabel: inAppBabel, traffic: t, ...sameInApp } = inApp.result;
      expect(t.errors).toBe(0);
      expect(inAppBabel).toBe(true);
      // Same values, guards, captured calls, registry, unguarded functions, failures and open handles.
      expect(sameInApp).toEqual(same);
    },
    60_000
  );

  it("gets the same results in the app's thread with neither worker threads nor require(esm)", () => {
    const bridgeOff = process.allowedNodeEnvironmentFlags.has('--no-require-module')
      ? '--no-require-module'
      : '--no-experimental-require-module';
    const threaded = node([...PRELOAD, 'src/main.mjs']);
    const inApp = node([bridgeOff, '--permission', '--allow-fs-read=*', ...PRELOAD, 'src/main.mjs']);
    expect(threaded.status, threaded.stderr).toBe(0);
    expect(inApp.status, inApp.stderr).toBe(0);
    expect(inApp.result.appThreadBabel).toBe(true);
    expect(threaded.result.appThreadBabel).toBe(!usesThread);
    expect({ ...inApp.result, appThreadBabel: !usesThread }).toEqual(threaded.result);
  });

  it('works as a --require preload', () => {
    const run = node(['--require', '@struct-ai/sdk/observations', 'src/require-main.cjs']);
    expect(run.status, run.stderr).toBe(0);
    expect(run.result).toMatchObject({ value: 101, guarded: true, status: { installed: true } });
  });

  it('installs nothing with STRUCT_OBSERVATIONS=off', () => {
    const run = node([...PRELOAD, 'src/main.mjs'], { STRUCT_OBSERVATIONS: 'off' });
    expect(run.status, run.stderr).toBe(0);
    expect(run.result.values).toEqual(VALUES);
    expect(run.result.guarded).toEqual(NONE_AT_LOAD_TIME);
    expect(run.result.prebuiltGuards).toBe(1);
    expect(run.result.status).toMatchObject({ installed: false, reason: 'disabled' });
  });

  it('applies include and exclude globs', () => {
    const included = node([...PRELOAD, 'src/main.mjs'], {
      STRUCT_OBSERVATIONS_INCLUDE: 'src/inc/**',
    });
    expect(included.status, included.stderr).toBe(0);
    expect(included.result.values).toEqual(VALUES);
    expect(included.result.guarded).toMatchObject({
      add: false,
      tsAdd: false,
      sharedFn: false,
      inc: true,
      skipFn: true,
    });

    const excluded = node([...PRELOAD, 'src/main.mjs'], {
      STRUCT_OBSERVATIONS_EXCLUDE: 'src/{inc/skip-me,esm}.mjs, @acme/shared/**',
    });
    expect(excluded.status, excluded.stderr).toBe(0);
    expect(excluded.result.values).toEqual(VALUES);
    expect(excluded.result.guarded).toEqual({
      ...ALL_FIRST_PARTY,
      add: false,
      skipFn: false,
      sharedFn: false,
    });
  });

  it('leaves a file with a syntax error to fail exactly as it would without the hook', () => {
    const plain = node(['src/broken.mjs']);
    const hooked = node([...PRELOAD, 'src/broken.mjs']);
    expect(plain.status).not.toBe(0);
    expect(hooked.status).toBe(plain.status);
    const syntaxLine = (stderr: string) =>
      stderr.split('\n').find((line) => line.startsWith('SyntaxError'));
    expect(syntaxLine(hooked.stderr)).toBe(syntaxLine(plain.stderr));
    expect(syntaxLine(plain.stderr)).toBeDefined();

    const loaded = node([...PRELOAD, 'src/load-broken.mjs']);
    expect(loaded.status, loaded.stderr).toBe(0);
    expect(loaded.result.error).toBe('SyntaxError');
    expect(loaded.result.unchanged.files).toEqual([
      expect.objectContaining({ file: path.join(app, 'src/broken.mjs'), reason: 'parse_error' }),
    ]);
  });

  it('keeps line numbers, and with source maps the exact positions, in stack traces', () => {
    const plain = node(['src/stack.mjs']);
    const hooked = node([...PRELOAD, 'src/stack.mjs']);
    expect(hooked.result.guarded).toBe(true);
    for (const key of ['mjs', 'ts'] as const) {
      const [plainLine, plainColumn] = plain.result[key].split(':');
      const [hookedLine, hookedColumn] = hooked.result[key].split(':');
      expect(hookedLine).toBe(plainLine);
      // Without source maps the column moves by the inserted guard.
      expect(Number(hookedColumn)).toBeGreaterThan(Number(plainColumn));
    }
    const plainMapped = node(['--enable-source-maps', 'src/stack.mjs']);
    const hookedMapped = node(['--enable-source-maps', ...PRELOAD, 'src/stack.mjs']);
    expect(hookedMapped.result.guarded).toBe(true);
    expect({ mjs: hookedMapped.result.mjs, ts: hookedMapped.result.ts }).toEqual({
      mjs: plainMapped.result.mjs,
      ts: plainMapped.result.ts,
    });
  });

  it('leaves CommonJS TypeScript with a type-only export sloppy, as Node runs it', () => {
    const plain = node(['src/types-main.mjs']);
    const hooked = node([...PRELOAD, 'src/types-main.mjs']);
    expect(plain.status, plain.stderr).toBe(0);
    expect(hooked.status, hooked.stderr).toBe(0);
    expect(plain.result.values).toEqual([true, true, 6]);
    expect(hooked.result.values).toEqual(plain.result.values);
    // Only the explicit 'use strict' file is guarded.
    expect(hooked.result.guarded).toEqual([false, false, true]);
  });

  it('maps stack positions through nested external source maps like Node does', () => {
    const plain = node(['--enable-source-maps', 'src/map-main.mjs']);
    const hooked = node(['--enable-source-maps', ...PRELOAD, 'src/map-main.mjs']);
    expect(plain.status, plain.stderr).toBe(0);
    expect(hooked.status, hooked.stderr).toBe(0);
    expect(hooked.result.guarded).toBe(true);
    // Node prints the mapped source as a path.
    const expected = path.join(app, 'src/compiled.ts');
    expect(plain.result.app.startsWith(`${expected}:3:`)).toBe(true);
    const { guarded: _hooked, ...hookedPositions } = hooked.result;
    const { guarded: _plain, ...plainPositions } = plain.result;
    expect(hookedPositions).toEqual(plainPositions);
    // An absolute source path keeps its '#' as part of the file name.
    expect(plain.result.absolute.startsWith(`${path.join(app, 'src/name#part.ts')}:3:`)).toBe(true);
  });

  it('guards TypeScript an earlier hook returns for .js URLs, as Node will strip it', () => {
    const args = ['--enable-source-maps', '--import', 'chain-hooks/as-ts.mjs'];
    const plain = node([...args, 'src/ts-main.cjs']);
    const hooked = node([...args, ...PRELOAD, 'src/ts-main.cjs']);
    expect(plain.status, plain.stderr).toBe(0);
    expect(hooked.status, hooked.stderr).toBe(0);
    expect(plain.result.values).toEqual([3, 6, true]);
    expect(hooked.result.values).toEqual(plain.result.values);
    // Same message and the same mapped file, line and column through the earlier map.
    expect(plain.result.error.at).toContain('original-mod.ts:12:');
    expect(hooked.result.error).toEqual(plain.result.error);
    // module-typescript and strict commonjs-typescript are guarded; sloppy CommonJS is not.
    expect(hooked.result.guarded).toEqual([true, true, false]);
    expect(hooked.result.calls).toEqual({ boom: [1, 1], add: [1, 1], g: [1, 1] });
    expect(plain.result.calls).toEqual({});
  });

  it('lets a format from an earlier hook beat the file extension', () => {
    const plain = node(['--import', 'chain-hooks/as-cjs.mjs', 'src/format-main.cjs']);
    const hooked = node(['--import', 'chain-hooks/as-cjs.mjs', ...PRELOAD, 'src/format-main.cjs']);
    expect(plain.status, plain.stderr).toBe(0);
    expect(hooked.status, hooked.stderr).toBe(0);
    expect(plain.result.values).toEqual([true, 6, 2]);
    expect(hooked.result.values).toEqual(plain.result.values);
    // Sloppy CommonJS in an .mjs stays unguarded; 'use strict' CommonJS in an .mjs and
    // an ES module in a .cjs are guarded.
    expect(hooked.result.guarded).toEqual([false, true, true]);
  });

  it.each([
    ['a working status', undefined, 1, true],
    ['a read-only status property', 'read-only', 0, false],
    ['a status setter that drops writes', 'drop-writes', 0, false],
    ['a status setter that freezes the status', 'freeze', 0, false],
    ['a status setter that seals the status', 'seal', 0, false],
  ])(
    'registers at most one hook across the ESM and CommonJS entries with %s',
    (_name, plant, registrations, guarded) => {
      const run = node(
        [
          '--require',
          'chain-hooks/plant.cjs',
          '--require',
          '@struct-ai/sdk/observations',
          ...PRELOAD,
          'src/install-main.mjs',
        ],
        plant ? { PLANT: plant } : {}
      );
      expect(run.status, run.stderr).toBe(0);
      // The status says installed exactly when guards are in place; the app is unchanged.
      expect(run.result).toEqual({ registrations, guarded, value: 3, installed: guarded });
    }
  );

  it.each([[[] as string[]], [['--enable-source-maps']]])(
    'keeps the symlink path in stack traces with --preserve-symlinks %j',
    (flags) => {
      const args = ['--preserve-symlinks', ...flags];
      const plain = node([...args, 'src/symlink-main.mjs']);
      const hooked = node([...args, ...PRELOAD, 'src/symlink-main.mjs']);
      expect(plain.status, plain.stderr).toBe(0);
      expect(hooked.status, hooked.stderr).toBe(0);
      expect(hooked.result.guarded).toEqual([true, true]);
      expect(plain.result.esm.at).toContain(path.join(app, 'node_modules/@acme/shared/index.js'));
      expect(plain.result.cjs.at).toContain(
        path.join(app, 'node_modules/@acme/shared-cjs/index.cjs')
      );
      for (const key of ['esm', 'cjs'] as const) {
        expect(hooked.result[key].message).toBe(plain.result[key].message);
        const [hookedFile, hookedLine, hookedColumn] = hooked.result[key].at.split(':');
        const [plainFile, plainLine, plainColumn] = plain.result[key].at.split(':');
        expect(decodeURI(hookedFile)).toBe(decodeURI(plainFile));
        expect(hookedLine).toBe(plainLine);
        // With source maps the column maps back too; without, it moves by the guard.
        if (flags.length > 0) expect(hookedColumn).toBe(plainColumn);
      }
    }
  );

  it('chains with hooks registered before and after it', () => {
    const run = node([
      '--import',
      'chain-hooks/before.mjs',
      ...PRELOAD,
      '--import',
      'chain-hooks/after.mjs',
      'src/chain-main.mjs',
    ]);
    expect(run.status, run.stderr).toBe(0);
    // The earlier hook's output is what gets guarded; the later hook sees guarded source.
    expect(run.result).toEqual({ value: ['before', 'after'], guarded: true, afterSaw: [true] });
  });

  it('lets a runtime installed after the modules loaded activate a slot', () => {
    const run = node([...PRELOAD, 'src/runtime-main.mjs']);
    expect(run.status, run.stderr).toBe(0);
    expect(run.result.before).toEqual([6, 1]);
    expect(run.result.after).toEqual([20, 2]);
    expect(run.result.ids).toEqual(
      expect.arrayContaining([
        '@acme/app/src/runtime/target.mjs',
        '@acme/app/src/runtime/target-cjs.cjs',
      ])
    );
    expect(run.result.calls).toEqual([
      ['enter', 'work', [4, 5]],
      ['exit', 0, 20],
      ['enter', 'workCjs', [1]],
      ['exit', 0, 2],
    ]);
  });

  /** The files and bare specifiers an entry reaches through static imports. */
  function staticGraph(entry: string): { files: string[]; imports: string[] } {
    const seen = new Set<string>();
    const pending = [path.join(packageDir, 'dist/esm', entry)];
    const imports: string[] = [];
    while (pending.length > 0) {
      const file = pending.pop()!;
      if (seen.has(file)) continue;
      seen.add(file);
      const text = readFileSync(file, 'utf8');
      for (const match of text.matchAll(
        /(?:^|\n)\s*(?:import|export)\s[^'"]*?from\s*['"]([^'"]+)['"]|import\(\s*['"]([^'"]+)['"]\s*\)|^\s*import\s+['"]([^'"]+)['"]/gm
      )) {
        const specifier = match[1] ?? match[2] ?? match[3]!;
        if (specifier.startsWith('.')) pending.push(path.resolve(path.dirname(file), specifier));
        else imports.push(specifier);
      }
    }
    const files = [...seen].map((file) => path.relative(path.join(packageDir, 'dist/esm'), file));
    return { files: files.sort(), imports };
  }

  it('loads no providers, instrumentations or network modules', () => {
    const { files, imports } = staticGraph('observations/preload.js');
    expect(
      imports.filter((specifier) =>
        /opentelemetry|^node:(https?|net|tls|dgram|http2)$/.test(specifier)
      )
    ).toEqual([]);
    // Nor the transform: Babel loads in the transform thread, or lazily for the fallback.
    expect(files).toEqual([
      'global-state.js',
      'observations/load-hook.js',
      'observations/load-local.js',
      'observations/options.js',
      'observations/preload.js',
      'observations/transform-thread.js',
      'observations/transform/marker.js',
      'observations/transform/path-exclusion.js',
      'observations/transform/safe-message.js',
      'observations/transform/unchanged-files.js',
      'observations/transform/unguarded-modules.js',
      'observations/worker-threads.js',
      'version.js',
    ]);
    expect(imports.filter((specifier) => specifier.startsWith('@babel'))).toEqual([]);
    // The thread's entry loads the transform only once it is running, so it can report a failure.
    expect(staticGraph('observations/transform-thread-entry.js').files).toEqual([
      'observations/load-local.js',
      'observations/transform-thread-entry.js',
    ]);
  });
});

describe('the built SDK metric dependencies', () => {
  beforeAll(prepareApp, 180_000);

  it.each(['esm', 'commonjs'])('defers the %s SDK metric dependencies until the metric reader is called', (dialect) => {
    const run = node(['--input-type=module', '-e', `
      import { createRequire } from 'node:module';
      import probe from 'probe';
      const require = createRequire(import.meta.url);
      const loaded = (name) => Object.keys(require.cache).some((file) =>
        file.replaceAll('\\\\', '/').includes('/node_modules/@opentelemetry/' + name + '/')
      );
      const metrics = () => [loaded('sdk-metrics'), loaded('exporter-metrics-otlp-http'), loaded('otlp-transformer')];
      const { struct, structMetricReader } = ${dialect === 'esm' ? "await import('@struct-ai/sdk')" : "require('@struct-ai/sdk')"};
      const imported = metrics();
      struct.init({ ingestKey: 'pk-test', endpoint: 'http://127.0.0.1:9' });
      const initialized = struct.initialized;
      await struct.shutdown();
      const shutDown = metrics();
      const inert = structMetricReader({ ingestKey: '' });
      const afterInert = metrics();
      const reader = structMetricReader({ ingestKey: 'pk-test', endpoint: 'http://127.0.0.1:9' });
      const afterReader = metrics();
      probe.report({
        imported, initialized, shutDown, afterInert, afterReader,
        readers: [inert, reader].map(({ collect, setMetricProducer, then }) =>
          typeof collect === 'function' && typeof setMetricProducer === 'function' && then === undefined
        ),
      });
    `], { STRUCT_OBSERVATIONS: 'off' });
    expect(run.status, run.stderr).toBe(0);
    expect(run.result).toEqual({
      imported: [false, false, false],
      initialized: true,
      shutDown: [false, false, false],
      afterInert: [true, false, false],
      afterReader: [true, false, false],
      readers: [true, true],
    });
  });
});

describe.runIf(!supported)(`the preload on Node ${process.versions.node}`, () => {
  beforeAll(prepareApp, 180_000);

  it('installs nothing and records that the build-time transform is needed', () => {
    const run = node([...PRELOAD, 'src/refusal-main.mjs']);
    expect(run.status, run.stderr).toBe(0);
    expect(run.result.values).toEqual([3, 'shared', 'dep', 8, 101]);
    expect(run.result.guarded).toEqual({
      add: false,
      sharedFn: false,
      depFn: false,
      prebuilt: true,
      strictFn: false,
    });
    expect(run.result.status).toMatchObject({ installed: false, reason: 'unsupported_node' });
    expect(run.result.status.message).toMatch(/build-time transform/);
  });
});
