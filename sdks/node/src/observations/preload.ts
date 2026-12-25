/**
 * `node --import @struct-ai/sdk/observations` (or `--require`): installs only the
 * Observations load-time transform hook, and connects the main thread with its worker
 * threads, which run this file too. No providers, no instrumentations, no network. See
 * ./load-hook.ts for which Node versions and settings install the hook.
 */
import { installLoadHook } from './load-hook.js';
import { connectThreads } from './worker-threads.js';

connectThreads();
installLoadHook();
