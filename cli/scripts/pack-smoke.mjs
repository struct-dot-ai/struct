import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { execFileSync } from 'node:child_process';
import { copyFileSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const temp = mkdtempSync(join(tmpdir(), 'struct-pack-'));
try {
  // prepack runs the same generation and strict compilation as npm run build.
  const [pack] = JSON.parse(
    execFileSync('npm', ['pack', '--json', '--pack-destination', temp], {
      encoding: 'utf8',
    })
  );
  assert.equal(pack.name, '@struct-ai/cli');
  assert.equal(pack.version, '7.0.1');
  for (const { path } of pack.files) {
    assert.match(path, /^(?:LICENSE|THIRD_PARTY_NOTICES\.txt|README\.md|package\.json|dist\/.+\.js)$/);
  }
  // Reuse the resolved dependency tree. A fresh npm ci can cache only the
  // locked tarballs, without the registry metadata for resolving ranges.
  for (const file of ['package.json', 'package-lock.json']) {
    copyFileSync(file, join(temp, file));
  }
  execFileSync(
    'npm',
    [
      'install',
      '--offline',
      '--omit=dev',
      '--ignore-scripts',
      '--no-audit',
      '--no-fund',
      '--prefix',
      temp,
      join(temp, pack.filename),
    ],
    { cwd: temp, stdio: 'inherit' }
  );
  const installed = join(temp, 'node_modules', '@struct-ai', 'cli');
  const manifest = JSON.parse(readFileSync(join(installed, 'package.json'), 'utf8'));
  const root = JSON.parse(readFileSync('package-lock.json', 'utf8')).packages[''];
  assert.equal(manifest.name, pack.name);
  assert.equal(manifest.version, pack.version);
  assert.deepEqual(manifest.repository, {
    type: 'git',
    url: 'git+https://github.com/struct-dot-ai/struct.git',
    directory: 'cli',
  });
  assert.equal(root.name, manifest.name);
  assert.equal(root.version, manifest.version);
  assert.deepEqual(root.dependencies, manifest.dependencies);
  assert.deepEqual(root.bin, manifest.bin);
  assert.equal(root.license, 'MIT');
  assert.equal(manifest.license, root.license);
  const notices = readFileSync(join(installed, 'THIRD_PARTY_NOTICES.txt'), 'utf8');
  assert.equal(notices, readFileSync('THIRD_PARTY_NOTICES.txt', 'utf8'));
  assert.equal(
    createHash('sha256').update(notices).digest('hex'),
    '7ca898a04813dfe4c9e910169398a9c4721d5d262f55ca4477158abdcae126b0',
    'Review the full third-party notice when updating the generator'
  );
  assert.match(notices, /^Copyright \(c\) 2022-present Victor Bury$/m);
  assert.ok(notices.includes('/tree/v' + JSON.parse(readFileSync('package-lock.json', 'utf8')).packages['node_modules/@orval/core'].version + '\n'));
  const license = readFileSync(join(installed, 'LICENSE'), 'utf8');
  assert.equal(license, readFileSync('LICENSE', 'utf8'));
  assert.match(license, /^Copyright \(c\) 2026 VillageAI Inc\.$/m);
  assert.deepEqual(Object.keys(manifest.bin), ['struct']);
  assert.equal(join(installed, manifest.bin.struct), join(installed, 'dist', 'index.js'));
  console.log(pack.filename, pack.files.length, 'files,', pack.size, 'bytes');
  execFileSync(
    process.execPath,
    [
      '--test',
      'tests/doctor.test.mjs',
      'tests/profiles.test.mjs',
      'tests/generated-clients.test.mjs',
      'tests/observations.test.mjs',
      'tests/skill-sources.test.mjs',
    ],
    {
      stdio: 'inherit',
      env: { ...process.env, STRUCT_TEST_BIN: join(temp, 'node_modules', '.bin', 'struct') },
    }
  );
} finally {
  rmSync(temp, { recursive: true, force: true });
}
