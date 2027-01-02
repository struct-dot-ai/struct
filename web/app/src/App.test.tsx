import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { exploreHref } from 'struct-web-ui/explore';
import { starterSpans } from 'struct-web-ui';
import { App } from './App';
import {
  accountServer,
  json,
  ME,
  PASSWORD,
  RILEY,
  signInAs,
  signOutFromMenu,
  stubServer,
  type SentRequest,
} from './test/server';

const SAM = 'sam@example.test';
const SAM_ME = { ...ME, user: { id: 'user-sam', name: 'Sam Example', email: SAM } };
const PEOPLE = {
  [RILEY]: { me: ME, role: 'admin' as const },
  [SAM]: { me: SAM_ME, role: 'admin' as const },
};

/** Telemetry and monitors: each person's server holds one service named for them. */
function reads({ url }: SentRequest, email: string) {
  if (url.startsWith('/api/telemetry/services')) {
    const serviceName = email === RILEY ? 'checkout=blue' : 'billing';
    return json(200, {
      since: '2026-12-22T09:00:00Z',
      truncated: false,
      services: [{ serviceName, traces: { count: 12 }, logs: null, metrics: null }],
    });
  }
  if (url === '/api/telemetry/query') {
    const service = email === RILEY ? 'checkout=blue' : 'billing';
    return json(200, {
      ok: true,
      result: {
        rows: [
          {
            group: `service.name=${service.replace('=', '\\=')}`,
            values: { requests: 2 },
          },
        ],
      },
    });
  }
  if (url === '/api/monitors/') return json(200, { monitors: [] });
  if (url.startsWith('/api/monitors/firings?')) {
    return json(200, { firings: [], hasMore: false, limit: 200, offset: 0 });
  }
  return json(404, { detail: 'Not found' });
}

/** A spans read's answer: one span named for the key that read it. */
function spansFor(name: string) {
  return json(200, {
    ok: true,
    result: {
      rows: [
        {
          id: name,
          fields: {
            timestamp: '2026-12-13T21:41:44.239036Z',
            'service.name': 'checkout',
            'span.name': name,
            kind: 'server',
            status: 'ok',
            duration: 1,
            trace_id: 'trace-1',
            span_id: 'span-1',
          },
        },
      ],
    },
  });
}

function readsSpans({ url, body }: SentRequest) {
  return (
    url === '/api/telemetry/query' &&
    (body as { document?: { result?: string } }).document?.result === 'raw'
  );
}

const ADMIN_KEY = 'ak-synthetic-not-real';

beforeEach(() => {
  window.history.replaceState(null, '', '/');
  localStorage.clear();
  sessionStorage.clear();
});

