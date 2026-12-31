import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { MemoryRouter, Route, Routes, useLocation } from 'react-router-dom';
import { describe, expect, it, vi } from 'vitest';
import { SessionContext } from '../session';
import { json, ME, stubServer, type SentRequest } from '../test/server';
import { MonitorPage, MonitorsPage, SyntheticPage } from './Monitors';

vi.mock('../services/RangeChart', () => ({ Plot: () => <div data-testid="plot" /> }));

const NOW = Date.now();
const iso = (offset: number) => new Date(NOW + offset).toISOString();

const check = {
  id: 's1',
  name: 'Checkout health',
  url: 'https://shop.example.com/health',
  method: 'GET',
  headers: { 'X-Api-Key': '********' },
  intervalSeconds: 60,
  timeoutSeconds: 10,
  assertions: { statuses: ['2xx'], maxDurationMs: null, bodyContains: 'ok' },
  locations: ['self-hosted'],
  enabled: true,
  alertMonitorId: 'r1',
  severity: 'critical',
  consecutiveFailures: 2,
  nextRunAt: iso(30_000),
  lastRunAt: iso(-30_000),
  lastSuccessAt: iso(-180_000),
  lastStatusCode: 503,
  lastDurationMs: 140,
  lastError: 'the status 503 is not one of 2xx',
  createdAt: iso(-86_400_000),
  updatedAt: iso(-3_600_000),
};
const quiet = {
  ...check,
  id: 's2',
  name: 'Docs home',
  url: 'https://docs.example.com/',
  headers: {},
  alertMonitorId: null,
  severity: null,
  consecutiveFailures: 0,
  lastStatusCode: 200,
  lastError: null,
  assertions: { statuses: ['2xx'], maxDurationMs: null, bodyContains: null },
};
const rule = {
  id: 'r1',
  name: 'Synthetic monitor: Checkout health',
  kind: 'synthetic',
  severity: 'critical',
  currentState: 'firing',
  cadenceSeconds: 60,
  evaluationWindowSeconds: 120,
  sourceType: 'condition',
  sourceConfig: {},
  enabled: true,
  notificationGroupIds: ['g1'],
};
const group = {
  id: 'g1',
  name: 'Payments on-call',
  destinations: [],
  updatedAt: '2026-12-01T00:00:00Z',
};
const passed = {
  passed: true,
  attempts: 1,
  statusCode: 200,
  durationSeconds: 0.12,
  errorType: null,
  error: null,
  tlsDaysRemaining: 80.4,
};

function runsAnswer(start: string) {
  return {
    ok: true,
    result: {
      points: [
        { bucket: start, group: 'resource.struct.synthetic.monitor_id=s1', value: 0 },
        { bucket: start, group: 'resource.struct.synthetic.monitor_id=s2', value: 1 },
      ],
    },
  };
}

function answer(request: SentRequest) {
  const { pathname } = new URL(request.url, 'https://example.test');
  const method = request.init.method ?? 'GET';
  if (pathname === '/api/synthetic-monitors' && method === 'GET') {
    return json(200, { observabilityEnabled: true, maxMonitors: 50, monitors: [check, quiet] });
  }
  if (pathname === '/api/synthetic-monitors/s1' && method === 'GET') return json(200, check);
  if (pathname === '/api/synthetic-monitors/s1/run') return json(200, passed);
  if (pathname === '/api/synthetic-monitors/test') return json(200, passed);
  if (pathname === '/api/synthetic-monitors' && method === 'POST') return json(201, check);
  if (pathname === '/api/synthetic-monitors/s1' && method === 'PATCH') return json(200, check);
  if (pathname === '/api/synthetic-monitors/s1' && method === 'DELETE') {
    return new Response(null, { status: 204 });
  }
  if (pathname === '/api/telemetry/query') {
    const document = (request.body as { document: { range: { start: string } } }).document;
    return json(200, runsAnswer(document.range.start));
  }
  if (pathname === '/api/monitors/') return json(200, { monitors: [rule] });
  if (pathname === '/api/monitors/r1') return json(200, rule);
  if (pathname === '/api/monitors/firings') return json(200, { firings: [], hasMore: false });
  if (pathname === '/api/notification-groups/') return json(200, { groups: [group] });
  return json(404, {});
}

