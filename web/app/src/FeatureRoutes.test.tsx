import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, expect, it } from 'vitest';
import { App } from './App';
import {
  accountServer,
  json,
  PASSWORD,
  RILEY,
  ME,
  signInAs,
  signOutFromMenu,
  stubServer,
} from './test/server';

afterEach(() => window.history.replaceState(null, '', '/'));

it('keeps a History link through sign-in and moves between sections in the same shell', async () => {
  const sent = stubServer(
    accountServer(({ url }) => {
      if (url === '/api/observations/history') {
        return json(200, {
          entries: [{ id: 'p1', kind: 'publication', revision: 3, at: '2026-01-02T03:04:05Z' }],
        });
      }
      if (url.startsWith('/api/monitors/?')) return json(200, { monitors: [] });
      if (url.startsWith('/api/monitors/firings?')) {
        return json(200, { firings: [], hasMore: false, limit: 200, offset: 0 });
      }
      if (url.startsWith('/api/observations?')) return json(200, { rows: [], nextCursor: null });
      return json(404, {});
    }).handler
  );
  window.history.replaceState(null, '', '/observations/history');
  render(<App />);
  await signInAs();
  expect(await screen.findByText('Published revision 3')).toBeInTheDocument();
  const pages = within(screen.getByRole('navigation', { name: 'Pages' }));
  const observations = pages.getByRole('link', { name: 'Observations' });
  const monitors = pages.getByRole('link', { name: 'Monitors' });
  expect(observations).toHaveAttribute('aria-current', 'page');
  fireEvent.click(monitors);
  expect(await screen.findByText('No monitors')).toBeInTheDocument();
  expect(monitors).toHaveAttribute('aria-current', 'page');
  fireEvent.click(observations);
  expect(await screen.findByText('No observations yet')).toBeInTheDocument();
  expect(window.location.pathname).toBe('/observations');
  expect(sent.filter(({ url }) => url === '/api/me')).toHaveLength(1);
});

it('cancels History on sign-out and reads it anew for the next person', async () => {
  let pending: AbortSignal | null | undefined;
  const SAM = 'sam@example.test';
  const people = {
    [RILEY]: { me: ME, role: 'admin' as const },
    [SAM]: {
      me: { ...ME, user: { ...ME.user, id: 'user-sam', name: 'Sam Example' } },
      role: 'admin' as const,
    },
  };
  const who: string[] = [];
  const sent = stubServer(
    accountServer(
      ({ url, init }, email) => {
        if (url !== '/api/observations/history') return json(404, {});
        who.push(email);
        if (email === RILEY) {
          pending = init.signal;
          return new Promise<Response>((_, reject) =>
            pending?.addEventListener('abort', () => reject(pending?.reason))
          );
        }
        return json(200, {
          entries: [{ id: 'p2', kind: 'publication', revision: 8, at: '2026-02-02T03:04:05Z' }],
        });
      },
      { people }
    ).handler
  );
  window.history.replaceState(null, '', '/observations/history');
  render(<App />);
  await signInAs(RILEY, PASSWORD);
  await waitFor(() => expect(pending?.aborted).toBe(false));
  await signOutFromMenu();
  expect(pending?.aborted).toBe(true);
  await signInAs(SAM, PASSWORD);
  expect(await screen.findByText('Published revision 8')).toBeInTheDocument();
  expect(who).toEqual([RILEY, SAM]);
  expect(sent.filter(({ url }) => url === '/api/observations/history')).toHaveLength(2);
});
