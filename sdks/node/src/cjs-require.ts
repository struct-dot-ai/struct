/**
 * The CommonJS `require` of the SDK's own module, or nothing in the ESM build.
 *
 * tshy builds `cjs-require-cjs.cts` in place of this file for CommonJS. A CommonJS app gets the
 * SDK's CommonJS build, and its `require("openai")` loads the library's CommonJS copy, while
 * `import()` loads the ESM copy of a dual-published library. The integrations patch both copies
 * when this is set, so the copy the app calls is patched either way.
 */
export const cjsRequire: NodeJS.Require | undefined = undefined;
