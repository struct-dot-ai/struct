import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { exploreHref } from 'struct-web-ui/explore';
import { starterSpans } from 'struct-web-ui';
import { App } from './App';
import { json, ME, stubServer, type SentRequest } from './test/server';

const KEY = 'test-key-not-real';

function signIn(key: string) {
  fireEvent.change(screen.getByLabelText('Key'), { target: { value: key } });
  fireEvent.click(screen.getByRole('button', { name: 'Sign in' }));
}

function struct({ url, init }: SentRequest) {
  const auth = new Headers(init.headers).get('Authorization');
  if (auth !== `Bearer ${KEY}`) {
    return json(401, { detail: { code: 'invalid_key', message: 'The key is not valid.' } });
  }
  if (url === '/api/me') {
    return json(200, ME);
  }
  if (url === '/api/telemetry/query') {
    return json(200, {
      ok: true,
      result: { rows: [{ group: 'service.name=checkout\\=blue', values: { requests: 2 } }] },
    });
  }
  if (url === '/api/monitors/') {
    return json(200, { monitors: [] });
  }
  if (url.startsWith('/api/monitors/firings?')) {
    return json(200, { firings: [], hasMore: false, limit: 200, offset: 0 });
  }
  return json(404, { detail: 'Not found' });
}

const OTHER_KEY = 'test-key-other-not-real';

/** Another key's server: another person, one service and no monitors. */
function otherStruct(url: string) {
  if (url === '/api/me') {
    return json(200, { ...ME, user: { id: 'user-other', name: 'Sam Example', email: null } });
  }
  if (url === '/api/telemetry/query') {
    return json(200, {
      ok: true,
      result: { rows: [{ group: 'service.name=billing', values: { requests: 1 } }] },
    });
  }
  if (url === '/api/monitors/') {
    return json(200, { monitors: [] });
  }
  if (url.startsWith('/api/monitors/firings?')) {
    return json(200, { firings: [], hasMore: false, limit: 200, offset: 0 });
  }
  return json(404, { detail: 'Not found' });
}

