import type {
  ExploreApi,
  ExploreRequest,
  ExploreTransport,
  SavedQueriesApi,
} from 'struct-web-ui/explore';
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

/**
 * Explore's saved queries, as the signed-in person: their session, and its CSRF token on a write.
 * Each answers `{ data }`; a refusal rejects with the app's `ApiError`, and a delete's
 * `204 No Content` answers `{ data: undefined }`.
 */
export function exploreSavedQueries(csrf: string): SavedQueriesApi {
  const ask = async <T>(
    method: string,
    path: string,
    request: ExploreRequest | undefined,
    body?: unknown
  ): Promise<{ data: T }> => ({
    data: await apiRequest<T>(csrf, path, { method, body, signal: request?.signal }),
  });
  const one = (id: string) => `/explore/saved-queries/${encodeURIComponent(id)}`;
  return {
    listSavedQueries: (params, request) =>
      ask('GET', withParams('/explore/saved-queries', params), request),
    createSavedQuery: (body, request) => ask('POST', '/explore/saved-queries', request, body),
    updateSavedQuery: (id, body, request) => ask('PATCH', one(id), request, body),
    deleteSavedQuery: (id, request) => ask('DELETE', one(id), request),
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
