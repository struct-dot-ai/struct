/**
 * The CommonJS build's `load-local` (tshy dialect switch): this module's own `require` and
 * directory.
 */
import * as path from 'node:path';

/** The transform thread's entry file. */
export const transformThreadEntry = (): string => path.join(__dirname, 'transform-thread-entry.js');

export const loadTransformModule = (): typeof import('./load-transform.js') => require('./load-transform.js');

export const loadWorkerLink = (): typeof import('./runtime/worker-link.js') => require('./runtime/worker-link.js');

export const loadTraceContext = (): typeof import('./runtime/trace-context.js') => require('./runtime/trace-context.js');

export const loadWorkerRuntime = (): typeof import('./runtime/worker-runtime.js') => require('./runtime/worker-runtime.js');
