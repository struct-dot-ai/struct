/**
 * What the load hook and a worker thread load only when they need it: the transform module, loaded
 * in the transform thread or on the first module the app's thread has to transform itself; the
 * transform thread's entry file; and a worker's part of the runtime. tshy builds
 * `load-local-cjs.cts` in place of this file for CommonJS. In the ESM build the load is
 * `require(esm)`, which every Node line the hook installs on supports; when an app turns that off
 * (`--no-require-module`), it loads the package's CommonJS build of the same module. Either copy
 * records diagnostics on the same global symbols.
 */
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';

// @ts-ignore: the CommonJS build compiles this file too, then uses load-local-cjs.cts in its place
const here: string = import.meta.url;
const requireLocal = createRequire(here);

/** The transform thread's entry file. Asked for when needed: a bundler may set `import.meta.url` to a path, which is no base for a URL. */
export const transformThreadEntry = (): string => fileURLToPath(new URL('./transform-thread-entry.js', here));

function load<T>(esm: () => unknown, commonJs: () => unknown): T {
  try {
    return esm() as T;
  } catch (error) {
    if ((error as { code?: unknown } | null)?.code !== 'ERR_REQUIRE_ESM') throw error;
    return commonJs() as T;
  }
}

export const loadTransformModule = (): typeof import('./load-transform.js') =>
  load(() => requireLocal('./load-transform.js'), () => requireLocal('../../commonjs/observations/load-transform.js'));

export const loadWorkerLink = (): typeof import('./runtime/worker-link.js') =>
  load(() => requireLocal('./runtime/worker-link.js'), () => requireLocal('../../commonjs/observations/runtime/worker-link.js'));

export const loadTraceContext = (): typeof import('./runtime/trace-context.js') =>
  load(() => requireLocal('./runtime/trace-context.js'), () => requireLocal('../../commonjs/observations/runtime/trace-context.js'));

export const loadWorkerRuntime = (): typeof import('./runtime/worker-runtime.js') =>
  load(() => requireLocal('./runtime/worker-runtime.js'), () => requireLocal('../../commonjs/observations/runtime/worker-runtime.js'));
