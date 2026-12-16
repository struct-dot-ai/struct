/**
 * Internal entry for the in-place guard transform. Used by the webpack/Turbopack
 * loader, by `withStruct`, and later by the load-time hook. Not a public API.
 */
export {
  GUARD_MARKER,
  REGISTRY_COMPACT_EVERY,
  RUNTIME_SYMBOL_KEY,
  isMarked,
  moduleIdFor,
  pathExclusion,
  transform,
  type FileTracingMode,
  type GuardSite,
  type RawSourceMap,
  type SiteKind,
  type SkipDetail,
  type SkipReason,
  type SkippedFunction,
  type SourceGrammar,
  type TransformOptions,
  type TransformResult,
  type TransformUnchanged,
  type UnchangedReason,
} from './transform.js';
export { globToRegExp, matchesAny } from './glob.js';
export {
  DETAIL_LIMIT,
  UNCHANGED_FILES_LIMIT,
  clearUnchangedFiles,
  isFailureReason,
  recordUnchangedFile,
  unchangedFiles,
  type FailureReason,
  type UnchangedFile,
} from './unchanged-files.js';
export {
  CACHE_LIMIT,
  clearPackageCache,
  locatePackage,
  lookUpPackage,
  type PackageLocation,
} from './package-info.js';
export {
  isDependencyPath,
  runObservationsLoader,
  type LoaderInput,
  type LoaderOutput,
  type ObservationsLoaderOptions,
} from './webpack-loader.js';
export {
  OBSERVATIONS_LOADER,
  mergeTurbopackRules,
  observationsTurbopackRules,
  observationsWebpackRule,
  type RuleDecision,
  type TurbopackLoaderRule,
  type TurbopackRules,
  type WebpackBuildContext,
  type WebpackRule,
} from './next-rules.js';
export { UNPRINTABLE, safeMessage } from './safe-message.js';
