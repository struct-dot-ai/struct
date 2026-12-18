import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { beforeEach, describe, expect, it } from 'vitest';
import { App } from '../App';
import {
  accountServer,
  json,
  ME,
  RILEY,
  renderSignedIn,
  signInAs,
  signOutFromMenu,
  stubServer,
  type SentRequest,
} from '../test/server';
import { ExplorePage } from './ExplorePage';

const CSRF = 'csrf-synthetic';

const teamQuery = {
  id: 'team-1',
  name: 'Checkout errors',
  signal: 'logs',
  visibility: 'team',
  document: {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'raw',
    queries: [{ name: 'logs', signal: 'logs', filter: 'severity_number >= 17', limit: 100 }],
  },
  ownerName: 'Ada Example',
  mine: false,
  canDelete: false,
  createdAt: '2026-12-17T00:00:00Z',
  updatedAt: '2026-12-17T00:00:00Z',
};

/** Telemetry reads answer an empty result; the saved queries answer from `queries`. */
function server(queries: unknown[]) {
  return stubServer(({ url, init, body }: SentRequest) => {
    const path = url.split('?')[0];
    if (path === '/api/explore/saved-queries' && init.method === 'POST') {
      const created = {
        ...teamQuery,
        ...(body as object),
        id: 'mine-1',
        ownerName: 'Riley Example',
        mine: true,
        canDelete: true,
      };
      queries.push(created);
      return json(201, created);
    }
    return answer(url, init, queries);
  });
}

/** The page's other reads: empty telemetry, no dashboards, and `rows` as the saved queries. */
function answer(url: string, init: RequestInit, rows: unknown[]) {
  const path = url.split('?')[0];
  if (path === '/api/explore/saved-queries' && (init.method ?? 'GET') === 'GET') {
    return json(200, { queries: rows });
  }
  if (path === '/api/telemetry/query') {
    return json(200, {
      ok: true,
      errors: [],
      result: { kind: 'raw', rows: [], columns: [] },
      evalTime: '2026-12-17T00:00:00Z',
    });
  }
  if (path === '/api/telemetry/describe') {
    const signal = new URLSearchParams(url.split('?')[1]).get('signal');
    return json(200, { signal, fields: [], total: 0 });
  }
  if (path === '/api/dashboards') return json(200, { dashboards: [], nextCursor: null });
  if (path === '/api/dashboard-folders') return json(200, { folders: [] });
  if (path === '/api/dashboard-home') return json(200, { dashboard: null });
  return json(200, {});
}

