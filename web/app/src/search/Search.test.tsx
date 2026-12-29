import { fireEvent, screen, waitFor, within } from '@testing-library/react';
import { useLocation } from 'react-router-dom';
import { observabilityItems, SidebarProvider } from 'struct-web-ui/shell';
import { expect, it } from 'vitest';
import { servicesInventoryQueryKey } from '../services/reads';
import { json, renderSignedIn, stubServer } from '../test/server';
import { Search } from './Search';

const items = observabilityItems({
  services: { to: '/services' },
  dashboards: { to: '/dashboards' },
  explore: { to: '/explore' },
  monitors: { to: '/monitors' },
  observations: { to: '/observations' },
});

function Location() {
  return <output aria-label="Current path">{useLocation().pathname}</output>;
}

function renderSearch(links = items) {
  return renderSignedIn(
    <SidebarProvider initialCollapsed>
      <Search groups={[{ label: 'Pages', items: links }]} />
      <Location />
    </SidebarProvider>
  );
}

function openSearch() {
  const button = screen.getByRole('button', { name: 'Search workspace' });
  const mac = button.getAttribute('aria-keyshortcuts') === 'Meta+K';
  fireEvent.keyDown(window, { key: 'k', metaKey: mac, ctrlKey: !mac });
  return screen.getByRole('combobox', { name: 'Search workspace' });
}

function type(input: HTMLElement, value: string) {
  fireEvent.change(input, { target: { value } });
}

const monitor = { id: 'm1', name: 'Cart latency', currentState: 'firing' };
const noDashboards = () => json(200, { dashboards: [], nextCursor: null });
const row = {
  scopeId: 'scope-a',
  observationId: 'cart/finished%2F',
  serviceName: 'cart',
  environment: 'test',
  description: 'Completed jobs',
  status: 'delivering',
  preview: null,
};

it('offers only installed jumps and keeps the shortcut usable when collapsed, without reads', async () => {
  const sent = stubServer(() => json(404, {}));
  renderSearch(items.slice(0, 3));
  const input = openSearch();
  expect(input).toHaveFocus();
  const jumps = screen.getByRole('group', { name: 'Jump to' });
  expect(
    within(jumps)
      .getAllByRole('option')
      .map((item) => item.textContent)
  ).toEqual(['Services', 'Dashboards', 'Explore']);
  expect(screen.queryByRole('group', { name: 'Recent' })).toBeNull();
  fireEvent.click(within(jumps).getByRole('option', { name: 'Explore' }));
  expect(screen.getByLabelText('Current path')).toHaveTextContent('/explore');
  expect(sent).toHaveLength(0);
});

it('debounces two filtered reads, includes only loaded services and opens their real links', async () => {
  const sent = stubServer(({ url }) => {
    if (url.startsWith('/api/dashboards')) return noDashboards();
    return url.startsWith('/api/monitors/')
      ? json(200, { monitors: [monitor] })
      : json(200, { rows: [row], nextCursor: null });
  });
  const { client } = renderSearch();
  client.setQueryData(servicesInventoryQueryKey(), {
    since: '2026-12-22T09:00:00Z',
    truncated: false,
    services: [
      {
        serviceName: 'cart=blue',
        traces: null,
        logs: null,
        metrics: { lastSeenAt: '2026-12-29T09:00:00Z', count: 4820 },
      },
    ],
  });
  const input = openSearch();
  type(input, '🛠'.repeat(201));
  expect(input).toHaveAttribute('aria-invalid', 'true');
  type(input, 'c');
  type(input, '  CART  ');
  expect(sent).toHaveLength(0);
  const service = await screen.findByRole('group', { name: 'Loaded services (1)' });
  expect(sent.map(({ url }) => url)).toEqual([
    '/api/dashboards?q=CART&limit=3',
    '/api/monitors/?q=CART',
    '/api/observations?q=CART&previews=exclude&limit=3',
  ]);
  expect(
    sent.every(({ init }) => init.method === 'GET' && init.credentials === 'same-origin')
  ).toBe(true);
  expect(screen.getByRole('img', { name: 'firing' })).toBeInTheDocument();
  expect(screen.getByRole('img', { name: 'Delivering' })).toBeInTheDocument();
  fireEvent.click(within(service).getByRole('option'));
  expect(screen.getByLabelText('Current path')).toHaveTextContent('/services/cart%3Dblue');
  expect(sent).toHaveLength(3);
});

it('adds a service loaded after search settles, without more reads or typing', async () => {
  const sent = stubServer(({ url }) => {
    if (url.startsWith('/api/dashboards')) return noDashboards();
    return url.startsWith('/api/monitors/')
      ? json(200, { monitors: [monitor] })
      : json(200, { rows: [], nextCursor: null });
  });
  const { client } = renderSearch();
  type(openSearch(), 'cart');
  expect(await screen.findByRole('option', { name: /Cart latency/ })).toBeVisible();
  expect(screen.queryByRole('group', { name: /Loaded services/ })).toBeNull();
  client.setQueryData(servicesInventoryQueryKey(), {
    since: '2026-12-22T09:00:00Z',
    truncated: false,
    services: [
      {
        serviceName: 'cart',
        traces: null,
        logs: { lastSeenAt: '2026-12-29T09:00:00Z', count: 12 },
        metrics: null,
      },
    ],
  });
  expect(await screen.findByRole('group', { name: 'Loaded services (1)' })).toBeVisible();
  expect(sent).toHaveLength(3);
});

