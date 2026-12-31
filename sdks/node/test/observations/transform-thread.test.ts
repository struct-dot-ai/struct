/**
 * The load hook's transform thread must give the hook the same output
 * and the same diagnostics as the transform in the hook's own thread, for every module, and the
 * hook must fall back to its own thread, without an error, when the thread can't be used.
 *
 * The thread runs the built entry (the setup file points the unit suite at it); the comparison
 * runs the source transform in this thread. Process tests in ./load-hook.test.ts check the
 * installed hook: Babel stays out of the app's thread, preloads stay out of the transform
 * thread, the thread never keeps the process alive, and a process that may not start worker
 * threads gets the same results from its own thread.
 */
import { execFileSync } from 'node:child_process';
import {
  cpSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  realpathSync,
  rmSync,
  statSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import * as path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { Worker } from 'node:worker_threads';

import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';

import { createLoadHook, type LoadResult } from '../../src/observations/load-hook.js';
import {
  transformLoadedSource,
  type LoadTransformRequest,
} from '../../src/observations/load-transform.js';
import {
  createTransformThread,
  type TransformEvent,
  type TransformThreadOptions,
} from '../../src/observations/transform-thread.js';
import {
  clearPackageCache,
  clearUnchangedFiles,
  unchangedFiles,
} from '../../src/observations/transform/index.js';

const packageDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const root = realpathSync(mkdtempSync(path.join(tmpdir(), 'struct-obs-thread-')));
afterAll(() => rmSync(root, { recursive: true, force: true }));

const RUNTIME = Symbol.for('struct.observations.runtime/1');
const holder = globalThis as Record<symbol, unknown>;

function newestMtime(dir: string): number {
  let newest = 0;
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    newest = Math.max(newest, entry.isDirectory() ? newestMtime(full) : statSync(full).mtimeMs);
  }
  return newest;
}

/** Builds the package when the thread's entry is missing or older than the sources. */
beforeAll(() => {
  const entry = path.join(packageDir, 'dist/esm/observations/transform-thread-entry.js');
  const sources = Math.max(
    newestMtime(path.join(packageDir, 'src')),
    statSync(path.join(packageDir, 'package.json')).mtimeMs
  );
  if (existsSync(entry) && statSync(entry).mtimeMs >= sources) return;
  execFileSync('npm', ['run', 'build'], { cwd: packageDir, stdio: 'pipe' });
}, 180_000);

function write(file: string, text: string): string {
  const full = path.join(root, file);
  mkdirSync(path.dirname(full), { recursive: true });
  writeFileSync(full, text);
  return full;
}

const FORMATS: Record<string, string> = {
  '.ts': 'module-typescript',
  '.mts': 'module-typescript',
  '.cts': 'commonjs-typescript',
  '.mjs': 'module',
  '.js': 'module',
  '.cjs': 'commonjs',
};

const corpusRoot = path.join(root, 'corpus');

/** This package's source and test files, plus a file for each diagnostic and source-map case. */
function writeCorpus(): string[] {
  write('corpus/package.json', JSON.stringify({ name: '@acme/corpus' }));
  cpSync(path.join(packageDir, 'src'), path.join(corpusRoot, 'src'), { recursive: true });
  // Test files are ruled out by name, so they go in under another one.
  for (const entry of readdirSync(path.join(packageDir, 'test'), { recursive: true })) {
    const name = String(entry);
    if (!name.endsWith('.ts') || name.includes('fixtures')) continue;
    const text = readFileSync(path.join(packageDir, 'test', name), 'utf8');
    write(`corpus/tests/${name.replace(/\.test\.ts$/, '-t.ts')}`, text);
  }
  write('corpus/cases/sloppy.cjs', 'function sloppyFn(a) { return a; }\nmodule.exports = { sloppyFn };\n');
  write('corpus/cases/syntax.mjs', 'export function broken( {\n');
  write('corpus/cases/reserved.mjs', 'export function f() { return __struct_obs_x; }\n');
  write('corpus/cases/plain.js', 'export const run = (a) => a * 2;\nexport function named() {}\n');
  const map = { version: 3, sources: ['../original/inline.ts'], names: [], mappings: 'AAAA' };
  const inline = Buffer.from(JSON.stringify(map)).toString('base64');
  write(
    'corpus/cases/inline-map.mjs',
    `export function mapped() { return 1; }\n//# sourceMappingURL=data:application/json;base64,${inline}\n`
  );
  write(
    'corpus/cases/external-map.mjs',
    'export function external() { return 2; }\n//# sourceMappingURL=maps/external.mjs.map\n'
  );
  write('corpus/cases/maps/external.mjs.map', JSON.stringify({ ...map, sourceRoot: '../src/' }));
  write(
    'corpus/cases/missing-map.mjs',
    'export function missing() { return 3; }\n//# sourceMappingURL=maps/none.map\n'
  );
  write('corpus/cases/bad-map.mjs', 'export function badMap() { return 4; }\n//# sourceMappingURL=maps/bad.map\n');
  write('corpus/cases/maps/bad.map', '{ "version": 3, "sources": 7, "mappings": 12 }');
  write('corpus/cases/typed.mts', 'export function typed(a: number): number { return a + 1; }\n');
  write('corpus/cases/typed.cts', 'export function typedCjs(a: number): number { return a; }\n');
  write('corpus/cases/skip-me.mjs', 'export function skipped() { return 5; }\n');
  return (readdirSync(corpusRoot, { recursive: true }) as string[])
    .map((name) => path.join(corpusRoot, name))
    .filter((file) => FORMATS[path.extname(file)] !== undefined && !file.endsWith('.d.ts'))
    .sort();
}

