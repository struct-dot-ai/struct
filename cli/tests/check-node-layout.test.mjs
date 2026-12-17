import assert from 'node:assert/strict';
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { pathToFileURL } from 'node:url';
import { checkNode } from '../dist/observations/check-node.js';

function fixture(t) {
  const root = mkdtempSync(join(tmpdir(), 'layout-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(join(root, 'dist'));
  const write = (file, text) => writeFileSync(join(root, file), text);
  write('package.json', '{"name":"checkout","type":"module"}');
  write('dist/package.json', '{"type":"commonjs"}');
  function offer(file, key = 'job') {
    const source = JSON.stringify({
      target: { module: 'checkout/dist/' + file, symbol: 'run' },
      at: { event: 'enter' },
      capture: { job: { read: `args['${key}']`, type: 'int' } },
      emit: { event: { name: 'checked', attributes: { job: { field: 'job' } } } },
    });
    return { moduleId: 'checkout/dist/' + file, observationId: 'test', definitionId: file, runtime: 'node', source };
  }
  return { root, write, offer };
}

const body = '"use strict";\nfunction run(job) { return job; }\nexports.run = run;\n';

test('Node checks honor type-only manifests and skip named nested packages', async (t) => {
  const { root, write, offer } = fixture(t);
  write('dist/run.js', body);
  const pair = await checkNode(root, [offer('run.js'), offer('run.js', 'old')]);
  assert.deepEqual(pair.map((f) => f.status), ['compatible', 'incompatible']);
  assert.equal(pair[1].reason, 'parameter_not_found');
  write('dist/package.json', '{"name":"nested"}');
  assert.equal((await checkNode(root, [offer('run.js')]))[0].reason, 'nested_package');
  write('dist/package.json', ' '.repeat(1024 * 1024 + 1));
  assert.equal((await checkNode(root, [offer('run.js')]))[0].reason, 'unsafe_manifest');
});

test('Node caches failed module reads separately from definition errors', async (t) => {
  const { root, write, offer } = fixture(t);
  write('dist/run.js', body);
  write('dist/package.json', '{');
  const json = t.mock.method(JSON, 'parse');
  const rows = await checkNode(root, [offer('run.js'), offer('run.js', 'old')]);
  assert.deepEqual(rows.map((r) => r.reason), Array(2).fill('cannot_inspect_definition_or_source'));
  assert.equal(json.mock.calls.filter((call) => call.arguments[0] === '{').length, 1);
  json.mock.restore();
  write('dist/package.json', '{}');
  const broken = offer('run.js');
  const definition = JSON.parse(broken.source);
  delete definition.at;
  broken.source = JSON.stringify(definition);
  write('dist/other.js', body.replace('run(job)', 'run(old)'));
  const fresh = await checkNode(root, [broken, offer('other.js'), offer('run.js'), offer('other.js', 'old')]);
  assert.deepEqual(fresh.map((r) => r.status), ['unknown', 'incompatible', 'compatible', 'compatible']);
});

test('Node checks use bounded inline and external source maps to detect bundles', async (t) => {
  const { root, write, offer } = fixture(t);
  const files = [];
  function mapped(url) {
    const file = `f${files.length}.js`;
    write('dist/' + file, body + '//# sourceMappingURL=' + url + '\n');
    files.push(offer(file));
  }
  for (const sources of [['one.ts'], ['one.ts', 'two.ts']]) {
    const map = JSON.stringify({ version: 3, names: [], mappings: 'AAAA', sources });
    const name = sources.length + '.map';
    write('dist/' + name, map);
    mapped(name);
    mapped('data:application/json;base64,' + Buffer.from(map).toString('base64'));
  }
  write('dist/incomplete.map', '{"sources":["one.ts"]}');
  mapped('incomplete.map');
  mapped('data:application/json;base64,' + Buffer.from('invalid JSON').toString('base64'));
  symlinkSync(join(root, 'dist/1.map'), join(root, 'dist/symlink.map'));
  mapped('symlink.map');
  mapped('../../outside.map');
  mapped('https://struct.example.com/remote.map');
  write('dist/large.map', ' '.repeat(4 * 1024 * 1024 + 1));
  mapped('large.map');
  const rows = await checkNode(root, files);
  assert.deepEqual(rows.map((r) => r.reason), [
    'selected', 'selected', 'bundle', 'bundle',
    'source_map_error', 'source_map_error', ...Array(4).fill('source_map_unavailable'),
  ]);
  assert.ok(rows.slice(2).every((r) => r.status === 'unknown'));
});

test('Node reports bounded evidence without dropping later parameters from matching', async (t) => {
  const { root, write, offer } = fixture(t);
  const names = [...Array.from({ length: 100 }, (_, i) => 'param_' + i), 'job'];
  write('dist/run.js', body.replace('run(job)', 'run(' + names.join(',') + ')'));
  write('dist/large.js', body.replace('run(job)', 'run(' + 'x'.repeat(512) + ',job)'));
  const rows = await checkNode(root, [offer('run.js'), offer('large.js')]);
  for (const row of rows) {
    assert.equal(row.status, 'compatible');
    assert.equal(row.parametersTruncated, true);
    assert.ok(Buffer.byteLength(JSON.stringify(row.parameters)) <= 256);
  }
  assert.equal(rows[0].parameters.length, 12);
  assert.deepEqual(rows[1].parameters, []);
});

test('Node uses SDK grammar for typed and JSX modules with source map comments', async (t) => {
  const { root, write, offer } = fixture(t);
  const map = JSON.stringify({ version: 3, names: [], mappings: 'AAAA', sources: ['one.ts'] });
  write('dist/package.json', '{"type":"module"}');
  write('dist/one.map', map);
  const candidates = [];
  for (const [index, suffix] of [
    '',
    'export const text = "//# sourceMappingURL=unused.map";',
    '//# sourceMappingURL=one.map',
    '//# sourceMappingURL=data:application/json;base64,' + Buffer.from(map).toString('base64'),
  ].entries()) {
    for (const extension of ['ts', 'tsx', 'jsx']) {
      const file = `typed${index}.${extension}`;
      const parameter = extension === 'jsx' ? 'job' : 'job: number';
      const value = extension === 'ts' ? 'job' : '<b>{job}</b>';
      write('dist/' + file, `export function run(${parameter}) { return ${value}; }\n${suffix}\n`);
      candidates.push(offer(file), offer(file, 'old'));
    }
  }
  const rows = await checkNode(root, candidates);
  for (const [i, row] of rows.entries()) {
    assert.equal(row.reason, i % 2 === 0 ? 'selected' : 'parameter_not_found', candidates[i].definitionId);
  }
});

test('Node distinguishes native typed CommonJS from strict and module controls', async (t) => {
  const { root, write, offer } = fixture(t);
  const candidates = [];
  for (const file of ['loose.cts', 'loose.ts', 'strict.cts', 'strict.ts', 'module.mts']) {
    const header = file.startsWith('strict') ? '"use strict";\n' : '';
    const fn = 'function run(job: number) { return job; }';
    const body = file.endsWith('.mts') ? 'export ' + fn : fn + '\nmodule.exports = { run };';
    write('dist/' + file, header + 'export type T = number;\n' + body);
    candidates.push(offer(file), offer(file, 'old'));
  }
  for (const manifest of ['{"type":"commonjs"}', '{}']) {
    write('dist/package.json', manifest);
    const rows = await checkNode(root, candidates);
    assert.ok(rows.slice(0, 4).every((r) => r.status === 'unknown' && r.reason === 'typed_format_uncertain'));
    assert.deepEqual(rows.slice(4).map((r) => r.reason),
      Array(3).fill(['selected', 'parameter_not_found']).flat());
  }
});

test('Node rejects an ancestor SDK with the wrong version before loading it', async (t) => {
  const { root, write, offer } = fixture(t);
  const cli = 'cli/dist/observations';
  mkdirSync(join(root, cli), { recursive: true });
  for (const name of ['check-node.js', 'check-types.js']) {
    copyFileSync(new URL('../dist/observations/' + name, import.meta.url), join(root, cli, name));
  }
  copyFileSync(new URL('../package.json', import.meta.url), join(root, 'cli/package.json'));
  const sdk = 'node_modules/@struct-ai/sdk';
  const loader = './dist/commonjs/observations/transform/webpack-loader.js';
  mkdirSync(join(root, sdk, loader, '..'), { recursive: true });
  write(sdk + '/package.json', JSON.stringify({
    name: '@struct-ai/sdk', version: '0.0.0', exports: { './observations/webpack-loader': loader },
  }));
  const marker = join(root, 'loaded');
  write(join(sdk, loader), `require('node:fs').writeFileSync(${JSON.stringify(marker)}, 'loaded');`);
  const adapter = await import(pathToFileURL(join(root, cli, 'check-node.js')).href);
  const [result] = await adapter.checkNode(root, [offer('run.js')]);
  assert.equal(result.status, 'unknown');
  assert.equal(result.reason, 'node_checker_unavailable');
  assert.equal(existsSync(marker), false);
});
