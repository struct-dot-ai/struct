import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { MemoryRouter, Route, Routes, useLocation } from 'react-router-dom';
import { describe, expect, it, vi } from 'vitest';
import { readExploreLink } from 'struct-web-ui/explore';
import { SessionContext } from '../session';
import { json, ME, stubServer, type SentRequest } from '../test/server';
import { MonitorPage, MonitorsPage } from './Monitors';

vi.mock('../services/RangeChart', () => ({ Plot: () => <div data-testid="plot" /> }));

const monitor = {
  id: 'm1',
  name: 'Checkout latency',
  kind: 'metrics',
  severity: 'warning',
  currentState: 'inactive',
  cadenceSeconds: 60,
  evaluationWindowSeconds: 300,
  sourceType: 'template',
  sourceConfig: {},
  threshold: { comparator: 'gt', value: 3 },
  enabled: true,
  cardSummary: 'Response time above 3 s',
  reviewReasons: [{ code: 'fired_often', count: 30 }],
};
const firing = {
  id: 'f1',
  monitorId: monitor.id,
  monitorName: monitor.name,
  state: 'firing',
  startedAt: new Date(Date.now() - 15 * 60_000).toISOString(),
  fingerprint: 'group-a',
  severity: 'warning',
};

function answer({ url }: SentRequest) {
  const { pathname, searchParams } = new URL(url, 'https://example.test');
  switch (pathname) {
    case '/api/monitors/':
      return json(200, { monitors: [monitor] });
    case '/api/monitors/m1':
      return json(200, monitor);
    case '/api/monitors/m1/timeseries':
      return json(200, {
        buckets: [{ at: firing.startedAt, value: 4 }],
        bucketSeconds: 60,
        cadenceSeconds: 60,
        windowSeconds: 14_400,
        firings: [firing],
      });
    case '/api/monitors/firings':
      return json(200, {
        firings:
          !searchParams.has('state') || searchParams.getAll('state').includes('firing')
            ? [firing]
            : [],
        hasMore: false,
      });
    case '/api/monitors/firings/summary':
      return json(200, { total: 1, open: 1, buckets: [], bucketSeconds: 3600 });
    case '/api/monitors/m1/firings/f1':
      return json(200, { firing, sends: [], alsoFiring: [], earlierFirings: [] });
    default:
      return json(404, {});
  }
}

function Location() {
  const location = useLocation();
  return <output>{location.pathname + location.search}</output>;
}

function visit(path: string, permission: 'member' | 'admin' = 'member') {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const controller = new AbortController();
  const view = render(
    <SessionContext
      value={{
        csrf: 'sample',
        me: { ...ME, permission },
        signOut: vi.fn(),
        signal: controller.signal,
      }}
    >
      <QueryClientProvider client={client}>
        <MemoryRouter initialEntries={[path]}>
          <Routes>
            <Route path="/monitors" element={<MonitorsPage />} />
            <Route path="/monitors/:monitorId" element={<MonitorPage />} />
          </Routes>
          <Location />
        </MemoryRouter>
      </QueryClientProvider>
    </SessionContext>
  );
  return { client, controller, view };
}

