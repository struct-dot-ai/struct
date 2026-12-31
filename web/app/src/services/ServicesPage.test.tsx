import { fireEvent, screen, waitFor, within } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { useSearch } from '../search/useSearch';
import { json, renderSignedIn, stubServer, type SentRequest } from '../test/server';
import { ServicesPage } from './ServicesPage';

const MINUTE = 60 * 1000;

type Document = { result?: string; range?: { last?: string } };

function telemetry(document: Document) {
  if (document.result === 'time_series') {
    return { ok: true, result: { points: [] } };
  }
  return {
    ok: true,
    result: {
      rows: [
        {
          group: 'service.name=checkout\\=blue',
          values: { requests: 12.5, error_rate: 0.4, p95: 81 },
        },
        { group: 'service.name=cart', values: { requests: 3, error_rate: 2.7, p95: 640 } },
      ],
    },
  };
}

type Counts = { traces?: number; logs?: number; metrics?: number };
const row = (serviceName: string, c: Counts) => ({
  serviceName,
  traces: c.traces !== undefined ? { count: c.traces } : null,
  logs: c.logs !== undefined ? { count: c.logs } : null,
  metrics: c.metrics !== undefined ? { count: c.metrics } : null,
});

function serviceArrivals(url: string, ingest7d = 48200, ingest1h = 4820) {
  const since = Number(new URL(url, 'http://app.test').searchParams.get('since_seconds') ?? 604800);
  const s = since === 14400 ? 2 : 1;
  const services =
    since === 604800
      ? [
          row('audit-logger', { logs: 2500 }),
          row('cart', { traces: 9000, logs: 1200 }),
          row('checkout=blue', { traces: 45000, metrics: 18000 }),
          row('incomplete-traces', { traces: 18 }),
          row('quiet', { metrics: 30 }),
          row('struct-ingest', { metrics: ingest7d }),
        ]
      : [
          row('audit-logger', { logs: 42 * s }),
          row('cart', { traces: 320 * s, logs: 85 * s }),
          row('checkout=blue', { traces: 1500 * s, metrics: 600 * s }),
          row('incomplete-traces', { traces: 18 * s }),
          ...(since === 2592000 ? [row('legacy=logs', { logs: 140 })] : []),
          row('struct-ingest', { metrics: (since === 3600 ? ingest1h : 4820) * s }),
        ];
  return { since: '2026-12-22T09:00:00Z', truncated: false, services };
}

function struct({ url, body }: SentRequest) {
  if (url.startsWith('/api/telemetry/services')) {
    return json(200, serviceArrivals(url));
  }
  if (url === '/api/telemetry/query') {
    return json(200, telemetry((body as { document: Document }).document));
  }
  if (url === '/api/monitors/') {
    return json(200, {
      monitors: [
        {
          id: 'mon_1',
          name: 'Cart errors',
          enabled: true,
          currentState: 'firing',
          services: ['cart'],
        },
      ],
    });
  }
  if (url.startsWith('/api/monitors/firings?')) {
    return json(200, {
      firings: [
        {
          id: 'f1',
          monitorId: 'mon_1',
          state: 'firing',
          startedAt: new Date(Date.now() - 38 * MINUTE).toISOString(),
        },
      ],
      hasMore: false,
      limit: 200,
      offset: 0,
    });
  }
  return json(404, {});
}

const FIRINGS = '/api/monitors/firings?';

function firingsUrl(offset: number) {
  return `/api/monitors/firings?open_only=true&limit=200&offset=${offset}`;
}

function firingsRead(sent: SentRequest[]) {
  return sent.filter(({ url }) => url.startsWith(FIRINGS)).map(({ url }) => url);
}

function firing(id: string, monitorId: string, minutesAgo: number) {
  return {
    id,
    monitorId,
    state: 'firing',
    startedAt: new Date(Date.now() - minutesAgo * MINUTE).toISOString(),
  };
}

function firingsPage(offset: number, firings: unknown[], hasMore: boolean) {
  return json(200, { firings, hasMore, limit: 200, offset });
}

/** What the page keeps of the open firings it read. */
type OpenFirings = { firings: Array<{ id: string }>; complete: boolean };

function isTimeSeries({ url, body }: SentRequest) {
  return (
    url === '/api/telemetry/query' &&
    (body as { document: Document }).document.result === 'time_series'
  );
}

function bucket(minutesAgo: number) {
  return new Date(Date.now() - minutesAgo * MINUTE).toISOString();
}

