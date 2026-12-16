/**
 * `node:http` as its CommonJS module object, for the primordials. An ESM import of `node:http`
 * builds its namespace from every export, which runs the lazy `WebSocket`, `CloseEvent` and
 * `MessageEvent` getters and loads Node's bundled undici: about 4 MiB the SDK never uses.
 * `require` returns the module without running them. tshy builds `node-http-cjs.cts` in place
 * of this file for CommonJS.
 */
import { createRequire } from 'node:module';

// @ts-ignore: the CommonJS build compiles this file too, then uses node-http-cjs.cts in its place
export const httpModule = createRequire(import.meta.url)('node:http') as typeof import('node:http');
