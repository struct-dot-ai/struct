/**
 * The CommonJS build's `load` (tshy dialect switch): this module's own `require` of `start.ts`.
 */
export function loadRuntime(): typeof import('./start.js') {
  // primordials: start-up, called once by init() before the runtime exists, not a built-in the runtime calls
  return require('./start.js') as typeof import('./start.js');
}
