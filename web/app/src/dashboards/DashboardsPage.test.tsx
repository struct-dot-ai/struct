import { act, fireEvent, screen, within } from '@testing-library/react';
import { dashboardListFixture } from 'struct-web-ui/fixtures';
import { describe, expect, it } from 'vitest';
import { json, renderSignedIn, stubServer } from '../test/server';
import { DashboardsPage } from './DashboardsPage';

describe('DashboardsPage', () => {
  it('says so when the server has not built the dashboards list', async () => {
    const sent = stubServer(() =>
      json(501, {
        detail: {
          code: 'not_built_yet',
          message: 'This route is not built yet: GET /api/dashboards.',
        },
      })
    );
    renderSignedIn(<DashboardsPage />);
    expect(await screen.findByText('This server does not list dashboards yet')).toBeInTheDocument();
    expect(
      screen.getByText('This route is not built yet: GET /api/dashboards.')
    ).toBeInTheDocument();
    expect(sent.map(({ url }) => url)).toEqual(['/api/dashboards?limit=25']);
    expect(screen.queryByRole('table')).not.toBeInTheDocument();
  });

  it('lists the dashboards a server answers, with no page to open them yet', async () => {
    stubServer(() => json(200, dashboardListFixture));
    renderSignedIn(<DashboardsPage />);
    const table = await screen.findByRole('table', { name: 'Dashboards' });
    const rows = within(table).getAllByRole('row').slice(1);
    expect(rows.map((row) => within(row).getAllByRole('cell')[0].textContent)).toEqual([
      'Checkout latency',
      'Ingest health',
      'My scratch',
      'Error budget',
    ]);
    expect(within(rows[2]).getByText('You')).toBeInTheDocument();
    expect(screen.queryAllByRole('link')).toHaveLength(0);
  });

  it.each([401, 403, 503])(
    'hides previous rows when the whole list fails to refresh (%d)',
    async (status) => {
      const [first] = dashboardListFixture.dashboards;
      const answers = [
        json(200, dashboardListFixture),
        json(status, { detail: { message: 'List unavailable.' } }),
        json(200, { dashboards: [first] }),
      ];
      const sent = stubServer(() => answers.shift() ?? json(500, {}));
      const { client } = renderSignedIn(<DashboardsPage />);
      expect(await screen.findByText('My scratch')).toBeInTheDocument();

      await act(() => client.refetchQueries({ type: 'active' }));
      expect(await screen.findByText('Could not load dashboards')).toBeInTheDocument();
      expect(screen.queryByRole('table')).not.toBeInTheDocument();
      expect(screen.queryByText('My scratch')).not.toBeInTheDocument();

      fireEvent.click(screen.getByRole('button', { name: 'Try again' }));
      expect(await screen.findByText(first.title)).toBeInTheDocument();
      expect(screen.queryByText('My scratch')).not.toBeInTheDocument();
      expect(sent.map(({ url }) => url)).toEqual(Array(3).fill('/api/dashboards?limit=25'));
    }
  );

  it('stops showing rows and offers no retry when a later page answers 501', async () => {
    const answers = [
      json(200, { ...dashboardListFixture, nextCursor: 'page-2' }),
      json(501, { detail: { code: 'not_built_yet', message: 'Not built yet.' } }),
    ];
    const sent = stubServer(() => answers.shift() ?? json(500, {}));
    renderSignedIn(<DashboardsPage />);
    fireEvent.click(await screen.findByRole('button', { name: 'Show more' }));
    expect(await screen.findByText('This server does not list dashboards yet')).toBeInTheDocument();
    expect(screen.getByText('Not built yet.')).toBeInTheDocument();
    expect(screen.queryByRole('table')).not.toBeInTheDocument();
    expect(screen.queryByRole('button')).not.toBeInTheDocument();
    expect(sent.map(({ url }) => url)).toEqual([
      '/api/dashboards?limit=25',
      '/api/dashboards?limit=25&cursor=page-2',
    ]);
  });

  it('keeps the rows read and offers Try again when the next page fails', async () => {
    const [first, ...rest] = dashboardListFixture.dashboards;
    const answers = [
      json(200, { dashboards: [first], nextCursor: 'page-2' }),
      json(503, { detail: { code: 'unavailable', message: 'Try again later.' } }),
      json(200, { dashboards: rest, nextCursor: null }),
    ];
    const sent = stubServer(() => answers.shift() ?? json(500, {}));
    renderSignedIn(<DashboardsPage />);

    fireEvent.click(await screen.findByRole('button', { name: 'Show more' }));
    expect(await screen.findByText('Could not load the next page')).toBeInTheDocument();
    expect(screen.getByText('Try again later.')).toBeInTheDocument();
    expect(screen.getByRole('cell', { name: 'Checkout latency' })).toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: 'Try again' }));
    expect(await screen.findByRole('cell', { name: 'Error budget' })).toBeInTheDocument();
    expect(screen.queryByText('Could not load the next page')).not.toBeInTheDocument();
    expect(sent.map(({ url }) => url)).toEqual([
      '/api/dashboards?limit=25',
      '/api/dashboards?limit=25&cursor=page-2',
      '/api/dashboards?limit=25&cursor=page-2',
    ]);
  });
});
