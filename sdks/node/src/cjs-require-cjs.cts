/**
 * The CommonJS build's `cjs-require` (tshy dialect switch): this module's own `require`, which
 * resolves libraries from the SDK's location, as `import()` does, and returns their CommonJS copy.
 */
export const cjsRequire: NodeJS.Require | undefined = require;
