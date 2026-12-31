/**
 * The property names guarded code uses, which a bundler's property mangling must keep. Shared by
 * the esbuild and Vite plugins.
 */

/**
 * Every property name the guards and module headers read or write, quoted or not: the runtime's
 * protocol, the site and skip records' keys, and the built-ins the header calls. esbuild's
 * `mangleProps` (with `mangleQuoted`, quoted keys too) and Terser's property mangling must keep them, or an external runtime
 * never sees the guards' calls or sites (a test checks the transform uses no other name).
 */
export const GUARD_PROPERTIES: readonly string[] = [
  'JSON',
  '__proto__',
  'async',
  'column',
  'deref',
  'detail',
  'enter',
  'exit',
  'file',
  'for',
  'id',
  'kind',
  'length',
  'line',
  'module',
  'modules',
  'params',
  'parse',
  'push',
  'reason',
  'sites',
  'skipped',
  'slots',
  'symbol',
  'v',
];

/** `reserveProps` keeping the build's own reservations and every guard property name. */
export function reservedGuardProperties(existing: unknown): RegExp {
  const guards = `^(?:${GUARD_PROPERTIES.join('|')})$`;
  return existing instanceof RegExp
    ? new RegExp(`(?:${existing.source})|${guards}`, existing.flags.replace(/[gy]/g, ''))
    : new RegExp(guards);
}
