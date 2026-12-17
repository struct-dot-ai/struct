import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import {
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  realpathSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { delimiter, join } from 'node:path';
import { test } from 'node:test';
import { checkPython } from '../dist/observations/check-python.js';

test(
  'Python uses only interpreters outside the service, including through symlinks',
  { skip: process.platform === 'win32' },
  async (t) => {
    const python = execFileSync(
      'python3',
      ['-I', '-S', '-c', 'import sys; print(sys.executable)'],
      { encoding: 'utf8' }
    ).trim();
    const base = realpathSync(mkdtempSync(join(tmpdir(), 'binding-interpreter-')));
    const originalPath = process.env.PATH;
    t.after(() => {
      process.env.PATH = originalPath;
      rmSync(base, { recursive: true, force: true });
    });
    const root = join(base, 'service');
    const local = join(root, 'bin');
    const directoryLink = join(base, 'dir-link');
    const executableLink = join(base, 'file-link');
    const external = join(base, 'external');
    mkdirSync(local, { recursive: true });
    mkdirSync(executableLink);
    mkdirSync(external);
    writeFileSync(join(root, 'jobs.py'), 'def charge(units): return units * 3\n');
    // Copy the system interpreter as an inert test input. The path alone excludes it.
    copyFileSync(python, join(local, 'python3'));
    symlinkSync(local, directoryLink);
    symlinkSync(join(local, 'python3'), join(executableLink, 'python3'));
    symlinkSync(python, join(external, 'python3'));
    const candidate = {
      source: JSON.stringify({
        target: { module: 'jobs', symbol: 'charge' },
        at: { event: 'return' },
        capture: { units: { type: 'int', read: "args['units']" } },
        emit: { event: { name: 'charge' } },
      }),
    };
    for (const dir of [local, directoryLink, executableLink]) {
      process.env.PATH = dir;
      const [blocked] = await checkPython(root, [candidate]);
      assert.equal(blocked.reason, 'python_unavailable');
      process.env.PATH = [dir, external].join(delimiter);
      const [accepted] = await checkPython(root, [candidate]);
      assert.equal(accepted.status, 'compatible');
    }
  }
);