const EXCLUDE = ['cases/skip-me.mjs'];

function loaded(file: string): LoadResult {
  return { format: FORMATS[path.extname(file)]!, source: readFileSync(file) };
}

function request(file: string, rootDir = corpusRoot): LoadTransformRequest {
  const format = FORMATS[path.extname(file)]!;
  return {
    url: pathToFileURL(file).href,
    filename: file,
    text: readFileSync(file, 'utf8'),
    format: format.startsWith('commonjs') ? 'commonjs' : 'module',
    typescript: format.endsWith('-typescript'),
    include: [],
    exclude: rootDir === corpusRoot ? EXCLUDE : [],
    rootDir,
  };
}

function resetRecords(): void {
  clearPackageCache();
  clearUnchangedFiles();
  delete holder[RUNTIME];
}

/** What hooks left behind in this process: failures and unguarded modules. */
function records(): unknown {
  const registry = holder[RUNTIME] as { skipped?: Record<string, unknown> } | undefined;
  return {
    unchanged: unchangedFiles(),
    skipped: registry?.skipped ? JSON.parse(JSON.stringify(registry.skipped)) : null,
  };
}

/** Runs every file through a fresh hook; returns the sources it produced and what it recorded. */
function runHook(files: string[], thread: boolean | TransformThreadOptions, rootDir = corpusRoot) {
  resetRecords();
  const hook = createLoadHook({ rootDir, exclude: rootDir === corpusRoot ? EXCLUDE : [], thread });
  const sources = files.map((file) => {
    const result = hook(pathToFileURL(file).href, {}, () => loaded(file));
    return typeof result.source === 'string' ? result.source : null;
  });
  return { sources, records: records() };
}

describe('the transform thread', () => {
  let corpus: string[] = [];
  beforeAll(() => {
    corpus = writeCorpus();
  });
  beforeEach(resetRecords);

  it('returns the same output and diagnostics as this thread, for every module', () => {
    expect(corpus.length).toBeGreaterThan(100);
    const thread = createTransformThread();
    let guarded = 0;
    const reasons = new Set<string>();
    for (const file of corpus) {
      const req = request(file);
      const reply = thread.transform(req);
      expect(reply, file).not.toBeNull();
      const events: TransformEvent[] = [];
      const code = transformLoadedSource(req, {
        unchangedFile: (f, reason, detail) => events.push(['unchanged', f, reason, detail]),
        unguardedModule: (id, f, skipped) => events.push(['unguarded', id, f, [...skipped]]),
      });
      expect(reply!.code, file).toBe(code);
      expect(reply!.events, file).toEqual(events);
      if (code !== null) guarded++;
      for (const event of events) reasons.add(event[0] === 'unchanged' ? event[2] : 'unguarded');
    }
    // The corpus has guarded files and every kind of diagnostic the hook records.
    expect(guarded).toBeGreaterThan(100);
    expect([...reasons].sort()).toEqual([
      'parse_error',
      'reserved_identifier',
      'source_map_error',
      'unguarded',
    ]);
  });

  it('gives the hook the same sources and records as the hook without a thread', () => {
    const inThread = runHook(corpus, true);
    const inProcess = runHook(corpus, false);
    expect(inThread.sources.filter((source) => source !== null).length).toBeGreaterThan(100);
    expect(inThread).toEqual(inProcess);
  });
});

