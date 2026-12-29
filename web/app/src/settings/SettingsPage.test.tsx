import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { MemoryRouter, Route, Routes } from 'react-router-dom';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { SessionContext } from '../session';
import { json, ME, stubServer, type SentRequest } from '../test/server';
import { SettingsPage } from './SettingsPage';

const RILEY = { ...ME, user: { ...ME.user, email: 'riley@example.test' } };
const MEMBER = { ...RILEY, role: 'member', permission: 'member' as const };

function answer({ url }: SentRequest) {
  return url === '/api/auth/password' ? json(200, { changed: true }) : json(404, {});
}

function visit(path: string, me = RILEY) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const { unmount } = render(
    <SessionContext
      value={{ csrf: 'csrf-sample', me, signOut: vi.fn(), signal: new AbortController().signal }}
    >
      <QueryClientProvider client={client}>
        <MemoryRouter initialEntries={[path]}>
          <Routes>
            <Route path="/settings" element={<SettingsPage />} />
          </Routes>
        </MemoryRouter>
      </QueryClientProvider>
    </SessionContext>
  );
  return { client, unmount };
}

const tabs = () => screen.getAllByRole('tab').map((tab) => tab.textContent);
const changes = (sent: SentRequest[]) =>
  sent
    .filter(({ init }) => (init.method ?? 'GET') !== 'GET')
    .map(({ url, init, body }) => ({
      sent: `${init.method} ${url}`,
      body,
      csrf: new Headers(init.headers).get('x-struct-csrf'),
    }));

afterEach(() => {
  localStorage.clear();
  sessionStorage.clear();
  vi.restoreAllMocks();
});

describe('Settings', () => {
  it('opens on Account, and offers Ingestion to the admin role', () => {
    const sent = stubServer(answer);
    visit('/settings');
    expect(tabs()).toEqual(['Account', 'Ingestion']);
    expect(screen.getByRole('tab', { name: 'Account' })).toHaveAttribute('aria-selected', 'true');
    expect(screen.getByRole('region', { name: 'Your account' })).toHaveTextContent(
      'Riley Exampleriley@example.test'
    );
    expect(sent).toEqual([]);
  });

  it.each(['member', 'configure'] as const)(
    'offers the %s role Account alone, and reads nothing for a link to Ingestion',
    (permission) => {
      const sent = stubServer(answer);
      visit('/settings', { ...MEMBER, permission });
      expect(tabs()).toEqual(['Account']);
      visit('/settings?tab=ingestion', { ...MEMBER, permission });
      expect(screen.getByText('Only an admin can manage ingestion.')).toBeInTheDocument();
      expect(sent).toEqual([]);
    }
  );

  it('cancels Ingestion’s reads when an admin goes back to Account', async () => {
    const sent = stubServer(() => new Promise<Response>(() => {}));
    visit('/settings');
    fireEvent.mouseDown(screen.getByRole('tab', { name: 'Ingestion' }));
    await waitFor(() =>
      expect(sent.map(({ url }) => url).sort()).toEqual([
        '/api/metric-scrape-endpoints',
        '/api/metric-scrape-endpoints/presets',
      ])
    );
    const cancelled = () => sent.map(({ init }) => init.signal?.aborted);
    expect(cancelled()).toEqual([false, false]);
    fireEvent.mouseDown(screen.getByRole('tab', { name: 'Account' }));
    expect(await screen.findByRole('region', { name: 'Your account' })).toBeInTheDocument();
    expect(cancelled()).toEqual([true, true]);
  });
});

describe('Account', () => {
  function openPassword() {
    fireEvent.click(screen.getByRole('button', { name: 'Update password' }));
    const dialog = screen.getByRole('dialog', { name: 'Update password' });
    const fill = (current: string, next: string, again = next) => {
      for (const [label, value] of [
        ['Current password', current],
        ['New password', next],
        ['Confirm password', again],
      ]) {
        fireEvent.change(within(dialog).getByLabelText(label), { target: { value } });
      }
      fireEvent.click(within(dialog).getByRole('button', { name: 'Save' }));
    };
    return { dialog, fill };
  }

  it('changes a member’s own password, keeping neither password', async () => {
    const sent = stubServer(answer);
    const { client } = visit('/settings', MEMBER);
    const { dialog, fill } = openPassword();
    fill('old-sample-password', 'new-sample-password');
    await waitFor(() => expect(dialog).not.toBeInTheDocument());
    expect(changes(sent)).toEqual([
      {
        sent: 'POST /api/auth/password',
        body: { currentPassword: 'old-sample-password', newPassword: 'new-sample-password' },
        csrf: 'csrf-sample',
      },
    ]);
    expect(client.getMutationCache().getAll()).toEqual([]);
    expect(localStorage.length + sessionStorage.length).toBe(0);
    fireEvent.click(screen.getByRole('button', { name: 'Update password' }));
    expect(screen.getByLabelText('Current password')).toHaveValue('');
  });

  it('sends nothing until every field is filled and the new password is typed twice alike', async () => {
    const sent = stubServer(answer);
    visit('/settings', MEMBER);
    const { dialog, fill } = openPassword();
    fill('old-sample-password', '');
    expect(within(dialog).getByRole('alert')).toHaveTextContent('Fill in every field.');
    fill('old-sample-password', 'new-sample-password', 'new-sample-passwore');
    expect(within(dialog).getByRole('alert')).toHaveTextContent("Passwords don't match.");
    expect(sent).toEqual([]);
  });

  it('shows the server’s reason for a refusal and stays open', async () => {
    let refusal = json(403, {
      detail: { code: 'invalid_credentials', message: 'The current password is wrong.' },
    });
    stubServer(() => refusal);
    visit('/settings', MEMBER);
    const { dialog, fill } = openPassword();
    fill('not-the-password', 'new-sample-password');
    expect(await within(dialog).findByRole('alert')).toHaveTextContent(
      'The current password is wrong.'
    );
    refusal = json(422, {
      detail: [{ msg: 'Value error, A password has at least 12 characters' }],
    });
    fill('old-sample-password', 'short');
    await waitFor(() =>
      expect(within(dialog).getByRole('alert')).toHaveTextContent(
        /^A password has at least 12 characters$/
      )
    );
    expect(within(dialog).getByLabelText('New password')).toHaveValue('short');
  });

  it('keeps no password in the request cache after a refusal and Cancel', async () => {
    stubServer(() => json(403, { detail: { code: 'invalid_credentials', message: 'Wrong.' } }));
    const { client } = visit('/settings', MEMBER);
    const { dialog, fill } = openPassword();
    fill('not-the-password', 'new-sample-password');
    expect(await within(dialog).findByRole('alert')).toHaveTextContent('Wrong.');
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }));
    expect(dialog).not.toBeInTheDocument();
    expect(client.getMutationCache().getAll()).toEqual([]);
  });

  it('keeps no password in the request cache when the page is left before the answer', async () => {
    let release: (answer: Response) => void = () => undefined;
    const held = new Promise<Response>((resolve) => (release = resolve));
    const sent = stubServer(() => held);
    const { client, unmount } = visit('/settings', MEMBER);
    openPassword().fill('old-sample-password', 'new-sample-password');
    await waitFor(() => expect(sent).toHaveLength(1));
    unmount();
    expect(client.getMutationCache().getAll()).toEqual([]);
    release(json(200, { changed: true }));
    await held;
    expect(client.getMutationCache().getAll()).toEqual([]);
  });
});
