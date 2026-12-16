// Webpack watch builds with the built public guard loader. Two transitions, each
// made without touching source or restarting webpack:
// 1. With `include: ['new-name/**']`, source below a nameless package.json takes
//    its name from a named ancestor. Renaming only that ancestor must rebuild the
//    file with guards and the new module ID.
// 2. A first-party file reached through a symlink, outside the app, with no
//    package.json above it at all, passes through. Creating its first named
//    package.json must rebuild it with guards and the package-based module ID,
//    and its function must return the same value.
// Usage: node watch/probe.mjs <app-dir-with-node_modules>
import { mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import * as path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const app = path.resolve(process.argv[2]);
const here = path.dirname(fileURLToPath(import.meta.url));
const { observationsWebpackRule } = await import(
  pathToFileURL(path.join(here, '../../../dist/esm/observations/transform/next-rules.js')).href
);
const appRequire = createRequire(path.join(app, 'package.json'));
const webpack = appRequire('webpack');

// Start clean, so the probe can run again in the same app folder.
for (const name of ['watch-src', 'watch-linked', 'watch-out-rename', 'watch-out-first-manifest']) {
  rmSync(path.join(app, name), { recursive: true, force: true });
}

/** Runs a watch build, applies `change` after the first build, returns both summaries. */
async function watchTransition(name, options, entry, change, summarize) {
  const decision = observationsWebpackRule({ isServer: true, nextRuntime: 'nodejs' }, options);
  if (!decision.apply) throw new Error(decision.reason);
  const outDir = path.join(app, `watch-out-${name}`);
  const compiler = webpack({
    context: app,
    mode: 'development',
    devtool: false,
    target: 'node',
    entry,
    output: { path: outDir, filename: 'bundle.js', library: { type: 'commonjs2' } },
    module: { rules: [decision.rule] },
  });
  // Webpack can rebuild once right after starting (files written just before the
  // watch began). Only a build that starts after the change counts as "after".
  let before = null;
  let after = null;
  let changedAt = 0;
  let scheduled = false;
  let buildsBeforeChange = 0;
  await new Promise((resolve, reject) => {
    const watching = compiler.watch({ aggregateTimeout: 200 }, (error, stats) => {
      if (error || stats.hasErrors()) {
        watching.close(() => reject(error ?? new Error(stats.toString('errors-only'))));
        return;
      }
      const bundlePath = path.join(outDir, 'bundle.js');
      const summary = summarize(readFileSync(bundlePath, 'utf8'), bundlePath);
      if (changedAt === 0 || stats.startTime < changedAt) {
        before = summary;
        buildsBeforeChange++;
        if (!scheduled) {
          scheduled = true;
          setTimeout(() => {
            changedAt = Date.now();
            change();
          }, 3000);
        }
        return;
      }
      after = summary;
      watching.close(resolve);
    });
    setTimeout(
      () => watching.close(() => reject(new Error(`${name}: no rebuild within 60 s`))),
      60_000
    ).unref();
  });
  return { before, after, buildsBeforeChange };
}

// 1. Renaming a named ancestor.
const src = path.join(app, 'watch-src');
mkdirSync(path.join(src, 'pkg'), { recursive: true });
writeFileSync(path.join(src, 'package.json'), JSON.stringify({ name: 'old-name' }));
writeFileSync(path.join(src, 'pkg/package.json'), JSON.stringify({ private: true }));
writeFileSync(path.join(src, 'pkg/lib.js'), 'export function libFn(x) {\n  return x + 1;\n}\n');
writeFileSync(
  path.join(src, 'index.js'),
  "import { libFn } from './pkg/lib.js';\nexport const out = libFn(1);\n"
);
const rename = await watchTransition(
  'rename',
  { include: ['new-name/**'] },
  path.join(src, 'index.js'),
  () => writeFileSync(path.join(src, 'package.json'), JSON.stringify({ name: 'new-name' })),
  (bundle) => ({
    guarded: bundle.includes('struct.observations.runtime/1'),
    oldModuleId: bundle.includes('"old-name/pkg/lib.js"'),
    newModuleId: bundle.includes('"new-name/pkg/lib.js"'),
  })
);

// 2. Creating the first manifest above an external first-party file.
const external = mkdtempSync(path.join(tmpdir(), 'struct-external-'));
mkdirSync(path.join(external, 'lib'));
writeFileSync(
  path.join(external, 'lib/ext.mjs'),
  'export function extFn(x) {\n  return x * 7;\n}\n'
);
const linked = path.join(app, 'watch-linked');
mkdirSync(linked, { recursive: true });
symlinkSync(path.join(external, 'lib'), path.join(linked, 'ext'));
writeFileSync(path.join(linked, 'index.js'), "export { extFn } from './ext/ext.mjs';\n");
const firstManifest = await watchTransition(
  'first-manifest',
  {},
  path.join(linked, 'index.js'),
  () =>
    writeFileSync(path.join(external, 'package.json'), JSON.stringify({ name: 'external-pkg' })),
  (bundle, bundlePath) => {
    delete appRequire.cache[bundlePath];
    const exports = appRequire(bundlePath);
    return {
      externalGuarded: bundle.includes('"external-pkg/lib/ext.mjs"'),
      extFnResult: exports.extFn(3),
    };
  }
);

const report = {
  webpack: webpack.version,
  renameBuildsBeforeChange: rename.buildsBeforeChange,
  renameBefore: rename.before,
  renameAfter: rename.after,
  externalRealPath: path.join(external, 'lib/ext.mjs'),
  firstManifestBuildsBeforeChange: firstManifest.buildsBeforeChange,
  firstManifestBefore: firstManifest.before,
  firstManifestAfter: firstManifest.after,
};
console.log(JSON.stringify(report));

// The printed report stays as evidence; these are the expected transitions.
const failures = [];
const expect = (ok, what) => ok || failures.push(what);
expect(!rename.before.guarded && !rename.before.newModuleId, 'rename: guarded before the rename');
expect(rename.after.guarded && rename.after.newModuleId, 'rename: no guard or new module ID after');
expect(!firstManifest.before.externalGuarded, 'first manifest: guarded before the manifest');
expect(firstManifest.after.externalGuarded, 'first manifest: no guard after the manifest');
expect(
  firstManifest.before.extFnResult === 21 && firstManifest.after.extFnResult === 21,
  'first manifest: extFn(3) changed'
);
if (failures.length > 0) {
  console.error(`WATCH PROBE FAILED: ${failures.join('; ')}`);
  process.exit(1);
}
