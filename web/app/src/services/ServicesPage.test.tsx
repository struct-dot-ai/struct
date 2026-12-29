import { fireEvent, screen, waitFor, within } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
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

function arrival(count?: number) {
  return count === undefined ? null : { lastSeenAt: '2026-12-29T09:00:00Z', count };
}

function arrivalRow(
  serviceName: string,
  counts: { traces?: number; logs?: number; metrics?: number }
) {
  return {
    serviceName,
    traces: arrival(counts.traces),
    logs: arrival(counts.logs),
    metrics: arrival(counts.metrics),
  };
}

function serviceArrivals(url: string) {
  const sinceSeconds = Number(
    new URL(url, 'http://app.test').searchParams.get('since_seconds') ?? '604800'
  );
  if (sinceSeconds === 604800) {
    return {
      since: '2026-12-22T09:00:00Z',
      truncated: false,
      services: [
        arrivalRow('audit-logger', { logs: 2500 }),
        arrivalRow('cart', { traces: 9000, logs: 1200 }),
        arrivalRow('checkout=blue', { traces: 45000, metrics: 18000 }),
        arrivalRow('quiet', { metrics: 30 }),
        arrivalRow('struct-ingest', { metrics: 48200 }),
      ],
    };
  }
  const scale = sinceSeconds === 14400 ? 2 : 1;
  return {
    since: '2026-12-29T08:00:00Z',
    truncated: false,
    services: [
      arrivalRow('audit-logger', { logs: 42 * scale }),
      arrivalRow('cart', { traces: 320 * scale, logs: 85 * scale }),
      arrivalRow('checkout=blue', { traces: 1500 * scale, metrics: 600 * scale }),
      arrivalRow('struct-ingest', { metrics: 4820 * scale }),
    ],
  };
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

function serviceGets(sent: SentRequest[], sinceSeconds?: number) {
  return sent.filter(({ url }) =>
    sinceSeconds === undefined
      ? url.startsWith('/api/telemetry/services')
      : url === `/api/telemetry/services?since_seconds=${sinceSeconds}`
  );
}

function healthySignalCell(service: string) {
  const row = within(screen.getByRole('region', { name: 'Healthy' }))
    .getAllByRole('row')
    .find((item) => within(item).queryByRole('link', { name: service }));
  return within(row!).getAllByRole('cell')[1];
}

describe('ServicesPage', () => {
  it('reads services, their traffic and their monitors from the open API', async () => {
    const sent = stubServer(struct);
    renderSignedIn(<ServicesPage />);

    const tile = await screen.findByRole('article', { name: 'cart' });
    expect(within(tile).getByText('Firing')).toBeInTheDocument();
    expect(within(tile).getByText('38 min')).toBeInTheDocument();
    expect(within(tile).getByText('Cart errors')).toBeInTheDocument();
    expect(within(tile).getByText('Traces')).toBeInTheDocument();
    expect(within(tile).getByText('320')).toBeInTheDocument();
    expect(within(tile).getByText('Logs')).toBeInTheDocument();
    expect(within(tile).getByText('85')).toBeInTheDocument();
    expect(within(tile).getByText('last 1h')).toBeInTheDocument();
    expect(within(tile).getByRole('img', { name: 'cart error rate' })).toBeInTheDocument();

    const healthy = screen.getByRole('region', { name: 'Healthy' });
    expect(
      within(healthy)
        .getAllByRole('columnheader')
        .map((cell) => cell.textContent)
    ).toEqual(['Service', 'Signals (last 1h)', 'Requests', 'Errors', 'p95']);
    const rows = within(healthy).getAllByRole('row').slice(1);
    expect(rows.map((row) => within(row).getAllByRole('cell')[0].textContent)).toEqual([
      'checkout=blue',
      'audit-logger',
      'quiet',
      'struct-ingest',
    ]);
    const logsOnlyCells = within(rows[1]).getAllByRole('cell');
    expect(logsOnlyCells[1]).toHaveTextContent('Logs42');
    expect(logsOnlyCells[2]).toHaveTextContent('–');
    expect(logsOnlyCells[3]).toHaveTextContent('–');
    expect(logsOnlyCells[4]).toHaveTextContent('–');

    const metricsOnlyCells = within(rows[3]).getAllByRole('cell');
    expect(metricsOnlyCells[1]).toHaveTextContent('Metrics4.8K');
    expect(metricsOnlyCells[1]).toHaveAttribute('title', 'Metrics: 4,820 (last 1 hour)');
    expect(metricsOnlyCells[2]).toHaveTextContent('–');
    expect(metricsOnlyCells[3]).toHaveTextContent('–');
    expect(metricsOnlyCells[4]).toHaveTextContent('–');

    expect(within(tile).getByRole('link', { name: 'cart' })).toHaveAttribute(
      'href',
      '/services/cart'
    );
    expect([
      ...new Set(
        within(healthy)
          .getAllByRole('link')
          .map((link) => link.getAttribute('href'))
      ),
    ]).toEqual([
      '/services/checkout%3Dblue',
      '/services/audit-logger',
      '/services/quiet',
      '/services/struct-ingest',
    ]);

    const serviceReads = sent.filter(({ url }) => url.startsWith('/api/telemetry/services'));
    expect(serviceReads.map(({ url }) => url).sort()).toEqual([
      '/api/telemetry/services?since_seconds=3600',
      '/api/telemetry/services?since_seconds=604800',
    ]);
    expect(serviceReads.every(({ init }) => (init.method ?? 'GET') === 'GET')).toBe(true);

    const queries = sent.filter(({ url }) => url === '/api/telemetry/query');
    expect(queries.map(({ init }) => init.method)).toEqual(['POST', 'POST']);
    const documents = queries.map(
      ({ body }) => (body as { document: Record<string, unknown> }).document
    );
    expect(documents.map((document) => document.result)).toEqual(['table', 'time_series']);
    expect(JSON.stringify(documents[1])).toContain("service.name = 'cart'");
    expect(sent.find(({ url }) => url.startsWith('/api/monitors/firings?'))?.url).toBe(
      '/api/monitors/firings?open_only=true&limit=200&offset=0'
    );

    fireEvent.change(screen.getByRole('searchbox', { name: 'Search services' }), {
      target: { value: 'zzz' },
    });
    expect(screen.getByText('No services match')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Show all services' }));
    expect(screen.getByRole('article', { name: 'cart' })).toBeInTheDocument();
  });

  it('tracks selected relative ranges, reuses 7d inventory, refreshes stale reselections and falls back on fixed windows', async () => {
    let ingest1h = 4820;
    const sent = stubServer((request) => {
      if (request.url === '/api/telemetry/services?since_seconds=3600') {
        const res = serviceArrivals(request.url);
        res.services[3] = arrivalRow('struct-ingest', { metrics: ingest1h });
        return json(200, res);
      }
      return struct(request);
    });
    const { client } = renderSignedIn(<ServicesPage />);
    client.setDefaultOptions({ queries: { retry: false, staleTime: 5 * 60 * 1000 } });

    const healthy = await screen.findByRole('region', { name: 'Healthy' });
    expect(within(healthy).getByRole('columnheader', { name: 'Signals (last 1h)' })).toBeVisible();

    // Reselecting 1h after the 5-minute freshness window refreshes signal counts alongside traffic.
    ingest1h = 7777;
    const nowSpy = vi.spyOn(Date, 'now').mockReturnValue(Date.now() + 6 * MINUTE);
    const postsBefore = sent.filter(({ url }) => url === '/api/telemetry/query').length;
    fireEvent.click(screen.getByRole('button', { name: '1h, last 1 hour' }));
    await waitFor(() => expect(serviceGets(sent, 3600)).toHaveLength(2));
    expect(sent.filter(({ url }) => url === '/api/telemetry/query').length).toBeGreaterThan(
      postsBefore
    );
    await waitFor(() =>
      expect(healthySignalCell('struct-ingest')).toHaveTextContent('Metrics7.8K')
    );
    nowSpy.mockRestore();

    // Switching to 7d within its freshness window reuses the cached 7d inventory read.
    const readsBefore7d = serviceGets(sent).length;
    fireEvent.click(screen.getByRole('button', { name: '7d, last 7 days' }));
    expect(await screen.findByRole('columnheader', { name: 'Signals (last 7d)' })).toBeVisible();
    expect(healthySignalCell('quiet')).toHaveTextContent('Metrics30');
    expect(serviceGets(sent)).toHaveLength(readsBefore7d);

    // Switching to 4h reads signal counts for 14,400 seconds.
    fireEvent.click(screen.getByRole('button', { name: '4h, last 4 hours' }));
    expect(await screen.findByRole('columnheader', { name: 'Signals (last 4h)' })).toBeVisible();
    expect(serviceGets(sent, 14400)).toHaveLength(1);
    expect(healthySignalCell('struct-ingest')).toHaveTextContent('Metrics9.6K');

    // Stepping to an earlier fixed window falls back to the 7d window and explains why.
    fireEvent.click(screen.getByRole('button', { name: 'Earlier' }));
    expect(await screen.findByRole('columnheader', { name: /Signals \(last 7d\)/ })).toBeVisible();
    expect(screen.getByRole('button', { name: 'About signal counts' })).toBeVisible();
  });

  it('recovers selected-window 503/network failures, deduplicates shared 604800 retries and aborts superseded reads', async () => {
    let mode: '503' | 'network' | 'ok' = '503';
    const sent = stubServer((request) => {
      if (request.url === '/api/telemetry/services?since_seconds=3600') {
        if (mode === '503')
          return json(503, {
            detail: { code: 'unavailable', message: 'Services index unavailable.' },
          });
        if (mode === 'network') return Promise.reject(new TypeError('Failed to fetch'));
      }
      return struct(request);
    });
    const { unmount } = renderSignedIn(<ServicesPage />);

    expect(await screen.findByText('Could not load services')).toBeInTheDocument();
    expect(screen.getByText('Services index unavailable.')).toBeInTheDocument();
    expect(serviceGets(sent, 3600)).toHaveLength(1);

    mode = 'network';
    fireEvent.click(screen.getByRole('button', { name: 'Try again' }));
    expect(
      await screen.findByText('Explore could not run the query. Try again.')
    ).toBeInTheDocument();
    expect(screen.queryByText(/Failed to fetch/)).not.toBeInTheDocument();

    mode = 'ok';
    fireEvent.click(screen.getByRole('button', { name: 'Try again' }));
    expect(await screen.findByRole('link', { name: 'struct-ingest' })).toBeInTheDocument();
    expect(serviceGets(sent, 3600)).toHaveLength(3);
    unmount();

    let deferredSignal: AbortSignal | undefined;
    let fail604800 = false;
    const sent2 = stubServer((request) => {
      if (request.url === '/api/telemetry/services?since_seconds=3600' && !deferredSignal) {
        deferredSignal = request.init.signal ?? undefined;
        return new Promise<Response>((_, reject) => {
          request.init.signal?.addEventListener('abort', () =>
            reject(new DOMException('The operation was aborted.', 'AbortError'))
          );
        });
      }
      if (request.url === '/api/telemetry/services?since_seconds=604800' && fail604800) {
        return json(503, { detail: { code: 'unavailable', message: 'Shared 7d down.' } });
      }
      return struct(request);
    });
    renderSignedIn(<ServicesPage />);
    await waitFor(() => expect(deferredSignal).toBeDefined());
    fireEvent.click(screen.getByRole('button', { name: '4h, last 4 hours' }));
    await waitFor(() => expect(deferredSignal?.aborted).toBe(true));
    expect(await screen.findByRole('columnheader', { name: 'Signals (last 4h)' })).toBeVisible();

    for (const [button, check] of [
      ['7d, last 7 days', () => screen.findByRole('columnheader', { name: 'Signals (last 7d)' })],
      ['Earlier', () => screen.findByRole('button', { name: 'About signal counts' })],
    ] as const) {
      fail604800 = true;
      fireEvent.click(screen.getByRole('button', { name: button }));
      expect(await screen.findByText('Shared 7d down.')).toBeInTheDocument();
      const beforeRetry = serviceGets(sent2, 604800).length;
      fail604800 = false;
      fireEvent.click(screen.getByRole('button', { name: 'Try again' }));
      expect(await check()).toBeVisible();
      expect(serviceGets(sent2, 604800)).toHaveLength(beforeRetry + 1);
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
