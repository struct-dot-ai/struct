import { fireEvent, render, screen, within } from '@testing-library/react';
import { MemoryRouter, Route, Routes, useLocation } from 'react-router-dom';
import { describe, expect, it } from 'vitest';
import { SettingsMark } from '../shell';
import { SettingsCard, SettingsShell, useSettingsTab } from '.';

const TABS = ['account', 'ingestion'] as const;

function Location() {
  const location = useLocation();
  return <output>{`${location.pathname}${location.search}`}</output>;
}

function Settings() {
  const [tab, setTab] = useSettingsTab(TABS);
  return (
    <SettingsShell
      value={tab}
      onValueChange={setTab}
      tabs={[
        { id: 'account', label: 'Account', content: <p>Account body</p> },
        {
          id: 'ingestion',
          label: 'Ingestion',
          content: (
            <SettingsCard
              title="Scrape endpoints"
              description="Endpoints Struct scrapes."
              action={<button type="button">Add endpoint</button>}
            >
              <p>Endpoint rows</p>
            </SettingsCard>
          ),
        },
      ]}
    />
  );
}

function visit(path: string) {
  render(
    <MemoryRouter initialEntries={[path]}>
      <Routes>
        <Route path="/settings/*" element={<Settings />} />
      </Routes>
      <SettingsMark to="/settings" isCollapsed={false} />
      <Location />
    </MemoryRouter>
  );
}

describe('Settings', () => {
  it('opens the tab its link names, and the first for any other', () => {
    visit('/settings?tab=ingestion');
    expect(screen.getByRole('tab', { name: 'Ingestion' })).toHaveAttribute('aria-selected', 'true');
    const card = screen.getByRole('region', { name: 'Scrape endpoints' });
    expect(card).toHaveTextContent('Endpoints Struct scrapes.');
    expect(within(card).getByRole('button', { name: 'Add endpoint' })).toBeInTheDocument();
    expect(screen.getByRole('heading', { name: 'Scrape endpoints', level: 2 })).toBeVisible();
    expect(screen.queryByText('Account body')).not.toBeInTheDocument();
  });

  it('falls back to the first tab, and keeps the open tab in the link', () => {
    visit('/settings?tab=billing');
    expect(screen.getByRole('tab', { name: 'Account' })).toHaveAttribute('aria-selected', 'true');
    expect(screen.getByText('Account body')).toBeInTheDocument();
    fireEvent.mouseDown(screen.getByRole('tab', { name: 'Ingestion' }), { button: 0 });
    expect(screen.getByText('/settings?tab=ingestion')).toBeInTheDocument();
    expect(screen.getByText('Endpoint rows')).toBeInTheDocument();
  });

  it('marks the foot’s gear as the current page anywhere under Settings', () => {
    visit('/settings/scrape-endpoints/new');
    const gear = screen.getByRole('link', { name: 'Settings' });
    expect(gear).toHaveAttribute('href', '/settings');
    expect(gear).toHaveAttribute('aria-current', 'page');
  });
});