describe('ExplorePage', () => {
  it('offers the Saved menu over the server’s saved-query routes, with the session’s CSRF token on a save', async () => {
    const sent = server([teamQuery]);
    renderSignedIn(<ExplorePage />, CSRF);
    const trigger = await screen.findByRole('button', { name: 'Saved' });
    fireEvent.click(trigger);
    const menu = await screen.findByRole('dialog', { name: 'Saved queries' });
    expect(await within(menu).findByText('Checkout errors')).toBeInTheDocument();
    expect(sent.map(({ url }) => url)).toContain('/api/explore/saved-queries?signal=logs');

    fireEvent.change(within(menu).getByRole('textbox'), { target: { value: 'My errors' } });
    fireEvent.click(within(menu).getByRole('button', { name: 'Save' }));
    await waitFor(() =>
      expect(
        sent.some(
          ({ init }) =>
            init.method === 'POST' &&
            init.body !== undefined &&
            String(init.body).includes('My errors')
        )
      ).toBe(true)
    );
    const save = sent.find(
      ({ url, init }) => url === '/api/explore/saved-queries' && init.method === 'POST'
    );
    expect(save?.body).toMatchObject({ name: 'My errors', signal: 'logs', visibility: 'private' });
    expect(new Headers(save?.init.headers).get('x-struct-csrf')).toBe(CSRF);
  });

  it('shows the server’s words when a save is refused: a full installation’s 409 and a 422', async () => {
    const refusals = [
      [409, 'saved_queries_full', 'This installation keeps 1,000 saved queries. Delete one first.'],
      [422, 'invalid_saved_query', 'The query can’t run: filter: unknown field nope.'],
    ] as const;
    let next = 0;
    stubServer(({ url, init }: SentRequest) => {
      if (url === '/api/explore/saved-queries' && init.method === 'POST') {
        const [status, code, message] = refusals[next++];
        return json(status, { detail: { code, message } });
      }
      return answer(url, init, [teamQuery]);
    });
    renderSignedIn(<ExplorePage />, CSRF);
    for (const [, , message] of refusals) {
      fireEvent.click(await screen.findByRole('button', { name: 'Saved' }));
      const menu = await screen.findByRole('dialog', { name: 'Saved queries' });
      fireEvent.change(within(menu).getByRole('textbox'), { target: { value: 'Refused' } });
      fireEvent.click(within(menu).getByRole('button', { name: 'Save' }));
      expect(await within(menu).findByRole('alert')).toHaveTextContent(message);
      fireEvent.keyDown(menu, { key: 'Escape' });
      await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());
    }
  });

  it('shows the server’s words when a change or a delete is refused', async () => {
    const mine = { ...teamQuery, id: 'mine-1', name: 'Mine', mine: true, canDelete: true };
    stubServer(({ url, init }: SentRequest) => {
      if (url === '/api/explore/saved-queries/mine-1' && init.method === 'PATCH') {
        return json(422, {
          detail: { code: 'invalid_saved_query', message: 'The query can’t run: no such field.' },
        });
      }
      if (url === '/api/explore/saved-queries/mine-1' && init.method === 'DELETE') {
        return json(403, {
          detail: { code: 'saved_query_forbidden', message: 'Only its owner can delete it.' },
        });
      }
      return answer(url, init, [mine]);
    });
    renderSignedIn(<ExplorePage />, CSRF);
    fireEvent.click(await screen.findByRole('button', { name: 'Saved' }));
    let menu = await screen.findByRole('dialog', { name: 'Saved queries' });
    fireEvent.click(await within(menu).findByRole('button', { name: /^Mine/ }));
    fireEvent.click(await screen.findByRole('button', { name: /^Mine/ }));
    menu = await screen.findByRole('dialog', { name: 'Saved queries' });
    fireEvent.change(within(menu).getByRole('textbox'), { target: { value: 'Renamed' } });
    fireEvent.click(within(menu).getByRole('button', { name: 'Save changes' }));
    expect(await within(menu).findByRole('alert')).toHaveTextContent(
      'The query can’t run: no such field.'
    );

    fireEvent.click(within(menu).getByRole('button', { name: 'Delete Mine' }));
    const confirm = await screen.findByRole('dialog', { name: 'Delete saved query?' });
    fireEvent.click(within(confirm).getByRole('button', { name: 'Delete' }));
    expect(await within(confirm).findByText('Only its owner can delete it.')).toBeInTheDocument();
  });

  it('saves, reopens over another range, edits and deletes Traces and Metrics queries, each tab with its own list', async () => {
    const metricsQuery = {
      ...teamQuery,
      id: 'metrics-1',
      name: 'Queue depth',
      signal: 'metrics',
      mine: true,
      canDelete: true,
      document: {
        version: 'struct-condition/1',
        kind: 'query',
        step: '1m',
        result: 'time_series',
        queries: [
          {
            name: 'A',
            signal: 'metrics',
            metric: { metric: 'queue_depth', time: 'avg', space: 'avg' },
          },
        ],
      },
    };
    const rows: Array<Record<string, unknown>> = [teamQuery, metricsQuery];
    const sent = stubServer(({ url, init, body }: SentRequest) => {
      const [path, search] = url.split('?');
      if (path === '/api/explore/saved-queries' && init.method === 'GET') {
        const tab = new URLSearchParams(search).get('signal');
        return json(200, { queries: rows.filter((row) => row.signal === tab) });
      }
      if (path === '/api/explore/saved-queries' && init.method === 'POST') {
        const row = { ...teamQuery, ...(body as object), id: `new-${rows.length}`, mine: true };
        rows.push(row);
        return json(201, row);
      }
      const id = path.startsWith('/api/explore/saved-queries/')
        ? decodeURIComponent(path.slice('/api/explore/saved-queries/'.length))
        : null;
      const index = rows.findIndex((row) => row.id === id);
      if (id && init.method === 'PATCH') {
        rows[index] = { ...rows[index], ...(body as object), updatedAt: '2026-12-17T01:00:00Z' };
        return json(200, rows[index]);
      }
      if (id && init.method === 'DELETE') {
        rows.splice(index, 1);
        return new Response(null, { status: 204 });
      }
      return answer(url, init, rows);
    });
    const saves = () =>
      sent.filter(({ url }) => url.startsWith('/api/explore/saved-queries') && !url.includes('?'));
    const lists = () =>
      sent
        .filter(({ url }) => url.startsWith('/api/explore/saved-queries?'))
        .map(({ url }) => url.split('=')[1]);
    const runs = () =>
      sent
        .filter(({ url }) => url === '/api/telemetry/query')
        .map(({ body }) => (body as { document: Record<string, unknown> }).document);
    renderSignedIn(<ExplorePage />, CSRF);
    const open = async () => {
      fireEvent.click(
        await screen.findByRole('button', { name: /^(Saved|Slow spans|Queue depth)/ })
      );
      return screen.findByRole('dialog', { name: 'Saved queries' });
    };

    fireEvent.click(await screen.findByRole('tab', { name: 'Traces' }));
    let menu = await open();
    expect(await within(menu).findByText('No saved queries.')).toBeInTheDocument();
    expect(lists()).toEqual(['traces']);
    fireEvent.change(within(menu).getByRole('textbox'), { target: { value: 'Slow spans' } });
    fireEvent.click(within(menu).getByRole('button', { name: 'Save' }));
    await screen.findByRole('button', { name: /^Slow spans/ });
    const traces = saves().at(-1)!;
    expect(traces.init.method).toBe('POST');
    expect(traces.body).toMatchObject({
      name: 'Slow spans',
      signal: 'traces',
      visibility: 'private',
    });
    expect(traces.body).not.toHaveProperty('document.range');
    expect(
      (traces.body as { document: { queries: Array<{ signal: string }> } }).document.queries[0]
        .signal
    ).toBe('traces');

    fireEvent.change(
      within(screen.getByRole('region', { name: 'Traces' })).getByLabelText('Filter'),
      {
        target: { value: 'duration_ms > 500' },
      }
    );
    menu = await open();
    fireEvent.click(within(menu).getByRole('button', { name: 'Save changes' }));
    await waitFor(() => expect(saves().at(-1)!.init.method).toBe('PATCH'));
    const edit = saves().at(-1)!;
    expect(edit.url).toBe('/api/explore/saved-queries/new-2');
    expect(edit.body).toMatchObject({ signal: 'traces' });
    expect(JSON.stringify(edit.body)).toContain('duration_ms > 500');
    expect(edit.body).not.toHaveProperty('document.range');
    expect(rows.find((row) => row.id === 'new-2')?.document).toEqual(
      (edit.body as { document: unknown }).document
    );

    fireEvent.click(screen.getByRole('tab', { name: 'Metrics' }));
    const metrics = screen.getByRole('region', { name: 'Metrics' });
    menu = await open();
    expect(await within(menu).findByText('Queue depth')).toBeInTheDocument();
    expect(within(menu).queryByText('Slow spans')).not.toBeInTheDocument();
    expect(within(menu).queryByText('Checkout errors')).not.toBeInTheDocument();
    expect(lists().at(-1)).toBe('metrics');
    expect(new Set(lists())).toEqual(new Set(['traces', 'metrics']));
    fireEvent.click(within(menu).getByRole('button', { name: /^Queue depth/ }));
    fireEvent.click(await within(metrics).findByRole('button', { name: '7d, last 7 days' }));
    menu = await open();
    const before = runs().length;
    fireEvent.click(within(menu).getByRole('button', { name: /^Queue depth/ }));
    await waitFor(() => expect(runs().length).toBeGreaterThan(before));
    const reopened = runs().find(
      (document, index) => index >= before && document.result === 'time_series'
    )!;
    expect(reopened.range).toEqual({ last: '7d' });
    expect(reopened.step).toMatch(/^[1-9][0-9]*[smhd]$/);
    expect(reopened.step).not.toBe('1m');
    expect(reopened.queries).toEqual(metricsQuery.document.queries);

    menu = await open();
    fireEvent.click(within(menu).getByRole('button', { name: 'Delete Queue depth' }));
    const confirm = await screen.findByRole('dialog', { name: 'Delete saved query?' });
    fireEvent.click(within(confirm).getByRole('button', { name: 'Delete' }));
    await waitFor(() =>
      expect(screen.queryByRole('dialog', { name: 'Delete saved query?' })).not.toBeInTheDocument()
    );
    expect(saves().at(-1)).toMatchObject({
      url: '/api/explore/saved-queries/metrics-1',
      init: { method: 'DELETE' },
    });
    expect(rows.map((row) => row.id)).toEqual(['team-1', 'new-2']);

    fireEvent.click(screen.getByRole('tab', { name: 'Traces' }));
    menu = await open();
    expect(await within(menu).findByText('Slow spans')).toBeInTheDocument();
    expect(within(menu).queryByText('Queue depth')).not.toBeInTheDocument();
    for (const { init } of saves()) {
      expect(new Headers(init.headers).get('x-struct-csrf')).toBe(CSRF);
    }
  });
});

