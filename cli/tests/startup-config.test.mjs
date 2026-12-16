import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';

const cli = fileURLToPath(new URL('../dist/index.js', import.meta.url));
for (const argument of ['--help', '--version']) {
  test(`invalid server configuration preserves offline ${argument}`, () => {
    const output = execFileSync(process.execPath, [cli, argument], {
      env: { ...process.env, STRUCT_MODE: 'cloud', STRUCT_API_URL: 'https://' },
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    assert.ok(output.trim());
  });
}

for (const value of ['https://', 'ftp://example.com', 'https://user:pw@example.com']) {
  test(`STRUCT_API_URL=${value} is a usage error (exit 2) for every command`, () => {
    for (const args of [
      ['whoami'],
      ['login', '--with-token'],
      ['logout'],
      ['orgs', 'list'],
      ['mcp', 'url'],
      ['mcp', 'install', '--client', 'cursor'],
    ]) {
      const run = spawnSync(process.execPath, [cli, ...args, '--json'], {
        env: { ...process.env, STRUCT_MODE: 'cloud', STRUCT_API_URL: value, HOME: '/nonexistent-struct-home' },
        input: 'token',
        encoding: 'utf8',
      });
      assert.equal(run.status, 2, `${args.join(' ')}: ${run.stdout}`);
      assert.equal(JSON.parse(run.stdout).error.code, 'invalid_server');
    }
  });
}
