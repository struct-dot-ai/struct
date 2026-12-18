import type { ExploreApi, ExploreRequest, ExploreTransport } from 'struct-web-ui/explore';
import { apiRequest, withParams } from '../api';

/**
 * The telemetry routes Explore reads, as the signed-in person. Each answers `{ data }`, the shape
 * Explore's reads take; a refusal rejects with the app's `ApiError` (its `status`, `retryAfter`).
 */
export function exploreApi(csrf: string): ExploreApi {
  const ask = async <T>(
    path: string,
    request: ExploreRequest | undefined,
    body?: unknown
  ): Promise<{ data: T }> => ({
    data: await apiRequest<T>(csrf, path, {
      method: body === undefined ? 'GET' : 'POST',
      body,
      signal: request?.signal,
    }),
  });
  return {
    queryTelemetry: (body, request) => ask('/telemetry/query', request, body),
    describeTelemetry: (params, request) => ask(withParams('/telemetry/describe', params), request),
    listTelemetryServices: (params, request) =>
      ask(withParams('/telemetry/services', params), request),
    readMetricLabels: (body, request) => ask('/telemetry/metric-labels', request, body),
  };
}

/** Sends a read with its signal and answers its data; signing out cancels it too. */
export function exploreTransport(session: AbortSignal): ExploreTransport {
  return async (signal, load) => {
    const both = AbortSignal.any([signal, session]);
    const { data } = await load({ signal: both });
    both.throwIfAborted();
    return data;
  };
}