const SAM = 'sam@example.test';
const SAM_ME = { ...ME, user: { id: 'user-sam', name: 'Sam Example', email: SAM } };

describe('Explore’s saved queries across sign-out', () => {
  beforeEach(() => {
    window.history.replaceState(null, '', '/explore');
    localStorage.clear();
    sessionStorage.clear();
  });

  it('cancels a pending Saved read and save on sign out; the next person sees only their own and team rows, and no late notice', async () => {
    const held: Array<{ method: string; signal: AbortSignal; late: () => void }> = [];
    const rileys = {
      ...teamQuery,
      id: 'riley-private',
      name: 'Riley private',
      visibility: 'private',
      mine: true,
    };
    const sams = {
      ...teamQuery,
      id: 'sam-private',
      name: 'Sam private',
      visibility: 'private',
      mine: true,
    };
    stubServer(
      accountServer(
        ({ url, init, body }, email) => {
          if (email === RILEY && url.startsWith('/api/explore/saved-queries')) {
            const signal = init.signal as AbortSignal;
            return new Promise<Response>((resolve, reject) => {
              const late = () =>
                resolve(
                  init.method === 'POST'
                    ? json(201, { ...rileys, ...(body as object), id: 'late' })
                    : json(200, { queries: [rileys, teamQuery] })
                );
              held.push({ method: init.method ?? 'GET', signal, late });
              signal.addEventListener('abort', () =>
                reject(new DOMException('The operation was aborted.', 'AbortError'))
              );
            });
          }
          if (url === '/api/explore/saved-queries?signal=logs') {
            return json(200, { queries: [sams, teamQuery] });
          }
          if (url === '/api/explore/saved-queries' && init.method === 'POST') {
            return json(201, { ...sams, ...(body as object), id: 'sam-new' });
          }
          return answer(url, init, []);
        },
        { people: { [RILEY]: { me: ME, role: 'admin' }, [SAM]: { me: SAM_ME, role: 'member' } } }
      ).handler
    );
    render(<App />);
    await signInAs(RILEY);
    fireEvent.click(await screen.findByRole('button', { name: 'Saved' }));
    let menu = await screen.findByRole('dialog', { name: 'Saved queries' });
    await waitFor(() => expect(held.map(({ method }) => method)).toEqual(['GET']));
    fireEvent.change(within(menu).getByRole('textbox'), { target: { value: 'Late save' } });
    fireEvent.click(within(menu).getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(held.map(({ method }) => method)).toEqual(['GET', 'POST']));
    fireEvent.keyDown(menu, { key: 'Escape' });
    await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());

    await signOutFromMenu();
    await waitFor(() => expect(held.map(({ signal }) => signal.aborted)).toEqual([true, true]));
    for (const { late } of held) late();

    await signInAs(SAM);
    fireEvent.click(await screen.findByRole('button', { name: 'Saved' }));
    menu = await screen.findByRole('dialog', { name: 'Saved queries' });
    expect(await within(menu).findByText('Sam private')).toBeInTheDocument();
    expect(within(menu).getByText('Checkout errors')).toBeInTheDocument();
    expect(within(menu).queryByText('Riley private')).not.toBeInTheDocument();
    expect(within(menu).queryByText('Late save')).not.toBeInTheDocument();
    expect(screen.queryByText('Query saved')).not.toBeInTheDocument();
    expect(screen.queryByText(/was not saved/)).not.toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Account' })).toHaveTextContent('Sam Example');

    fireEvent.change(within(menu).getByRole('textbox'), { target: { value: 'Sam new' } });
    fireEvent.click(within(menu).getByRole('button', { name: 'Save' }));
    expect(await screen.findByText('Query saved')).toBeInTheDocument();
  });
});
