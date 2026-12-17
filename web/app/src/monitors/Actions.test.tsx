import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { MemoryRouter, Route, Routes, useLocation } from 'react-router-dom';
import { toast } from 'sonner';
import { beforeEach, expect, it, vi } from 'vitest';
import { SessionContext } from '../session';
import { json, ME, stubServer, type SentRequest } from '../test/server';
import { MonitorPage, MonitorsPage } from './Monitors';

vi.mock('../services/RangeChart', () => ({ Plot: () => null }));
vi.mock('sonner', () => ({ toast: { success: vi.fn(), error: vi.fn() } }));

beforeEach(() => vi.clearAllMocks());

const group = {
  id: 'g1',
  name: 'On call',
  destinations: [{ type: 'webhook', config: { url: 'https://example.test' } }],
  monitorCount: 1,
  createdAt: '2026-01-02T03:00:00Z',
  updatedAt: '2026-01-02T03:00:00Z',
};
const monitor = {
  id: 'm1',
  name: 'Checkout latency',
  severity: 'warning',
  currentState: 'inactive',
  cadenceSeconds: 60,
  evaluationWindowSeconds: 300,
  sourceType: 'template',
  sourceConfig: {},
  enabled: true,
  notificationGroupIds: [group.id],
};
const firing = {
  id: 'f1',
  monitorId: monitor.id,
  monitorName: monitor.name,
  state: 'firing',
  startedAt: new Date(Date.now() - 600_000).toISOString(),
  fingerprint: 'one',
  groupDimensions: { route: '/checkout' },
};
const sent = {
  receiver: 'webhook:example.test',
  target: 'example.test',
  kind: 'webhook',
  groupId: group.id,
  groupName: group.name,
  status: 'sent',
  configured: true,
  sentAt: firing.startedAt,
};
const failed = { ...sent, receiver: 'other', status: 'failed', sentAt: null };
const detail = '/api/monitors/m1/firings/f1';

function answer({ url }: SentRequest) {
  const { pathname, searchParams } = new URL(url, 'https://example.test');
  switch (pathname) {
    case '/api/notification-groups/':
      return json(200, { groups: [group] });
    case '/api/monitors/':
      return json(200, { monitors: [monitor] });
    case '/api/monitors/m1':
      return json(200, monitor);
    case '/api/monitors/m1/timeseries':
      return json(200, { buckets: [], firings: [], bucketSeconds: 60, cadenceSeconds: 60 });
    case '/api/monitors/firings':
      return json(200, {
        firings:
          !searchParams.has('state') || searchParams.getAll('state').includes('firing')
            ? [firing]
            : [],
        hasMore: false,
      });
    case '/api/monitors/firings/summary':
      return json(200, { total: 1, open: 1, buckets: [], bucketSeconds: 3600 });
    case detail:
      return json(200, { firing, sends: [sent, failed] });
    default:
      return json(404, {});
  }
}

function Location() {
  const { pathname, search } = useLocation();
  return <output>{pathname + search}</output>;
}

function visit(path: string, permission: 'admin' | 'configure' = 'admin') {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: 300_000 } },
  });
  const controller = new AbortController();
  const view = render(
    <SessionContext
      value={{
        csrf: 'sample',
        me: { ...ME, permission },
        signOut: vi.fn(),
        signal: controller.signal,
      }}
    >
      <QueryClientProvider client={client}>
        <MemoryRouter initialEntries={[path]}>
          <Routes>
            <Route path="/monitors" element={<MonitorsPage />} />
            <Route path="/monitors/:monitorId" element={<MonitorPage />} />
            <Route path="/monitors/new" element={<h1>New monitor</h1>} />
          </Routes>
          <Location />
        </MemoryRouter>
      </QueryClientProvider>
    </SessionContext>
  );
  return { client, controller, view };
}

async function choose(item: string) {
  fireEvent.keyDown(await screen.findByRole('button', { name: 'More' }), { key: 'Enter' });
  fireEvent.click(await screen.findByRole('menuitem', { name: item }));
}

it('reads the groups once for the list and detail and opens the edit and duplicate routes', async () => {
  const requests = stubServer(answer);
  const { client } = visit('/monitors');
  expect(await screen.findByText(group.name)).toBeInTheDocument();
  expect(client.getQueryData(['notification-groups'])).toEqual([group]);
  expect(screen.getByRole('link', { name: 'New monitor' })).toHaveAttribute(
    'href',
    '/monitors/new'
  );
  fireEvent.click(screen.getByRole('link', { name: monitor.name }));
  expect(await screen.findByRole('link', { name: 'Edit' })).toHaveAttribute(
    'href',
    '/monitors/m1/edit'
  );
  expect(screen.getByText(group.name)).toBeInTheDocument();
  await choose('Duplicate');
  expect(await screen.findByText('/monitors/new?from=m1')).toBeInTheDocument();
  expect(requests.filter(({ url }) => url === '/api/notification-groups/')).toHaveLength(1);
  expect(requests.every(({ init }) => init.method === 'GET')).toBe(true);
});

