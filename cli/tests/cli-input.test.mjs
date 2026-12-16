/** Shared option and content readers (built modules). */
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

const { integerOption } = await import('../dist/cli/validation.js');
const { readTextInput } = await import('../dist/cli/input.js');
const { CliError, ExitCode } = await import('../dist/cli/runtime.js');

test('integerOption accepts whole numbers in range and names the flag otherwise', () => {
  assert.equal(integerOption('--limit', undefined, 1, 100), undefined);
  assert.equal(integerOption('--limit', '1', 1, 100), 1);
  assert.equal(integerOption('--page', '0', 0, 100_000), 0);
  for (const value of ['0', '101', '-1', '1.5', '1e2', ' 5', '', 'abc', '9'.repeat(20)]) {
    assert.throws(
      () => integerOption('--limit', value, 1, 100),
      (error) =>
        error instanceof CliError &&
        error.code === 'usage_error' &&
        error.exitCode === ExitCode.Usage &&
        error.message === '--limit must be a whole number from 1 to 100.',
      JSON.stringify(value)
    );
  }
});

test('readTextInput reads a UTF-8 file and reports an unreadable one by error code only', async () => {
  const dir = await mkdtemp(path.join(os.tmpdir(), 'struct-input-'));
  try {
    const file = path.join(dir, 'skill.md');
    await writeFile(file, '## Step 1: Café\n');
    assert.equal(await readTextInput(file), '## Step 1: Café\n');

    const missing = path.join(dir, 'missing.md');
    await assert.rejects(readTextInput(missing), (error) => {
      assert.ok(error instanceof CliError);
      assert.equal(error.code, 'file_unreadable');
      assert.equal(error.exitCode, ExitCode.Usage);
      assert.equal(error.message, `Cannot read ${missing} (ENOENT).`);
      return true;
    });
    await assert.rejects(readTextInput(dir), (error) => {
      assert.equal(error.code, 'file_unreadable');
      assert.equal(error.message, `Cannot read ${dir} (EISDIR).`);
      return true;
    });
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test('readTextInput refuses a file over maxBytes and reads one at exactly maxBytes', async () => {
  const dir = await mkdtemp(path.join(os.tmpdir(), 'struct-input-'));
  try {
    const tooLarge = () => new CliError('too_large', 'Too large.', ExitCode.Usage);
    const exact = path.join(dir, 'exact.md');
    // Several read pieces, ending exactly at the limit.
    await writeFile(exact, 'é'.repeat(100_000));
    assert.equal(await readTextInput(exact, { maxBytes: 200_000, tooLarge }), 'é'.repeat(100_000));
    await assert.rejects(readTextInput(exact, { maxBytes: 199_999, tooLarge }), (error) => {
      assert.equal(error.code, 'too_large');
      return true;
    });
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test('readTextInput refuses a named pipe that keeps writing small pieces before it closes', async () => {
  const dir = await mkdtemp(path.join(os.tmpdir(), 'struct-input-'));
  const fifo = path.join(dir, 'report.fifo');
  execFileSync('mkfifo', [fifo]);
  // A writer that sends 10 bytes at a time and never closes on its own.
  const writer = spawn(
    process.execPath,
    [
      '-e',
      `const fs = require('fs'); const fd = fs.openSync(${JSON.stringify(fifo)}, 'w');
       setInterval(() => { try { fs.writeSync(fd, 'x'.repeat(10)); } catch { process.exit(0); } }, 1);`,
    ],
    { stdio: 'ignore' }
  );
  try {
    const tooLarge = () => new CliError('too_large', 'Too large.', ExitCode.Usage);
    await assert.rejects(readTextInput(fifo, { maxBytes: 2_000, tooLarge }), (error) => {
      assert.equal(error.code, 'too_large');
      return true;
    });
    // Closing the reader may already have stopped the writer with EPIPE; the writer never
    // closes on its own, so the refusal above came before any EOF.
  } finally {
    writer.kill();
    await rm(dir, { recursive: true, force: true });
  }
});