/** The points a chart draws: its path's moves and lines. */
function drawn(chart: HTMLElement) {
  const path = chart.querySelector('path')?.getAttribute('d') ?? '';
  return [...path.matchAll(/([ML])(-?[\d.]+) (-?[\d.]+)/g)].map(([, command, x, y]) => ({
    command,
    x: Number(x),
    y: Number(y),
  }));
}

const SVC = '/api/telemetry/services';
const svcUrl = (s: number) => `${SVC}?since_seconds=${s}`;
const svcGets = (sent: SentRequest[], s?: number) =>
  sent.filter(({ url }) => (s === undefined ? url.startsWith(SVC) : url === svcUrl(s)));
const err503 = (message: string) => json(503, { detail: { code: 'unavailable', message } });
const click = (name: string) => fireEvent.click(screen.getByRole('button', { name }));
const col = (name: RegExp) => screen.findByRole('columnheader', { name });
const healthyRow = (name: string) =>
  within(screen.getByRole('region', { name: 'Healthy' }))
    .getAllByRole('row')
    .find((r) => within(r).queryByRole('link', { name }))!;
const cell1 = (name: string) => within(healthyRow(name)).getAllByRole('cell')[1];
const rowValues = (r: HTMLElement) =>
  within(r)
    .getAllByRole('cell')
    .slice(1)
    .map((c) => c.textContent);

function LoadedSearch({ query }: { query: string }) {
  const req = { query, page: null, enabled: true };
  const { search } = useSearch([{ title: 'Services', url: '/services' }], req);
  const hits = (search.data?.results ?? []).filter((r) => r.type === 'service').map((r) => r.title);
  return <output aria-label="Search matches">{hits.join(',')}</output>;
}