describe('the source-map cases of the post-build command', () => {
  // The hook's map handling: a map comment that ends the file
  // is replaced in place, any other gets the composed map appended; maps are found behind CRLF,
  // on the code's last line, before footer lines and through file: URLs; sources resolve with
  // sourceRoot as Node resolves them, keeping `#`, `?` and `%` in names.
  const mapsRoot = path.join(root, 'maps');
  write('maps/package.json', JSON.stringify({ name: '@acme/maps' }));
  const code = '"use strict";\nfunction price(n) {\n  return n * 2;\n}\nexports.price = price;\n';
  const mapOf = (sources: string[], extra: Record<string, unknown> = {}): string =>
    JSON.stringify({ version: 3, sources, names: [], mappings: 'AAAA;AACA', ...extra });
  const inline = (map: string): string =>
    `data:application/json;charset=utf-8;base64,${Buffer.from(map).toString('base64')}`;
  const cases: Record<string, string> = {};
  function add(name: string, text: string, map?: [string, string]): void {
    if (map) write(`maps/dist/${map[0]}`, map[1]);
    cases[name] = write(`maps/dist/${name}`, text);
  }
  add('crlf.js', `${code}//# sourceMappingURL=crlf.js.map\n`.replace(/\n/g, '\r\n'), [
    'crlf.js.map',
    mapOf(['../src/crlf.ts']),
  ]);
  add('same-line.js', `${code.trimEnd()} //# sourceMappingURL=same-line.js.map\n`, [
    'same-line.js.map',
    mapOf(['../src/same-line.ts']),
  ]);
  add('footer.js', `${code}//# sourceMappingURL=footer.js.map\n// one\nvoid 0;\n// two\n`, [
    'footer.js.map',
    mapOf(['../src/footer.ts']),
  ]);
  add('file-url.js', `${code}//# sourceMappingURL=${pathToFileURL(path.join(mapsRoot, 'dist/file-url.js.map')).href}\n`, [
    'file-url.js.map',
    mapOf(['../src/file-url.ts']),
  ]);
  add('ends-external.js', `${code}//# sourceMappingURL=ends-external.js.map\n`, [
    'ends-external.js.map',
    mapOf(['../src/ends-external.ts']),
  ]);
  add('ends-inline.js', `${code}//# sourceMappingURL=${inline(mapOf(['../src/ends-inline.ts']))}`);
  add('ends-block.js', `${code}/*# sourceMappingURL=ends-block.js.map */\n\n`, [
    'ends-block.js.map',
    mapOf(['../src/ends-block.ts']),
  ]);
  add('no-map-no-newline.js', code.trimEnd());
  add(
    'template.js',
    `${code}const TEXT = \`top\n//# sourceMappingURL=${inline(mapOf(['x.ts']))}\nend\`;\nexports.TEXT = TEXT;\n`
  );
  add('lost.js', `${code}//# sourceMappingURL=lost.js.map\n`);
  add('empty-map.js', `${code}//# sourceMappingURL=data:application/json;base64,\n`);
  add('relative-root.js', `${code}//# sourceMappingURL=maps/relative-root.js.map\n`, [
    'maps/relative-root.js.map',
    mapOf(['relative-root.ts', 'shared/util.ts'], { sourceRoot: '../../src/' }),
  ]);
  add('absolute.js', `${code}//# sourceMappingURL=absolute.js.map\n`, [
    'absolute.js.map',
    mapOf([path.join(mapsRoot, 'src/absolute.ts'), pathToFileURL(path.join(mapsRoot, 'src/as-url.ts')).href]),
  ]);
  add('absolute-root.js', `${code}//# sourceMappingURL=absolute-root.js.map\n`, [
    'absolute-root.js.map',
    mapOf(['absolute-root.ts'], { sourceRoot: path.join(mapsRoot, 'src') + path.sep }),
  ]);
  add('remote.js', `${code}//# sourceMappingURL=remote.js.map\n`, [
    'remote.js.map',
    mapOf(['webpack://app/./src/remote.ts', 'https://example.com/src/remote.ts']),
  ]);
  add('we#i?rd%41 name.js', `${code}//# sourceMappingURL=we%23i%3Frd%2541%20name.js.map\n`, [
    'we#i?rd%41 name.js.map',
    mapOf(['../src/we#i?rd%41 name.ts', '../src/plain.ts']),
  ]);
  add('weird-inline.js', `${code}//# sourceMappingURL=${inline(mapOf(['../src/a#b?c%20d.ts'], { sourceRoot: '' }))}\n`);

  const requestFor = (file: string): LoadTransformRequest => ({
    url: pathToFileURL(file).href,
    filename: file,
    text: readFileSync(file, 'utf8'),
    format: 'commonjs',
    typescript: false,
    include: [],
    exclude: [],
    rootDir: mapsRoot,
  });

  it('gives byte-identical code and maps in the thread and in this thread', () => {
    const thread = createTransformThread();
    const outcomes: Record<string, string> = {};
    for (const [name, file] of Object.entries(cases)) {
      const req = requestFor(file);
      const reply = thread.transform(req);
      expect(reply, name).not.toBeNull();
      const events: TransformEvent[] = [];
      const code = transformLoadedSource(req, {
        unchangedFile: (f, reason, detail) => events.push(['unchanged', f, reason, detail]),
        unguardedModule: (id, f, skipped) => events.push(['unguarded', id, f, [...skipped]]),
      });
      expect(reply!.code, name).toBe(code);
      expect(reply!.events, name).toEqual(events);
      outcomes[name] =
        code === null
          ? `unchanged:${events.map((event) => (event[0] === 'unchanged' ? event[2] : '')).join()}`
          : code.split('\n').length === req.text.split('\n').length
            ? 'guarded, same lines'
            : 'guarded, one line more';
    }
    // The cases reach each branch of the map handling.
    expect(outcomes).toEqual({
      'crlf.js': 'guarded, same lines',
      'same-line.js': 'guarded, same lines',
      'footer.js': 'guarded, one line more',
      'file-url.js': 'guarded, same lines',
      'ends-external.js': 'guarded, same lines',
      'ends-inline.js': 'guarded, same lines',
      'ends-block.js': 'guarded, same lines',
      'no-map-no-newline.js': 'guarded, one line more',
      'template.js': 'guarded, one line more',
      // A map that can't be read stays referenced and nothing is appended.
      'lost.js': 'guarded, same lines',
      'empty-map.js': 'guarded, same lines',
      'relative-root.js': 'guarded, same lines',
      'absolute.js': 'guarded, same lines',
      'absolute-root.js': 'guarded, same lines',
      'remote.js': 'guarded, same lines',
      'we#i?rd%41 name.js': 'guarded, same lines',
      'weird-inline.js': 'guarded, same lines',
    });
  });

  it('gives the hook the same sources and records with and without the thread', () => {
    const files = Object.values(cases);
    expect(runHook(files, true, mapsRoot)).toEqual(runHook(files, false, mapsRoot));
  });
});

