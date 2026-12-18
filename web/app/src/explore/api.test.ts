import { describe, expect, it } from 'vitest';
import { failedResponse, type ExploreDocument } from 'struct-web-ui/explore';
import { ApiError } from '../api';
import { json, stubServer } from '../test/server';
import { exploreApi, exploreSavedQueries, exploreTransport } from './api';

const CSRF = 'csrf-synthetic';
const document: ExploreDocument = {
  version: 'struct-condition/1',
  kind: 'query',
  result: 'raw',
  range: { last: '1h' },
  queries: [{ name: 'logs', signal: 'logs', limit: 10 }],
};

describe('exploreApi', () => {
  it('sends each telemetry read to its route with the session, and the CSRF token on a POST', async () => {
    const sent = stubServer(({ url }) => json(200, { url }));
    const api = exploreApi(CSRF);
    const { signal } = new AbortController();
    await api.queryTelemetry({ document }, { signal });
    await api.describeTelemetry({ signal: 'logs', field: 'service.name', page: 2 }, { signal });
    await api.listTelemetryServices({ since_seconds: 3600 }, { signal });
    const labels = await api.readMetricLabels(
      { metric: 'http.server.requests', start: 'a', end: 'b' },
      { signal }
    );
    expect(labels).toEqual({ data: { url: '/api/telemetry/metric-labels' } });
    expect(sent.map(({ url, init, body }) => [url, init.method, body])).toEqual([
      ['/api/telemetry/query', 'POST', { document }],
      ['/api/telemetry/describe?signal=logs&field=service.name&page=2', 'GET', undefined],
      ['/api/telemetry/services?since_seconds=3600', 'GET', undefined],
      [
        '/api/telemetry/metric-labels',
        'POST',
        { metric: 'http.server.requests', start: 'a', end: 'b' },
      ],
    ]);
    for (const { init } of sent) {
      const headers = new Headers(init.headers);
      expect(headers.get('Authorization')).toBeNull();
      expect(headers.get('x-struct-csrf')).toBe(init.method === 'POST' ? CSRF : null);
      expect(init.credentials).toBe('same-origin');
      expect(init.signal).toBeDefined();
    }
  });

  it('rejects a refusal with its status and the delay the server asked for', async () => {
    stubServer(
      () =>
        new Response(JSON.stringify({ detail: { code: 'busy', message: 'Try again.' } }), {
          status: 429,
          headers: { 'Content-Type': 'application/json', 'Retry-After': '7' },
        })
    );
    const refused = exploreApi(CSRF).queryTelemetry({ document });
    await expect(refused).rejects.toBeInstanceOf(ApiError);
    await expect(refused).rejects.toMatchObject({ status: 429, retryAfter: 7 });
  });
});

describe('exploreSavedQueries', () => {
  const saved = {
    id: 'query/1',
    name: 'Errors',
    signal: 'logs',
    visibility: 'private',
    document,
    ownerName: 'Riley Example',
    mine: true,
    canDelete: true,
    createdAt: '2026-12-17T00:00:00Z',
    updatedAt: '2026-12-17T00:00:00Z',
  };

  it('sends each saved-query route as the session, with the CSRF token on every write', async () => {
    const sent = stubServer(({ init }) =>
      init.method === 'DELETE'
        ? new Response(null, { status: 204 })
        : json(
            init.method === 'POST' ? 201 : 200,
            init.method === 'GET' ? { queries: [saved] } : saved
          )
    );
    const api = exploreSavedQueries(CSRF);
    const { signal } = new AbortController();
    expect(await api.listSavedQueries({ signal: 'logs' }, { signal })).toEqual({
      data: { queries: [saved] },
    });
    const create = { name: 'Errors', signal: 'logs', visibility: 'private', document } as const;
    expect(await api.createSavedQuery(create, { signal })).toEqual({ data: saved });
    await api.updateSavedQuery('query/1', { name: 'Errors 5xx', visibility: 'team' }, { signal });
    expect(await api.deleteSavedQuery('query/1', { signal })).toEqual({ data: undefined });
    expect(sent.map(({ url, init, body }) => [url, init.method, body])).toEqual([
      ['/api/explore/saved-queries?signal=logs', 'GET', undefined],
      ['/api/explore/saved-queries', 'POST', create],
      ['/api/explore/saved-queries/query%2F1', 'PATCH', { name: 'Errors 5xx', visibility: 'team' }],
      ['/api/explore/saved-queries/query%2F1', 'DELETE', undefined],
    ]);
    for (const { init } of sent) {
      const headers = new Headers(init.headers);
      expect(headers.get('Authorization')).toBeNull();
      expect(headers.get('x-struct-csrf')).toBe(init.method === 'GET' ? null : CSRF);
      expect(init.credentials).toBe('same-origin');
      expect(init.signal).toBe(signal);
    }
  });

  it('rejects a refusal as the same ApiError, its answer readable where the Saved menu reads it', async () => {
    const answer = { detail: { code: 'saved_queries_full', message: 'Delete one first.' } };
    stubServer(() => json(409, answer));
    const refused = exploreSavedQueries(CSRF).createSavedQuery({
      name: 'One too many',
      signal: 'logs',
      document,
    });
    await expect(refused).rejects.toBeInstanceOf(ApiError);
    await expect(refused).rejects.toMatchObject({
      status: 409,
      code: 'saved_queries_full',
      message: 'Delete one first.',
      retryAfter: 0,
      body: answer,
    });
    expect(failedResponse(await refused.catch((error: unknown) => error))).toEqual({
      status: 409,
      data: answer,
      retryAfter: 0,
    });

    stubServer(
      () =>
        new Response(JSON.stringify({ detail: { code: 'busy', message: 'Busy.' } }), {
          status: 503,
          headers: { 'Content-Type': 'application/json', 'Retry-After': '7' },
        })
    );
    const busy = exploreSavedQueries(CSRF).listSavedQueries({ signal: 'traces' });
    await expect(busy).rejects.toBeInstanceOf(ApiError);
    await expect(busy).rejects.toMatchObject({ status: 503, code: 'busy', retryAfter: 7 });
  });
});

describe('exploreTransport', () => {
  it('answers the data, and cancels a read when the page or the session does', async () => {
    const session = new AbortController();
    const read = exploreTransport(session.signal);
    expect(await read(new AbortController().signal, async () => ({ data: 3 }))).toBe(3);

    const signals: AbortSignal[] = [];
    const pending = read(new AbortController().signal, (request) => {
      signals.push(request.signal as AbortSignal);
      return new Promise(() => undefined);
    });
    session.abort();
    expect(signals[0].aborted).toBe(true);
    void pending;

    const page = new AbortController();
    const late = read(page.signal, async () => {
      page.abort();
      return { data: 'late' };
    });
    await expect(late).rejects.toThrow();
  });
});
