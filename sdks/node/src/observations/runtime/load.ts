/**
 * Loads `start.ts` synchronously, so `init()` starts the runtime before it returns.
 * tshy builds `load-cjs.cts` in place of this file for CommonJS. In the ESM build this is
 * `require(esm)`, which every Node line Observations start on supports.
 */
import { createRequire } from 'node:module';

// @ts-ignore: the CommonJS build compiles this file too, then uses load-cjs.cts in its place
const requireStart = createRequire(import.meta.url);

export function loadRuntime(): typeof import('./start.js') {
  // primordials: start-up, called once by init() before the runtime exists, not a built-in the runtime calls
  return requireStart('./start.js') as typeof import('./start.js');
}
