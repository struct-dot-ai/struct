import { act, fireEvent, screen, within } from '@testing-library/react';
import { dashboardListFixture } from 'struct-web-ui/fixtures';
import { describe, expect, it } from 'vitest';
import { json, renderSignedIn, stubServer, type SentRequest } from '../test/server';
import { DashboardsPage } from './DashboardsPage';

/** The server's answers by route; the list's own answers come from `list`, in order. */
function server(list: Response[], others: Record<string, Response> = {}) {
  return stubServer(({ url }: SentRequest) => {
    const path = url.split('?')[0];
    if (path === '/api/dashboards') {
      return list.shift() ?? json(500, {});
    }
    return (
      others[path]?.clone() ??
      (path === '/api/dashboard-folders'
        ? json(200, { folders: [{ name: 'Payments', count: 1 }] })
        : path === '/api/dashboard-home'
          ? json(200, { dashboard: null })
          : json(404, {}))
    );
  });
}

const listed = (sent: SentRequest[]) =>
  sent.map(({ url }) => url).filter((url) => url.startsWith('/api/dashboards'));

describe('DashboardsPage', () => {
  it('lists the dashboards the server answers, each opening its own page', async () => {
    const sent = server([json(200, dashboardListFixture)]);
    renderSignedIn(<DashboardsPage />);
    const table = await screen.findByRole('table', { name: 'Dashboards' });
    const rows = within(table).getAllByRole('row').slice(1);
    expect(rows.map((row) => within(row).getAllByRole('cell')[0].textContent)).toEqual([
      'Checkout latency',
      'Ingest health',
      'My scratch',
      'Error budget',
    ]);
    expect(within(table).getByRole('link', { name: 'Checkout latency' })).toHaveAttribute(
      'href',
      '/dashboards/checkout-latency'
    );
    expect(listed(sent)).toEqual(['/api/dashboards?limit=25']);
    expect(sent.map(({ url }) => url)).toContain('/api/dashboard-folders');
    expect(sent.map(({ url }) => url)).toContain('/api/dashboard-home');
  });

  it('lists them for a key that may not read the folders or the home', async () => {
    server([json(200, dashboardListFixture)], {
      '/api/dashboard-folders': json(403, { detail: { message: 'Administrators only.' } }),
      '/api/dashboard-home': json(403, { detail: { message: 'Administrators only.' } }),
    });
    renderSignedIn(<DashboardsPage />);
    expect(await screen.findByRole('table', { name: 'Dashboards' })).toBeInTheDocument();
    expect(screen.getByText('My scratch')).toBeInTheDocument();
  });

  it.each([401, 403, 503])(
    'says it could not load the dashboards (%d), and reads them again on Try again',
    async (status) => {
      const [first] = dashboardListFixture.dashboards;
      const sent = server([
        json(status, { detail: { message: 'List unavailable.' } }),
        json(200, { dashboards: [first], nextCursor: null }),
      ]);
      renderSignedIn(<DashboardsPage />);
      expect(await screen.findByText('Could not load dashboards')).toBeInTheDocument();
      expect(screen.queryByRole('table')).not.toBeInTheDocument();

      fireEvent.click(screen.getByRole('button', { name: 'Try again' }));
      expect(await screen.findByText(first.title)).toBeInTheDocument();
      expect(listed(sent)).toEqual(Array(2).fill('/api/dashboards?limit=25'));
    }
  );

  it('keeps the rows read when a refresh fails', async () => {
    server([
      json(200, dashboardListFixture),
      json(503, { detail: { message: 'List unavailable.' } }),
    ]);
    const { client } = renderSignedIn(<DashboardsPage />);
    expect(await screen.findByText('My scratch')).toBeInTheDocument();
    await act(() => client.refetchQueries({ type: 'active' }));
    expect(screen.getByText('My scratch')).toBeInTheDocument();
    expect(screen.queryByText('Could not load dashboards')).not.toBeInTheDocument();
  });
});