describe('a transform thread without work', () => {
  write('idle/package.json', JSON.stringify({ name: '@acme/idle' }));
  // One module gets guards, the other a diagnostic.
  const modules = [
    write('idle/src/mod.mjs', 'export function add(a, b) { return a + b; }\n'),
    write('idle/src/sloppy.cjs', 'function loose(a) { return a; }\nmodule.exports = { loose };\n'),
  ].map((file) => request(file, path.join(root, 'idle')));
  const expected = modules.map((req) => {
    const events: TransformEvent[] = [];
    const code = transformLoadedSource(req, {
      unchangedFile: (f, reason, detail) => events.push(['unchanged', f, reason, detail]),
      unguardedModule: (id, f, skipped) => events.push(['unguarded', id, f, [...skipped]]),
    });
    return { code, events };
  });
  const built = (name: string) =>
    pathToFileURL(path.join(packageDir, 'dist/esm/observations', name)).href;
  const pause = (ms: number) => Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);

  /** The real entry, logging when it starts and when it ends. Ending takes it a second. */
  function logged(name: string) {
    const log = write(`idle/${name}.log`, '');
    const entry = write(
      `idle/${name}.mjs`,
      `import { appendFileSync } from 'node:fs';
const log = (line) => appendFileSync(${JSON.stringify(log)}, line + '\\n');
process.on('exit', () => {
  log('end');
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 1_000);
});
log('start');
await import(${JSON.stringify(built('transform-thread-entry.js'))});
`
    );
    return { entry, lines: () => readFileSync(log, 'utf8').split('\n').filter(Boolean) };
  }

  it('ends though the thread that started it is blocked, and a new one takes the next module', async () => {
    const { entry, lines } = logged('blocked');
    const gate = new Int32Array(new SharedArrayBuffer(4));
    const worker = new Worker(
      `const { parentPort, workerData } = require('node:worker_threads');
import(workerData.module).then(({ createTransformThread }) => {
  const thread = createTransformThread({ entry: workerData.entry, idleMs: 200 });
  const load = () => parentPort.postMessage(workerData.modules.map((req) => thread.transform(req)));
  load();
  Atomics.wait(workerData.gate, 0, 0);
  load();
});`,
      { eval: true, workerData: { module: built('transform-thread.js'), entry, modules, gate } }
    );
    const replies: unknown[] = [];
    worker.on('message', (reply) => replies.push(reply));
    try {
      await vi.waitFor(() => expect(lines()).toEqual(['start', 'end']), 5_000);
      expect(replies).toEqual([expected]);
      Atomics.store(gate, 0, 1);
      Atomics.notify(gate, 0);
      await vi.waitFor(() => expect(replies).toEqual([expected, expected]), 4_000);
    } finally {
      await worker.terminate();
    }
  });

  it('leaves a module that comes in as it ends to a new thread', () => {
    const { entry, lines } = logged('ending');
    const thread = createTransformThread({ entry, idleMs: 200 });
    expect(modules.map((req) => thread.transform(req))).toEqual(expected);
    for (let i = 0; i < 500 && lines().length < 2; i++) pause(10);
    expect(lines()).toEqual(['start', 'end']);
    expect(modules.map((req) => thread.transform(req))).toEqual(expected);
    expect(lines().slice(0, 3)).toEqual(['start', 'end', 'start']);
  });

  it('stays for a module that comes in just before it would end', async () => {
    const { entry, lines } = logged('claimed');
    const thread = createTransformThread({ entry, idleMs: 200 });
    // The thread's idle time passes while the hook still copies a module into its message.
    const slow = modules.map((req) => ({
      ...req,
      get text() {
        pause(400);
        return req.text;
      },
    }));
    expect(slow.map((req) => thread.transform(req))).toEqual(expected);
    await vi.waitFor(() => expect(lines()).toEqual(['start', 'end']), 5_000);
  });
});

