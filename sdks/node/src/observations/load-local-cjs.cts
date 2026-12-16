/**
 * The CommonJS build's `load-local` (tshy dialect switch): this module's own `require` and
 * directory.
 */
import * as path from 'node:path';

/** The transform thread's entry file. */
export const TRANSFORM_THREAD_ENTRY = path.join(__dirname, 'transform-thread-entry.js');

export function loadTransformModule(): typeof import('./load-transform.js') {
  return require('./load-transform.js') as typeof import('./load-transform.js');
}
