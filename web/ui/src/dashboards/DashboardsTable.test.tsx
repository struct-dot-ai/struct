import { fireEvent, render, screen, within } from '@testing-library/react';
import { MemoryRouter, Route, Routes, useLocation } from 'react-router-dom';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { dashboardListFixture, FIXTURE_VIEWER_ID } from '../fixtures';
import { DashboardsTable } from './DashboardsTable';

const { dashboards } = dashboardListFixture;

// The Updated column reads the clock: a later day of the fixtures' year, after their last change.
beforeEach(() => {
  vi.useFakeTimers({ toFake: ['Date'] });
  vi.setSystemTime(new Date('2026-12-20T12:00:00Z'));
});

afterEach(() => {
  vi.useRealTimers();
});

function Where() {
  return <p data-testid="where">{useLocation().pathname}</p>;
}

describe('DashboardsTable', () => {
  it('lists each dashboard’s name, folder, owner, last change and access', () => {
    render(
      <MemoryRouter>
        <DashboardsTable dashboards={dashboards} userId={FIXTURE_VIEWER_ID} />
      </MemoryRouter>
    );
    const table = screen.getByRole('table', { name: 'Dashboards' });
    expect(
      within(table)
        .getAllByRole('columnheader')
        .map((cell) => cell.textContent)
    ).toEqual(['Name', 'Folder', 'Owner', 'Updated', 'Access', 'Actions']);
    const rows = within(table).getAllByRole('row').slice(1);
    expect(
      rows.map((row) =>
        within(row)
          .getAllByRole('cell')
          .map((cell) => cell.textContent)
      )
    ).toEqual([
      ['Checkout latency', 'Payments', 'Avery Example', 'Dec 12', 'Team', ''],
      ['Ingest health', '', '', 'Dec 8', 'Team', ''],
      ['My scratch', '', 'You', 'Oct 21', 'Private', ''],
      ['Error budget', 'Reliability', 'You', 'Dec 30, 2025', 'Team', ''],
    ]);
    expect(within(rows[0]).getByText('Dec 12')).toHaveAttribute('title', '2026-12-12 09:14 UTC');
    expect(screen.queryAllByRole('link')).toHaveLength(0);
    expect(rows[0]).not.toHaveClass('cursor-pointer');
  });

  it('opens a dashboard from its name or its row when the app has a page for it', () => {
    render(
      <MemoryRouter initialEntries={['/dashboards']}>
        <Routes>
          <Route
            path="*"
            element={
              <>
                <DashboardsTable
                  dashboards={dashboards}
                  userId={FIXTURE_VIEWER_ID}
                  linkFor={(dashboard) => `/dashboards/${dashboard.id}`}
                  actionsFor={(dashboard) => (
                    <button type="button">{`More for ${dashboard.title}`}</button>
                  )}
                />
                <Where />
              </>
            }
          />
        </Routes>
      </MemoryRouter>
    );
    expect(screen.getByRole('link', { name: 'Checkout latency' })).toHaveAttribute(
      'href',
      '/dashboards/checkout-latency'
    );
    const row = screen.getByRole('row', { name: /Ingest health/ });
    expect(row).toHaveClass('cursor-pointer');

    fireEvent.click(screen.getByRole('button', { name: 'More for My scratch' }));
    expect(screen.getByTestId('where')).toHaveTextContent('/dashboards');
    fireEvent.click(within(row).getAllByRole('cell')[3]);
    expect(screen.getByTestId('where')).toHaveTextContent('/dashboards/ingest-health');
  });
});