describe('when the transform thread cannot be used', () => {
  const fallbackRoot = path.join(root, 'fallback');
  const file = write('fallback/src/mod.mjs', 'export function add(a, b) { return a + b; }\n');
  const sloppy = write('fallback/src/sloppy.cjs', 'function loose(a) { return a; }\nmodule.exports = { loose };\n');
  const syntax = write('fallback/src/syntax.mjs', 'export function broken( {\n');
  write('fallback/package.json', JSON.stringify({ name: '@acme/fallback' }));
  const starts = path.join(root, 'starts.log');
  const fake = (name: string, onMessage: string): string =>
    write(
      `fake/${name}.mjs`,
      `import { workerData } from 'node:worker_threads';
import { appendFileSync } from 'node:fs';
appendFileSync(${JSON.stringify(starts)}, ${JSON.stringify(`${name}\n`)});
const { port, signal, idleMs } = workerData;
const wake = () => { Atomics.add(signal, 0, 1); Atomics.notify(signal, 0); };
process.on('exit', () => { Atomics.store(signal, 1, 1); wake(); });
const idle = setTimeout(() => { if (Atomics.compareExchange(signal, 2, 1, 2) === 1) port.close(); }, idleMs);
port.on('message', ({ id }) => { Atomics.store(signal, 2, 1); idle.refresh(); ${onMessage} });
`
    );
  const echo = fake('echo', "port.postMessage({ id, code: 'echo', events: [] }); wake();");
  const exits = fake('exits', 'process.exit(1);');

  beforeEach(() => {
    resetRecords();
    writeFileSync(starts, '');
  });
  afterEach(() => vi.restoreAllMocks());
  const started = () => readFileSync(starts, 'utf8').split('\n').filter(Boolean);

  /** The thread gives up within maxMs, for good: later modules start no new thread. */
  function expectGivenUp(options: TransformThreadOptions, maxMs: number): void {
    const thread = createTransformThread(options);
    const begun = performance.now();
    expect(thread.transform(request(file, fallbackRoot))).toBeNull();
    expect(performance.now() - begun).toBeLessThan(maxMs);
    const count = started().length;
    expect(thread.transform(request(file, fallbackRoot))).toBeNull();
    expect(started()).toHaveLength(count);
  }

  it('uses the thread while it answers, and starts a new one after it stopped for being idle', async () => {
    const thread = createTransformThread({ entry: echo, idleMs: 50 });
    expect(thread.transform(request(file, fallbackRoot))).toEqual({ code: 'echo', events: [] });
    expect(thread.transform(request(file, fallbackRoot))).toEqual({ code: 'echo', events: [] });
    expect(started()).toEqual(['echo']);
    await new Promise((resolve) => setTimeout(resolve, 300));
    expect(thread.transform(request(file, fallbackRoot))).toEqual({ code: 'echo', events: [] });
    expect(started()).toEqual(['echo', 'echo']);
  });

  it('gives up when the entry file is missing', () => {
    expectGivenUp({ entry: path.join(root, 'fake/none.mjs') }, 1_000);
    expect(started()).toEqual([]);
  });

  it('gives up at once, not after the timeout, when the thread dies mid-request', () => {
    expectGivenUp({ entry: exits }, 5_000);
    expect(started()).toEqual(['exits']);
  });

  it('gives up when the thread throws while handling a module', () => {
    expectGivenUp({ entry: fake('throws', "throw new Error('boom');") }, 5_000);
  });

  it('gives up after the timeout when the thread never answers', () => {
    const begun = performance.now();
    expectGivenUp({ entry: fake('silent', ''), timeoutMs: 200 }, 5_000);
    expect(performance.now() - begun).toBeGreaterThanOrEqual(200);
  });

  it('times out on a monotonic clock, even with Date.now frozen', () => {
    vi.spyOn(Date, 'now').mockReturnValue(0);
    const begun = performance.now();
    expectGivenUp({ entry: fake('frozen', ''), timeoutMs: 200 }, 5_000);
    expect(performance.now() - begun).toBeGreaterThanOrEqual(200);
  });

  it('stops an idle thread even when clearTimeout throws', async () => {
    // Node announces a new worker asynchronously: let earlier tests' announcements pass first.
    await new Promise((resolve) => setTimeout(resolve, 100));
    let exits = 0;
    const onWorker = (worker: { on(event: 'exit', listener: () => void): void }) =>
      worker.on('exit', () => exits++);
    process.on('worker', onWorker);
    try {
      const thread = createTransformThread({ entry: echo, idleMs: 50 });
      expect(thread.transform(request(file, fallbackRoot))).toEqual({ code: 'echo', events: [] });
      vi.spyOn(globalThis, 'clearTimeout').mockImplementation(() => {
        throw new Error('replaced by the app');
      });
      await new Promise((resolve) => setTimeout(resolve, 300));
      vi.restoreAllMocks();
      expect(exits).toBe(1);
      expect(thread.transform(request(file, fallbackRoot))).toEqual({ code: 'echo', events: [] });
      expect(started()).toEqual(['echo', 'echo']);
    } finally {
      process.off('worker', onWorker);
    }
  });

  it('gives up after the timeout when the thread fails to load', () => {
    const entry = write('fake/broken.mjs', "throw new Error('cannot load');\n");
    expectGivenUp({ entry, timeoutMs: 500 }, 5_000);
  });

  it('gives up on a reply it does not understand', () => {
    expectGivenUp({ entry: fake('garbled', 'port.postMessage({ id, code: 42 }); wake();') }, 5_000);
  });

  it('gives up when the thread reports that the transform failed', () => {
    expectGivenUp({ entry: fake('failed', 'port.postMessage({ id, failed: true }); wake();') }, 5_000);
  });

  it('lets the hook transform in its own thread, with the same results and no error', async () => {
    const files = [file, sloppy, syntax];
    const expected = runHook(files, false, fallbackRoot);
    expect(expected.sources[0]).toContain('__struct_obs_');
    const unhandled: unknown[] = [];
    const onUnhandled = (reason: unknown) => unhandled.push(reason);
    process.on('unhandledRejection', onUnhandled);
    try {
      for (const entry of [exits, path.join(root, 'fake/none.mjs')]) {
        expect(runHook(files, { entry }, fallbackRoot)).toEqual(expected);
      }
      // The dead thread's exit and error events arrive later; none may reach the app.
      await new Promise((resolve) => setTimeout(resolve, 200));
    } finally {
      process.off('unhandledRejection', onUnhandled);
    }
    expect(unhandled).toEqual([]);
  });
});
