import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { MemoryRouter, Route, Routes, useLocation } from 'react-router-dom';
import { describe, expect, it, vi } from 'vitest';
import { SessionContext } from '../session';
import { json, ME, stubServer, type SentRequest } from '../test/server';
import { MonitorsPage } from '../monitors/Monitors';
import { SloFormPage, SloPage } from '.';

vi.mock('../services/RangeChart', () => ({ Plot: () => <div data-testid="plot" /> }));

const alert = (kind: 'fast' | 'slow') => ({
  kind,
  monitorId: `s1-${kind}`,
  name: `SLO Checkout availability: ${kind} burn`,
  severity: kind === 'fast' ? 'critical' : 'warning',
  burnRate: kind === 'fast' ? 14.4 : 6,
  budgetPercent: kind === 'fast' ? 2 : 5,
  longWindowSeconds: kind === 'fast' ? 3600 : 21600,
  shortWindowSeconds: kind === 'fast' ? 300 : 1800,
  cadenceSeconds: 300,
  enabled: true,
  state: 'inactive',
  silencedUntil: null,
});

const slo = {
  id: 's1',
  name: 'Checkout availability',
  service: 'checkout',
  filter: null,
  indicator: 'availability',
  latencyThresholdMs: null,
  targetPercent: 99.5,
  windowDays: 30,
  enabled: true,
  notificationGroupIds: ['g1'],
  noDataBehavior: 'alert',
  noDataThresholdSeconds: 600,
  alerts: [alert('fast'), alert('slow')],
  budget: {
    asOf: '2026-12-08T12:00:00Z',
    windowStart: '2026-11-08T12:00:00Z',
    total: 86400,
    bad: 86,
    allowedBad: 432,
    attainedPercent: 99.9,
    budgetLeftPercent: 80,
    burn1h: 0.2,
    burn6h: 0.2,
    exhaustedInSeconds: null,
    error: null,
  },
};
const detail = {
  ...slo,
  firstCountedAt: '2026-10-01T00:00:00Z',
  budgetSeries: [],
  burnSeries: [],
  usedBy: [],
  firings: [],
};

function answer({ url, init }: SentRequest) {
  const { pathname } = new URL(url, 'https://example.test');
  const method = init.method ?? 'GET';
  switch (`${method} ${pathname}`) {
    case 'GET /api/slos':
      return json(200, { slos: [slo] });
    case 'GET /api/slos/s1':
      return json(200, detail);
    case 'PATCH /api/slos/s1':
      return json(200, slo);
    case 'GET /api/monitors/':
      return json(200, { monitors: [] });
    case 'GET /api/monitors/firings':
      return json(200, { firings: [], hasMore: false });
    case 'GET /api/notification-groups/':
      return json(200, { groups: [{ id: 'g1', name: 'Checkout on-call' }] });
    case 'GET /api/telemetry/services':
      return json(200, {
        since: '2026-12-01T00:00:00Z',
        services: [{ serviceName: 'checkout', traces: { lastSeen: '2026-12-08T12:00:00Z' } }],
        truncated: false,
      });
    case 'POST /api/slos/preview':
      return new Promise<Response>(() => undefined);
    default:
      return json(404, {});
  }
}

function Location() {
  const location = useLocation();
  return <output>{location.pathname + location.search}</output>;
}

function visit(path: string, permission: 'member' | 'admin') {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <SessionContext
      value={{
        csrf: 'sample',
        me: { ...ME, permission },
        signOut: vi.fn(),
        signal: new AbortController().signal,
      }}
    >
      <QueryClientProvider client={client}>
        <MemoryRouter initialEntries={[path]}>
          <Routes>
            <Route path="/monitors" element={<MonitorsPage />} />
            <Route path="/monitors/slos/new" element={<SloFormPage />} />
            <Route path="/monitors/slos/:sloId/edit" element={<SloFormPage />} />
            <Route path="/monitors/slos/:sloId" element={<SloPage />} />
          </Routes>
          <Location />
        </MemoryRouter>
      </QueryClientProvider>
    </SessionContext>
  );
}

const paths = (sent: SentRequest[]) =>
  sent.map(
    ({ url, init }) => `${init.method ?? 'GET'} ${new URL(url, 'https://example.test').pathname}`
  );

describe('SLOs', () => {
  it('lists the SLOs in the Monitors tabs and opens one, read only for a member', async () => {
    const sent = stubServer(answer);
    visit('/monitors?tab=slos', 'member');
    const link = await screen.findByRole('link', { name: slo.name });
    expect(screen.getAllByRole('tab').map((tab) => tab.textContent)).toEqual([
      'Monitors',
      'SLOs',
      'Synthetics',
      'Firings',
    ]);
    expect(screen.queryByRole('link', { name: 'New SLO' })).not.toBeInTheDocument();
    expect(screen.queryByRole('button', { name: `More for ${slo.name}` })).not.toBeInTheDocument();

    fireEvent.click(link);
    expect(await screen.findByRole('heading', { name: slo.name })).toBeInTheDocument();
    expect(screen.getByRole('status')).toHaveTextContent('/monitors/slos/s1');
    expect(
      within(screen.getByRole('group', { name: 'Sends to' })).getByText('1 group')
    ).toBeInTheDocument();
    expect(screen.queryByRole('link', { name: 'Edit' })).not.toBeInTheDocument();
    expect(paths(sent)).toContain('GET /api/slos/s1');
    expect(paths(sent)).not.toContain('GET /api/notification-groups/');
    for (const request of sent) {
      expect(new Headers(request.init.headers).get('Authorization')).toBeNull();
      expect(request.init.credentials).toBe('same-origin');
    }
  });

  it("saves an admin's change with PATCH and goes to the SLO", async () => {
    const sent = stubServer(answer);
    visit('/monitors/slos/s1/edit', 'admin');
    const target = await screen.findByLabelText('Target');
    fireEvent.change(target, { target: { value: '99.9' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save changes' }));
    await waitFor(() =>
      expect(screen.getByRole('status')).toHaveTextContent(/^\/monitors\/slos\/s1$/)
    );
    const patch = sent.find(({ init }) => init.method === 'PATCH');
    expect(patch?.url).toBe('/api/slos/s1');
    expect(patch?.body).toEqual({ targetPercent: 99.9 });
    expect(new Headers(patch?.init.headers).get('x-struct-csrf')).toBe('sample');
  });
});