it('does not infer totals or retry a denied reader, and follows the exact Observation cursor', async () => {
  const cursor = 'next+/=';
  const sent = stubServer(({ url }) => {
    if (url.startsWith('/api/dashboards')) return noDashboards();
    if (url.startsWith('/api/monitors/')) return json(403, { detail: 'Denied' });
    const last = url.includes('cursor=');
    return json(200, { rows: [row], nextCursor: last ? null : cursor });
  });
  renderSearch();
  type(openSearch(), 'cart');
  expect(
    await screen.findByText('Some results unavailable (Monitors not available)')
  ).toBeVisible();
  expect(screen.queryByText('Retry search')).toBeNull();
  expect(screen.queryByText('No results for “cart”')).toBeNull();
  fireEvent.click(screen.getByRole('option', { name: 'More Observations' }));
  fireEvent.click(await screen.findByRole('option', { name: 'Next page' }));
  fireEvent.click(await screen.findByRole('option', { name: /Completed jobs/ }));
  expect(screen.getByLabelText('Current path')).toHaveTextContent(
    '/observations/scope-a/cart%2Ffinished%252F'
  );
  expect(sent.slice(3).map(({ url }) => url)).toEqual([
    '/api/observations?q=cart&previews=exclude&limit=20',
    '/api/observations?q=cart&previews=exclude&limit=20&cursor=next%2B%2F%3D',
  ]);
});

it('keeps matches usable after a transient failure and cancels both obsolete reads', async () => {
  const sent = stubServer(({ url }) => {
    if (url.includes('pending')) return new Promise<Response>(() => undefined);
    if (url.startsWith('/api/dashboards')) return noDashboards();
    if (url.startsWith('/api/observations')) return json(504, {});
    return json(200, { monitors: [monitor] });
  });
  renderSearch();
  const input = openSearch();
  type(input, 'pending');
  await waitFor(() => expect(sent).toHaveLength(3));
  type(input, 'cart');
  await waitFor(() =>
    expect(sent.slice(0, 3).every(({ init }) => init.signal?.aborted)).toBe(true)
  );
  expect(
    await screen.findByText('Some results unavailable (Observations timed out)')
  ).toBeVisible();
  expect(screen.getByRole('option', { name: 'Retry search' })).toBeInTheDocument();
  fireEvent.click(screen.getByRole('option', { name: /latency/ }));
  expect(screen.getByLabelText('Current path')).toHaveTextContent('/monitors/m1');
});

it('offers no detail links for invalid results and queries only monitors when expanded', async () => {
  const sent = stubServer(({ url }) => {
    if (url.startsWith('/api/dashboards')) return noDashboards();
    if (url.startsWith('/api/observations')) {
      return json(200, { rows: [{ ...row, preview: { state: 'active' } }] });
    }
    const monitors = Array.from({ length: 4 }, (_, index) => ({
      ...monitor,
      id: `m${index}`,
      name: `Cart latency ${index}`,
    }));
    return json(200, { monitors });
  });
  renderSearch();
  type(openSearch(), 'latency');
  expect(
    await screen.findByText('Some results unavailable (Observations could not load)')
  ).toBeVisible();
  expect(screen.queryByRole('option', { name: /Completed jobs/ })).toBeNull();
  fireEvent.click(screen.getByRole('option', { name: 'All 4 Monitors' }));
  expect(await screen.findByRole('group', { name: 'Monitors (4)' })).toBeVisible();
  expect(sent.slice(3).map(({ url }) => url)).toEqual(['/api/monitors/?q=latency']);
});

it('finds dashboards by title, names their folder and opens one', async () => {
  const sent = stubServer(({ url }) => {
    if (url.startsWith('/api/dashboards')) {
      return json(200, {
        dashboards: [{ id: 'd 1', title: 'Checkout overview', folder: 'Payments' }],
        nextCursor: null,
      });
    }
    return url.startsWith('/api/monitors/')
      ? json(200, { monitors: [] })
      : json(200, { rows: [], nextCursor: null });
  });
  renderSearch();
  type(openSearch(), 'checkout');
  const group = await screen.findByRole('group', { name: 'Dashboards (1)' });
  expect(within(group).getByRole('option', { name: /Checkout overview/ })).toHaveTextContent(
    'Payments'
  );
  expect(sent[0].url).toBe('/api/dashboards?q=checkout&limit=3');
  fireEvent.click(within(group).getByRole('option', { name: /Checkout overview/ }));
  expect(screen.getByLabelText('Current path')).toHaveTextContent('/dashboards/d%201');
});
