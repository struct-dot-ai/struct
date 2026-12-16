import { cjsRequire } from "../cjs-require.js";

/**
 * Each library an integration loads, with a literal `import()` and a literal `require()`, so a
 * bundler that follows the SDK's imports still sees them as the SDK's dependencies.
 */
export type LoadableLibrary =
  | "openai"
  | "@anthropic-ai/sdk"
  | "@langchain/core/callbacks/manager"
  | "@langchain/core/language_models/chat_models"
  | "@langchain/core/utils/stream"
  | "@langchain/core/runnables";

// Typed loosely on purpose: the declarations shipped for this file name no peer's types.
const LOADERS: Record<LoadableLibrary, { esm: () => Promise<unknown>; cjs: () => unknown }> = {
  openai: {
    esm: () => import("openai"),
    cjs: () => cjsRequire?.("openai"),
  },
  "@anthropic-ai/sdk": {
    esm: () => import("@anthropic-ai/sdk"),
    cjs: () => cjsRequire?.("@anthropic-ai/sdk"),
  },
  "@langchain/core/callbacks/manager": {
    esm: () => import("@langchain/core/callbacks/manager"),
    cjs: () => cjsRequire?.("@langchain/core/callbacks/manager"),
  },
  "@langchain/core/language_models/chat_models": {
    esm: () => import("@langchain/core/language_models/chat_models"),
    cjs: () => cjsRequire?.("@langchain/core/language_models/chat_models"),
  },
  "@langchain/core/runnables": {
    esm: () => import("@langchain/core/runnables"),
    cjs: () => cjsRequire?.("@langchain/core/runnables"),
  },
  "@langchain/core/utils/stream": {
    esm: () => import("@langchain/core/utils/stream"),
    cjs: () => cjsRequire?.("@langchain/core/utils/stream"),
  },
};

/**
 * Every copy of `library` the app can be calling: the ESM copy that `import()` loads and, in
 * the SDK's CommonJS build, the CommonJS copy that `require()` loads. A dual-published library
 * (`openai`, `@anthropic-ai/sdk`, `@langchain/core`) has one of each, with separate classes, and
 * a CommonJS app calls the CommonJS one. Patching only the `import()` copy left such an app's
 * model calls untraced. Rejects with the first load error when no copy loads.
 */
export function loadCopies(library: LoadableLibrary): Promise<unknown[]> {
  const loader = LOADERS[library];
  return collect(loader.esm, loader.cjs);
}

/**
 * `loadCopies` for an optional companion package named at run time (`@anthropic-ai/bedrock-sdk`,
 * `@anthropic-ai/vertex-sdk`), which may not be installed and so can't be imported literally.
 */
export function loadOptionalCopies(specifier: string): Promise<unknown[]> {
  return collect(
    () => import(specifier),
    () => cjsRequire?.(specifier)
  );
}

async function collect(esm: () => Promise<unknown>, cjs: () => unknown): Promise<unknown[]> {
  const copies: unknown[] = [];
  let firstError: unknown;
  try {
    copies.push(await esm());
  } catch (err) {
    firstError = err;
  }
  if (cjsRequire !== undefined) {
    try {
      const copy = cjs();
      if (copy !== undefined && !copies.includes(copy)) copies.push(copy);
    } catch (err) {
      firstError ??= err;
    }
  }
  if (copies.length === 0) throw firstError;
  return copies;
}
