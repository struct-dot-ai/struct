import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { MemoryRouter } from 'react-router-dom';
import { MonitorContext } from 'struct-web-ui/monitors';
import type { NotificationGroup } from 'struct-web-ui/monitors/notifications';
import { describe, expect, it, vi } from 'vitest';
import { SessionContext } from '../../session';
import { json, ME, stubServer } from '../../test/server';
import { monitorReads } from '../reads';
import { NotificationsTab } from './NotificationsTab';
import { readGroup } from './reads';

vi.mock('../../services/RangeChart', () => ({ Plot: () => null }));

const first = '2026-01-01T00:00:00Z';
const second = '2026-01-02T00:00:00Z';
const group: NotificationGroup = {
  id: 'g1',
  name: 'Example',
  destinations: [
    {
      type: 'webhook',
      config: {
        url: 'https://hooks.example.test/********#0123456789abcdef',
        headers: { 'X-Example': '********' },
        hmac_secret: '********',
      },
    },
    { type: 'slack', config: { channel: 'CEXAMPLE', bot_token: '********' } },
    {
      type: 'pagerduty',
      config: { routing_key: '********#0123456789abcdef', region: 'eu', label: 'Sample' },
    },
  ],
  monitorCount: 0,
  createdAt: first,
  updatedAt: first,
};
const groupsUrl = '/api/notification-groups/';
const groupUrl = `${groupsUrl}g1`;

function visit(id = group.id, permission: 'admin' | 'member' | 'configure' = 'admin') {
  const controller = new AbortController();
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const source = {
    ...monitorReads('sample'),
    useChanges: () => null,
    useEditLinks: () => ({}),
    useFiringWrites: () => null,
    useRefreshMonitor: () => null,
    useSilence: () => null,
    toast: { success: vi.fn(), error: vi.fn() },
  };
  const view = render(
    <SessionContext
      value={{
        csrf: 'sample',
        me: { ...ME, permission },
        signal: controller.signal,
        signOut: vi.fn(),
      }}
    >
      <QueryClientProvider client={client}>
        <MemoryRouter initialEntries={[`/monitors?tab=notifications&group=${id}`]}>
          <MonitorContext value={source}>
            <NotificationsTab tabs={null} />
          </MonitorContext>
        </MemoryRouter>
      </QueryClientProvider>
    </SessionContext>
  );
  return { client, controller, source, view };
}

const button = (name: string) => screen.getByRole('button', { name });
const type = (label: string, value: string) =>
  fireEvent.change(screen.getByLabelText(label), { target: { value } });

