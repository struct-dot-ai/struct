import { describe, expect, it } from 'vitest';
import type { ExploreDocument } from 'struct-web-ui/explore';
import { ApiError } from '../api';
import { json, stubServer } from '../test/server';
import { exploreApi, exploreTransport } from './api';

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