describe('Monitors', () => {
  it('uses the shared filters, monitor chart, history and side panel without unavailable actions', async () => {
    const sent = stubServer(answer);
    visit('/monitors?q=missing');
    fireEvent.click(await screen.findByRole('button', { name: 'Clear filters' }));
    expect(screen.getAllByRole('tab').map((tab) => tab.textContent)).toEqual([
      'Monitors',
      'SLOs',
      'Synthetics',
      'Firings',
    ]);
    expect(screen.queryByText('New monitor')).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: /Needs review/ }));
    expect(screen.getByText('Fired 30 times in 7 days')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('link', { name: monitor.name }));
    expect(await screen.findByText(monitor.cardSummary)).toBeInTheDocument();
    expect(await screen.findByTestId('plot')).toBeInTheDocument();
    fireEvent.click(await screen.findByRole('button', { name: /Firing, started/ }));
    expect(await screen.findByText('What was sent')).toBeInTheDocument();
    expect(screen.getByText('/monitors/m1?firing=f1')).toBeInTheDocument();
    expect(
      screen.queryByText(/^(Resolve|Re-send|Edit|Silence|Open groups|Open in Explore)$/)
    ).not.toBeInTheDocument();
    expect(
      sent.every(
        ({ url, init }) => url.startsWith('/api/monitors/') && init.method === 'GET' && init.signal
      )
    ).toBe(true);
    expect(sent.some(({ url }) => url === '/api/monitors/?include_review_reasons=true')).toBe(true);
    const params = sent.map(({ url }) => new URL(url, 'https://example.test').searchParams);
    expect(
      params.some((p) => p.getAll('state').join() === 'no_data,evaluation_error,unhealthy')
    ).toBe(true);
    expect(
      params.some(
        (p) =>
          p.get('monitor_id') === 'm1' &&
          p.get('open_only') === 'true' &&
          p.get('alerts_only') === 'true'
      )
    ).toBe(true);
  });

  it('opens a condition monitor’s rule in Explore over the page’s window', async () => {
    const condition = {
      version: 'struct-condition/1',
      kind: 'monitor',
      queries: [
        { name: 'A', signal: 'logs', filter: "service.name = 'cart'", aggregation: 'count()' },
      ],
      window: '5m',
      cadence: '1m',
      detect: { kind: 'threshold', on: 'A', op: '>', value: 3 },
    };
    const ruled = {
      ...monitor,
      sourceType: 'condition',
      sourceConfig: { condition, preset: null },
    };
    stubServer((request) =>
      request.url.startsWith('/api/monitors/m1?') || request.url === '/api/monitors/m1'
        ? json(200, ruled)
        : answer(request)
    );
    visit('/monitors/m1');
    const link = await screen.findByRole('link', { name: 'Open in Explore' });
    const href = new URL(link.getAttribute('href') ?? '', 'https://example.test');
    expect(href.pathname).toBe('/explore');
    const opened = readExploreLink(href.searchParams);
    expect(JSON.parse(opened.text)).toMatchObject({
      kind: 'query',
      result: 'time_series',
      step: '5m',
      queries: condition.queries,
      output: 'A',
    });
  });

  it('uses identical filters and repeated states for firing rows and the count, and opens a firing in place', async () => {
    const sent = stubServer(answer);
    visit('/monitors?tab=firings&severity=warning&q=cart');
    expect(await screen.findByText('1 firing, 1 still open')).toBeInTheDocument();
    fireEvent.click(await screen.findByRole('button', { name: monitor.name }));
    expect(await screen.findByText('Nothing sent.')).toBeInTheDocument();
    expect(screen.getByText(/firing=m1%3Af1/)).toBeInTheDocument();
    const reads = sent.filter(({ url }) => url.startsWith('/api/monitors/firings'));
    expect(reads).toHaveLength(2);
    for (const { url } of reads) {
      const { searchParams } = new URL(url, 'https://example.test');
      expect(searchParams.getAll('state')).toEqual(['firing', 'resolved', 'expired']);
      expect(searchParams.get('severity')).toBe('warning');
      expect(searchParams.get('q')).toBe('cart');
      expect(searchParams.get('include_deleted')).toBe('true');
      expect(searchParams.get('alerts_only')).toBe('true');
    }
  });

  it('asks before turning off and refreshes both service caches after the confirmed write', async () => {
    const sent = stubServer((req) =>
      req.init.method === 'PUT' ? json(200, { ...monitor, enabled: false }) : answer(req)
    );
    const { client, controller } = visit('/monitors', 'admin');
    client.setQueryData(['services-monitors'], {});
    client.setQueryData(['services-open-firings'], {});
    fireEvent.keyDown(await screen.findByRole('button', { name: `More for ${monitor.name}` }), {
      key: 'Enter',
    });
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Turn off' }));
    const dialog = await screen.findByRole('dialog', { name: 'Turn off this monitor' });
    expect(sent.every(({ init }) => init.method === 'GET')).toBe(true);
    fireEvent.click(within(dialog).getByRole('button', { name: 'Turn off' }));
    await waitFor(() =>
      expect(client.getQueryState(['services-monitors'])?.isInvalidated).toBe(true)
    );
    expect(client.getQueryState(['services-open-firings'])?.isInvalidated).toBe(true);
    const writes = sent.filter(({ init }) => init.method !== 'GET');
    expect(writes).toHaveLength(1);
    expect(writes[0].body).toEqual({ enabled: false });
    expect(writes[0].url).toBe('/api/monitors/m1');
    expect(writes[0].init.method).toBe('PUT');
    expect(writes[0].init.signal).toBe(controller.signal);
  });

  it('offers only Copy link on rows without permission to make changes', async () => {
    const sent = stubServer(answer);
    visit('/monitors');
    fireEvent.keyDown(await screen.findByRole('button', { name: `More for ${monitor.name}` }), {
      key: 'Enter',
    });
    expect(await screen.findByRole('menuitem', { name: 'Copy link' })).toBeInTheDocument();
    expect(screen.getAllByRole('menuitem')).toHaveLength(1);
    expect(screen.queryByRole('checkbox')).not.toBeInTheDocument();
    expect(sent.every(({ init }) => init.method === 'GET')).toBe(true);
  });

  it('submits the shared silence form and ends the silence without submitting a second body', async () => {
    let until: string | null = null;
    const sent = stubServer((req) => {
      if (req.url === '/api/monitors/m1/silence') {
        if (req.init.method === 'POST') {
          until = (req.body as { silencedUntil: string }).silencedUntil;
          return json(200, { id: 's1', monitorId: monitor.id, silencedUntil: until });
        }
        until = null;
        return json(200, { unsilenced: true });
      }
      if (req.url === '/api/monitors/m1') return json(200, { ...monitor, silencedUntil: until });
      return answer(req);
    });
    const { controller } = visit('/monitors/m1', 'admin');
    fireEvent.click(await screen.findByRole('button', { name: 'Silence' }));
    const form = await screen.findByRole('dialog', { name: 'Silence this monitor' });
    fireEvent.click(within(form).getByRole('radio', { name: 'Silence for 4 hours' }));
    fireEvent.change(within(form).getByRole('textbox', { name: 'Reason' }), {
      target: { value: '  Testing a change  ' },
    });
    const start = Date.now();
    fireEvent.click(within(form).getByRole('button', { name: 'Silence' }));
    fireEvent.click(await screen.findByRole('button', { name: 'End silence' }));
    expect(await screen.findByRole('button', { name: 'Silence' })).toBeInTheDocument();
    const writes = sent.filter(({ init }) => init.method !== 'GET');
    expect(writes.map(({ init }) => init.method)).toEqual(['POST', 'DELETE']);
    expect(writes.every(({ init }) => init.signal === controller.signal)).toBe(true);
    expect(writes[0].body).toEqual({
      silencedUntil: expect.any(String),
      reason: 'Testing a change',
    });
    const submittedAt =
      Date.parse((writes[0].body as { silencedUntil: string }).silencedUntil) - 14_400_000;
    expect(submittedAt).toBeGreaterThanOrEqual(start);
    expect(submittedAt).toBeLessThanOrEqual(Date.now());
    expect(writes[1].body).toBeUndefined();
  });

  it('cancels in-flight firing pages when the cache is cleared', async () => {
    const sent = stubServer((req) => {
      if (!req.url.includes('/firings?')) return answer(req);
      if (req.url.includes('offset=0')) return json(200, { firings: [firing], hasMore: true });
      return new Promise<Response>((_, reject) => {
        req.init.signal?.addEventListener('abort', () => reject(new Error('cancelled')));
      });
    });
    const { client, view } = visit('/monitors');
    await waitFor(() => expect(sent.some(({ url }) => url.endsWith('offset=200'))).toBe(true));
    client.clear();
    view.unmount();
    expect(sent.find(({ url }) => url.endsWith('offset=200'))?.init.signal?.aborted).toBe(true);
    expect(client.getQueryCache().getAll()).toHaveLength(0);
  });

  it('shows a missing monitor without a retry or any history reads', async () => {
    const sent = stubServer(answer);
    visit('/monitors/missing');
    expect(await screen.findByText('This monitor is not there any more')).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'Try again' })).not.toBeInTheDocument();
    expect(sent.map(({ url }) => url)).toEqual(['/api/monitors/missing']);
  });

  it('keeps server failures distinct from an empty list and retries only on request', async () => {
    let attempts = 0;
    stubServer((req) => {
      if (!req.url.startsWith('/api/monitors/?')) return answer(req);
      return ++attempts === 1 ? json(403, { detail: 'Unavailable' }) : json(200, { monitors: [] });
    });
    visit('/monitors');
    expect(await screen.findByText('Could not load monitors')).toBeInTheDocument();
    expect(screen.getByText('Your role does not allow this.')).toBeInTheDocument();
    expect(attempts).toBe(1);
    fireEvent.click(screen.getByRole('button', { name: 'Try again' }));
    expect(await screen.findByText('No monitors')).toBeInTheDocument();
    expect(attempts).toBe(2);
  });
});
