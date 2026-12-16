import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';

import { parse } from '@babel/parser';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';

import { createLoadHook } from '../../src/observations/load-hook.js';

vi.mock('@babel/parser', async (original) => {
  const babel = await original<typeof import('@babel/parser')>();
  return { ...babel, parse: vi.fn(babel.parse) };
});

let root: string;
const previous = Buffer.from(
  JSON.stringify({ version: 3, sources: ['original.ts'], names: [], mappings: 'AAAA' })
).toString('base64');
const source = `export const run = () => 1;\n//# sourceMappingURL=data:application/json;base64,${previous}`;
const loaded = { format: 'module', source };

beforeEach(() => {
  root = mkdtempSync(join(tmpdir(), 'struct-load-hook-map-work-'));
  writeFileSync(join(root, 'package.json'), JSON.stringify({ name: 'map-work' }));
  vi.mocked(parse).mockClear();
});

afterEach(() => rmSync(root, { recursive: true, force: true }));

it('finds a real inline map using the guard transform parse', () => {
  const hook = createLoadHook({ rootDir: root });
  const url = pathToFileURL(join(root, 'work.mjs')).href;
  const result = hook(url, { format: 'module' }, () => loaded);
  expect(result.source).toContain('/*struct-observations:guarded*/');
  expect(parse).toHaveBeenCalledTimes(1);
});

it('does not parse a map directive in a module the include list excludes', () => {
  const hook = createLoadHook({ rootDir: root, include: ['other.mjs'] });
  const url = pathToFileURL(join(root, 'work.mjs')).href;
  expect(hook(url, { format: 'module' }, () => loaded)).toBe(loaded);
  expect(parse).not.toHaveBeenCalled();
});
