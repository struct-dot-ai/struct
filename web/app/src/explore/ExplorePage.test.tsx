import { fireEvent, screen, waitFor, within } from '@testing-library/react';
import { describe, expect, it } from 'vitest';
import { json, renderSignedIn, stubServer, type SentRequest } from '../test/server';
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
    if (path === '/api/explore/saved-queries') {
      return json(200, { queries });
    }
    if (path === '/api/telemetry/query') {
      return json(200, {
        ok: true,
        errors: [],
        result: { kind: 'raw', rows: [], columns: [] },
        evalTime: '2026-12-17T00:00:00Z',
      });
    }
    if (path === '/api/dashboards') return json(200, { dashboards: [], nextCursor: null });
    if (path === '/api/dashboard-folders') return json(200, { folders: [] });
    if (path === '/api/dashboard-home') return json(200, { dashboard: null });
    return json(200, {});
  });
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
});