describe('App', () => {
  it('links both font licenses from the signed-in shell', async () => {
    stubServer(accountServer(reads).handler);
    render(<App />);
    await signInAs();
    await screen.findByRole('heading', { name: 'Services' });
    const notices = document.querySelectorAll<HTMLLinkElement>('link[rel="license"]');
    expect(Array.from(notices, (link) => link.title).sort()).toEqual(['Geist Mono', 'Inter']);
  });

  it.each(['/agent', '/issues'])(
    'has no destination or data reads for %s even for an admin',
    async (path) => {
      window.history.replaceState(null, '', path);
      const sent = stubServer(accountServer(reads).handler);
      render(<App />);
      await signInAs();
      expect(await screen.findByText('There is no page here')).toBeInTheDocument();
      expect(sent.map(({ url }) => url)).toEqual([
        '/api/auth/session',
        '/api/auth/state',
        '/api/auth/sign-in',
        '/api/me',
      ]);
    }
  );

  it('opens a dashboard by its address, reading only that dashboard', async () => {
    window.history.replaceState(null, '', '/dashboards/example');
    const sent = stubServer(
      accountServer((request, email) =>
        request.url === '/api/dashboards/example'
          ? json(404, { detail: { code: 'dashboard_not_found', message: 'No such dashboard.' } })
          : reads(request, email)
      ).handler
    );
    render(<App />);
    await signInAs();
    expect(
      await screen.findByText("Dashboard not found, or you don't have access.")
    ).toBeInTheDocument();
    expect(sent.map(({ url }) => url).filter((url) => !url.startsWith('/api/auth/'))).toEqual([
      '/api/me',
      '/api/dashboards/example',
    ]);
  });

  it('keeps page search on a read-only edit for a member, which only reads', async () => {
    window.history.replaceState(null, '', '/monitors/m1/edit');
    const member = { ...ME, role: 'member', permission: 'member' as const };
    const sent = stubServer(
      accountServer(() => json(403, {}), { people: { [RILEY]: { me: member, role: 'member' } } })
        .handler
    );
    render(<App />);
    await signInAs();
    await waitFor(() => expect(sent.map(({ url }) => url)).toContain('/api/monitors/m1'));
    fireEvent.click(screen.getByRole('button', { name: 'Search workspace' }));
    const jumps = screen.getByRole('group', { name: 'Jump to' });
    expect(
      within(jumps)
        .getAllByRole('option')
        .map((item) => item.textContent)
    ).toEqual(['Services', 'Dashboards', 'Explore', 'Monitors', 'Observations']);
    const seen = sent.filter(({ url }) => !url.startsWith('/api/auth/'));
    expect(seen.every(({ init }) => (init.method ?? 'GET') === 'GET')).toBe(true);
    expect(
      seen.filter(({ url }) => /presets|notification-groups/.test(url)).map(({ url }) => url)
    ).toEqual([]);
  });

  it('offers a member no Settings, and refuses its address without reading', async () => {
    window.history.replaceState(null, '', '/settings?tab=ingestion');
    const member = { ...ME, role: 'member', permission: 'member' as const };
    const sent = stubServer(
      accountServer(() => json(403, {}), { people: { [RILEY]: { me: member, role: 'member' } } })
        .handler
    );
    render(<App />);
    await signInAs();
    expect(await screen.findByText('Only an admin can manage ingestion.')).toBeInTheDocument();
    expect(screen.queryByRole('link', { name: 'Settings' })).not.toBeInTheDocument();
    expect(screen.queryByRole('tab')).not.toBeInTheDocument();
    expect(sent.map(({ url }) => url).filter((url) => !url.startsWith('/api/auth/'))).toEqual([
      '/api/me',
    ]);
  });

  it('opens the old scrape endpoint addresses in Settings', async () => {
    for (const [from, to] of [
      ['/scrape-endpoints', '/settings?tab=ingestion'],
      ['/scrape-endpoints/new', '/settings/scrape-endpoints/new'],
    ]) {
      window.history.replaceState(null, '', from);
      stubServer(accountServer(reads).handler);
      const { unmount } = render(<App />);
      await signInAs();
      expect(await screen.findByRole('link', { name: 'Settings', current: 'page' })).toBeVisible();
      expect(`${window.location.pathname}${window.location.search}`).toBe(to);
      unmount();
    }
  });

  it('signs in with an email and a password, sends the session cookie and the CSRF token, and keeps no secret', async () => {
    const sent = stubServer(accountServer(reads).handler);
    render(<App />);

    expect(await screen.findByRole('heading', { name: 'Sign in to Struct' })).toBeInTheDocument();
    expect(screen.getByText('Welcome back! Please sign in to continue')).toBeInTheDocument();
    await signInAs(RILEY, 'not-the-password');
    expect(await screen.findByRole('alert')).toHaveTextContent('The email or password is wrong.');

    await signInAs();
    expect(await screen.findByRole('heading', { name: 'Services' })).toBeInTheDocument();
    expect(await screen.findByRole('cell', { name: 'checkout=blue' })).toBeInTheDocument();
    expect(screen.queryByLabelText('Password')).not.toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Account' })).toHaveTextContent('Riley Example');
    expect(screen.queryByText(ME.user.id)).not.toBeInTheDocument();
    expect(window.location.pathname).toBe('/services');

    expect(document.documentElement.outerHTML).not.toContain(PASSWORD);
    expect(document.documentElement.outerHTML).not.toContain('csrf-1');
    expect(localStorage.length).toBe(0);
    expect(sessionStorage.length).toBe(0);
    for (const { url, init } of sent) {
      expect(url.startsWith('/api/')).toBe(true);
      expect(new Headers(init.headers).get('Authorization')).toBeNull();
      expect(init).toMatchObject({
        redirect: 'error',
        credentials: 'same-origin',
        cache: 'no-store',
      });
    }

    await signOutFromMenu();
    expect(screen.getByRole('heading', { name: 'Sign in to Struct' })).toBeInTheDocument();
    expect(screen.queryByText('checkout=blue')).not.toBeInTheDocument();
    const out = sent.find(({ url }) => url === '/api/auth/sign-out');
    expect(out?.init.method).toBe('POST');
    expect(new Headers(out?.init.headers).get('x-struct-csrf')).toBe('csrf-1');
  });

  it('resumes the session the cookie names without asking to sign in', async () => {
    const server = accountServer(reads);
    stubServer(async (request) => {
      if (request.url === '/api/auth/session' && !server.signedIn()) {
        await server.handler({
          url: '/api/auth/sign-in',
          init: { method: 'POST' },
          body: { email: RILEY, password: PASSWORD },
        });
      }
      return server.handler(request);
    });
    render(<App />);
    expect(await screen.findByRole('heading', { name: 'Services' })).toBeInTheDocument();
    expect(screen.queryByRole('heading', { name: 'Sign in to Struct' })).not.toBeInTheDocument();
  });

  it('offers only first-time setup while there is no account; the key goes with that request only', async () => {
    let made = false;
    const server = accountServer(reads, { setupRequired: true });
    const sent = stubServer((request) => {
      const auth = new Headers(request.init.headers).get('Authorization');
      if (request.url === '/api/auth/setup') {
        if (auth !== `Bearer ${ADMIN_KEY}`) {
          return json(401, { detail: { code: 'invalid_key', message: 'Not valid.' } });
        }
        made = true;
        return server.handler({
          url: '/api/auth/sign-in',
          init: { method: 'POST' },
          body: { email: RILEY, password: PASSWORD },
        });
      }
      return server.handler(request);
    });
    render(<App />);
    expect(await screen.findByRole('heading', { name: 'Set up Struct' })).toBeInTheDocument();
    const fill = (label: string, value: string) =>
      fireEvent.change(screen.getByLabelText(label), { target: { value } });
    fill('Administrator key', 'ak-wrong');
    fill('Your name', 'Riley Example');
    fill('Email address', RILEY);
    fill('Password', PASSWORD);
    fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    expect(await screen.findByRole('alert')).toHaveTextContent(
      'This key was not accepted. Check it and try again.'
    );
    fill('Administrator key', ADMIN_KEY);
    fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    expect(await screen.findByRole('heading', { name: 'Services' })).toBeInTheDocument();
    expect(made).toBe(true);
    const setups = sent.filter(({ url }) => url === '/api/auth/setup');
    expect(setups.map(({ body }) => body)).toEqual([
      { name: 'Riley Example', email: RILEY, password: PASSWORD },
      { name: 'Riley Example', email: RILEY, password: PASSWORD },
    ]);
    const withKey = sent.filter(({ init }) => new Headers(init.headers).has('Authorization'));
    expect(withKey.map(({ url }) => url)).toEqual(['/api/auth/setup', '/api/auth/setup']);
    expect(document.documentElement.outerHTML).not.toContain(ADMIN_KEY);
  });

  it('refuses an answer that is not a Struct server’s, and says so when the server cannot be reached', async () => {
    const page = new Response('<!doctype html><html></html>', {
      status: 200,
      headers: { 'Content-Type': 'text/html' },
    });
    stubServer(() => page);
    const { unmount } = render(<App />);
    expect(
      await screen.findByText('The server at /api did not answer as a Struct server.')
    ).toBeInTheDocument();
    unmount();

    stubServer(() => Promise.reject(new TypeError('Failed to fetch')));
    render(<App />);
    expect(
      await screen.findByText('Could not reach the Struct server. Try again.')
    ).toBeInTheDocument();
    stubServer(accountServer(reads).handler);
    fireEvent.click(screen.getByRole('button', { name: 'Try again' }));
    expect(await screen.findByRole('heading', { name: 'Sign in to Struct' })).toBeInTheDocument();
  });

  it('signs the page out when a read finds the session ended', async () => {
    const server = accountServer(reads);
    let ended = false;
    stubServer((request) =>
      ended && request.url === '/api/telemetry/query'
        ? json(401, { detail: { code: 'auth_required', message: 'Sign in first.' } })
        : server.handler(request)
    );
    render(<App />);
    await signInAs();
    expect(await screen.findByRole('cell', { name: 'checkout=blue' })).toBeInTheDocument();
    ended = true;
    fireEvent.click(
      within(screen.getByRole('navigation', { name: 'Pages' })).getByRole('link', {
        name: 'Explore',
      })
    );
    expect(await screen.findByRole('heading', { name: 'Sign in to Struct' })).toBeInTheDocument();
  });

  it('cancels a later page of open firings and deferred signal reads on sign out, and the next person reads only their own answers', async () => {
    let pageTwo: AbortSignal | undefined;
    let deferredSignals: AbortSignal | undefined;
    const who: string[] = [];
    const sent = stubServer(
      accountServer(
        (request, email) => {
          const { url, init } = request;
          who.push(email);
          if (email === RILEY && url === '/api/telemetry/services?since_seconds=3600') {
            deferredSignals = init.signal ?? undefined;
            return new Promise<Response>((_, reject) => {
              init.signal?.addEventListener('abort', () =>
                reject(new DOMException('The operation was aborted.', 'AbortError'))
              );
            });
          }
          if (
            email === RILEY &&
            url === '/api/monitors/firings?open_only=true&limit=200&offset=0'
          ) {
            return json(200, { firings: [], hasMore: true, limit: 200, offset: 0 });
          }
          if (
            email === RILEY &&
            url === '/api/monitors/firings?open_only=true&limit=200&offset=200'
          ) {
            pageTwo = init.signal ?? undefined;
            return new Promise<Response>((_, reject) => {
              init.signal?.addEventListener('abort', () =>
                reject(new DOMException('The operation was aborted.', 'AbortError'))
              );
            });
          }
          return reads(request, email);
        },
        { people: PEOPLE }
      ).handler
    );
    render(<App />);
    await signInAs(RILEY);
    await waitFor(() => expect(pageTwo).toBeDefined());
    await waitFor(() => expect(deferredSignals).toBeDefined());
    expect(screen.getByText('Loading services')).toBeInTheDocument();
    const before = who.length;

    await signOutFromMenu();
    expect(pageTwo?.aborted).toBe(true);
    expect(deferredSignals?.aborted).toBe(true);

    await signInAs(SAM);
    expect(await screen.findByRole('cell', { name: 'billing' })).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Account' })).toHaveTextContent('Sam Example');
    expect(screen.queryByText('checkout=blue')).not.toBeInTheDocument();
    expect(who.slice(before).every((email) => email === SAM)).toBe(true);
    expect(sent.filter(({ url }) => url.startsWith('/api/monitors/firings?'))).toHaveLength(3);
  });

  it('lists the pages in the sidebar and opens Members from the account menu', async () => {
    stubServer(
      accountServer((request, email) =>
        request.url === '/api/members'
          ? json(200, {
              members: [
                {
                  userId: ME.user.id,
                  email: RILEY,
                  name: 'Riley Example',
                  role: 'admin',
                  joinedAt: '2026-12-01T00:00:00Z',
                },
              ],
            })
          : request.url === '/api/members/invitations'
            ? json(200, { invitations: [] })
            : reads(request, email)
      ).handler
    );
    render(<App />);
    await signInAs();
    await screen.findByRole('heading', { name: 'Services' });
    const pages = screen.getByRole('navigation', { name: 'Pages' });
    expect(
      within(pages)
        .getAllByRole('link')
        .map((link) => [link.textContent, link.getAttribute('href')])
    ).toEqual([
      ['{struct}', '/'],
      ['Services', '/services'],
      ['Dashboards', '/dashboards'],
      ['Explore', '/explore'],
      ['Monitors', '/monitors'],
      ['Observations', '/observations'],
      ['', '/settings'],
    ]);
    expect(within(pages).getByRole('link', { name: 'Settings' })).toHaveAttribute(
      'href',
      '/settings'
    );
    fireEvent.keyDown(screen.getByRole('button', { name: 'Account' }), { key: 'Enter' });
    const menu = await screen.findByRole('menu');
    expect(menu).toHaveTextContent('Admin');
    fireEvent.click(within(menu).getByRole('menuitem', { name: 'Members' }));
    expect(await screen.findByRole('heading', { name: 'Members' })).toBeInTheDocument();
    expect(window.location.pathname).toBe('/members');
    expect(await screen.findByText('(you)')).toBeInTheDocument();
    vi.restoreAllMocks();
  });

  it('opens Appearance from the account menu, between Members and Sign out', async () => {
    stubServer(accountServer(reads).handler);
    render(<App />);
    await signInAs();
    await screen.findByRole('heading', { name: 'Services' });
    fireEvent.keyDown(screen.getByRole('button', { name: 'Account' }), { key: 'Enter' });
    const menu = await screen.findByRole('menu');
    expect(
      within(menu)
        .getAllByRole('menuitem')
        .map((item) => item.textContent)
    ).toEqual(['Members', 'Appearance', 'Sign out']);
    fireEvent.click(within(menu).getByRole('menuitem', { name: 'Appearance' }));
    const dialog = await screen.findByRole('dialog', { name: 'Appearance' });
    expect(
      within(dialog)
        .getAllByRole('radio')
        .map((choice) => choice.textContent)
    ).toEqual(['Light', 'Dark', 'System']);
  });

  it('opens Explore from the sidebar, keeps the old spans address, and the next person reads only their own spans', async () => {
    const who: string[] = [];
    const sent = stubServer(
      accountServer(
        (request, email) => {
          if (readsSpans(request)) {
            who.push(email);
            return spansFor(email === RILEY ? 'GET /riley' : 'GET /sam');
          }
          return reads(request, email);
        },
        { people: PEOPLE }
      ).handler
    );
    render(<App />);
    await signInAs(RILEY);
    await screen.findByRole('heading', { name: 'Services' });
    fireEvent.click(
      within(screen.getByRole('navigation', { name: 'Pages' })).getByRole('link', {
        name: 'Explore',
      })
    );
    expect(await screen.findByRole('heading', { name: 'Explore' })).toBeInTheDocument();
    expect(window.location.pathname).toBe('/explore');

    // The spans page's old address opens the Traces tab's spans over the last hour.
    await signOutFromMenu();
    window.history.replaceState(null, '', '/explore/spans');
    await signInAs(RILEY);
    expect(await screen.findByText('GET /riley')).toBeInTheDocument();
    expect(window.location.pathname).toBe('/explore');
    expect(screen.getByRole('tab', { name: 'Traces' })).toHaveAttribute('aria-selected', 'true');
    const read = who.length;

    await signOutFromMenu();
    window.history.replaceState(null, '', '/explore/spans');
    await signInAs(SAM);
    expect(await screen.findByText('GET /sam')).toBeInTheDocument();
    expect(screen.queryByText('GET /riley')).not.toBeInTheDocument();
    expect(who.slice(read).length).toBeGreaterThan(0);
    expect(who.slice(read).every((email) => email === SAM)).toBe(true);
    for (const { init } of sent.filter(readsSpans)) {
      expect(new Headers(init.headers).get('Authorization')).toBeNull();
      expect(new Headers(init.headers).get('x-struct-csrf')).toMatch(/^csrf-/);
    }
  });

  it('offers Add to dashboard in Explore, and Update panel when a dashboard panel opened it', async () => {
    const linked = { ...starterSpans({ last: '5m' }), kind: 'query' as const };
    window.history.replaceState(null, '', exploreHref(linked));
    stubServer(
      accountServer((request, email) =>
        readsSpans(request) ? spansFor('GET /cart') : reads(request, email)
      ).handler
    );
    render(<App />);
    await signInAs();
    expect(await screen.findByText('GET /cart')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Add to dashboard' })).toBeInTheDocument();
    expect(screen.queryByRole('link', { name: 'Back to the dashboard' })).not.toBeInTheDocument();

    await signOutFromMenu();
    window.history.replaceState(
      null,
      '',
      `${exploreHref(linked)}&dashboard=checkout-latency&panel=p1&query=requests`
    );
    await signInAs();
    expect(await screen.findByText('GET /cart')).toBeInTheDocument();
    expect(screen.getByRole('link', { name: 'Back to the dashboard' })).toHaveAttribute(
      'href',
      '/dashboards/checkout-latency'
    );
    expect(screen.getByRole('button', { name: 'Update panel' })).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'Add to dashboard' })).not.toBeInTheDocument();
  });

  it('opens an Explore link on its own document, and the old spans address on the last hour of spans', async () => {
    const linked = { ...starterSpans({ last: '5m' }), kind: 'query' as const };
    window.history.replaceState(null, '', exploreHref(linked));
    const sent = stubServer(
      accountServer((request, email) =>
        readsSpans(request) ? spansFor('GET /cart') : reads(request, email)
      ).handler
    );
    render(<App />);
    await signInAs();
    expect(await screen.findByText('GET /cart')).toBeInTheDocument();
    expect(sent.filter(readsSpans).map(({ body }) => body)).toEqual([{ document: linked }]);

    await signOutFromMenu();
    const read = sent.length;
    window.history.replaceState(null, '', `/explore/spans?q=${encodeURIComponent('{}')}&range=5m`);
    await signInAs();
    await waitFor(() => expect(sent.slice(read).filter(readsSpans)).toHaveLength(1));
    expect(sent.slice(read).filter(readsSpans)[0].body).toEqual({
      document: starterSpans({ last: '1h' }),
    });
  });

  it('keeps recent queries across a reload, for the person who ran them only', async () => {
    const spans = { ...starterSpans({ last: '5m' }), kind: 'query' as const };
    const filter = "status = 'error'";
    const linked = { ...spans, queries: [{ ...spans.queries[0], filter }] };
    window.history.replaceState(null, '', exploreHref(linked));
    const sent = stubServer(
      accountServer(
        (request, email) => (readsSpans(request) ? spansFor('GET /cart') : reads(request, email)),
        { people: PEOPLE }
      ).handler
    );
    const filtered = () => sent.filter(({ body }) => JSON.stringify(body)?.includes(filter));
    const openRecent = async () => {
      expect(await screen.findByText('GET /cart')).toBeInTheDocument();
      fireEvent.click(screen.getByRole('button', { name: /^(Recent|Saved)$/ }));
      return within(await screen.findByRole('dialog', { name: /^(Recent|Saved) queries$/ }));
    };
    const page = render(<App />);
    await signInAs(RILEY);
    expect(await screen.findByText('GET /cart')).toBeInTheDocument();
    page.unmount();

    window.history.replaceState(null, '', '/explore/spans');
    const reloaded = render(<App />);
    const recent = await openRecent();
    const before = filtered().length;
    fireEvent.click(recent.getByRole('button', { name: /status = 'error'/ }));
    await waitFor(() => expect(filtered().length).toBeGreaterThan(before));

    await signOutFromMenu();
    reloaded.unmount();
    window.history.replaceState(null, '', '/explore/spans');
    render(<App />);
    await signInAs(SAM);
    const theirs = await openRecent();
    expect(theirs.getByRole('button', { name: /^All services/ })).toBeInTheDocument();
    expect(theirs.queryByText(/status = 'error'/)).not.toBeInTheDocument();
  });

  describe('recent queries a browser refuses to keep', () => {
    const [EARLIER, FIRST, SECOND, THIRD] = ['earlier', 'first', 'second', 'third'].map(
      (name) => `span.name = '${name}'`
    );
    const spans = { ...starterSpans({ last: '5m' }), kind: 'query' as const };
    const openSpans = async () => {
      const sent = stubServer(
        accountServer((request, email) =>
          readsSpans(request) ? spansFor('GET /cart') : reads(request, email)
        ).handler
      );
      const linked = { ...spans, queries: [{ ...spans.queries[0], filter: FIRST }] };
      window.history.replaceState(null, '', exploreHref(linked));
      const page = render(<App />);
      await signInAs();
      expect(await screen.findByText('GET /cart')).toBeInTheDocument();
      return { page, sent };
    };
    const run = async (sent: SentRequest[], filter: string) => {
      const matching = () =>
        sent.filter((each) => readsSpans(each) && JSON.stringify(each.body).includes(filter));
      fireEvent.change(screen.getByRole('textbox', { name: 'Filter' }), {
        target: { value: filter },
      });
      fireEvent.click(screen.getByRole('button', { name: /^Run query/ }));
      await waitFor(() => expect(matching()).not.toHaveLength(0));
      expect(await screen.findByText('GET /cart')).toBeInTheDocument();
    };
    const listed = async () => {
      const button = screen.getByRole('button', { name: /^(Recent|Saved)$/ });
      fireEvent.click(button);
      const menu = await screen.findByRole('dialog', { name: /^(Recent|Saved) queries$/ });
      const filters = Array.from(
        menu.textContent.matchAll(/span\.name = '\w+'/g),
        ([filter]) => filter
      );
      fireEvent.click(button);
      await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());
      return filters;
    };
    const denied = () => {
      throw new DOMException('Access is denied for this document.', 'SecurityError');
    };

    it('lists this page’s runs until it closes when the browser blocks its storage', async () => {
      const storage = vi.spyOn(window, 'localStorage', 'get').mockImplementation(denied);
      try {
        const { page, sent } = await openSpans();
        await run(sent, SECOND);
        expect(await listed()).toEqual([SECOND, FIRST]);
        expect(storage).toHaveBeenCalled();
        page.unmount();
        window.history.replaceState(null, '', '/explore/spans');
        render(<App />);
        expect(await screen.findByText('GET /cart')).toBeInTheDocument();
        expect(await listed()).toEqual([]);
      } finally {
        storage.mockRestore();
      }
    });

    it('keeps what was stored when writes are refused, and stores the refused runs with the next one', async () => {
      const kept = {
        ...spans,
        range: undefined,
        queries: [{ ...spans.queries[0], filter: EARLIER }],
      };
      const key = `struct:explore-recent-runs:local:${ME.user.id}`;
      localStorage.setItem(key, JSON.stringify([{ tab: 'traces', document: kept, at: 1 }]));
      const before = localStorage.getItem(key);
      const write = vi.spyOn(localStorage, 'setItem').mockImplementation(() => {
        throw new DOMException('The quota has been exceeded.', 'QuotaExceededError');
      });
      const { page, sent } = await openSpans();
      try {
        await run(sent, SECOND);
        expect(await listed()).toEqual([SECOND, FIRST, EARLIER]);
        expect(localStorage.getItem(key)).toBe(before);
      } finally {
        write.mockRestore();
      }
      await run(sent, THIRD);
      page.unmount();
      window.history.replaceState(null, '', '/explore/spans');
      render(<App />);
      expect(await screen.findByText('GET /cart')).toBeInTheDocument();
      expect(await listed()).toEqual([THIRD, SECOND, FIRST, EARLIER]);
    });
  });
});
