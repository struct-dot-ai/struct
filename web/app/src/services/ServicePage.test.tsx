import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, expect, it } from 'vitest';
import { App } from '../App';
import {
  accountServer,
  json,
  signInAs,
  signOutFromMenu,
  stubServer,
  type SentRequest,
} from '../test/server';

afterEach(() => window.history.replaceState(null, '', '/'));

const service = 'checkout & billing';
async function openService() {
  window.history.replaceState(null, '', `/services/${encodeURIComponent(service)}?range=4h`);
  render(<App />);
  await signInAs();
}

function read({ url, body }: SentRequest) {
  if (url === '/api/monitors/')
    return json(200, {
      monitors: [
        {
          id: 'one',
          name: 'High latency',
          enabled: true,
          currentState: 'firing',
          services: [service],
        },
      ],
    });
  if (url.startsWith('/api/monitors/firings?')) return json(200, { firings: [], hasMore: false });
  if (url.startsWith('/api/telemetry/describe?')) {
    const page = new URLSearchParams(url.split('?')[1]).get('page');
    return json(
      200,
      page === '1'
        ? { metrics: [], next_page: 2 }
        : {
            metrics: [{ name: 'k8s.pod.cpu.limit_utilization', type: 'gauge' }],
            discovery_notice: {
              partial: true,
              failed_parts: [{ part: 'labels', reason: 'limit' }],
            },
          }
    );
  }
  if (url.startsWith('/api/telemetry/services')) {
    const seen = (count: number) => ({ lastSeenAt: '2026-12-29T09:00:00Z', count });
    return json(200, {
      since: '2026-12-22T09:00:00Z',
      truncated: false,
      services: [
        { serviceName: 'audit-logger', traces: null, logs: seen(42), metrics: null },
        { serviceName: service, traces: seen(100), logs: null, metrics: null },
        { serviceName: 'struct-ingest', traces: null, logs: null, metrics: seen(4820) },
      ],
    });
  }
  if (url !== '/api/telemetry/query') return json(404, {});
  const { document } = body as { document: { queries: { name: string; groupBy?: string[] }[] } };
  const first = document.queries[0];
  if (first.name === 'first_seen')
    return json(200, {
      ok: true,
      evalTime: new Date().toISOString(),
      result: {
        rows: [
          {
            group: `resource.service.version=2.1|service.name=${service}`,
            values: { first_seen: Date.now() / 1000 - 1800 },
          },
        ],
      },
    });
  if (first.groupBy?.includes('http.route'))
    return json(200, {
      ok: false,
      errors: ["queries[requests].groupBy: unknown field 'http.route' for traces"],
    });
  if (first.name === 'cpu')
    return json(200, {
      ok: true,
      result: { points: [{ bucket: new Date().toISOString(), group: '', values: { cpu: 0.5 } }] },
    });
  return json(200, { ok: true, result: { points: [], rows: [] } });
}

it('keeps the range and service across sign-in and reads the whole detail without unsupported links', async () => {
  const sent = stubServer(accountServer(read).handler);
  await openService();
  expect(await screen.findByRole('heading', { name: service })).toBeInTheDocument();
  expect(await screen.findByText('High latency')).toBeInTheDocument();
  expect(await screen.findByText('No routes in this range')).toBeInTheDocument();
  expect(await screen.findByText('CPU')).toBeInTheDocument();
  expect(screen.getAllByText(/labels \(limit\)/)).toHaveLength(2);
  expect(screen.getByText('2.1')).toBeInTheDocument();
  const detail = within(screen.getByRole('main'));
  expect(detail.getByRole('link', { name: /Services/ })).toHaveAttribute(
    'href',
    '/services?range=4h'
  );
  expect(detail.getByRole('link', { name: 'High latency' })).toHaveAttribute(
    'href',
    '/monitors/one'
  );
  expect(
    sent.filter((r) => r.url.startsWith('/api/telemetry/describe?')).map((r) => r.url)
  ).toEqual(
    [1, 2].map(
      (page) =>
        `/api/telemetry/describe?signal=metrics&service=checkout+%26+billing&page=${page}&pageSize=100`
    )
  );
  const docs = sent
    .filter((r) => r.url === '/api/telemetry/query')
    .map((r) => JSON.stringify(r.body));
  expect(docs.filter((doc) => doc.includes('first_seen'))).toHaveLength(1);
  expect(docs.find((doc) => doc.includes('first_seen'))).toContain(`service.name = '${service}'`);
  expect(docs.some((doc) => doc.includes('d0_p95'))).toBe(true);
  expect(docs.some((doc) => doc.includes('p95_1d'))).toBe(true);
  expect(docs).toHaveLength(7);
  for (const { init, url } of sent) {
    if (!url.startsWith('/api/auth/') && url !== '/api/me')
      expect(init.signal).toBeInstanceOf(AbortSignal);
    expect(init.credentials).toBe('same-origin');
    expect(init.redirect).toBe('error');
    expect(init.cache).toBe('no-store');
  }
  expect(localStorage.length + sessionStorage.length).toBe(0);
});

it('shows a rejected catalog, retries it once for both sections and cancels the next page on sign out', async () => {
  let tries = 0;
  const sent = stubServer(
    accountServer((request) => {
      if (request.url.startsWith('/api/telemetry/describe?')) {
        tries++;
        if (tries === 1) return json(200, { error: 'Catalog unavailable' });
        if (tries === 3)
          return new Promise<Response>((resolve) =>
            request.init.signal?.addEventListener('abort', () =>
              resolve(json(200, { metrics: [], nextPage: 3 }))
            )
          );
      }
      return read(request);
    }).handler
  );
  await openService();
  expect(await screen.findByText('Could not load metrics')).toBeInTheDocument();
  expect(screen.getByText('Could not load saturation')).toBeInTheDocument();
  expect(screen.queryByText('No metrics in the last 24 hours')).not.toBeInTheDocument();
  fireEvent.click(
    within(screen.getByRole('region', { name: 'Metrics it sends' })).getByRole('button', {
      name: 'Try again',
    })
  );
  await waitFor(() => expect(tries).toBe(3));
  const last = sent.filter((r) => r.url.startsWith('/api/telemetry/describe?')).at(-1);
  await signOutFromMenu();
  await waitFor(() => expect(last?.init.signal?.aborted).toBe(true));
  expect(tries).toBe(3);
  expect(screen.getByRole('heading', { name: 'Sign in to Struct' })).toBeInTheDocument();
});

it('includes metrics-only and logs-only services in the service switcher', async () => {
  const sent = stubServer(accountServer(read).handler);
  await openService();
  expect(await screen.findByRole('heading', { name: service })).toBeInTheDocument();

  fireEvent.keyDown(screen.getByRole('button', { name: 'Switch service' }), { key: 'Enter' });
  const menu = await screen.findByRole('menu');
  expect(await within(menu).findByRole('menuitem', { name: 'struct-ingest' })).toBeVisible();
  expect(within(menu).getByRole('menuitem', { name: 'audit-logger' })).toBeVisible();
  expect(sent.map(({ url }) => url)).toContain('/api/telemetry/services?since_seconds=604800');
});
