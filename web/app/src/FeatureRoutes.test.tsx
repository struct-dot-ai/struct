import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, expect, it } from 'vitest';
import { App } from './App';
import { json, ME, stubServer } from './test/server';

afterEach(() => window.history.replaceState(null, '', '/'));

function enter(key: string) {
  fireEvent.change(screen.getByLabelText('Key'), { target: { value: key } });
  fireEvent.click(screen.getByRole('button', { name: 'Sign in' }));
}

it('keeps a History link through sign-in and moves between sections in the same shell', async () => {
  const sent = stubServer(({ url }) => {
    if (url === '/api/me') return json(200, ME);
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
  });
  window.history.replaceState(null, '', '/observations/history');
  render(<App />);
  enter('example');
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

it('cancels History on sign-out and reads it anew for the next key', async () => {
  let pending: AbortSignal | null | undefined;
  const sent = stubServer(({ url, init }) => {
    if (url === '/api/me') return json(200, ME);
    if (url !== '/api/observations/history') return json(404, {});
    if (new Headers(init.headers).get('Authorization') === 'Bearer first') {
      pending = init.signal;
      return new Promise<Response>((_, reject) =>
        pending?.addEventListener('abort', () => reject(pending?.reason))
      );
    }
    return json(200, {
      entries: [{ id: 'p2', kind: 'publication', revision: 8, at: '2026-02-02T03:04:05Z' }],
    });
  });
  window.history.replaceState(null, '', '/observations/history');
  render(<App />);
  enter('first');
  await waitFor(() => expect(pending?.aborted).toBe(false));
  fireEvent.click(screen.getByRole('button', { name: 'Sign out' }));
  expect(pending?.aborted).toBe(true);
  enter('second');
  expect(await screen.findByText('Published revision 8')).toBeInTheDocument();
  const history = sent.filter(({ url }) => url === '/api/observations/history');
  expect(history.map(({ init }) => new Headers(init.headers).get('Authorization'))).toEqual([
    'Bearer first',
    'Bearer second',
  ]);
});