it('never asks for groups or offers administrator actions to a non-administrator', async () => {
  const requests = stubServer(answer);
  visit('/monitors/m1?firing=f1', 'configure');
  expect(await screen.findByText('What was sent')).toBeInTheDocument();
  expect(await screen.findByText('1 group')).toBeInTheDocument();
  expect(
    screen.queryByText(/^(Resolve|Re-send|Open groups|Edit|Silence)$/)
  ).not.toBeInTheDocument();
  expect(
    requests.every(({ url, init }) => url.startsWith('/api/monitors/') && init.method === 'GET')
  ).toBe(true);
});

it('keeps a failed delete open, then returns to the list when it was already deleted', async () => {
  let attempts = 0;
  const requests = stubServer((req) => {
    if (req.init.method === 'DELETE') {
      return ++attempts === 1 ? json(200, { deleted: false }) : json(404, { detail: 'Not found' });
    }
    return answer(req);
  });
  const { controller } = visit('/monitors/m1');
  await choose('Delete');
  const dialog = within(await screen.findByRole('dialog', { name: 'Delete this monitor' }));
  expect(dialog.getByText('Its firings, for 180 days')).toBeInTheDocument();
  expect(attempts).toBe(0);
  fireEvent.click(dialog.getByRole('button', { name: 'Delete monitor' }));
  expect(await dialog.findByRole('alert')).toHaveTextContent('Could not delete it');
  fireEvent.click(dialog.getByRole('button', { name: 'Delete monitor' }));
  expect(await screen.findByText('/monitors')).toBeInTheDocument();
  const writes = requests.filter(({ init }) => init.method !== 'GET');
  expect(writes).toHaveLength(2);
  for (const write of writes) {
    expect(write.url).toBe('/api/monitors/m1');
    expect(write.body).toBeUndefined();
    expect(write.init.signal).toBe(controller.signal);
  }
});

it('confirms a selection, refreshes its groups and retries only the failed monitor', async () => {
  const second = { ...monitor, id: 'm2', name: 'Error rate' };
  let removed = false;
  const requests = stubServer((req) => {
    if (req.url.startsWith('/api/monitors/?')) {
      return json(200, { monitors: removed ? [second] : [monitor, second] });
    }
    if (req.init.method === 'DELETE') {
      if (req.url.endsWith('/m1')) removed = true;
      else if (requests.filter(({ url }) => url === '/api/monitors/m2').length === 1)
        return json(403, {});
      return json(200, { deleted: true });
    }
    return answer(req);
  });
  visit('/monitors');
  fireEvent.click(
    await screen.findByRole('checkbox', { name: 'Select every monitor on this page' })
  );
  fireEvent.click(screen.getByRole('button', { name: 'Delete' }));
  const dialog = within(await screen.findByRole('dialog', { name: 'Delete 2 monitors' }));
  expect(removed).toBe(false);
  fireEvent.click(dialog.getByRole('button', { name: 'Delete 2 monitors' }));
  expect(await dialog.findByRole('alert')).toHaveTextContent('Could not delete Error rate');
  expect(requests.filter(({ url }) => url === '/api/notification-groups/')).toHaveLength(2);
  fireEvent.click(dialog.getByRole('button', { name: 'Delete monitor' }));
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  expect(requests.filter(({ init }) => init.method === 'DELETE').map(({ url }) => url)).toEqual([
    '/api/monitors/m1',
    '/api/monitors/m2',
    '/api/monitors/m2',
  ]);
});

it('explains a resolve, keeps the reason after failure, and refreshes on both attempts', async () => {
  let attempts = 0;
  const requests = stubServer((req) => {
    if (req.url === detail + '/resolve') {
      return ++attempts === 1
        ? json(403, {})
        : json(200, { ...firing, state: 'resolved', endedAt: new Date().toISOString() });
    }
    return answer(req);
  });
  const { client, controller } = visit('/monitors/m1');
  client.setQueryData(['services-open-firings'], {});
  fireEvent.click(await screen.findByRole('button', { name: 'Resolve' }));
  const dialog = within(await screen.findByRole('dialog', { name: 'Resolve this firing' }));
  expect(await dialog.findByText('This firing (/checkout)')).toBeInTheDocument();
  expect(await dialog.findByText(group.name)).toBeInTheDocument();
  expect(await dialog.findByText('Nothing else')).toBeInTheDocument();
  const reason = dialog.getByRole('textbox', { name: 'Reason' });
  fireEvent.change(reason, { target: { value: '  Recovered  ' } });
  expect(attempts).toBe(0);
  fireEvent.click(dialog.getByRole('button', { name: 'Resolve' }));
  expect(await dialog.findByRole('alert')).toHaveTextContent('Your role does not allow this.');
  expect(reason).toHaveValue('  Recovered  ');
  expect(client.getQueryState(['services-open-firings'])?.isInvalidated).toBe(true);
  fireEvent.click(dialog.getByRole('button', { name: 'Resolve' }));
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  const writes = requests.filter(({ init }) => init.method !== 'GET');
  expect(writes).toHaveLength(2);
  for (const write of writes) {
    expect(write.url).toBe(detail + '/resolve');
    expect(write.init.method).toBe('POST');
    expect(write.body).toEqual({ reason: 'Recovered' });
    expect(write.init.signal).toBe(controller.signal);
  }
  expect(
    requests.filter(({ url, init }) => url === '/api/monitors/m1' && init.method === 'GET')
  ).toHaveLength(3);
});

