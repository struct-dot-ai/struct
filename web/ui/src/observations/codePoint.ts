import type { Observation } from './source';

/**
 * The code an observation hooks: its module, its function (the definition's `symbol`) and the
 * point in that function, in words, with the module's package and its place in that package, as
 * the tree groups them. Read from the observation's own definition, so it needs no code index.
 */
export type CodePoint = {
  module: string;
  symbol: string;
  hook: string;
  /** The tree's top level: a Python module's first name, a Node package, a Ruby app directory. */
  pkg: string;
  /** The module inside `pkg`, as the tree's second level shows it. */
  inPackage: string;
};

const HOOK_WORDS: Record<string, string> = {
  enter: 'is called',
  return: 'returns',
  unwind: 'exits with an exception',
};
/** Hook points in the order a call meets them; a point inside the function sorts after these. */
const HOOK_ORDER = ['is called', 'returns', 'exits with an exception'];

function object(value: unknown): Record<string, unknown> {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

/** The runtime a module's shape belongs to: dotted is Python, an `.rb` path Ruby, a path Node. */
function shapeOf(module: string) {
  if (!module.includes('/')) {
    return 'python';
  }
  return module.endsWith('.rb') ? 'ruby' : 'node';
}

/**
 * A module's package and its place in that package, by the runtime the definition is written
 * for (the compiler checks the module's shape against it):
 * - Python, a dotted import path: `acme.jobs.run` is `acme` › `jobs.run`.
 * - Node, a package then a file in it: `@acme/agent/src/planner.ts` is `@acme/agent` ›
 *   `src/planner.ts`, and `web/app/page.tsx` is `web` › `app/page.tsx`.
 * - Ruby, an app file: `app/services/acme/checkout.rb` is `app/services` › `acme/checkout.rb`.
 *
 * Without a runtime (a link holds only the module) the module's shape decides, which gives the
 * same answer for every module the compiler accepts. A module with nothing to split is its own
 * package.
 */
export function splitModule(module: string, runtime?: string | null) {
  const language =
    runtime === 'python' || runtime === 'node' || runtime === 'ruby' ? runtime : shapeOf(module);
  if (language === 'python') {
    const at = module.indexOf('.');
    return at > 0 && at < module.length - 1
      ? { pkg: module.slice(0, at), inPackage: module.slice(at + 1) }
      : { pkg: module, inPackage: module };
  }
  const parts = module.split('/');
  const size = language === 'ruby' || parts[0]?.startsWith('@') ? 2 : 1;
  return parts.length > size
    ? { pkg: parts.slice(0, size).join('/'), inPackage: parts.slice(size).join('/') }
    : { pkg: module, inPackage: module };
}

/**
 * The code point of a stored normalized definition, or null when it names no module and function.
 * `runtime` is the definition content's (python, node or ruby).
 */
export function codePointOf(
  definition: Record<string, unknown> | null | undefined,
  runtime?: string | null
): CodePoint | null {
  const target = object(definition?.target);
  const { module, symbol } = target;
  if (typeof module !== 'string' || !module || typeof symbol !== 'string' || !symbol) {
    return null;
  }
  const { event, operation } = object(definition?.at ?? object(definition?.start).at);
  const { call, kind } = object(operation);
  let hook = typeof event === 'string' ? (HOOK_WORDS[event] ?? event) : '';
  if ((event === 'before' || event === 'after') && typeof call === 'string') {
    hook = `${event} it ${kind === 'await_assignment' ? 'awaits' : 'calls'} ${call}`;
  }
  return { module, symbol, hook, ...splitModule(module, runtime) };
}

/** The code point of an observation: the first of its versions whose definition names one. */
export function codePointOfObservation(observation: Pick<Observation, 'versions'>) {
  for (const version of observation.versions) {
    const point = codePointOf(version.content?.definition, version.content?.runtime);
    if (point) {
      return point;
    }
  }
  return null;
}

export function hookRank(hook: string) {
  const at = HOOK_ORDER.indexOf(hook);
  return at === -1 ? HOOK_ORDER.length : at;
}

export function compareCodePoints(a: CodePoint, b: CodePoint) {
  return (
    a.module.localeCompare(b.module) ||
    a.symbol.localeCompare(b.symbol) ||
    hookRank(a.hook) - hookRank(b.hook) ||
    a.hook.localeCompare(b.hook)
  );
}
