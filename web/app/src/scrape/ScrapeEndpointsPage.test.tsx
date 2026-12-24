import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { MemoryRouter, Route, Routes, useLocation } from 'react-router-dom';
import { describe, expect, it, vi } from 'vitest';
import { SessionContext } from '../session';
import { AddScrapeEndpointPage, SettingsPage } from '../settings/SettingsPage';
import { json, ME, stubServer, type SentRequest } from '../test/server';

const recent = new Date(Date.now() - 30_000).toISOString();
const endpoints = [
  {
    id: 'e1',
    name: 'checkout-api',
    url: 'https://checkout.example.com/metrics',
    preset: 'generic',
    authType: 'none',
    enabled: true,
    lastScrapeAt: recent,
    lastSuccessAt: recent,
    lastError: null,
    lastSamples: 1204,
  },
  {
    id: 'e2',
    name: 'queue-exporter',
    url: 'https://queue.example.com/metrics',
    preset: 'generic',
    authType: 'bearer',
    enabled: false,
    lastScrapeAt: null,
    lastSuccessAt: null,
    lastError: null,
    lastSamples: null,
  },
];
const presets = [
  {
    key: 'temporal_cloud',
    label: 'Temporal Cloud',
    auth: 'bearer',
    url: 'https://metrics.temporal.io/v1/metrics',
    parameters: [],
    username: null,
    secret: 'An API key of a service account with the Metrics Read-Only role',
    docs: 'https://docs.temporal.io/cloud/metrics/openmetrics',
  },
  {
    key: 'generic',
    label: 'Any Prometheus endpoint',
    auth: null,
    url: null,
    parameters: [],
    username: null,
    secret: 'Basic or bearer credentials, or none',
    docs: 'https://prometheus.io/docs/instrumenting/exposition_formats/',
  },
];
const tested = {
  ok: true,
  error: null,
  name: 'orders-api',
  url: 'http://10.0.0.9:9100/metrics',
  durationSeconds: 0.05,
  samples: 42,
  metricCount: 2,
  metrics: [
    { name: 'http_requests_total', type: 'counter', samples: 40 },
    { name: 'process_start_time_seconds', type: 'gauge', samples: 2 },
  ],
  notAlertable: [],
};

function answer(request: SentRequest) {
  const { pathname } = new URL(request.url, 'https://example.test');
  const method = request.init.method ?? 'GET';
  if (pathname === '/api/metric-scrape-endpoints' && method === 'GET') {
    return json(200, {
      observabilityEnabled: true,
      scraping: true,
      scrapeIntervalSeconds: 60,
      maxEndpoints: 50,
      endpoints,
    });
  }
  if (pathname === '/api/metric-scrape-endpoints/presets') return json(200, { presets });
  if (pathname === '/api/metric-scrape-endpoints/test') return json(200, tested);
  if (pathname === '/api/metric-scrape-endpoints' && method === 'POST') {
    return json(201, { ...endpoints[0], id: 'e3', name: 'orders-api', url: tested.url });
  }
  if (pathname === '/api/metric-scrape-endpoints/e2' && method === 'PATCH') {
    return json(200, { ...endpoints[1], enabled: true });
  }
  if (pathname === '/api/metric-scrape-endpoints/e1' && method === 'DELETE') {
    return new Response(null, { status: 204 });
  }
  return json(404, {});
}

function Location() {
  const location = useLocation();
  return <output>{`${location.pathname}${location.search}`}</output>;
}

function visit(path: string, me = ME) {
  render(
    <SessionContext
      value={{
        csrf: 'csrf-sample',
        me,
        signOut: vi.fn(),
        signal: new AbortController().signal,
      }}
    >
      <QueryClientProvider
        client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
      >
        <MemoryRouter initialEntries={[path]}>
          <Routes>
            <Route path="/settings" element={<SettingsPage />} />
            <Route path="/settings/scrape-endpoints/new" element={<AddScrapeEndpointPage />} />
          </Routes>
          <Location />
        </MemoryRouter>
      </QueryClientProvider>
    </SessionContext>
  );
}

function openMenu(name: string) {
  fireEvent.pointerDown(screen.getByRole('button', { name: `More for ${name}` }), {
    button: 0,
    ctrlKey: false,
  });
}

