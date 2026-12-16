import {
  mkdirSync,
  mkdtempSync,
  realpathSync,
  rmSync,
  symlinkSync,
  utimesSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import * as path from 'node:path';

import { afterAll, beforeEach, describe, expect, it } from 'vitest';

import { getObservationsState } from '../../src/global-state.js';
import {
  GUARD_MARKER,
  OBSERVATIONS_LOADER,
  UNPRINTABLE,
  UNCHANGED_FILES_LIMIT,
  clearUnchangedFiles,
  clearPackageCache,
  globToRegExp,
  isDependencyPath,
  locatePackage,
  mergeTurbopackRules,
  observationsTurbopackRules,
  observationsWebpackRule,
  recordUnchangedFile,
  runObservationsLoader,
  safeMessage,
  unchangedFiles,
} from '../../src/observations/transform/index.js';
import loader, { type LoaderContextLike } from '../../src/observations/transform/webpack-loader.js';

const root = realpathSync(mkdtempSync(path.join(tmpdir(), 'struct-obs-loader-')));
const SOURCE = 'export function run(a: number) { return a + 1; }\n';

function write(file: string, text: string): string {
  const full = path.join(root, file);
  mkdirSync(path.dirname(full), { recursive: true });
  writeFileSync(full, text);
  return full;
}

write('app/package.json', JSON.stringify({ name: '@acme/web' }));
write('app/src/agents/planner.ts', SOURCE);
write('app/src/lib/util.ts', SOURCE);
write('app/src/esm/package.json', JSON.stringify({ type: 'module' }));
write('app/src/esm/inner.ts', SOURCE);
write('app/src/broken.ts', 'export function (');
write('packages/shared/package.json', JSON.stringify({ name: '@acme/shared' }));
write('packages/shared/src/index.ts', SOURCE);
write('nameless/package.json', JSON.stringify({ private: true }));
write('nameless/src/a.ts', SOURCE);
write('vendor/node_modules/dep/package.json', JSON.stringify({ name: 'dep' }));
write('vendor/node_modules/dep/index.js', SOURCE);
mkdirSync(path.join(root, 'app/node_modules/@acme'), { recursive: true });
symlinkSync(path.join(root, 'packages/shared'), path.join(root, 'app/node_modules/@acme/shared'));
symlinkSync(path.join(root, 'vendor/node_modules/dep'), path.join(root, 'app/src/linked-dep'));

afterAll(() => rmSync(root, { recursive: true, force: true }));
beforeEach(() => {
  clearPackageCache();
  clearUnchangedFiles();
});

const appRoot = path.join(root, 'app');

function load(file: string, options: { include?: string[]; exclude?: string[] } = {}) {
  return runObservationsLoader({
    resourcePath: path.join(root, file),
    rootContext: appRoot,
    options,
    source: SOURCE,
  });
}

describe('package location', () => {
  it.each([
    ['app/src/agents/planner.ts', '@acme/web', 'src/agents/planner.ts'],
    ['app/src/esm/inner.ts', '@acme/web', 'src/esm/inner.ts'],
    ['packages/shared/src/index.ts', '@acme/shared', 'src/index.ts'],
    ['nameless/src/a.ts', 'nameless', 'src/a.ts'],
  ])('%s belongs to %s as %s', (file, packageName, pathInPackage) => {
    expect(locatePackage(path.join(root, file))).toMatchObject({ packageName, pathInPackage });
  });

  it('sees a renamed package and a newly named nested manifest without a restart', () => {
    write('rename/package.json', JSON.stringify({ name: 'first' }));
    write('rename/sub/package.json', JSON.stringify({ type: 'module' }));
    const file = write('rename/sub/x.ts', SOURCE);
    const bump = (manifest: string, text: string, seconds: number) => {
      writeFileSync(path.join(root, manifest), text);
      const when = new Date(Date.now() + seconds * 1000);
      utimesSync(path.join(root, manifest), when, when);
    };
    expect(locatePackage(file)).toMatchObject({ packageName: 'first', pathInPackage: 'sub/x.ts' });
    // The cache is not cleared between these lookups, as across webpack rebuilds.
    bump('rename/package.json', JSON.stringify({ name: 'second' }), 10);
    expect(locatePackage(file)).toMatchObject({ packageName: 'second', pathInPackage: 'sub/x.ts' });
    bump('rename/sub/package.json', JSON.stringify({ name: 'inner', type: 'module' }), 20);
    expect(locatePackage(file)).toMatchObject({ packageName: 'inner', pathInPackage: 'x.ts' });
    expect(locatePackage(file)!.checked).toEqual([path.join(root, 'rename/sub/package.json')]);
  });

  it('sees a manifest rewritten to the same size within the same timestamp', () => {
    // Two writes in one tick of a coarse file clock: the same size, inode and modification
    // time. Only the content tells them apart.
    const when = new Date();
    const manifest = write('same-stamp/package.json', JSON.stringify({ name: '@acme/aaaa' }));
    utimesSync(manifest, when, when);
    const file = write('same-stamp/src/x.ts', SOURCE);
    expect(locatePackage(file)).toMatchObject({ packageName: '@acme/aaaa' });
    writeFileSync(manifest, JSON.stringify({ name: '@acme/bbbb' }));
    utimesSync(manifest, when, when);
    expect(locatePackage(file)).toMatchObject({
      packageName: '@acme/bbbb',
      pathInPackage: 'src/x.ts',
    });
  });

  it('lists every manifest it checked on the way up', () => {
    expect(locatePackage(path.join(root, 'app/src/esm/inner.ts'))!.checked).toEqual([
      path.join(root, 'app/src/esm/package.json'),
      path.join(root, 'app/src/package.json'),
      path.join(root, 'app/package.json'),
    ]);
  });
});

describe('dependency classification', () => {
  it.each([
    ['a plain first-party path', 'app/src/agents/planner.ts', false],
    [
      'a workspace package through a node_modules symlink',
      'app/node_modules/@acme/shared/src/index.ts',
      false,
    ],
    ['a real dependency', 'vendor/node_modules/dep/index.js', true],
    ['a symlink that resolves into node_modules', 'app/src/linked-dep/index.js', false],
  ])('%s', (_name, file, expected) => {
    expect(isDependencyPath(path.join(root, file))).toBe(expected);
    const decision = observationsWebpackRule({ isServer: true, nextRuntime: 'nodejs' });
    if (!decision.apply) throw new Error('expected a rule');
    expect(decision.rule.exclude(path.join(root, file))).toBe(expected);
  });
});

describe('runObservationsLoader', () => {
  it('transforms first-party files with the package-based module ID', () => {
    const output = load('app/src/agents/planner.ts');
    expect(output?.code).toContain(GUARD_MARKER);
    expect(output?.code).toContain('"@acme/web/src/agents/planner.ts"');
    expect(output?.packageJsonPath).toBe(path.join(appRoot, 'package.json'));
  });

  it('records the path inside the package at build time, and the absolute path when running', () => {
    const file = path.join(root, 'app/src/agents/planner.ts');
    const built = load('app/src/agents/planner.ts');
    expect(built?.code).toContain('file: "src/agents/planner.ts"');
    expect(built?.code).not.toContain(root);
    const running = runObservationsLoader({
      resourcePath: file,
      rootContext: appRoot,
      options: {},
      source: SOURCE,
      register: true,
    });
    expect(running?.code).toContain(`file: ${JSON.stringify(realpathSync(file))}`);
  });

  it('follows a workspace symlink to code outside node_modules', () => {
    const output = load('app/node_modules/@acme/shared/src/index.ts');
    expect(output?.code).toContain('"@acme/shared/src/index.ts"');
  });

  it('skips a file whose real path is inside node_modules, even through a symlink', () => {
    expect(load('vendor/node_modules/dep/index.js')).toBeNull();
    expect(load('app/src/linked-dep/index.js')).toBeNull();
  });

  it.each([
    [{ include: ['src/agents/**'] }, true, false],
    [{ include: ['@acme/web/src/lib/*.ts'] }, false, true],
    [{ exclude: ['**/agents/**'] }, false, true],
    [{ include: ['src/**'], exclude: ['src/lib/**'] }, true, false],
    [{ include: ['src/{agents,lib}/*.ts'] }, true, true],
  ])('applies include and exclude globs %j', (options, planner, util) => {
    expect(load('app/src/agents/planner.ts', options) !== null).toBe(planner);
    expect(load('app/src/lib/util.ts', options) !== null).toBe(util);
  });

  it('passes through a file that fails to parse', () => {
    expect(
      runObservationsLoader({
        resourcePath: path.join(root, 'app/src/broken.ts'),
        rootContext: appRoot,
        options: {},
        source: 'export function (',
      })
    ).toBeNull();
  });
});

describe('the loader function', () => {
  function context(resourcePath: string, options: unknown = {}) {
    const results: unknown[][] = [];
    const dependencies: string[] = [];
    const missing: string[] = [];
    const ctx: LoaderContextLike = {
      resourcePath,
      rootContext: appRoot,
      getOptions: () => options,
      addDependency: (file) => dependencies.push(file),
      addMissingDependency: (file) => missing.push(file),
      callback: (...args) => results.push(args),
    };
    return { ctx, results, dependencies, missing };
  }

  it('returns the transformed code and a source map through the callback', () => {
    const { ctx, results, dependencies, missing } = context(
      path.join(root, 'app/src/agents/planner.ts')
    );
    loader.call(ctx, SOURCE, undefined, { meta: 1 });
    expect(results).toHaveLength(1);
    const [error, code, map, meta] = results[0]!;
    expect(error).toBeNull();
    expect(code).toContain(GUARD_MARKER);
    expect(map).toMatchObject({ version: 3, mappings: expect.any(String) });
    expect(meta).toEqual({ meta: 1 });
    // Every manifest the package lookup checked is watched, present or not.
    expect(dependencies).toEqual([path.join(appRoot, 'package.json')]);
    expect(missing).toEqual([
      path.join(appRoot, 'src/agents/package.json'),
      path.join(appRoot, 'src/package.json'),
    ]);
  });

  it('watches the manifests of a file a glob filters out, since a rename can change that', () => {
    const { ctx, results, dependencies, missing } = context(
      path.join(root, 'app/src/agents/planner.ts'),
      { include: ['new-name/**'] }
    );
    loader.call(ctx, SOURCE);
    expect(results).toEqual([[null, SOURCE, undefined, undefined]]);
    expect(dependencies).toEqual([path.join(appRoot, 'package.json')]);
    expect(missing).toEqual([
      path.join(appRoot, 'src/agents/package.json'),
      path.join(appRoot, 'src/package.json'),
    ]);
  });

  it('names the transformed resource in a composed source map', () => {
    const resource = path.join(root, 'app/src/agents/planner.ts');
    const { ctx, results } = context(resource);
    loader.call(ctx, SOURCE, {
      version: 3,
      file: 'earlier-output.js',
      sources: ['original.ts'],
      sourcesContent: [SOURCE],
      names: [],
      mappings: 'AAAA',
    });
    expect(results).toHaveLength(1);
    const [error, code, map] = results[0]!;
    expect(error).toBeNull();
    expect(code).toContain(GUARD_MARKER);
    expect(map).toMatchObject({
      file: resource,
      sources: ['original.ts'],
      sourcesContent: [SOURCE],
    });
  });

  it('watches for a manifest being added above a file that has none', () => {
    const file = write('noowner/src/x.ts', SOURCE);
    const { ctx, results, dependencies, missing } = context(file);
    loader.call(ctx, SOURCE);
    expect(results).toEqual([[null, SOURCE, undefined, undefined]]);
    expect(dependencies).toEqual([]);
    expect(missing.slice(0, 3)).toEqual([
      path.join(root, 'noowner/src/package.json'),
      path.join(root, 'noowner/package.json'),
      path.join(root, 'package.json'),
    ]);
  });

  it('passes the source and incoming map through unchanged when it skips a file', () => {
    const incoming = { version: 3, sources: ['x'], names: [], mappings: '' };
    const { ctx, results } = context(path.join(root, 'app/src/broken.ts'));
    loader.call(ctx, 'export function (', incoming);
    expect(results).toEqual([[null, 'export function (', incoming, undefined]]);
  });

  it('never fails the build, even when reading its options throws', () => {
    const { ctx, results } = context(path.join(root, 'app/src/agents/planner.ts'));
    ctx.getOptions = () => {
      throw new Error('bad options');
    };
    loader.call(ctx, Buffer.from(SOURCE));
    expect(results).toHaveLength(1);
    expect(results[0]![0]).toBeNull();
    expect(unchangedFiles()).toEqual({
      files: [
        {
          file: path.join(root, 'app/src/agents/planner.ts'),
          reason: 'loader_error',
          detail: 'bad options',
        },
      ],
      dropped: 0,
    });
  });
});

describe('files left unchanged by a failure', () => {
  const broken = path.join(root, 'app/src/broken.ts');

  function loadSource(file: string, source: string) {
    return runObservationsLoader({ resourcePath: file, rootContext: appRoot, options: {}, source });
  }

  it('records a parse failure once, with its reason and the parser message', () => {
    expect(loadSource(broken, 'export function (')).toBeNull();
    expect(loadSource(broken, 'export function (')).toBeNull();
    const { files, dropped } = unchangedFiles();
    expect(dropped).toBe(0);
    expect(files).toHaveLength(1);
    expect(files[0]).toMatchObject({ file: broken, reason: 'parse_error' });
    expect(files[0]!.detail).toMatch(/Unexpected token/);
  });

  it('records a bad incoming source map as a failure', () => {
    const file = path.join(root, 'app/src/agents/planner.ts');
    expect(
      runObservationsLoader({
        resourcePath: file,
        rootContext: appRoot,
        options: {},
        source: SOURCE,
        inputSourceMap: '{not json',
      })
    ).toBeNull();
    expect(unchangedFiles().files).toMatchObject([{ file, reason: 'source_map_error' }]);
  });

  it('records a file left alone because it uses the reserved prefix', () => {
    const file = path.join(root, 'app/src/lib/util.ts');
    expect(
      loadSource(file, 'export function f() { const __struct_obs_r = 1; return 1; }')
    ).toBeNull();
    expect(unchangedFiles().files).toEqual([{ file, reason: 'reserved_identifier' }]);
  });

  it('does not record files skipped on purpose', () => {
    expect(load('vendor/node_modules/dep/index.js')).toBeNull();
    expect(load('app/src/lib/util.ts', { include: ['src/agents/**'] })).toBeNull();
    expect(
      loadSource(path.join(root, 'app/src/legacy.js'), 'function f() { return 1; }\n')
    ).toBeNull();
    expect(loadSource(path.join(root, 'app/src/run.test.ts'), 'export function (')).toBeNull();
    expect(
      runObservationsLoader({
        resourcePath: path.join(root, 'app/src/lib/util.ts'),
        rootContext: appRoot,
        options: { preserveFileTracing: 'file' },
        source: "import path from 'node:path';\nexport function d() { return path.join(process.cwd(), 'a'); }\n",
      })
    ).toBeNull();
    expect(
      loadSource(
        path.join(root, 'app/src/lib/util.ts'),
        '/* struct-observations:ignore */\n\nexport function f() { return 1; }\n'
      )
    ).toBeNull();
    expect(unchangedFiles()).toEqual({ files: [], dropped: 0 });
  });

  it('keeps at most the limit and counts the rest as dropped', () => {
    for (let i = 0; i < UNCHANGED_FILES_LIMIT + 5; i++) {
      recordUnchangedFile(`/app/src/f${i}.ts`, 'parse_error', 'x'.repeat(1000));
    }
    const { files, dropped } = unchangedFiles();
    expect(files).toHaveLength(UNCHANGED_FILES_LIMIT);
    expect(dropped).toBe(5);
    expect(files[0]!.detail).toHaveLength(300);
  });

  it('shares one list per process through the global state registry', () => {
    // Another copy of the SDK (say, the CommonJS build) created the list first.
    const shared = { files: [{ file: '/other/copy.ts', reason: 'transform_error' }], dropped: 2 };
    getObservationsState().unchangedFiles = shared;
    expect(loadSource(broken, 'export function (')).toBeNull();
    expect(shared.files.map((entry) => entry.file)).toEqual(['/other/copy.ts', broken]);
    expect(unchangedFiles().dropped).toBe(2);
  });

  it('replaces a malformed global value instead of throwing', () => {
    getObservationsState().unchangedFiles = 'not a list' as unknown as { files: unknown[]; dropped: number };
    expect(loadSource(broken, 'export function (')).toBeNull();
    expect(unchangedFiles().files).toHaveLength(1);
  });
});

describe('hostile thrown values', () => {
  function hostileError(): Error {
    const error = new Error('hidden');
    Object.defineProperty(error, 'message', {
      get() {
        throw new Error('message getter');
      },
    });
    return error;
  }
  const hostileObject = {
    toString() {
      throw new Error('toString');
    },
    [Symbol.toPrimitive]() {
      throw new Error('toPrimitive');
    },
  };

  it.each([
    ['an Error whose message getter throws', hostileError],
    ['an object whose string conversion throws', () => hostileObject],
  ])('never escape the loader: %s', (_name, make) => {
    const results: unknown[][] = [];
    const map = { version: 3, sources: ['x'], names: [], mappings: '' };
    const meta = { meta: true };
    const ctx: LoaderContextLike = {
      resourcePath: path.join(root, 'app/src/agents/planner.ts'),
      rootContext: appRoot,
      getOptions: () => {
        throw make();
      },
      callback: (...args) => results.push(args),
    };
    expect(() => loader.call(ctx, SOURCE, map, meta)).not.toThrow();
    expect(results).toHaveLength(1);
    expect(results[0]![0]).toBeNull();
    expect(results[0]![1]).toBe(SOURCE);
    expect(results[0]![2]).toBe(map);
    expect(results[0]![3]).toBe(meta);
    expect(unchangedFiles().files).toEqual([
      {
        file: path.join(root, 'app/src/agents/planner.ts'),
        reason: 'loader_error',
        detail: UNPRINTABLE,
      },
    ]);
  });

  it('formats ordinary values as before', () => {
    expect(safeMessage(new Error('plain'))).toBe('plain');
    expect(safeMessage('text')).toBe('text');
    expect(safeMessage(hostileObject)).toBe(UNPRINTABLE);
  });
});

describe('Next.js rules', () => {
  it.each([
    [{ isServer: false }, false, false],
    [{ isServer: true, nextRuntime: 'edge' }, false, false],
    [{ isServer: true }, false, true],
    [{ isServer: true, nextRuntime: 'nodejs' }, true, false],
  ])('webpack rule for %j', (context, apply, refused) => {
    const decision = observationsWebpackRule(context, { include: ['src/**'] });
    expect(decision.apply).toBe(apply);
    if (decision.apply) {
      expect(decision.rule).toMatchObject({
        enforce: 'pre',
        use: [
          {
            loader: OBSERVATIONS_LOADER,
            options: { include: ['src/**'], preserveFileTracing: 'function' },
          },
        ],
      });
      expect(decision.rule.test.test('a.tsx')).toBe(true);
      expect(decision.rule.test.test('a.css')).toBe(false);
    } else {
      expect(decision.refused).toBe(refused);
    }
  });

  it.each([
    ['15.5.4', false],
    ['14.2.0', false],
    ['not-a-version', false],
    ['16.0.0', true],
    ['16.2.1', true],
  ])('Turbopack rules for Next.js %s', (version, apply) => {
    const decision = observationsTurbopackRules(version);
    expect(decision.apply).toBe(apply);
    if (decision.apply) {
      expect(decision.rule['*.ts']).toEqual([
        {
          condition: { all: ['node', { not: 'foreign' }] },
          loaders: [{ loader: OBSERVATIONS_LOADER, options: { preserveFileTracing: 'function' } }],
        },
      ]);
      expect(Object.keys(decision.rule)).toHaveLength(8);
    } else {
      expect(decision).toMatchObject({
        refused: true,
        reason: expect.stringContaining('Node server'),
      });
    }
  });

  it.each([false, true, 'function', 'file'] as const)(
    'honors explicit preserveFileTracing: %j in webpack and Turbopack rules',
    (mode) => {
      const wp = observationsWebpackRule(
        { isServer: true, nextRuntime: 'nodejs' },
        { preserveFileTracing: mode }
      );
      if (!wp.apply) throw new Error('expected webpack rule');
      expect(wp.rule.use[0]!.options.preserveFileTracing).toBe(mode);

      const tp = observationsTurbopackRules('16.0.0', { preserveFileTracing: mode });
      if (!tp.apply) throw new Error('expected turbopack rules');
      expect(tp.rule['*.ts']![0]!.loaders[0]!.options.preserveFileTracing).toBe(mode);
    }
  );

  it('puts Struct rules ahead of existing ones', () => {
    const decision = observationsTurbopackRules('16.0.0');
    if (!decision.apply) throw new Error('expected rules');
    const existing = {
      '*.ts': { loaders: ['other-loader'] },
      '*.svg': { loaders: ['@svgr/webpack'], as: '*.js' },
    };
    const merged = mergeTurbopackRules(existing, decision.rule);
    expect(merged['*.svg']).toBe(existing['*.svg']);
    expect(merged['*.ts']).toEqual([...decision.rule['*.ts']!, existing['*.ts']]);
  });

  it('puts Struct globs ahead of an existing broader glob', () => {
    const decision = observationsTurbopackRules('16.0.0');
    if (!decision.apply) throw new Error('expected rules');
    const broad = { loaders: ['lowering-loader'] };
    const merged = mergeTurbopackRules({ '*': broad, '*.tsx': [broad] }, decision.rule);
    const keys = Object.keys(merged);
    // Turbopack runs matching rules in key order: every Struct glob comes before '*'.
    expect(keys.slice(0, 8)).toEqual(Object.keys(decision.rule));
    expect(keys.indexOf('*')).toBe(8);
    expect(merged['*']).toBe(broad);
    expect(merged['*.tsx']).toEqual([...decision.rule['*.tsx']!, broad]);
  });
});

describe('globs', () => {
  it.each([
    ['src/**', 'src/a/b.ts', true],
    ['src/**/*.ts', 'src/b.ts', true],
    ['src/*.ts', 'src/a/b.ts', false],
    ['./src/?.ts', 'src/a.ts', true],
    ['**/agents/**', 'src/agents/x.ts', true],
    ['src/{a,b}/*.ts', 'src/b/x.ts', true],
    ['src/(x).ts', 'src/(x).ts', true],
    ['src/{a', 'src/a', true],
  ])('%s matches %s: %s', (glob, file, expected) => {
    expect(globToRegExp(glob).test(file)).toBe(expected);
  });
});
