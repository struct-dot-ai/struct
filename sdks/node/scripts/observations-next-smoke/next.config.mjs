// The guard loader on the Node server compilation only, plus an existing broad loader, to check
// the guard runs first. Two ways: wired by hand with the rule helpers, or (SMOKE_WITH_STRUCT=1)
// by `withStruct`, the way an app wires it. SMOKE_NO_GUARDS=1 builds the same app without the
// guard loader, as a control.
import { realpathSync } from 'node:fs';
import { createRequire } from 'node:module';
import { fileURLToPath, pathToFileURL } from 'node:url';

const require = createRequire(import.meta.url);
const sdkDir =
  process.env.STRUCT_SDK_DIR ??
  realpathSync(fileURLToPath(new URL('./node_modules/@struct-ai/sdk', import.meta.url)));
const renameLoader = require.resolve('./loaders/rename-loader.cjs');

// The app's own config: a broad Turbopack rule and a webpack rule of its own.
const appConfig = {
  transpilePackages: ['@smoke/shared'],
  turbopack: {
    rules: {
      // An app's own broad rule, declared before Struct's.
      '*': {
        condition: { all: [{ not: 'foreign' }, { path: /renamed\.ts$/ }] },
        loaders: [renameLoader],
      },
    },
  },
  webpack(config) {
    if (process.env.SMOKE_SYMLINKS === 'false') config.resolve.symlinks = false;
    config.module.rules.push({ test: /renamed\.ts$/, use: [{ loader: renameLoader }] });
    return config;
  },
};

async function byHand() {
  // The rule helpers aren't a public export; load them from the installed SDK.
  const { mergeTurbopackRules, observationsTurbopackRules, observationsWebpackRule } = await import(
    pathToFileURL(`${sdkDir}/dist/esm/observations/transform/next-rules.js`).href
  );
  const nextVersion = require('next/package.json').version;
  const turbopack = observationsTurbopackRules(nextVersion);
  if (!turbopack.apply) throw new Error(turbopack.reason);
  const guards = process.env.SMOKE_NO_GUARDS !== '1';
  return {
    ...appConfig,
    turbopack: guards ? { rules: mergeTurbopackRules(appConfig.turbopack.rules, turbopack.rule) } : appConfig.turbopack,
    webpack(config, context) {
      appConfig.webpack(config);
      const decision = observationsWebpackRule(context);
      if (decision.apply && guards) config.module.rules.push(decision.rule);
      else if (decision.refused) throw new Error(decision.reason);
      return config;
    },
  };
}

async function viaWithStruct() {
  const { withStruct } = await import(pathToFileURL(`${sdkDir}/dist/esm/next.js`).href);
  return withStruct(appConfig, { observations: process.env.SMOKE_NO_GUARDS !== '1' });
}

export default process.env.SMOKE_WITH_STRUCT === '1' ? await viaWithStruct() : await byHand();