describe('Scrape endpoints', () => {
  it('are a card of Settings’ Ingestion tab, the tab a bare Settings link opens', async () => {
    stubServer(answer);
    visit('/settings');
    expect(screen.getByRole('tab', { name: 'Ingestion' })).toHaveAttribute('aria-selected', 'true');
    const card = screen.getByRole('region', { name: 'Scrape endpoints' });
    expect(await within(card).findByRole('table', { name: 'Endpoints' })).toBeInTheDocument();
    expect(within(card).getByRole('link', { name: 'Add endpoint' })).toHaveAttribute(
      'href',
      '/settings/scrape-endpoints/new'
    );
  });

  it('are not offered to a role other than admin, and nothing is read for them', () => {
    const sent = stubServer(answer);
    visit('/settings?tab=ingestion', { ...ME, permission: 'configure' });
    expect(screen.getByText('Only an admin can manage ingestion.')).toBeInTheDocument();
    expect(screen.queryByRole('tab')).not.toBeInTheDocument();
    cleanup();
    visit('/settings/scrape-endpoints/new', { ...ME, permission: 'member' });
    expect(screen.getByText('Only an admin can manage ingestion.')).toBeInTheDocument();
    expect(screen.queryByRole('textbox', { name: 'URL' })).not.toBeInTheDocument();
    expect(sent).toEqual([]);
  });

  it('lists each endpoint with its last scrape and links it to its service', async () => {
    stubServer(answer);
    visit('/settings?tab=ingestion');
    const table = await screen.findByRole('table', { name: 'Endpoints' });
    const rows = within(table).getAllByRole('row').slice(1);
    expect(within(rows[0]).getByRole('link', { name: 'checkout-api' })).toHaveAttribute(
      'href',
      '/services/checkout-api'
    );
    expect(within(rows[0]).getByText('1,204 samples')).toBeInTheDocument();
    expect(within(rows[0]).getByText('Just now')).toBeInTheDocument();
    expect(within(rows[1]).getByText('Off')).toBeInTheDocument();
    expect(within(rows[1]).getByText('Never')).toBeInTheDocument();
  });

  it('turns an endpoint on, and removes one after asking', async () => {
    const sent = stubServer(answer);
    visit('/settings?tab=ingestion');
    await screen.findByRole('table', { name: 'Endpoints' });
    openMenu('queue-exporter');
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Turn on' }));
    await waitFor(() =>
      expect(
        sent.find(({ url, init }) => url.endsWith('/e2') && init.method === 'PATCH')?.body
      ).toEqual({ enabled: true })
    );
    openMenu('checkout-api');
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Remove' }));
    const dialog = await screen.findByRole('dialog');
    fireEvent.click(within(dialog).getByRole('button', { name: 'Remove endpoint' }));
    await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());
    expect(sent.some(({ url, init }) => url.endsWith('/e1') && init.method === 'DELETE')).toBe(
      true
    );
  });

  it('tests an endpoint before adding it, and adds only what passed', async () => {
    const sent = stubServer(answer);
    visit('/settings/scrape-endpoints/new');
    fireEvent.change(await screen.findByRole('textbox', { name: 'URL' }), {
      target: { value: 'http://10.0.0.9:9100/metrics' },
    });
    fireEvent.change(screen.getByRole('textbox', { name: 'Name' }), {
      target: { value: 'orders-api' },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Test' }));
    expect(await screen.findByText('Read 42 samples of 2 metrics in 0.05 s.')).toBeVisible();
    expect(screen.getByText('http_requests_total')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Add endpoint' }));
    await waitFor(() => expect(screen.getByText('/settings?tab=ingestion')).toBeInTheDocument());
    const posts = sent.filter(({ init }) => init.method === 'POST').map(({ url }) => url);
    expect(posts).toEqual(['/api/metric-scrape-endpoints/test', '/api/metric-scrape-endpoints']);
    for (const { init } of sent.filter(({ init }) => init.method === 'POST')) {
      expect(new Headers(init.headers).get('x-struct-csrf')).toBe('csrf-sample');
    }
    expect(sent.find(({ url }) => url === '/api/metric-scrape-endpoints/test')?.body).toEqual({
      preset: 'generic',
      name: 'orders-api',
      url: 'http://10.0.0.9:9100/metrics',
      auth: { type: 'none' },
    });
  });

  it('does not add an endpoint whose test scrape failed', async () => {
    const sent = stubServer((request) =>
      request.url.endsWith('/test')
        ? json(200, { ...tested, ok: false, error: 'The endpoint answered 401.' })
        : answer(request)
    );
    visit('/settings/scrape-endpoints/new');
    fireEvent.change(await screen.findByRole('textbox', { name: 'URL' }), {
      target: { value: 'https://orders.example.com/metrics' },
    });
    fireEvent.change(screen.getByRole('textbox', { name: 'Name' }), {
      target: { value: 'orders-api' },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Add endpoint' }));
    expect(await screen.findByText('The endpoint answered 401.')).toBeVisible();
    expect(
      sent.some(({ url, init }) => url === '/api/metric-scrape-endpoints' && init.method === 'POST')
    ).toBe(false);
  });
});
