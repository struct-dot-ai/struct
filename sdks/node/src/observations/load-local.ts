/**
 * The load hook's two lazily used neighbours: the transform module, loaded in the transform thread
 * or on the first module the app's thread has to transform itself, and the transform thread's
 * entry file. tshy builds `load-local-cjs.cts` in place of this file for CommonJS. In the ESM build
 * the load is `require(esm)`, which every Node line the hook installs on supports; when an app
 * turns that off (`--no-require-module`), it loads the package's CommonJS build of the same module.
 * Either copy records diagnostics on the same global symbols.
 */
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';

// @ts-ignore: the CommonJS build compiles this file too, then uses load-local-cjs.cts in its place
const here: string = import.meta.url;
const requireLocal = createRequire(here);

/** The transform thread's entry file. */
export const TRANSFORM_THREAD_ENTRY = fileURLToPath(new URL('./transform-thread-entry.js', here));

export function loadTransformModule(): typeof import('./load-transform.js') {
  try {
    return requireLocal('./load-transform.js') as typeof import('./load-transform.js');
  } catch (error) {
    if ((error as { code?: unknown } | null)?.code !== 'ERR_REQUIRE_ESM') throw error;
    return requireLocal('../../commonjs/observations/load-transform.js') as typeof import('./load-transform.js');
  }
}
