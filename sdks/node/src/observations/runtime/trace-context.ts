/** The trace context of a captured call, from the app's OpenTelemetry API or its own reader. */
import { context, trace } from '@opentelemetry/api';

import { isHexId } from './core/codec.js';
import type { TraceContextReader } from './core/core.js';
import { ownData, saved } from './primordials.js';

/**
 * The active span context through the app's OpenTelemetry API, for each event's trace fields. It
 * is returned as is: the host validates it without running any of its code.
 */
export function activeTraceContext(): unknown {
  return trace.getSpanContext(context.active()) ?? null;
}

function snapshotField(snapshot: object, key: string): unknown {
  const field = ownData(snapshot, key);
  return field.found && !field.blocked ? field.value : undefined;
}

export function hostTraceContext(reader: TraceContextReader): TraceContextReader {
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
