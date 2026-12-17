import type {
  ObservationApi,
  ObservationChanges,
  ObservationHistoryEntry,
} from 'struct-web-ui/observations';
import { ApiError, apiRequest, describeApiError, NOT_STRUCT, withParams } from '../api';

type Answer<K extends keyof ObservationApi> = Awaited<ReturnType<ObservationApi[K]>>;
type HistoryEntry = Omit<ObservationHistoryEntry, 'actor'> & {
  actor?: { kind: string; channel: string } | null;
};

function invalid(): never {
  throw new ApiError(200, NOT_STRUCT, 'Unexpected response.');
}

function validId(id: string) {
  return typeof id === 'string' && /^[A-Za-z0-9_-]{1,64}$/.test(id);
}

function scopePath(id: string) {
  if (!validId(id)) invalid();
  return `/observations/scopes/${id}`;
}

function checkCursor(next: string | null | undefined, current?: string | null) {
  if (next != null && (typeof next !== 'string' || !next || next === current)) invalid();
}

export function observationApi(csrf: string): ObservationApi {
  function read<T>(path: string, signal?: AbortSignal) {
    signal?.throwIfAborted();
    return apiRequest<T>(csrf, path, { signal });
  }

  return {
    listKey: (params) => ['/observations', params],
    list: async (params, signal) => {
      const data = await read<Answer<'list'>>(withParams('/observations', params), signal);
      if (
        !Array.isArray(data.rows) ||
        data.rows.some(
          (row) =>
            !row ||
            typeof row.observationId !== 'string' ||
            typeof row.serviceName !== 'string' ||
            typeof row.environment !== 'string' ||
            typeof row.description !== 'string' ||
            !validId(row.scopeId)
        )
      )
        invalid();
      checkCursor(data.nextCursor, params.cursor);
      return data;
    },
    scope: async (id, signal) => {
      const data = await read<Answer<'scope'>>(scopePath(id), signal);
      if (
        data.id !== id ||
        typeof data.serviceName !== 'string' ||
        typeof data.environment !== 'string' ||
        !Number.isSafeInteger(data.baselineRevision)
      )
        invalid();
      return data;
    },
    observations: async (id, params, signal) => {
      const page = await read<Answer<'observations'> & { scopeId: string }>(
        withParams(`${scopePath(id)}/observations`, params),
        signal
      );
      if (
        page.scopeId !== id ||
        !Number.isSafeInteger(page.revision) ||
        !Array.isArray(page.observations) ||
        page.observations.some(
          (item) =>
            !item ||
            typeof item.observationId !== 'string' ||
            typeof item.enabled !== 'boolean' ||
            !Number.isSafeInteger(item.baselineRevision) ||
            !Array.isArray(item.versions) ||
            (item.overlayId &&
              !page.overlays?.some(
                (overlay) =>
                  overlay.overlayId === item.overlayId &&
                  Number.isSafeInteger(overlay.revision) &&
                  Number.isFinite(Date.parse(overlay.expiresAt)) &&
                  (overlay.previewId === null ||
                    (typeof overlay.previewId === 'string' && overlay.previewId.length > 0))
              ))
        )
      )
        invalid();
      checkCursor(page.nextCursor, params.cursor);
      return page;
    },
    definitions: async (ids, signal) => {
      const { definitions } = await read<{ definitions: Answer<'definitions'> }>(
        withParams('/observations/definitions', { id: ids }),
        signal
      );
      if (!Array.isArray(definitions)) invalid();
      return definitions;
    },
    verify: async (id, params, signal) => {
      const data = await read<Answer<'verify'> & { scope: { id: string } }>(
        withParams(`${scopePath(id)}/verify`, params),
        signal
      );
      if (data.scope?.id !== id || (data.observations && !Array.isArray(data.observations)))
        invalid();
      return data;
    },
    historyKey: (filters) => ['/observations/history', filters],
    history: async (params, signal) => {
      const data = await read<{ entries: HistoryEntry[]; nextCursor?: string | null }>(
        withParams('/observations/history', params),
        signal
      );
      if (!Array.isArray(data.entries)) invalid();
      checkCursor(data.nextCursor, params.cursor);
      return {
        entries: data.entries.map(({ actor, ...entry }) => ({
          ...entry,
          actor: actor?.kind === 'api_key' ? { label: 'API key' } : null,
        })),
        nextCursor: data.nextCursor,
      };
    },
    query: async (document, signal) => {
      signal.throwIfAborted();
      const data = await apiRequest<Answer<'query'>>(csrf, '/telemetry/query', {
        method: 'POST',
        body: { document },
        signal,
      });
      if (data.ok && !data.error) {
        const result = data.result;
        if (typeof result !== 'object' || !result) invalid();
        if (
          document.result === 'time_series' &&
          !('points' in result && Array.isArray(result.points))
        )
          invalid();
        if (document.result === 'raw' && !('rows' in result && Array.isArray(result.rows)))
          invalid();
        if (document.result === 'trace' && !('spans' in result && Array.isArray(result.spans)))
          invalid();
      }
      return data;
    },
  };
}

export function failure(error: unknown) {
  if (!(error instanceof ApiError)) return {};
  const { status, code } = error;
  const missing =
    status === 404 && (code === 'scope_not_found' || code === 'observation_not_found');
  const detail =
    status === 409
      ? 'The configuration changed. Review the latest revision.'
      : describeApiError(error);
  return { status, code, detail, missing };
}

export function observationChanges(csrf: string, signal: AbortSignal): ObservationChanges {
  return {
    signal,
    message: (error) => failure(error).detail,
    createDraft: async (body) => {
      const draft = await apiRequest<{ id: string; serviceName: string; environment: string }>(
        csrf,
        '/observations/drafts',
        { method: 'POST', body, signal }
      );
      if (
        !validId(draft.id) ||
        draft.serviceName !== body.serviceName ||
        draft.environment !== body.environment
      )
        invalid();
      return draft.id;
    },
    publish: async (id) => {
      if (!validId(id)) invalid();
      const receipt = await apiRequest<{ draftId: string; publicationRevision: number }>(
        csrf,
        `/observations/drafts/${id}/publish`,
        { method: 'POST', signal }
      );
      if (receipt.draftId !== id || !Number.isSafeInteger(receipt.publicationRevision)) invalid();
    },
  };
}
