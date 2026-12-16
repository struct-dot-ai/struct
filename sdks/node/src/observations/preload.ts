/**
 * `node --import @struct-ai/sdk/observations` (or `--require`): installs only the
 * Observations load-time transform hook. No providers, no instrumentations, no
 * network. See ./load-hook.ts for which Node versions and settings install it.
 */
import { installLoadHook } from './load-hook.js';

installLoadHook();
