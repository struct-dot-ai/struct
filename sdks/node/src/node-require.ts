/**
 * A synchronous `NodeJS.Require` anchored at the SDK's own location, for
 * non-loading `require.resolve()` probes and synchronous peer loads in both
 * dialects. tshy compiles `node-require-cjs.cts` in place of this file for CJS.
 */
import { createRequire } from "node:module";

// @ts-ignore: the CommonJS build compiles this file too, then uses node-require-cjs.cts in its place
export const nodeRequire: NodeJS.Require = createRequire(import.meta.url);
