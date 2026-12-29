import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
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
  type SentRequest,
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

const morgan = {
  userId: 'user-morgan',
  email: 'morgan@example.test',
  name: 'Morgan Example',
  role: 'member',
  joinedAt: '2026-01-01T00:00:00Z',
};
const published = {
  id: 'p3',
  kind: 'publication',
  revision: 3,
  at: '2026-01-02T03:04:05Z',
  actor: { kind: 'person', channel: 'web', userId: morgan.userId },
};

/** One Observation that Morgan added, and its History. */
function observations({ url }: SentRequest) {
  const [path] = url.split('?');
  if (path === '/api/observations/history') return json(200, { entries: [published] });
  if (path === '/api/observations') {
    const row = {
      scopeId: 's1',
      serviceName: 'worker',
      environment: 'test',
      observationId: 'job',
      enabled: true,
      description: 'Finished jobs',
      status: 'delivering',
      overlayId: null,
      expiresAt: null,
      preview: null,
      volume24h: { events: 2, spans: 0 },
      healthReason: null,
    };
    return json(200, { rows: [row], nextCursor: null });
  }
  if (path === '/api/observations/scopes/s1') {
    return json(200, { id: 's1', serviceName: 'worker', environment: 'test', baselineRevision: 3 });
  }
  if (path === '/api/observations/scopes/s1/observations') {
    const job = { observationId: 'job', baselineRevision: 3, enabled: true, versions: [] };
    return json(200, { scopeId: 's1', revision: 3, observations: [job] });
  }
  return json(404, {});
}

it('shares one read of the members between its pages, and stops naming a person once removed', async () => {
  let members = [morgan];
  const sent = stubServer(
    accountServer((request) => {
      const { url, init } = request;
      if (url === '/api/members') return json(200, { members });
      if (url === '/api/members/invitations') return json(200, { invitations: [] });
      if (url === '/api/members/user-morgan' && init.method === 'DELETE') {
        members = [];
        return json(200, {});
      }
      return observations(request);
    }).handler
  );
  const reads = () => sent.filter(({ url }) => url === '/api/members').length;
  const openMembers = async () => {
    fireEvent.keyDown(screen.getByRole('button', { name: 'Account' }), { key: 'Enter' });
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Members' }));
  };
  const openHistory = async () => {
    const pages = within(screen.getByRole('navigation', { name: 'Pages' }));
    fireEvent.click(pages.getByRole('link', { name: 'Observations' }));
    fireEvent.keyDown(await screen.findByRole('button', { name: 'More' }), { key: 'Enter' });
    fireEvent.click(await screen.findByRole('menuitem', { name: 'History' }));
    expect(await screen.findByText('Published revision 3')).toBeInTheDocument();
  };
  window.history.replaceState(null, '', '/members');
  render(<App />);
  await signInAs();
  expect(await screen.findByText('Morgan Example')).toBeInTheDocument();
  await openHistory();
  expect(screen.getByText(/Morgan Example via web/)).toBeInTheDocument();
  fireEvent.click(within(screen.getByRole('main')).getByRole('link', { name: 'Observations' }));
  fireEvent.click(await screen.findByRole('link', { name: /job/ }));
  expect(await screen.findByText('Morgan Example via web')).toBeInTheDocument();
  expect(reads()).toBe(1);

  await openMembers();
  fireEvent.click(await screen.findByRole('button', { name: 'Remove' }));
  const dialog = await screen.findByRole('dialog');
  fireEvent.click(within(dialog).getByRole('button', { name: 'Remove' }));
  await waitFor(() => expect(screen.queryByText('Morgan Example')).not.toBeInTheDocument());
  await openHistory();
  expect(screen.getByText(/Workspace member via web/)).toBeInTheDocument();
  expect(document.body.textContent).not.toMatch(/Morgan|morgan/);
  expect(reads()).toBe(2);
});

it('cancels the read of the members on sign-out, and never shows its names to the next person', async () => {
  const SAM = 'sam@example.test';
  const sam = { ...ME, user: { ...ME.user, id: 'user-sam', name: 'Sam Example' } };
  let answerRiley!: (response: Response) => void;
  let signal: AbortSignal | null | undefined;
  const who: string[] = [];
  stubServer(
    accountServer(
      (request, email) => {
        if (request.url !== '/api/members') return observations(request);
        who.push(email);
        if (email === SAM) return json(200, { members: [{ ...morgan, name: 'Morgan Renamed' }] });
        signal = request.init.signal;
        return new Promise<Response>((resolve) => {
          answerRiley = resolve;
        });
      },
      { people: { [RILEY]: { me: ME, role: 'admin' }, [SAM]: { me: sam, role: 'admin' } } }
    ).handler
  );
  window.history.replaceState(null, '', '/observations/history');
  render(<App />);
  await signInAs(RILEY);
  expect(await screen.findByText(/Workspace member via web/)).toBeInTheDocument();
  await waitFor(() => expect(signal?.aborted).toBe(false));
  await signOutFromMenu();
  expect(signal?.aborted).toBe(true);
  await signInAs(SAM);
  expect(await screen.findByText(/Morgan Renamed via web/)).toBeInTheDocument();
  await act(async () => answerRiley(json(200, { members: [morgan] })));
  expect(screen.getByText(/Morgan Renamed via web/)).toBeInTheDocument();
  expect(screen.queryByText(/Morgan Example/)).not.toBeInTheDocument();
  expect(who).toEqual([RILEY, SAM]);
});

it('signs out when the read of the members says the session has ended', async () => {
  stubServer(
    accountServer((request) =>
      request.url === '/api/members' ? json(401, { detail: 'Ended.' }) : observations(request)
    ).handler
  );
  window.history.replaceState(null, '', '/observations/history');
  render(<App />);
  await signInAs();
  await waitFor(() => expect(screen.getByLabelText('Password')).toHaveValue(''));
  expect(screen.queryByText('Published revision 3')).not.toBeInTheDocument();
});