function bearer({ init }: SentRequest) {
  return new Headers(init.headers).get('Authorization');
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

beforeEach(() => {
  window.history.replaceState(null, '', '/');
  localStorage.clear();
  sessionStorage.clear();
});

describe('App', () => {
  it('links both font licenses from the signed-in shell', async () => {
    stubServer(struct);
    render(<App />);
    signIn(KEY);
    await screen.findByRole('heading', { name: 'Services' });
    const notices = document.querySelectorAll<HTMLLinkElement>('link[rel="license"]');
    expect(Array.from(notices, (link) => link.title).sort()).toEqual(['Geist Mono', 'Inter']);
    expect(
      new Set(Array.from(notices, (link) => link.getAttribute('href')).filter(Boolean)).size
    ).toBe(2);
  });

  it.each(['/settings', '/agent', '/issues'])(
    'has no destination or data reads for %s even for an administrator',
    async (path) => {
      window.history.replaceState(null, '', path);
      const sent = stubServer(struct);
      render(<App />);
      signIn(KEY);
      expect(await screen.findByText('There is no page here')).toBeInTheDocument();
      expect(sent.map(({ url }) => url)).toEqual(['/api/me']);
    }
  );

  it('opens a dashboard by its address, reading only that dashboard', async () => {
    window.history.replaceState(null, '', '/dashboards/example');
    const sent = stubServer((request) =>
      request.url === '/api/dashboards/example'
        ? json(404, { detail: { code: 'dashboard_not_found', message: 'No such dashboard.' } })
        : struct(request)
    );
    render(<App />);
    signIn(KEY);
    expect(
      await screen.findByText("Dashboard not found, or you don't have access.")
    ).toBeInTheDocument();
    expect(sent.map(({ url }) => url)).toEqual(['/api/me', '/api/dashboards/example']);
  });

  it('keeps page search available on a refused edit without fetching the monitor', async () => {
    window.history.replaceState(null, '', '/monitors/m1/edit');
    const sent = stubServer(({ url }) =>
      url === '/api/me' ? json(200, { ...ME, permission: 'configure' }) : json(403, {})
    );
    render(<App />);
    signIn(KEY);
    expect(
      await screen.findByText('An administrator key is required to set up monitors.')
    ).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Search' }));
    const jumps = screen.getByRole('group', { name: 'Jump to' });
    expect(
      within(jumps)
        .getAllByRole('option')
        .map((item) => item.textContent)
    ).toEqual(['Services', 'Dashboards', 'Explore', 'Monitors', 'Observations']);
    expect(sent.map(({ url }) => url)).toEqual(['/api/me']);
  });

  it('signs in with a key that /api/me accepts, and keeps the key in memory only', async () => {
    const sent = stubServer(struct);
    render(<App />);

    signIn('not-this-one');
    expect(await screen.findByRole('alert')).toHaveTextContent(
      'This key was not accepted. Check it and try again.'
    );

    signIn(KEY);
    expect(await screen.findByRole('heading', { name: 'Services' })).toBeInTheDocument();
    expect(await screen.findByRole('cell', { name: 'checkout=blue' })).toBeInTheDocument();
    expect(screen.queryByLabelText('Key')).not.toBeInTheDocument();
    expect(screen.getByText('Riley Example')).toBeInTheDocument();
    expect(screen.queryByText(ME.user.id)).not.toBeInTheDocument();
    expect(window.location.pathname).toBe('/services');

    expect(document.documentElement.outerHTML).not.toContain(KEY);
    expect(localStorage.length).toBe(0);
    expect(sessionStorage.length).toBe(0);
    expect(document.cookie).toBe('');
    for (const { url, init } of sent.slice(1)) {
      expect(url.startsWith('/api/')).toBe(true);
      expect(new Headers(init.headers).get('Authorization')).toBe(`Bearer ${KEY}`);
      expect(init).toMatchObject({ redirect: 'error', credentials: 'omit', cache: 'no-store' });
    }

    fireEvent.click(screen.getByRole('button', { name: 'Sign out' }));
    expect(screen.getByRole('heading', { name: 'Sign in to Struct' })).toBeInTheDocument();
    expect(screen.queryByText('checkout=blue')).not.toBeInTheDocument();
  });

  it('refuses an answer that is not a Struct server’s: a page, or JSON without a user', async () => {
    const page = new Response('<!doctype html><html></html>', {
      status: 200,
      headers: { 'Content-Type': 'text/html' },
    });
    const answers = [page, json(200, { user: {}, permission: 'admin' })];
    stubServer(() => answers.shift() ?? json(500, {}));
    render(<App />);
    for (let attempt = 0; attempt < 2; attempt += 1) {
      signIn(KEY);
      expect(await screen.findByRole('alert')).toHaveTextContent(
        'The server at /api did not answer as a Struct server.'
      );
      await waitFor(() => expect(screen.getByRole('button', { name: 'Sign in' })).toBeEnabled());
    }
    expect(screen.getByRole('heading', { name: 'Sign in to Struct' })).toBeInTheDocument();
  });

  it('names a key that belongs to no person by what it may do, never by its id', async () => {
    const keyOnly = { ...ME, user: { id: 'token:0000', name: null, email: null } };
    stubServer((request) => (request.url === '/api/me' ? json(200, keyOnly) : struct(request)));
    render(<App />);
    signIn(KEY);
    expect(await screen.findByText('Admin key')).toBeInTheDocument();
    expect(document.body.textContent).not.toContain('token:0000');
  });

  it('says so when the server cannot be reached or redirects', async () => {
    stubServer(() => Promise.reject(new TypeError('Failed to fetch')));
    render(<App />);
    signIn(KEY);
    expect(await screen.findByRole('alert')).toHaveTextContent(
      'Could not reach the Struct server. Try again.'
    );
    expect(vi.mocked(fetch)).toHaveBeenCalledTimes(1);
  });

  it('cancels a later page of open firings on sign out, and the next key reads only its own answers', async () => {
    let pageTwo: AbortSignal | undefined;
    const sent = stubServer((request) => {
      const { url, init } = request;
      if (bearer(request) === `Bearer ${OTHER_KEY}`) {
        return otherStruct(url);
      }
      if (url === '/api/monitors/firings?open_only=true&limit=200&offset=0') {
        return json(200, { firings: [], hasMore: true, limit: 200, offset: 0 });
      }
      if (url === '/api/monitors/firings?open_only=true&limit=200&offset=200') {
        pageTwo = init.signal ?? undefined;
        return new Promise<Response>((_, reject) => {
          init.signal?.addEventListener('abort', () =>
            reject(new DOMException('The operation was aborted.', 'AbortError'))
          );
        });
      }
      return struct(request);
    });
    render(<App />);
    signIn(KEY);
    await waitFor(() => expect(pageTwo).toBeDefined());
    expect(screen.getByText('Loading services')).toBeInTheDocument();
    const read = sent.length;

    fireEvent.click(screen.getByRole('button', { name: 'Sign out' }));
    expect(pageTwo?.aborted).toBe(true);

    signIn(OTHER_KEY);
    expect(await screen.findByRole('cell', { name: 'billing' })).toBeInTheDocument();
    expect(screen.getByText('Sam Example')).toBeInTheDocument();
    expect(screen.queryByText('checkout=blue')).not.toBeInTheDocument();
    expect(screen.queryByText('Riley Example')).not.toBeInTheDocument();
    const after = sent.slice(read);
    expect(after.map(bearer)).toEqual(after.map(() => `Bearer ${OTHER_KEY}`));
    expect(sent.filter(({ url }) => url.startsWith('/api/monitors/firings?')).map(bearer)).toEqual([
      `Bearer ${KEY}`,
      `Bearer ${KEY}`,
      `Bearer ${OTHER_KEY}`,
    ]);
  });

  it('opens Explore from the header, keeps the old spans address, and the next key reads only its own spans', async () => {
    const sent = stubServer((request) => {
      if (readsSpans(request)) {
        return spansFor(bearer(request) === `Bearer ${KEY}` ? 'GET /first-key' : 'GET /other-key');
      }
      return bearer(request) === `Bearer ${OTHER_KEY}` ? otherStruct(request.url) : struct(request);
    });
    render(<App />);
    signIn(KEY);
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
      ['Scrape endpoints', '/scrape-endpoints'],
    ]);

    fireEvent.click(within(pages).getByRole('link', { name: 'Explore' }));
    expect(await screen.findByRole('heading', { name: 'Explore' })).toBeInTheDocument();
    expect(window.location.pathname).toBe('/explore');

    // The spans page's old address opens the Traces tab's spans over the last hour.
    fireEvent.click(screen.getByRole('button', { name: 'Sign out' }));
    window.history.replaceState(null, '', '/explore/spans');
    signIn(KEY);
    expect(await screen.findByText('GET /first-key')).toBeInTheDocument();
    expect(window.location.pathname).toBe('/explore');
    expect(screen.getByRole('tab', { name: 'Traces' })).toHaveAttribute('aria-selected', 'true');
    const read = sent.length;

    fireEvent.click(screen.getByRole('button', { name: 'Sign out' }));
    window.history.replaceState(null, '', '/explore/spans');
    signIn(OTHER_KEY);
    expect(await screen.findByText('GET /other-key')).toBeInTheDocument();
    expect(screen.queryByText('GET /first-key')).not.toBeInTheDocument();
    const after = sent.slice(read);
    expect(after.map(bearer)).toEqual(after.map(() => `Bearer ${OTHER_KEY}`));
  });

  it('offers Add to dashboard in Explore, and Update panel when a dashboard panel opened it', async () => {
    const linked = { ...starterSpans({ last: '5m' }), kind: 'query' as const };
    window.history.replaceState(null, '', exploreHref(linked));
    stubServer((request) => (readsSpans(request) ? spansFor('GET /cart') : struct(request)));
    render(<App />);
    signIn(KEY);
    expect(await screen.findByText('GET /cart')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Add to dashboard' })).toBeInTheDocument();
    expect(screen.queryByRole('link', { name: 'Back to the dashboard' })).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: 'Sign out' }));
    window.history.replaceState(
      null,
      '',
      `${exploreHref(linked)}&dashboard=checkout-latency&panel=p1&query=requests`
    );
    signIn(KEY);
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
    const sent = stubServer((request) =>
      readsSpans(request) ? spansFor('GET /cart') : struct(request)
    );
    render(<App />);
    signIn(KEY);
    expect(await screen.findByText('GET /cart')).toBeInTheDocument();
    expect(sent.filter(readsSpans).map(({ body }) => body)).toEqual([{ document: linked }]);

    fireEvent.click(screen.getByRole('button', { name: 'Sign out' }));
    const read = sent.length;
    window.history.replaceState(null, '', `/explore/spans?q=${encodeURIComponent('{}')}&range=5m`);
    signIn(KEY);
    await waitFor(() => expect(sent.slice(read).filter(readsSpans)).toHaveLength(1));
    expect(sent.slice(read).filter(readsSpans)[0].body).toEqual({
      document: starterSpans({ last: '1h' }),
    });
  });
});