function Location() {
  const location = useLocation();
  return <output>{location.pathname + location.search}</output>;
}

function visit(path: string, permission: 'member' | 'admin' = 'admin') {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(
    <SessionContext
      value={{
        csrf: 'sample',
        me: { ...ME, permission },
        signOut: vi.fn(),
        signal: new AbortController().signal,
      }}
    >
      <QueryClientProvider client={client}>
        <MemoryRouter initialEntries={[path]}>
          <Routes>
            <Route path="/monitors" element={<MonitorsPage />} />
            <Route path="/monitors/synthetics/new" element={<SyntheticPage />} />
            <Route path="/monitors/synthetics/:checkId/edit" element={<SyntheticPage />} />
            <Route path="/monitors/:monitorId" element={<MonitorPage />} />
          </Routes>
          <Location />
        </MemoryRouter>
      </QueryClientProvider>
    </SessionContext>
  );
  return client;
}

describe('Synthetics', () => {
  it('lists every check with its request, state, last run, last 24 hours and alert groups', async () => {
    const sent = stubServer(answer);
    visit('/monitors?tab=synthetics');
    const table = await screen.findByRole('table', { name: 'Checks' });
    const rows = within(table).getAllByRole('row').slice(1);
    expect(rows.map((row) => within(row).getAllByRole('cell')[0].textContent)).toEqual([
      'Checkout healthGET shop.example.com/health',
      'Docs homeGET docs.example.com/',
    ]);
    expect(within(rows[0]).getByText('Firing')).toBeInTheDocument();
    expect(within(rows[0]).getByText('503 in 140 ms')).toBeInTheDocument();
    expect(await within(rows[0]).findByText('Payments on-call')).toBeInTheDocument();
    expect(within(rows[1]).getByText('No alert')).toBeInTheDocument();
    expect(
      await within(rows[0]).findByRole('img', { name: /1 half-hour with a failed run/ })
    ).toBeInTheDocument();
    expect(
      within(rows[1]).getByRole('img', { name: /0 half-hours with a failed run, 1 with only/ })
    ).toBeInTheDocument();
    const runs = sent.find(({ url }) => url === '/api/telemetry/query');
    expect(runs?.init.method).toBe('POST');
    expect(runs?.body).toMatchObject({
      document: {
        step: '30m',
        queries: [
          {
            metric: { metric: 'synthetic.monitor.success', time: 'min', space: 'min' },
            groupBy: ['resource.struct.synthetic.monitor_id'],
          },
        ],
      },
    });
    expect(screen.getByRole('link', { name: 'New check' })).toHaveAttribute(
      'href',
      '/monitors/synthetics/new'
    );
  });

  it('runs a check now, and deletes one after asking, without a body', async () => {
    const sent = stubServer(answer);
    visit('/monitors?tab=synthetics');
    fireEvent.pointerDown(await screen.findByRole('button', { name: 'More for Checkout health' }), {
      button: 0,
      ctrlKey: false,
    });
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Run now' }));
    expect(await screen.findByText(/Ran now, .*: passed\. 200 in 120 ms, 1 try/)).toBeVisible();
    expect(
      sent.some(
        ({ url, init }) => url === '/api/synthetic-monitors/s1/run' && init.method === 'POST'
      )
    ).toBe(true);

    fireEvent.pointerDown(screen.getByRole('button', { name: 'More for Checkout health' }), {
      button: 0,
      ctrlKey: false,
    });
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Delete' }));
    const dialog = await screen.findByRole('dialog');
    expect(
      within(dialog).getByText('The check, its alert and its stored header values')
    ).toBeInTheDocument();
    fireEvent.click(within(dialog).getByRole('button', { name: 'Delete check' }));
    await waitFor(() =>
      expect(
        sent.some(
          ({ url, init }) => url === '/api/synthetic-monitors/s1' && init.method === 'DELETE'
        )
      ).toBe(true)
    );
    await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());
  });

  it('shows the checks without changes to a person who may only read', async () => {
    stubServer(answer);
    visit('/monitors?tab=synthetics', 'member');
    await screen.findByRole('table', { name: 'Checks' });
    expect(screen.queryByRole('link', { name: 'New check' })).not.toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /More for/ })).not.toBeInTheDocument();
  });

  it('tests a new check against a private address, and creates it with its alert', async () => {
    const sent = stubServer(answer);
    visit('/monitors/synthetics/new');
    fireEvent.change(await screen.findByRole('textbox', { name: 'URL' }), {
      target: { value: 'http://10.0.0.8:8080/health' },
    });
    fireEvent.change(screen.getByRole('textbox', { name: 'Name' }), {
      target: { value: 'Internal health' },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Test' }));
    expect(await screen.findByText('Passed')).toBeInTheDocument();
    expect(screen.getByText('80 days left')).toBeInTheDocument();
    const test = sent.find(({ url }) => url === '/api/synthetic-monitors/test');
    expect(test?.body).toMatchObject({
      name: 'Internal health',
      url: 'http://10.0.0.8:8080/health',
      method: 'GET',
      intervalSeconds: 60,
      timeoutSeconds: 10,
      assertions: { statuses: ['2xx'], maxDurationMs: null, bodyContains: null },
      alert: true,
      severity: 'critical',
    });
    fireEvent.click(screen.getByRole('button', { name: 'Create check' }));
    await waitFor(() => expect(screen.getByText('/monitors?tab=synthetics')).toBeInTheDocument());
    const created = sent.find(
      ({ url, init }) => url === '/api/synthetic-monitors' && init.method === 'POST'
    );
    expect(created?.body).toMatchObject({ name: 'Internal health', notificationGroupIds: [] });
  });

  it('opens a stored check with its header names only and saves only what changed', async () => {
    const sent = stubServer(answer);
    visit('/monitors/synthetics/s1/edit');
    const url = await screen.findByRole('textbox', { name: 'URL' });
    expect(url).toHaveValue(check.url);
    expect(screen.getByRole('textbox', { name: 'Header 1 name' })).toHaveValue('X-Api-Key');
    expect(screen.getByRole('textbox', { name: 'Header 1 value' })).toHaveValue('');
    expect(await screen.findByText('Payments on-call')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Run' }));
    expect(await screen.findByText('Passed')).toBeInTheDocument();
    fireEvent.change(screen.getByRole('textbox', { name: 'Name' }), {
      target: { value: 'Checkout health, EU' },
    });
    expect(screen.getByText('was Checkout health')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Save changes' }));
    await waitFor(() => expect(screen.getByText('/monitors?tab=synthetics')).toBeInTheDocument());
    const saved = sent.find(
      ({ url: to, init }) => to === '/api/synthetic-monitors/s1' && init.method === 'PATCH'
    );
    expect(saved?.body).toEqual({ name: 'Checkout health, EU' });
  });

  it('edits a check’s alert in the check’s form, and from the Synthetics tab until the check is known', async () => {
    let list!: (answer: Response) => void;
    const checks = new Promise<Response>((resolve) => {
      list = resolve;
    });
    stubServer((request) => (request.url === '/api/synthetic-monitors' ? checks : answer(request)));
    visit('/monitors/r1');
    const edit = await screen.findByRole('link', { name: 'Edit' });
    expect(edit).toHaveAttribute('href', '/monitors?tab=synthetics');
    list(json(200, { maxMonitors: 50, monitors: [quiet, check] }));
    await waitFor(() => expect(edit).toHaveAttribute('href', '/monitors/synthetics/s1/edit'));
    fireEvent.click(edit);
    expect(await screen.findByRole('textbox', { name: 'URL' })).toHaveValue(check.url);
  });

  it.each([
    [
      'a list without its check',
      () => json(200, { maxMonitors: 50, monitors: [quiet] }),
      'success',
    ],
    ['an empty list', () => json(200, { maxMonitors: 50, monitors: [] }), 'success'],
    ['an unavailable server', () => json(503, { detail: 'Private reason.' }), 'error'],
    ['an answer that is no list', () => json(200, { monitors: 'none' }), 'error'],
    [
      'a check with no name',
      () => json(200, { maxMonitors: 50, monitors: [{ id: 's1' }] }),
      'error',
    ],
    ['no connection', () => Promise.reject(new TypeError('Private reason.')), 'error'],
  ])(
    'keeps Edit on the Synthetics tab after %s, until a later read finds the check',
    async (_, first, status) => {
      const key = ['synthetic-monitors', 'list'];
      let checks: () => Response | Promise<Response> = first;
      const sent = stubServer((request) =>
        request.url === '/api/synthetic-monitors' ? checks() : answer(request)
      );
      const client = visit('/monitors/r1');
      const edit = await screen.findByRole('link', { name: 'Edit' });
      await waitFor(() => expect(client.getQueryState(key)?.status).toBe(status));
      expect(edit).toHaveAttribute('href', '/monitors?tab=synthetics');
      expect(screen.getByRole('heading', { name: rule.name })).toBeInTheDocument();
      expect(document.body.textContent).not.toContain('Private reason');

      const readAgain = () =>
        act(async () => {
          await client.refetchQueries({ queryKey: key });
          await new Promise((shown) => setTimeout(shown));
        });
      checks = () => json(200, { maxMonitors: 50, monitors: [quiet, check] });
      await readAgain();
      expect(edit).toHaveAttribute('href', '/monitors/synthetics/s1/edit');
      checks = first;
      await readAgain();
      expect(edit).toHaveAttribute(
        'href',
        status === 'error' ? '/monitors/synthetics/s1/edit' : '/monitors?tab=synthetics'
      );
      expect(sent.filter(({ url }) => url === '/api/synthetic-monitors')).toHaveLength(3);
      expect(sent.every(({ init }) => init.method === 'GET')).toBe(true);
    }
  );

  it('reads the checks for a check’s alert only, and only for a person who may change it', async () => {
    const plain = { ...rule, id: 'm1', name: 'Slow checkout', kind: 'metrics' };
    const sent = stubServer((request) =>
      request.url === '/api/monitors/m1' ? json(200, plain) : answer(request)
    );
    visit('/monitors/m1');
    expect(await screen.findByRole('link', { name: 'Edit' })).toHaveAttribute(
      'href',
      '/monitors/m1/edit'
    );
    cleanup();
    visit('/monitors/r1', 'member');
    expect(await screen.findByRole('heading', { name: rule.name })).toBeInTheDocument();
    expect(screen.queryByRole('link', { name: 'Edit' })).not.toBeInTheDocument();
    expect(sent.some(({ url }) => url.startsWith('/api/synthetic-monitors'))).toBe(false);
  });

  describe('A check’s alert among the other monitors', () => {
    const calm = {
      ...rule,
      id: 'r2',
      name: 'Synthetic monitor: Docs home',
      currentState: 'inactive',
    };
    const slow = { ...calm, id: 'm1', name: 'Slow checkout', kind: 'metrics' };
    const errors = { ...rule, id: 'm2', name: 'Checkout errors', kind: 'metrics' };
    const list = (request: SentRequest) => {
      const { pathname } = new URL(request.url, 'https://example.test');
      if (pathname === '/api/monitors/') {
        return json(200, { monitors: [rule, calm, slow, errors] });
      }
      return request.init.method === 'GET' ? answer(request) : json(200, {});
    };
    const monitorNames = () =>
      [
        ...screen.queryAllByRole('article').map((tile) => tile.getAttribute('aria-label')),
        ...screen
          .queryAllByRole('row')
          .slice(1)
          .map((row) => within(row).getByRole('link').textContent),
      ].sort();
    const open = async (name: string | RegExp) => {
      fireEvent.keyDown(await screen.findByRole('button', { name }), { key: 'Enter' });
      return within(await screen.findByRole('menu'));
    };
    const items = async (name: string) => {
      const menu = await open(`More for ${name}`);
      const words = menu.getAllByRole('menuitem').map((item) => item.textContent);
      fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' });
      await waitFor(() => expect(screen.queryByRole('menu')).not.toBeInTheDocument());
      return words;
    };
    const writes = (sent: SentRequest[]) =>
      sent
        .filter(({ init }) => init.method !== 'GET')
        .map(({ url, init }) => `${init.method} ${url}`);

    it('is what Synthetic check shows, and is left out of Metrics', async () => {
      stubServer(list);
      visit('/monitors');
      await screen.findByRole('link', { name: calm.name });
      expect(monitorNames()).toEqual([errors.name, slow.name, calm.name, rule.name].sort());
      expect(screen.getAllByText('Synthetic check')).toHaveLength(2);
      let menu = await open(/^Kind/);
      expect(menu.getAllByRole('menuitemradio').map((item) => item.textContent)).toEqual([
        'All4',
        'Metrics2',
        'Logs0',
        'Traces0',
        'Synthetic check2',
      ]);
      fireEvent.click(menu.getByRole('menuitemradio', { name: /^Synthetic check/ }));
      await waitFor(() => expect(monitorNames()).toEqual([calm.name, rule.name].sort()));
      expect(screen.getByText('/monitors?kind=synthetic')).toBeInTheDocument();
      menu = await open(/^Kind/);
      fireEvent.click(menu.getByRole('menuitemradio', { name: /^Metrics/ }));
      await waitFor(() => expect(monitorNames()).toEqual([errors.name, slow.name].sort()));
    });

    it('offers its silence and its link, firing or not, and not what its check changes', async () => {
      const sent = stubServer(list);
      visit('/monitors');
      await screen.findByRole('link', { name: calm.name });
      const silences = [
        'Silence for 1 hour',
        'Silence for 4 hours',
        'Silence until tomorrow 9:00 UTC',
      ];
      expect(await items(rule.name)).toEqual([...silences, 'Copy link']);
      expect(await items(calm.name)).toEqual([...silences, 'Copy link']);
      expect(await items(errors.name)).toEqual([...silences, 'Turn off', 'Delete']);
      expect(await items(slow.name)).toEqual([...silences, 'Turn off', 'Delete']);
      const menu = await open(`More for ${calm.name}`);
      fireEvent.click(menu.getByRole('menuitem', { name: 'Silence for 1 hour' }));
      await waitFor(() => expect(writes(sent)).toEqual(['POST /api/monitors/r2/silence']));
    });

    it.each([
      ['Silence for 1 hour', 'POST /api/monitors/m1/silence'],
      ['Turn off', 'PUT /api/monitors/m1'],
      ['Delete', 'DELETE /api/monitors/m1'],
    ])('is never sent when every monitor is picked for %s', async (action, request) => {
      const sent = stubServer((each) =>
        each.init.method === 'DELETE' ? json(200, { deleted: true }) : list(each)
      );
      visit('/monitors');
      await screen.findByRole('link', { name: calm.name });
      expect(screen.getByRole('checkbox', { name: `Select ${slow.name}` })).toBeInTheDocument();
      expect(screen.queryByRole('checkbox', { name: `Select ${calm.name}` })).toBeNull();
      fireEvent.click(screen.getByRole('checkbox', { name: 'Select every monitor on this page' }));
      expect(screen.getByText('1 selected')).toBeInTheDocument();
      fireEvent.click(screen.getByRole('button', { name: action }));
      if (action === 'Delete') {
        const dialog = within(await screen.findByRole('dialog'));
        fireEvent.click(dialog.getByRole('button', { name: 'Delete monitor' }));
      }
      await waitFor(() => expect(writes(sent)).toEqual([request]));
      await waitFor(() => expect(screen.queryByText('1 selected')).not.toBeInTheDocument());
      expect(writes(sent)).toEqual([request]);
    });
  });
});
