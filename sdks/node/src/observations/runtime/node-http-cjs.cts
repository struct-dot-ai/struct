/**
 * The CommonJS build's `node-http` (tshy dialect switch): `node:http` through this module's own
 * `require`, which runs none of its lazy getters.
 */
export const httpModule = require('node:http') as typeof import('node:http');
