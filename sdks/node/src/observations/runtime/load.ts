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

/**
 * Never called: it keeps `start.js`, and what worker threads load (`../load-local.ts`), in apps
 * deployed as a traced copy, such as Next.js's standalone output. A tracer copies only the files it
 * can follow from the app's code. The one webpack builds use in Next.js 15.0 to 16.2 follows a
 * literal `import()`, but not `createRequire()`.
 */
export const traceRuntime = (): Promise<unknown>[] => [import('./start.js'), import('./worker-link.js'), import('./worker-runtime.js')];