it('distinguishes a refused re-send from a queued one and handles a resolve race in the panel', async () => {
  let attempts = 0;
  const requests = stubServer((req) => {
    if (req.url === detail + '/redispatch')
      return ++attempts === 1 ? json(409, {}) : json(200, firing);
    if (req.url === detail + '/resolve') return json(409, {});
    return answer(req);
  });
  const { controller } = visit('/monitors?tab=firings&firing=m1%3Af1');
  const panel = within(await screen.findByRole('complementary', { name: /^Fired / }));
  expect(await panel.findByRole('link', { name: 'Open groups' })).toHaveAttribute(
    'href',
    '/monitors?tab=notifications&group=g1'
  );
  fireEvent.click(panel.getByRole('button', { name: 'Re-send' }));
  await waitFor(() => expect(toast.error).toHaveBeenCalledWith('Could not send it again.'));
  expect(panel.queryByText(/^Queued/)).toBeNull();
  fireEvent.click(panel.getByRole('button', { name: 'Re-send' }));
  expect(await panel.findByText(/^Queued for re-send /)).toBeInTheDocument();
  fireEvent.click(panel.getByRole('button', { name: 'Resolve' }));
  const dialog = await screen.findByRole('dialog', { name: 'Resolve this firing' });
  fireEvent.click(within(dialog).getByRole('button', { name: 'Resolve' }));
  await waitFor(() => expect(toast.success).toHaveBeenCalledWith('It had already closed.'));
  const writes = requests.filter(({ init }) => init.method === 'POST');
  expect(writes.map(({ url }) => url)).toEqual([
    detail + '/redispatch',
    detail + '/redispatch',
    detail + '/resolve',
  ]);
  expect(writes.map(({ body }) => body)).toEqual([{}, {}, {}]);
  expect(writes.every(({ init }) => init.signal === controller.signal)).toBe(true);
});

it.each([
  { state: 'pending', endedAt: null, monitorDeleted: false, canResolve: true },
  {
    state: 'resolved',
    endedAt: new Date().toISOString(),
    monitorDeleted: false,
    canResolve: false,
  },
  { state: 'firing', endedAt: null, monitorDeleted: true, canResolve: false },
])('withholds Re-send for $state, deleted: $monitorDeleted', async ({ canResolve, ...fields }) => {
  const requests = stubServer((req) =>
    req.url === detail ? json(200, { firing: { ...firing, ...fields }, sends: [] }) : answer(req)
  );
  visit('/monitors?tab=firings&firing=m1%3Af1');
  expect(await screen.findByText('What was sent')).toBeInTheDocument();
  expect(screen.queryByRole('button', { name: 'Re-send' })).toBeNull();
  expect(Boolean(screen.queryByRole('button', { name: 'Resolve' }))).toBe(canResolve);
  expect(requests.every(({ init }) => init.method === 'GET')).toBe(true);
});

it('stops a pending re-send on sign-out without reporting or refreshing in the next session', async () => {
  let finish!: (response: Response) => void;
  const requests = stubServer((req) =>
    req.url === detail + '/redispatch'
      ? new Promise<Response>((resolve) => {
          finish = resolve;
        })
      : answer(req)
  );
  const { controller, client, view } = visit('/monitors/m1?firing=f1');
  const button = await screen.findByRole('button', { name: 'Re-send' });
  fireEvent.click(button);
  expect(button).toBeDisabled();
  const write = requests.find(({ init }) => init.method === 'POST');
  expect(write?.init.signal).toBe(controller.signal);
  const invalidate = vi.spyOn(client, 'invalidateQueries');
  controller.abort();
  client.clear();
  view.unmount();
  expect(write?.init.signal?.aborted).toBe(true);
  await act(async () => finish(json(409, {})));
  expect(invalidate).not.toHaveBeenCalled();
  expect(toast.error).not.toHaveBeenCalled();
  expect(toast.success).not.toHaveBeenCalled();
});
