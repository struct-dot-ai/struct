/**
 * Rule configs for running the guard loader in Next.js builds, for `withStruct`.
 *
 * The record requires the build-time transform to run only on the Node server
 * compilation, and to refuse with a reason when a Next.js version can't limit
 * the rule to it.
 */
import { isDependencyPath, type ObservationsLoaderOptions } from './webpack-loader.js';

/** Package specifier of the loader. Webpack and Turbopack resolve it from the project root. */
export const OBSERVATIONS_LOADER = '@struct-ai/sdk/observations/webpack-loader';

const EXTENSIONS = ['js', 'jsx', 'mjs', 'cjs', 'ts', 'tsx', 'mts', 'cts'] as const;

export type RuleDecision<T> =
  | { apply: true; rule: T }
  /** `refused` is true when Struct can't run here safely and the caller must say why. */
  | { apply: false; refused: boolean; reason: string };

export interface WebpackBuildContext {
  isServer: boolean;
  /** `'nodejs'`, `'edge'`, or undefined for the client compilation (Next.js 12.2+). */
  nextRuntime?: string;
}

export interface WebpackRule {
  test: RegExp;
  /** Real dependencies only, by real path; see `isDependencyPath`. */
  exclude: (file: string) => boolean;
  enforce: 'pre';
  use: { loader: string; options: ObservationsLoaderOptions }[];
}

function nextLoaderOptions(options: ObservationsLoaderOptions): ObservationsLoaderOptions {
  const resolved: ObservationsLoaderOptions = { ...options };
  if (resolved.preserveFileTracing === undefined) {
    resolved.preserveFileTracing = 'function';
  }
  return resolved;
}

/**
 * The webpack rule for one compilation. Call it from `webpack(config, context)`
 * and push `rule` onto `config.module.rules` when `apply` is true.
 */
export function observationsWebpackRule(
  context: WebpackBuildContext,
  options: ObservationsLoaderOptions = {},
  loader: string = OBSERVATIONS_LOADER
): RuleDecision<WebpackRule> {
  if (!context.isServer) {
    return { apply: false, refused: false, reason: 'client compilation' };
  }
  if (context.nextRuntime === undefined) {
    return {
      apply: false,
      refused: true,
      reason:
        'this Next.js version does not say whether a server compilation targets Node or Edge, ' +
        'so Struct cannot limit Observations guards to the Node server',
    };
  }
  if (context.nextRuntime !== 'nodejs') {
    return { apply: false, refused: false, reason: `${context.nextRuntime} compilation` };
  }
  return {
    apply: true,
    rule: {
      test: /\.(?:[cm]?[jt]sx?)$/,
      // By real path, so a workspace package kept under node_modules by
      // `resolve.symlinks: false` still gets guards.
      exclude: isDependencyPath,
      // Before next-swc-loader, so the transform sees the original source.
      enforce: 'pre',
      use: [{ loader, options: nextLoaderOptions(options) }],
    },
  };
}

export interface TurbopackLoaderRule {
  condition: unknown;
  loaders: { loader: string; options: ObservationsLoaderOptions }[];
}

export type TurbopackRules = Record<string, TurbopackLoaderRule[]>;

function majorVersion(version: string): number | null {
  const match = /^v?(\d+)\./.exec(version.trim());
  return match ? Number(match[1]) : null;
}

/**
 * Turbopack rules keyed by file glob. Next.js 16 added loader conditions with the
 * built-in `node` and `foreign` conditions; earlier versions can't limit a loader
 * to the Node server, so this refuses there.
 */
export function observationsTurbopackRules(
  nextVersion: string,
  options: ObservationsLoaderOptions = {},
  loader: string = OBSERVATIONS_LOADER
): RuleDecision<TurbopackRules> {
  const major = majorVersion(nextVersion);
  if (major === null || major < 16) {
    return {
      apply: false,
      refused: true,
      reason:
        `Next.js ${nextVersion} has no Turbopack loader conditions, so Struct cannot limit ` +
        'Observations guards to the Node server; use Next.js 16 or later, or build with webpack',
    };
  }
  const resolvedOptions = nextLoaderOptions(options);
  const rules: TurbopackRules = {};
  for (const extension of EXTENSIONS) {
    rules[`*.${extension}`] = [
      {
        condition: { all: ['node', { not: 'foreign' }] },
        loaders: [{ loader, options: { ...resolvedOptions } }],
      },
    ];
  }
  return { apply: true, rule: rules };
}

/**
 * Puts Struct's globs first and Struct's rules first within a shared glob.
 * Turbopack runs matching rules in key order, so an existing broad rule (say,
 * `'*'`) would otherwise transform the source before the guard sees it.
 * Existing rules are all kept.
 */
export function mergeTurbopackRules(
  existing: Record<string, unknown> | undefined,
  ours: TurbopackRules
): Record<string, unknown> {
  const merged: Record<string, unknown> = { ...ours, ...(existing ?? {}) };
  for (const [glob, rules] of Object.entries(ours)) {
    const current = existing?.[glob];
    merged[glob] =
      current === undefined ? rules : [...rules, ...(Array.isArray(current) ? current : [current])];
  }
  return merged;
}
