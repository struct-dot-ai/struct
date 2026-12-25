/**
 * Starting Observations from `struct.init()`.
 *
 * Observations start when all of these hold, as in the Python SDK:
 *
 * - `observations` isn't `false` and `STRUCT_OBSERVATIONS` isn't `off`;
 * - the key is a runtime API key or a signed ingest key; the API checks its permissions;
 * - there is an API to poll: `apiUrl`, else `STRUCT_API_URL`, else Struct's own observability
 *   API (`https://obs-api.struct.ai`) when the ingest endpoint is Struct's own (a custom ingest
 *   endpoint with no API URL never sends the key to a guessed host);
 * - this is the main thread.
 *
 * Off the main thread it returns before any other check: a worker thread that re-runs the app's
 * startup (Node passes `--import`/`--require` to workers, as in pino's transport thread) polls,
 * sends and reports nothing, so it can't make a working service look unsupported. It captures for
 * the main thread's runtime once it loads a file of the app's own (`worker-link.ts`).
 *
 * It checks the conditions it can without the runtime first, and loads the runtime and its
 * capture core only when they hold.
 */
import { isMainThread } from 'node:worker_threads';

import type { Clocks } from './freshness.js';
import type { HealthLogger } from './health.js';
import type { TraceContextReader } from './core/core.js';
import type { HttpSend } from './http.js';
import { snapshotRedaction } from './core/redaction.js';
// `http.ts` loads with the runtime: this saves what it uses before the app can replace it.
import './http-primordials.js';
import { loadRuntime } from './load.js';
import { execRegExp, saved, startsWith, trimTrailingSlashes } from './primordials.js';
import type { ObservationsRuntime } from './runtime.js';
import {
  OBSERVATIONS_POLL_INTERVAL_ENV,
  observationsSwitchedOff,
  resolveObservationPollIntervalMs,
} from '../options.js';
import { connectThreads, peekThreads } from '../worker-threads.js';

export type { ObservationsRuntime } from './runtime.js';

/** Struct's hosted observability API, which serves both runtime routes. */
export const DEFAULT_API_URL = 'https://obs-api.struct.ai';
const DEFAULT_INGEST_HOST = 'ingest.struct.ai';
const INGEST_KEY_PREFIX = 'pk-';

export interface StartObservationsOptions {
  /** For tests: the Node version to check instead of this process's. */
  nodeVersion?: string;
  /** `false` turns Observations off for this process. */
  observations?: boolean;
  observationRedactAttributes?: unknown;
  observationPollIntervalMs?: unknown;
  readObservationTraceContext?: TraceContextReader;
  apiUrl?: string;
  /** The same SDK credential goes to the configured API and ingest endpoint. */
  apiKey: string;
  /** The ingest endpoint batches go to. */
  endpoint: string;
  service: string;
  environment: string;
  resource: Record<string, unknown>;
  sdkVersion: string;
  logger: () => HealthLogger | undefined;
  log?: (message: string) => void;
  onCapture?: () => void;
  env?: Record<string, string | undefined>;
  /** Internal, for tests: the transport, clocks and trace context reader. */
  traceContext?: TraceContextReader;
  send?: HttpSend;
  clocks?: Clocks;
  intervalMs?: number;
  random?: () => number;
  maxGuardedSites?: number;
  maxOpenCalls?: number;
}

/** Why Observations didn't start, or undefined when they did. */
export type NotStarted =
  | 'disabled'
  | 'ingest_only_key'
  | 'not_configured'
  | 'no_api_url'
  | 'unsupported_node'
  /** The main thread's runtime captures here. */
  | 'worker_thread'
  /** A worker thread started before the main thread loaded the SDK, or without its flags. */
  | 'worker_not_connected'
  | 'not_started';

/**
 * Node releases Observations run on (22.15 or later with the build-time
 * transform, 24 and 26), each line with its first qualified release. On older lines V8 keeps a
 * native `Error.stack` as an internal accessor whose descriptor lookup formats the stack, running
 * `name`/`message` getters or `Error.prepareStackTrace`: reading values safely isn't possible there.
 */
