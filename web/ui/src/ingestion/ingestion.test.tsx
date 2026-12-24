import { QueryClient, QueryClientProvider, useQuery } from '@tanstack/react-query';
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { MemoryRouter } from 'react-router-dom';
import { describe, expect, it, vi } from 'vitest';
import {
  ScrapeContext,
  ScrapeEndpoints,
  type ScrapeEndpoint,
  type ScrapeEndpointList,
  type ScrapeSource,
} from '.';

const endpoint: ScrapeEndpoint = {
  id: 'e1',
  name: 'checkout-api',
  url: 'https://checkout.example.com/metrics',
  preset: 'generic',
  authType: 'none',
  enabled: true,
  lastScrapeAt: null,
  lastSuccessAt: null,
  lastError: null,
  lastSamples: null,
};
const list: ScrapeEndpointList = {
  observabilityEnabled: true,
  scraping: true,
  scrapeIntervalSeconds: 30,
  maxEndpoints: 50,
  endpoints: [endpoint],
};

/** A host of its own: its links, its writes and its words for a failure. */
function source(overrides: Partial<ScrapeSource> = {}): ScrapeSource {
  return {
    useEndpoints: () => useQuery({ queryKey: ['list'], queryFn: () => list }),
    usePresets: () => useQuery({ queryKey: ['presets'], queryFn: () => [] }),
    test: vi.fn(),
    add: vi.fn(),
    setEnabled: vi.fn(async () => ({ ...endpoint, enabled: false })),
    remove: vi.fn(async () => undefined),
    hrefs: {
      list: '/host/settings?tab=ingestion',
      add: '/host/settings/scrape-endpoints/new',
      service: (name) => `/host/services/${name}`,
    },
    failure: (error) => (error as { status?: number; message?: string }) ?? {},
    describe: () => 'The host says no.',
    toast: { success: vi.fn(), error: vi.fn() },
    ...overrides,
  };
}

function show(value: ScrapeSource) {
  render(
    <QueryClientProvider
      client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
    >
      <MemoryRouter>
        <ScrapeContext value={value}>
          <ScrapeEndpoints />
        </ScrapeContext>
      </MemoryRouter>
    </QueryClientProvider>
  );
}

describe('The shared scrape endpoints card', () => {
  it('reads, links and writes through the host it is given', async () => {
    const host = source();
    show(host);
    const card = screen.getByRole('region', { name: 'Scrape endpoints' });
    expect(await within(card).findByRole('link', { name: 'checkout-api' })).toHaveAttribute(
      'href',
      '/host/services/checkout-api'
    );
    expect(within(card).getByRole('link', { name: 'Add endpoint' })).toHaveAttribute(
      'href',
      '/host/settings/scrape-endpoints/new'
    );
    expect(card).toHaveTextContent('Struct scrapes each endpoint every 30 seconds');
    fireEvent.pointerDown(screen.getByRole('button', { name: 'More for checkout-api' }), {
      button: 0,
      ctrlKey: false,
    });
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Turn off' }));
    await waitFor(() =>
      expect(host.toast.success).toHaveBeenCalledWith('Turned off checkout-api.')
    );
    expect(host.setEnabled).toHaveBeenCalledWith('e1', false);
  });

  it('says why a write failed in the host’s words, and drops one that is gone', async () => {
    const host = source({
      remove: vi.fn().mockRejectedValueOnce({ status: 500 }).mockRejectedValueOnce({ status: 404 }),
    });
    show(host);
    const ask = async () => {
      fireEvent.pointerDown(await screen.findByRole('button', { name: 'More for checkout-api' }), {
        button: 0,
        ctrlKey: false,
      });
      fireEvent.click(await screen.findByRole('menuitem', { name: 'Remove' }));
    };
    await ask();
    const dialog = await screen.findByRole('dialog');
    fireEvent.click(within(dialog).getByRole('button', { name: 'Remove endpoint' }));
    expect(
      await within(dialog).findByText('Could not remove checkout-api: The host says no.')
    ).toBeVisible();
    fireEvent.click(within(dialog).getByRole('button', { name: 'Remove endpoint' }));
    await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());
    expect(host.toast.success).not.toHaveBeenCalled();
  });
});