describe('ServicesPage', () => {
  it('reads services, their traffic and their monitors from the open API', async () => {
    const sent = stubServer(struct);
    renderSignedIn(<ServicesPage />);

    const tile = await screen.findByRole('article', { name: 'cart' });
    const tileText = ['Firing', '38 min', 'Cart errors', 'Traces', '320', 'Logs', '85', 'last 1h'];
    for (const t of tileText) expect(within(tile).getByText(t)).toBeInTheDocument();
    expect(within(tile).getByRole('img', { name: 'cart error rate' })).toBeInTheDocument();

    const healthy = screen.getByRole('region', { name: 'Healthy' });
    const cols = within(healthy)
      .getAllByRole('columnheader')
      .map((c) => c.textContent?.replace(/i$/, ''));
    expect(cols).toEqual(['Service', 'Signals (last 1h)', 'Requests', 'Errors', 'p95']);
    const rows = within(healthy).getAllByRole('row').slice(1);
    const names = ['checkout=blue', 'audit-logger', 'incomplete-traces', 'quiet', 'struct-ingest'];
    expect(rows.map((r) => within(r).getAllByRole('cell')[0].textContent)).toEqual(names);
    expect(rowValues(rows[1])).toEqual(['Logs42', '–', '–', '–']);
    expect(rowValues(rows[2])).toEqual(['Traces18', '–', '–', '–']);
    expect(within(rows[4]).getAllByRole('cell')[1]).toHaveAttribute(
      'title',
      'Metrics: 4,820 (last 1 hour)'
    );
    expect(rowValues(rows[4])).toEqual(['Metrics4.8K', '–', '–', '–']);
    expect(within(tile).getByRole('link', { name: 'cart' })).toHaveAttribute(
      'href',
      '/services/cart'
    );
    const hrefs = new Set(
      within(healthy)
        .getAllByRole('link')
        .map((l) => l.getAttribute('href'))
    );
    expect([...hrefs]).toEqual(names.map((n) => `/services/${encodeURIComponent(n)}`));

    const reads = svcGets(sent);
    expect(reads.map(({ url }) => url).sort()).toEqual([svcUrl(3600), svcUrl(604800)]);
    expect(reads.every(({ init }) => (init.method ?? 'GET') === 'GET')).toBe(true);
    const queries = sent.filter(({ url }) => url === '/api/telemetry/query');
    expect(queries.map(({ init }) => init.method)).toEqual(['POST', 'POST']);
    const docs = queries.map(
      ({ body }) => (body as { document: Record<string, unknown> }).document
    );
    expect(docs.map((d) => d.result)).toEqual(['table', 'time_series']);
    expect(JSON.stringify(docs[1])).toContain("service.name = 'cart'");
    expect(sent.find(({ url }) => url.startsWith('/api/monitors/firings?'))?.url).toBe(
      '/api/monitors/firings?open_only=true&limit=200&offset=0'
    );
    fireEvent.change(screen.getByRole('searchbox', { name: 'Search services' }), {
      target: { value: 'zzz' },
    });
    expect(screen.getByText('No services match')).toBeInTheDocument();
    click('Show all services');
    expect(screen.getByRole('article', { name: 'cart' })).toBeInTheDocument();
  });

  it('tracks ranges, refreshes stale 1h and shared 7d with search, guards in-flight reselections and falls back on fixed windows', async () => {
    let ingest1h = 4820;
    let ingest7d = 48200;
    let defer7d = false;
    let pending: { signal?: AbortSignal | null; resolve: (r: Response) => void } | undefined;
    const sent = stubServer((req) => {
      if (req.url === svcUrl(604800) && defer7d) {
        defer7d = false;
        return new Promise<Response>((resolve) => {
          pending = { signal: req.init.signal, resolve };
        });
      }
      if (req.url.startsWith(SVC)) return json(200, serviceArrivals(req.url, ingest7d, ingest1h));
      return struct(req);
    });
    const baseNow = Date.now();
    const nowSpy = vi.spyOn(Date, 'now').mockReturnValue(baseNow);
    try {
      const { client } = renderSignedIn(
        <>
          <ServicesPage />
          <LoadedSearch query="ingest" />
        </>
      );
      client.setDefaultOptions({ queries: { retry: false, staleTime: 5 * MINUTE } });
      expect(await col(/Signals \(last 1h\)/)).toBeVisible();
      const searchOut = () => screen.getByLabelText('Search matches');
      await waitFor(() => expect(searchOut()).toHaveTextContent('struct-ingest'));

      ingest1h = 7777;
      nowSpy.mockReturnValue(baseNow + 6 * MINUTE);
      const posts = sent.filter(({ url }) => url === '/api/telemetry/query').length;
      click('1h, last 1 hour');
      await waitFor(() => expect(svcGets(sent, 3600)).toHaveLength(2));
      expect(sent.filter(({ url }) => url === '/api/telemetry/query').length).toBeGreaterThan(
        posts
      );
      await waitFor(() => expect(cell1('struct-ingest')).toHaveTextContent('Metrics7.8K'));

      const readsBefore7d = svcGets(sent).length;
      nowSpy.mockReturnValue(baseNow + 1 * MINUTE);
      click('7d, last 7 days');
      expect(await col(/Signals \(last 7d\)/)).toBeVisible();
      expect(cell1('quiet')).toHaveTextContent('Metrics30');
      expect(svcGets(sent)).toHaveLength(readsBefore7d);

      ingest7d = 61200;
      nowSpy.mockReturnValue(baseNow + 7 * MINUTE);
      click('7d, last 7 days');
      await waitFor(() => expect(cell1('struct-ingest')).toHaveTextContent('Metrics61.2K'));
      expect(svcGets(sent, 604800)).toHaveLength(2);
      expect(searchOut()).toHaveTextContent('struct-ingest');

      const startDeferred = async (min: number, expected: number) => {
        defer7d = true;
        nowSpy.mockReturnValue(baseNow + min * MINUTE);
        click('7d, last 7 days');
        await waitFor(() => expect(svcGets(sent, 604800)).toHaveLength(expected));
        const active = pending!;
        nowSpy.mockReturnValue(baseNow + (min + 1) * MINUTE);
        click('7d, last 7 days');
        expect(svcGets(sent, 604800)).toHaveLength(expected);
        expect(active.signal?.aborted).toBe(false);
        return active;
      };
      const okReq = await startDeferred(13, 3);
      okReq.resolve(json(200, serviceArrivals(svcUrl(604800), 72400)));
      await waitFor(() => expect(cell1('struct-ingest')).toHaveTextContent('Metrics72.4K'));
      expect(svcGets(sent, 604800)).toHaveLength(3);

      const errReq = await startDeferred(20, 4);
      errReq.resolve(err503('Shared 7d refresh down.'));
      expect(await screen.findByText('Could not load services')).toBeInTheDocument();
      expect(screen.getByText('Shared 7d refresh down.')).toBeInTheDocument();
      ingest7d = 83500;
      click('Try again');
      await waitFor(() => expect(cell1('struct-ingest')).toHaveTextContent('Metrics83.5K'));
      expect(svcGets(sent, 604800)).toHaveLength(5);

      click('4h, last 4 hours');
      expect(await col(/Signals \(last 4h\)/)).toBeVisible();
      expect(svcGets(sent, 14400)).toHaveLength(1);
      expect(cell1('struct-ingest')).toHaveTextContent('Metrics9.6K');

      click('30d, last 30 days');
      expect(await col(/Signals \(last 30d\)/)).toBeVisible();
      const legacy = healthyRow('legacy=logs');
      expect(within(legacy).getByRole('link', { name: 'legacy=logs' })).toHaveAttribute(
        'href',
        '/services/legacy%3Dlogs?range=30d'
      );
      expect(rowValues(legacy)).toEqual(['Logs140', '–', '–', '–']);

      click('1h, last 1 hour');
      await waitFor(() => expect(screen.queryByRole('link', { name: 'legacy=logs' })).toBeNull());
      click('Earlier');
      expect(await col(/Signals \(last 7d\)/)).toBeVisible();
      const info = within(screen.getByRole('region', { name: 'Healthy' })).getByRole('button', {
        name: 'About signal counts',
      });
      fireEvent.focus(info);
      expect(await screen.findByRole('tooltip')).toHaveTextContent(/up to 1 day ahead/);
    } finally {
      nowSpy.mockRestore();
    }
  });

  it('recovers selected-window 503/network failures, deduplicates shared 604800 retries and aborts superseded reads', async () => {
    let mode: '503' | 'network' | 'ok' = '503';
    const sent = stubServer((req) => {
      if (req.url === svcUrl(3600)) {
        if (mode === '503') return err503('Services index unavailable.');
        if (mode === 'network') return Promise.reject(new TypeError('Failed to fetch'));
      }
      return struct(req);
    });
    const { unmount } = renderSignedIn(<ServicesPage />);
    expect(await screen.findByText('Could not load services')).toBeInTheDocument();
    expect(screen.getByText('Services index unavailable.')).toBeInTheDocument();
    expect(svcGets(sent, 3600)).toHaveLength(1);
    mode = 'network';
    click('Try again');
    expect(await screen.findByText('Explore could not run the query. Try again.')).toBeVisible();
    expect(screen.queryByText(/Failed to fetch/)).not.toBeInTheDocument();
    mode = 'ok';
    click('Try again');
    expect(await screen.findByRole('link', { name: 'struct-ingest' })).toBeInTheDocument();
    expect(svcGets(sent, 3600)).toHaveLength(3);
    unmount();

    let sig: AbortSignal | undefined;
    let fail7d = false;
    const sent2 = stubServer((req) => {
      if (req.url === svcUrl(3600) && !sig) {
        sig = req.init.signal ?? undefined;
        return new Promise<Response>((_, reject) =>
          req.init.signal?.addEventListener('abort', () =>
            reject(new DOMException('The operation was aborted.', 'AbortError'))
          )
        );
      }
      if (req.url === svcUrl(604800) && fail7d) return err503('Shared 7d down.');
      return struct(req);
    });
    renderSignedIn(<ServicesPage />);
    await waitFor(() => expect(sig).toBeDefined());
    click('4h, last 4 hours');
    await waitFor(() => expect(sig?.aborted).toBe(true));
    expect(await col(/Signals \(last 4h\)/)).toBeVisible();
    for (const [button, check] of [
      ['7d, last 7 days', () => col(/Signals \(last 7d\)/)],
      [
        'Earlier',
        async () =>
          within(await screen.findByRole('region', { name: 'Healthy' })).getByRole('button', {
            name: 'About signal counts',
          }),
      ],
    ] as const) {
      fail7d = true;
      click(button);
      expect(await screen.findByText('Shared 7d down.')).toBeInTheDocument();
      const before = svcGets(sent2, 604800).length;
      fail7d = false;
      click('Try again');
      expect(await check()).toBeVisible();
      expect(svcGets(sent2, 604800)).toHaveLength(before + 1);
    }
  });

  it('says what the server refused, with Try again', async () => {
    stubServer(({ url }) =>
      url === '/api/telemetry/query'
        ? json(200, { ok: false, errors: ['queries[requests].limit: at most 1000'] })
        : struct({ url, init: {}, body: undefined })
    );
    renderSignedIn(<ServicesPage />);
    expect(await screen.findByText('Could not load services')).toBeInTheDocument();
    expect(screen.getByText('queries[requests].limit: at most 1000')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Try again' })).toBeInTheDocument();
  });

  it("says a read that got no answer failed in Explore's words, not the browser's", async () => {
    stubServer(({ url }) =>
      url === '/api/telemetry/query'
        ? Promise.reject(new TypeError('Failed to fetch'))
        : struct({ url, init: {}, body: undefined })
    );
    renderSignedIn(<ServicesPage />);
    expect(await screen.findByText('Could not load services')).toBeInTheDocument();
    expect(screen.getByText('Explore could not run the query. Try again.')).toBeInTheDocument();
    expect(screen.queryByText(/Failed to fetch/)).not.toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Try again' })).toBeInTheDocument();
  });

  it('says so when no service sent telemetry', async () => {
    stubServer(({ url }) => {
      if (url.startsWith('/api/telemetry/services')) {
        return json(200, { since: '2026-12-22T09:00:00Z', services: [], truncated: false });
      }
      if (url === '/api/telemetry/query') {
        return json(200, { ok: true, result: { rows: [] } });
      }
      return url === '/api/monitors/'
        ? json(200, { monitors: [] })
        : json(200, { firings: [], hasMore: false, limit: 200, offset: 0 });
    });
    renderSignedIn(<ServicesPage />);
    expect(
      await screen.findByText('No services sent telemetry in the last 7 days')
    ).toBeInTheDocument();
  });
});

describe('ServicesPage open firings, a page at a time', () => {
  it('reads on while hasMore is true, keeps a firing that came twice once, and stops when hasMore is false', async () => {
    const monitors = [
      {
        id: 'mon_1',
        name: 'Cart errors',
        enabled: true,
        currentState: 'firing',
        services: ['cart'],
      },
      {
        id: 'mon_2',
        name: 'Checkout latency',
        enabled: true,
        currentState: 'recovering',
        services: ['checkout=blue'],
      },
      {
        id: 'mon_3',
        name: 'Quiet errors',
        enabled: true,
        currentState: 'firing',
        services: ['quiet'],
      },
    ];
    const recovering = {
      ...firing('f2', 'mon_2', 180),
      state: 'recovering',
      recoveringSince: new Date(Date.now() - 120 * MINUTE).toISOString(),
    };
    const sent = stubServer((request) => {
      if (request.url === '/api/monitors/') {
        return json(200, { monitors });
      }
      if (request.url === firingsUrl(0)) {
        return firingsPage(0, [firing('f1', 'mon_1', 38)], true);
      }
      if (request.url === firingsUrl(200)) {
        return firingsPage(200, [firing('f1', 'mon_1', 38), recovering], false);
      }
      return struct(request);
    });
    const { client } = renderSignedIn(<ServicesPage />);

    const cart = await screen.findByRole('article', { name: 'cart' });
    expect(within(cart).getByText('38 min')).toBeInTheDocument();
    const checkout = screen.getByRole('article', { name: 'checkout=blue' });
    expect(within(checkout).getByText('Recovering')).toBeInTheDocument();
    expect(within(checkout).getByText('2 h')).toBeInTheDocument();
    const quiet = screen.getByRole('article', { name: 'quiet' });
    expect(within(quiet).getByText('time unknown')).toBeInTheDocument();

    expect(firingsRead(sent)).toEqual([firingsUrl(0), firingsUrl(200)]);
    const kept = client.getQueryData<OpenFirings>(['services-open-firings']);
    expect(kept?.firings.map(({ id }) => id)).toEqual(['f1', 'f2']);
    expect(kept?.complete).toBe(false);
  });

  it('stops after ten full pages, offsets 0 to 1,800, and says time unknown for a firing it did not read', async () => {
    const sent = stubServer((request) => {
      if (request.url.startsWith(FIRINGS)) {
        const offset = Number(new URL(request.url, 'http://app.test').searchParams.get('offset'));
        const firings = Array.from({ length: 200 }, (_, index) =>
          firing(`f${offset + index}`, 'mon_other', 5)
        );
        return firingsPage(offset, firings, true);
      }
      return struct(request);
    });
    const { client } = renderSignedIn(<ServicesPage />);

    const cart = await screen.findByRole('article', { name: 'cart' });
    expect(within(cart).getByText('Firing')).toBeInTheDocument();
    expect(within(cart).getByText('time unknown')).toBeInTheDocument();
    expect(firingsRead(sent)).toEqual(
      Array.from({ length: 10 }, (_, page) => firingsUrl(page * 200))
    );
    const kept = client.getQueryData<OpenFirings>(['services-open-firings']);
    expect(new Set(kept?.firings.map(({ id }) => id)).size).toBe(2000);
    expect(kept?.complete).toBe(false);
  });

  it('fails the list when a later page fails, and Try again reads every page again from the first', async () => {
    let refuse = true;
    const sent = stubServer((request) => {
      if (request.url === firingsUrl(0)) {
        return firingsPage(0, [firing('f1', 'mon_1', 38)], true);
      }
      if (request.url === firingsUrl(200)) {
        if (refuse) {
          refuse = false;
          return json(503, { detail: { code: 'unavailable', message: 'Try again later.' } });
        }
        return firingsPage(200, [], false);
      }
      return struct(request);
    });
    renderSignedIn(<ServicesPage />);

    expect(await screen.findByText('Could not load services')).toBeInTheDocument();
    expect(screen.getByText('Try again later.')).toBeInTheDocument();
    expect(firingsRead(sent)).toEqual([firingsUrl(0), firingsUrl(200)]);

    fireEvent.click(screen.getByRole('button', { name: 'Try again' }));
    const cart = await screen.findByRole('article', { name: 'cart' });
    expect(within(cart).getByText('38 min')).toBeInTheDocument();
    expect(firingsRead(sent)).toEqual([
      firingsUrl(0),
      firingsUrl(200),
      firingsUrl(0),
      firingsUrl(200),
    ]);
  });
});

describe('ServicesPage error-rate charts', () => {
  it('draws the points the read returns, joining over a gap', async () => {
    stubServer((request) =>
      isTimeSeries(request)
        ? json(200, {
            ok: true,
            result: {
              points: [
                { bucket: bucket(50), group: 'service.name=cart', values: { error_rate: 0 } },
                { bucket: bucket(40), group: 'service.name=cart', values: { error_rate: 1.2 } },
                { bucket: bucket(30), group: 'service.name=cart', values: { error_rate: null } },
                { bucket: bucket(20), group: 'service.name=cart', values: { error_rate: 2.4 } },
              ],
            },
          })
        : struct(request)
    );
    renderSignedIn(<ServicesPage />);

    const chart = await screen.findByRole('img', { name: 'cart error rate' });
    await waitFor(() => expect(drawn(chart)).toHaveLength(3));
    const points = drawn(chart);
    expect(points.map(({ command }) => command)).toEqual(['M', 'L', 'L']);
    expect(points.map(({ x }) => Math.round(x))).toEqual([20, 40, 80]);
    expect(points.map(({ y }) => y)).toEqual([23, 13.4, 3.9]);
    expect(chart.querySelector('path')).toHaveClass('stroke-status');
  });

  it('keeps a tile’s state, monitor and traffic when the charts fail, and Try again draws them', async () => {
    let refuse = true;
    const sent = stubServer((request) => {
      if (!isTimeSeries(request)) {
        return struct(request);
      }
      if (refuse) {
        refuse = false;
        return json(503, { detail: { code: 'unavailable', message: 'Try again later.' } });
      }
      return json(200, {
        ok: true,
        result: {
          points: [
            { bucket: bucket(30), group: 'service.name=cart', values: { error_rate: 1.5 } },
            { bucket: bucket(10), group: 'service.name=cart', values: { error_rate: 3 } },
          ],
        },
      });
    });
    renderSignedIn(<ServicesPage />);

    const tile = await screen.findByRole('article', { name: 'cart' });
    expect(await within(tile).findByText('Could not read the error rate')).toBeInTheDocument();
    const facts = ['Firing', '38 min', 'Cart errors', '3.0 /s · 2.7% · 640 ms'];
    for (const fact of facts) {
      expect(within(tile).getByText(fact)).toBeInTheDocument();
    }
    expect(within(tile).queryByRole('img')).not.toBeInTheDocument();

    fireEvent.click(within(tile).getByRole('button', { name: 'Try again' }));
    const chart = await within(tile).findByRole('img', { name: 'cart error rate' });
    await waitFor(() => expect(drawn(chart)).toHaveLength(2));
    expect(within(tile).queryByText('Could not read the error rate')).not.toBeInTheDocument();
    for (const fact of facts) {
      expect(within(tile).getByText(fact)).toBeInTheDocument();
    }
    expect(screen.queryByText('Could not load services')).not.toBeInTheDocument();
    expect(sent.filter(isTimeSeries)).toHaveLength(2);
  });
});
