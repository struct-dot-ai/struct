/**
 * The part of `startObservations` that needs the runtime, its capture core and its transport.
 * `index.ts` loads this module only once every start condition holds, so an `init()` that
 * starts no Observations loads none of them.
 */
import { context, trace } from '@opentelemetry/api';

import { ConfigClient } from './config-client.js';
import { isHexId } from './core/codec.js';
import type { TraceContextReader } from './core/core.js';
import { snapshotRedaction } from './core/redaction.js';
import { Delivery, deliveryHeader } from './delivery.js';
import { processStreamId } from './health.js';
import { nodeHttp } from './http.js';
import type { StartObservationsOptions } from './index.js';
import { append, ownData, saved } from './primordials.js';
import { ObservationsRuntime } from './runtime.js';

export { HealthLogProcessor } from '../../health-logs.js';

/**
 * The active span context through the app's OpenTelemetry API, for each event's trace fields. It
 * is returned as is: the host validates it without running any of its code.
 */
function activeTraceContext(): unknown {
  return trace.getSpanContext(context.active()) ?? null;
}

function snapshotField(snapshot: object, key: string): unknown {
  const field = ownData(snapshot, key);
  return field.found && !field.blocked ? field.value : undefined;
}

function hostTraceContext(reader: TraceContextReader): TraceContextReader {
  if (typeof reader !== 'function' || saved.isProxy(reader) || saved.isAsyncFunction(reader)) return () => undefined;
  return () => {
    const snapshot = reader();
    if (snapshot === null || typeof snapshot !== 'object' || saved.isProxy(snapshot)) return undefined;
    const prototype = saved.getPrototypeOf(snapshot);
    if (prototype !== null && prototype !== saved.objectPrototype) return undefined;
    const traceId = snapshotField(snapshot, 'traceId');
    const spanId = snapshotField(snapshot, 'spanId');
    const traceFlags = snapshotField(snapshot, 'traceFlags');
    if (typeof traceId !== 'string' || typeof spanId !== 'string' ||
        typeof traceFlags !== 'number' || !saved.numberIsSafeInteger(traceFlags) || traceFlags < 0 || traceFlags > 255 ||
        !isHexId(traceId, 16) || !isHexId(spanId, 8)) return undefined;
    return { traceId, spanId, traceFlags };
  };
}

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
