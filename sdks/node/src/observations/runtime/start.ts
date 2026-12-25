/**
 * The part of `startObservations` that needs the runtime, its capture core and its transport.
 * `index.ts` loads this module only once every start condition holds, so an `init()` that
 * starts no Observations loads none of them.
 */
import { ConfigClient } from './config-client.js';
import { snapshotRedaction } from './core/redaction.js';
import { Delivery, deliveryHeader } from './delivery.js';
import { processStreamId } from './health.js';
import { nodeHttp } from './http.js';
import type { StartObservationsOptions } from './index.js';
import { append, saved } from './primordials.js';
import { ObservationsRuntime } from './runtime.js';
import { activeTraceContext, hostTraceContext } from './trace-context.js';

export { HealthLogProcessor } from '../../health-logs.js';

function resourcePairs(resource: Record<string, unknown>): [string, string | number | boolean][] {
  const pairs: [string, string | number | boolean][] = [];
  const keys = saved.keys(resource);
  const instance = 'service.instance.id';
  let instanceId: string | undefined;
  for (let i = 0; i < keys.length; i++) {
    const key = keys[i];
    const value = resource[key];
    if (key === instance) {
      if (typeof value === 'string' && value) instanceId = value;
      continue;
    }
    if (typeof value === 'string' || typeof value === 'boolean' || (typeof value === 'number' && saved.numberIsFinite(value))) {
      append(pairs, [key, value]);
    }
  }
  append(pairs, [instance, instanceId ?? processStreamId()]);
  return pairs;
}

/** Starts the runtime for `startObservations`, which has checked every start condition. */
export function startRuntime(options: StartObservationsOptions, apiUrl: string): ObservationsRuntime | undefined {
  return ObservationsRuntime.start({
    apiUrl,
    apiKey: options.apiKey,
    endpoint: options.endpoint,
    service: options.service,
    environment: options.environment,
    resource: resourcePairs(options.resource),
    redaction: snapshotRedaction(options.observationRedactAttributes),
    sdkVersion: options.sdkVersion,
    logger: options.logger,
    log: options.log,
    traceContext: options.readObservationTraceContext === undefined
      ? options.traceContext ?? activeTraceContext
      : hostTraceContext(options.readObservationTraceContext),
    network: { ConfigClient, Delivery, deliveryHeader, send: options.send ?? nodeHttp },
    clocks: options.clocks,
    intervalMs: options.intervalMs,
    random: options.random,
    onCapture: options.onCapture,
    maxGuardedSites: options.maxGuardedSites,
    maxOpenCalls: options.maxOpenCalls,
  });
}
