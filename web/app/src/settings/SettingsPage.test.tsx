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
  const signOut = vi.fn();
  const { unmount } = render(
    <SessionContext
      value={{ csrf: 'csrf-sample', me, signOut, signal: new AbortController().signal }}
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
  return { client, signOut, unmount };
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

  /** Puts the cursor in a field, and says whether the page let go of it: React keeps the last one. */
  function typeIn(dialog: HTMLElement) {
    const letGo = vi.fn();
    const field = within(dialog).getByLabelText('Confirm password');
    field.addEventListener('blur', letGo);
    field.focus();
    return letGo;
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
    typeIn(dialog);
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
    expect(within(dialog).getByLabelText('Confirm password')).toHaveFocus();
  });

  const RETRY = 'Could not reach the Struct server. Try again.';
  it.each([
    ['a 500', () => json(500, { detail: 'Internal Server Error' }), RETRY],
    [
      'a busy server',
      () => json(503, { detail: { code: 'server_busy', message: 'Struct is busy. Retry later.' } }),
      RETRY,
    ],
    ['a dropped connection', () => Promise.reject(new TypeError('Failed to fetch')), RETRY],
    [
      'a rate limit',
      () => new Response('Slow down', { status: 429 }),
      'Too many attempts. Wait a few minutes, then try again.',
    ],
    [
      'a page that is not Struct’s',
      () => new Response('<!doctype html>'),
      'The server at /api did not answer as a Struct server.',
    ],
  ])('after %s says so, signs nobody out and saves again when asked', async (_, fail, says) => {
    let answerNow: () => Response | Promise<Response> = fail;
    const sent = stubServer(() => answerNow());
    const { client, signOut } = visit('/settings', MEMBER);
    const { dialog, fill } = openPassword();
    typeIn(dialog);
    fill('old-sample-password', 'new-sample-password');
    expect(await within(dialog).findByRole('alert')).toHaveTextContent(says);
    expect(within(dialog).getByLabelText('Confirm password')).toHaveFocus();
    expect(sent).toHaveLength(1);
    expect(signOut).not.toHaveBeenCalled();
    answerNow = () => json(200, { changed: true });
    fireEvent.click(within(dialog).getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(dialog).not.toBeInTheDocument());
    expect(sent.map(({ body }) => body)).toEqual(
      Array(2).fill({ currentPassword: 'old-sample-password', newPassword: 'new-sample-password' })
    );
    expect(client.getMutationCache().getAll()).toEqual([]);
  });

  it('signs out when the session has ended, and does not go back to the field', async () => {
    stubServer(() => json(401, { detail: { code: 'auth_required', message: 'Sign in first.' } }));
    const { signOut } = visit('/settings', MEMBER);
    const { dialog, fill } = openPassword();
    typeIn(dialog);
    fill('old-sample-password', 'new-sample-password');
    await waitFor(() => expect(signOut).toHaveBeenCalledOnce());
    expect(within(dialog).getByLabelText('Confirm password')).not.toHaveFocus();
    expect(within(dialog).queryByRole('alert')).not.toBeInTheDocument();
  });

  const press = (name: string) => () => fireEvent.click(screen.getByRole('button', { name }));
  const LEAVE = {
    Escape: () => fireEvent.keyDown(document.activeElement!, { key: 'Escape' }),
    Cancel: press('Cancel'),
    'the close button': press('Close'),
    'a click outside': () => fireEvent.pointerDown(document.body),
  };

  it('sends one request and stays open while a save waits for its answer', async () => {
    let release: (answer: Response) => void = () => undefined;
    const sent = stubServer(() => new Promise<Response>((resolve) => (release = resolve)));
    visit('/settings', MEMBER);
    const { dialog, fill } = openPassword();
    fill('old-sample-password', 'new-sample-password');
    await waitFor(() => expect(sent).toHaveLength(1));
    const letGo = typeIn(dialog);
    press('Save')();
    fireEvent.submit(within(dialog).getByRole('form', { name: 'Update password' }));
    for (const leave of Object.values(LEAVE)) leave();
    expect(dialog).toBeInTheDocument();
    expect(sent).toHaveLength(1);
    expect(letGo).not.toHaveBeenCalled();
    release(json(200, { changed: true }));
    await waitFor(() => expect(dialog).not.toBeInTheDocument());
    expect(sent).toHaveLength(1);
    expect(letGo).toHaveBeenCalled();
  });

  it.each(Object.entries(LEAVE))('closes on %s, letting go of its fields', async (_, leave) => {
    stubServer(() => json(500, { detail: 'Internal Server Error' }));
    visit('/settings', MEMBER);
    const { dialog, fill } = openPassword();
    fill('old-sample-password', 'new-sample-password');
    await within(dialog).findByRole('alert');
    const letGo = typeIn(dialog);
    leave();
    await waitFor(() => expect(dialog).not.toBeInTheDocument());
    expect(letGo).toHaveBeenCalled();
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
    const { dialog, fill } = openPassword();
    const letGo = typeIn(dialog);
    fill('old-sample-password', 'new-sample-password');
    await waitFor(() => expect(sent).toHaveLength(1));
    expect(letGo).toHaveBeenCalled();
    unmount();
    expect(client.getMutationCache().getAll()).toEqual([]);
    release(json(200, { changed: true }));
    await held;
    expect(client.getMutationCache().getAll()).toEqual([]);
  });
});