export const OBSERVATIONS_NODE_LINES: Readonly<Record<number, readonly [minor: number, patch: number]>> = {
  22: [15, 0],
  24: [0, 0],
  26: [0, 0],
};

const NODE_VERSION = /^v?(\d+)\.(\d+)\.(\d+)/;

export function observationsNodeSupported(version: string): boolean {
  const match = execRegExp(NODE_VERSION, version);
  if (!match) return false;
  const major = saved.Number(match[1]) as number;
  const minor = saved.Number(match[2]) as number;
  const patch = saved.Number(match[3]) as number;
  const first = OBSERVATIONS_NODE_LINES[major];
  if (first === undefined) return false;
  return minor > first[0] || (minor === first[0] && patch >= first[1]);
}

/** The API to poll: explicit, then `STRUCT_API_URL`, then Struct's own for Struct's ingest. */
export function resolveApiUrl(
  apiUrl: string | undefined,
  endpoint: string,
  env: Record<string, string | undefined>
): string | undefined {
  const explicit = apiUrl || env.STRUCT_API_URL;
  if (explicit) return trimTrailingSlashes(explicit);
  try {
    return saved.apply(saved.urlHostname, new saved.URL(endpoint), []) === DEFAULT_INGEST_HOST ? DEFAULT_API_URL : undefined;
  } catch {
    return undefined;
  }
}

// A worker connects as it loads the SDK: only modules that register later capture there. With guards
// added at build time there is no `--import` flag that would have connected it before.
if (!isMainThread) connectThreads();

/**
 * `init()` in a worker thread. The first one that wants Observations decides for the thread, as on
 * the main thread, where it gets the runtime.
 */
function joinMainThread(options: StartObservationsOptions): NotStarted {
  const threads = peekThreads();
  if (threads === undefined) return 'worker_not_connected';
  if (threads.own === undefined || threads.own.off) {
    threads.own = {
      off: options.observations === false,
      redaction: snapshotRedaction(options.observationRedactAttributes),
      traceContext: options.readObservationTraceContext,
    };
    threads.wake?.();
  }
  return 'worker_thread';
}

/** Starts the runtime, or says why not. Never throws. */
export function startObservations(
  options: StartObservationsOptions
): { runtime: ObservationsRuntime } | { notStarted: NotStarted } {
  try {
    if (!isMainThread) return { notStarted: joinMainThread(options) };
    // primordials: start-up configuration the app's own init call reads, not a built-in the runtime calls
    const env = options.env ?? process.env;
    if (options.observations === false || observationsSwitchedOff(env.STRUCT_OBSERVATIONS)) return { notStarted: 'disabled' };
    if (!options.apiKey || !options.service || !options.environment) return { notStarted: 'not_configured' };
    if (startsWith(options.apiKey, INGEST_KEY_PREFIX) && !startsWith(options.apiKey, 'pk-v2.')) return { notStarted: 'ingest_only_key' };
    const apiUrl = resolveApiUrl(options.apiUrl, options.endpoint, env);
    if (apiUrl === undefined) return { notStarted: 'no_api_url' };
    // primordials: start-up configuration the app's own init call reads, not a built-in the runtime calls
    if (!observationsNodeSupported(options.nodeVersion ?? process.versions.node)) {
      return { notStarted: 'unsupported_node' };
    }
    const intervalMs =
      options.intervalMs !== undefined
        ? options.intervalMs
        : resolveObservationPollIntervalMs(options.observationPollIntervalMs, env[OBSERVATIONS_POLL_INTERVAL_ENV]);
    const effectiveOptions = options.intervalMs !== undefined ? options : { ...options, intervalMs };
    connectThreads();
    const runtime = loadRuntime().startRuntime(effectiveOptions, apiUrl);
    return runtime === undefined ? { notStarted: 'not_started' } : { runtime };
  } catch {
    return { notStarted: 'not_started' };
  }
}