describe('Notifications', () => {
  it.each(['member', 'configure'] as const)(
    'does not fetch groups or show a deep link for %s',
    (permission) => {
      const sent = stubServer(() => json(403, {}));
      const { view } = visit(group.id, permission);
      expect(view.container).toBeEmptyDOMElement();
      expect(sent).toHaveLength(0);
    }
  );

  it('keeps a refused group read distinct from an empty list and retries on request', async () => {
    let attempts = 0;
    stubServer(() => (++attempts === 1 ? json(403, {}) : json(200, { groups: [] })));
    visit();
    expect(await screen.findByText('Your role does not allow this.')).toBeInTheDocument();
    expect(screen.queryByText('New group')).not.toBeInTheDocument();
    fireEvent.click(button('Try again'));
    expect(await screen.findByText('No notification groups')).toBeInTheDocument();
    expect(attempts).toBe(2);
  });

  it('creates a group with a Slack bot and a manual PagerDuty key and retains only masked answers', async () => {
    let created = false;
    const saved = { ...group, destinations: group.destinations?.slice(1) };
    const sent = stubServer(({ url, init }) => {
      if (url === groupsUrl && init.method === 'POST') {
        created = true;
        return json(201, saved);
      }
      if (url === groupsUrl) return json(200, { groups: created ? [saved] : [] });
      if (url === `${groupUrl}/monitors`) return json(200, { monitors: [] });
      return json(404, {});
    });
    const { client, controller } = visit('new');
    await screen.findByLabelText('Group name');
    type('Group name', group.name);
    fireEvent.click(button('Add'));
    expect(screen.queryByText(/SMS|iMessage/)).not.toBeInTheDocument();
    type('Slack channel ID or link', '#example');
    type('Slack bot token', 'synthetic-only');
    expect(button('Add destination')).toBeDisabled();
    type('Slack channel ID or link', 'https://example.test/archives/CEXAMPLE');
    fireEvent.click(button('Every 1 hour'));
    fireEvent.click(button('Add destination'));
    fireEvent.click(button('Add'));
    fireEvent.click(button('PagerDuty'));
    expect(screen.queryByText(/Connected service|Connect PagerDuty/)).not.toBeInTheDocument();
    const routingKey = '0'.repeat(32);
    type('PagerDuty routing key', routingKey);
    type('PagerDuty label', 'Sample');
    fireEvent.click(button('EU'));
    fireEvent.click(button('Add destination'));
    fireEvent.click(button('Create group'));
    expect(await screen.findByRole('button', { name: 'Send test' })).toBeInTheDocument();
    const writes = sent.filter(({ init }) => init.method !== 'GET');
    expect(writes).toHaveLength(1);
    expect(writes[0].init.signal).toBe(controller.signal);
    expect(writes[0].body).toEqual({
      name: group.name,
      description: null,
      destinations: [
        {
          type: 'slack',
          config: { channel: 'CEXAMPLE', botToken: 'synthetic-only' },
          repeatIntervalSeconds: 3600,
        },
        {
          type: 'pagerduty',
          config: { routingKey, label: 'Sample', region: 'eu' },
          repeatIntervalSeconds: null,
        },
      ],
    });
    expect(sent.every(({ url }) => url === groupsUrl || url === `${groupUrl}/monitors`)).toBe(true);
    expect(client.getQueryData(['notification-groups'])).toEqual([saved]);
    expect(document.body.innerHTML).not.toContain(routingKey);
    expect(document.body.innerHTML).not.toContain('synthetic-only');
  });

  it('reports a failed test without retrying and shows each outcome of a partial delivery', async () => {
    let tests = 0;
    const sent = stubServer(({ url }) => {
      if (url === groupsUrl) return json(200, { groups: [group] });
      if (url === `${groupUrl}/monitors`) return json(200, { monitors: [] });
      if (url !== `${groupUrl}/test`) return json(404, {});
      if (++tests === 1) return json(503, {});
      return json(200, {
        groupId: group.id,
        groupName: group.name,
        ok: false,
        results: [
          { type: 'webhook', target: 'hooks.example.test', ok: false, error: 'Timed out' },
          { type: 'slack', target: 'CEXAMPLE', ok: true },
          { type: 'pagerduty', target: 'Sample', ok: true },
        ],
      });
    });
    visit();
    fireEvent.click(await screen.findByRole('button', { name: 'Send test' }));
    expect(await screen.findByText('Struct is busy. Try again later.')).toBeInTheDocument();
    expect(tests).toBe(1);
    fireEvent.click(button('Send test again'));
    expect(await screen.findByText('Send failed: Timed out')).toBeInTheDocument();
    expect(screen.getAllByText('Accepted')).toHaveLength(2);
    expect(screen.getByText(/Test sent \d\d:\d\d UTC by you/)).toBeInTheDocument();
    expect(sent.filter(({ init }) => init.method === 'POST').map(({ body }) => body)).toEqual([
      undefined,
      undefined,
    ]);
  });

  it('recognizes a concurrent edit and preserves redacted destinations on the next write', async () => {
    let current = group;
    const sent = stubServer(({ url, init }) => {
      if (url === groupsUrl) return json(200, { groups: [current] });
      if (init.method !== 'PATCH' || url !== groupUrl) return json(200, { monitors: [] });
      if (current === group) {
        current = { ...group, description: 'Updated elsewhere', updatedAt: second };
        return json(409, { detail: { code: 'group_changed', message: 'Changed' } });
      }
      return json(400, {
        detail: { code: 'webhook_secret_required', message: 'Enter the full value again.' },
      });
    });
    visit();
    const description = await screen.findByLabelText('Group description');
    type('Group description', 'Mine');
    fireEvent.blur(description);
    expect(await screen.findByText(/Updated elsewhere/)).toBeInTheDocument();
    expect(description).toHaveValue('Mine');
    fireEvent.click(button('Keep theirs'));
    fireEvent.click(button('Add'));
    fireEvent.click(button('Webhook'));
    type('Webhook address', 'https://receiver.example.test');
    fireEvent.click(button('Add destination'));
    expect(await screen.findByText('Enter the full value again.')).toBeInTheDocument();
    expect(sent.filter(({ init }) => init.method === 'PATCH').map(({ body }) => body)).toEqual([
      { description: 'Mine', expectedUpdatedAt: first },
      {
        expectedUpdatedAt: second,
        destinations: [
          ...(group.destinations ?? []),
          {
            type: 'webhook',
            config: { url: 'https://receiver.example.test' },
            repeatIntervalSeconds: null,
          },
        ],
      },
    ]);
    expect(screen.queryByText('receiver.example.test')).not.toBeInTheDocument();
  });

  it('saves a removal against the read version and keeps the answer if refreshing fails', async () => {
    const remaining = group.destinations?.slice(1);
    const updated = { ...group, destinations: remaining, updatedAt: second };
    let changed = false;
    const sent = stubServer(({ url, init }) => {
      if (url === groupsUrl) return changed ? json(503, {}) : json(200, { groups: [group] });
      if (url === groupUrl && init.method === 'PATCH') {
        changed = true;
        return json(200, updated);
      }
      return json(200, { monitors: [] });
    });
    const { client } = visit();
    fireEvent.click(await screen.findByRole('button', { name: 'Remove hooks.example.test' }));
    await screen.findByText(/Could not refresh the groups/);
    expect(screen.queryByText('hooks.example.test')).toBeNull();
    expect(client.getQueryData(['notification-groups'])).toEqual([updated]);
    expect(sent.find(({ init }) => init.method === 'PATCH')?.body).toEqual({
      destinations: remaining,
      expectedUpdatedAt: first,
    });
  });

  it('offers a move only for a group in use, keeps a refused move open and refreshes monitor data', async () => {
    const target = { ...group, id: 'g2', name: 'Backup' };
    const monitor = { id: 'm1', name: 'Example monitor' };
    let moves = 0;
    const sent = stubServer(({ url }) => {
      if (url === groupsUrl) return json(200, { groups: moves < 2 ? [group, target] : [target] });
      if (url === `${groupUrl}/monitors`) return json(200, { monitors: [monitor] });
      if (url.startsWith('/api/monitors/firings?'))
        return json(200, { firings: [], hasMore: false });
      if (url !== `${groupUrl}/move-and-delete`) return json(404, {});
      if (++moves === 1) return json(409, { detail: 'Moving would exceed 20 receivers.' });
      return json(200, { deleted: true, movedMonitors: [monitor] });
    });
    const { client } = visit();
    client.setQueryData(['monitors', 'detail', 'm1'], {});
    expect(await screen.findByRole('link', { name: monitor.name })).toHaveAttribute(
      'href',
      '/monitors/m1'
    );
    fireEvent.click(button('Delete group'));
    const dialog = within(await screen.findByRole('dialog'));
    expect(await dialog.findByText('None of them')).toBeInTheDocument();
    fireEvent.click(dialog.getByRole('button', { name: 'Move and delete' }));
    expect(await dialog.findByText('Moving would exceed 20 receivers.')).toBeInTheDocument();
    fireEvent.click(dialog.getByRole('button', { name: 'Move and delete' }));
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
    expect(sent.filter(({ init }) => init.method !== 'GET').map(({ body }) => body)).toEqual([
      { toGroupIds: [target.id] },
      { toGroupIds: [target.id] },
    ]);
    expect(client.getQueryState(['monitors', 'detail', 'm1'])?.isInvalidated).toBe(true);
  });

  it('deletes an unused group without a move or an open firings read', async () => {
    let deleted = false;
    const sent = stubServer(({ url, init }) => {
      if (url === groupsUrl) return json(200, { groups: deleted ? [] : [group] });
      if (url === groupUrl && init.method === 'DELETE') {
        deleted = true;
        return json(200, { deleted: true });
      }
      return json(200, { monitors: [] });
    });
    visit();
    await screen.findByText('No monitors', { selector: 'p' });
    fireEvent.click(button('Delete group'));
    const dialog = within(await screen.findByRole('dialog'));
    fireEvent.click(dialog.getByRole('button', { name: 'Delete group' }));
    expect(await screen.findByText('No notification groups')).toBeInTheDocument();
    expect(sent.every(({ url }) => url.startsWith(groupsUrl))).toBe(true);
    expect(sent.filter(({ init }) => init.method !== 'GET')).toHaveLength(1);
  });

  it('does not refresh or refill the cache after sign-out during an edit', async () => {
    let finish!: (response: Response) => void;
    const pending = new Promise<Response>((resolve) => {
      finish = resolve;
    });
    const sent = stubServer(({ url, init }) => {
      if (url === groupsUrl) return json(200, { groups: [group] });
      if (init.method === 'PATCH') return pending;
      return json(200, { monitors: [] });
    });
    const { client, controller, view } = visit();
    const field = await screen.findByLabelText('Group description');
    type('Group description', 'New value');
    fireEvent.blur(field);
    await waitFor(() => expect(sent.at(-1)?.init.method).toBe('PATCH'));
    controller.abort();
    client.clear();
    view.unmount();
    const count = sent.length;
    expect(sent.at(-1)?.init.signal?.aborted).toBe(true);
    await act(async () => {
      finish(json(200, { ...group, description: 'New value', updatedAt: second }));
      await pending;
    });
    expect(client.getQueryCache().getAll()).toHaveLength(0);
    expect(sent).toHaveLength(count);
  });

  it('refuses an unexpected or unmasked group instead of retaining a submitted credential', () => {
    expect(() => readGroup({ ...group, id: '../wrong' })).toThrow();
    expect(() =>
      readGroup({
        ...group,
        destinations: [
          { type: 'slack', config: { channel: 'CEXAMPLE', bot_token: 'synthetic-only' } },
        ],
      })
    ).toThrow();
    expect(() =>
      readGroup({
        ...group,
        destinations: [{ type: 'pagerduty', config: { routing_key: '********' } }],
      })
    ).toThrow();
  });
});
