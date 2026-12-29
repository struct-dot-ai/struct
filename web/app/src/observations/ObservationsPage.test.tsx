import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { MemoryRouter, Route, Routes } from 'react-router-dom';
import { expect, it, vi } from 'vitest';
import { observationFilter } from 'struct-web-ui/observations';
import { observationExploreLink } from 'struct-web-ui/explore';
import { SessionContext } from '../session';
import { json, ME, stubServer, type SentRequest } from '../test/server';
import { ObservationHistory, ObservationPage, ObservationsListPage } from './ObservationsPage';

const root = '/api/observations';
const scope = { id: 'scope-a', serviceName: 'worker', environment: 'test', baselineRevision: 7 };
const scoped = `${root}/scopes/${scope.id}`;
const id = 'job/done%2F';
const detail = `/observations/${scope.id}/job%2Fdone%252F`;
const definition = {
  target: { module: 'jobs.runner', symbol: 'Job.finish' },
  at: { event: 'return' },
  emit: { event: { name: 'job.finished', attributes: { count: { field: 'processed' } } } },
};
const version = { definitionId: 'def_1', content: { runtime: 'python', definition } };
const row = {
  scopeId: scope.id,
  serviceName: scope.serviceName,
  environment: scope.environment,
  observationId: id,
  enabled: true,
  description: 'Finished jobs',
  status: 'delivering',
  overlayId: null,
  expiresAt: null,
  preview: null,
  volume24h: { events: 2, spans: 0 },
  healthReason: null,
};
const observation = {
  observationId: id,
  baselineRevision: 3,
  enabled: true,
  versions: [version],
  description: row.description,
};
const metadata = { scopeId: scope.id, revision: 8, observations: [observation] };
const entry = {
  id: 'entry-one',
  at: '2026-02-01T12:00:00Z',
  kind: 'publication',
  revision: 7,
  actor: { kind: 'api_key', channel: 'api', credentialId: 'not-for-display' },
};

function open(path: string, permission: 'member' | 'admin' = 'member') {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: 300_000 } },
  });
  const controller = new AbortController();
  const view = render(
    <SessionContext
      value={{
        csrf: 'test-only',
        me: { ...ME, permission },
        signOut: vi.fn(),
        signal: controller.signal,
      }}
    >
      <QueryClientProvider client={client}>
        <MemoryRouter initialEntries={[path]}>
          <Routes>
            <Route path="/observations" element={<ObservationsListPage />} />
            <Route path="/observations/history" element={<ObservationHistory />} />
            <Route path="/observations/:scopeId/:observationId" element={<ObservationPage />} />
          </Routes>
        </MemoryRouter>
      </QueryClientProvider>
    </SessionContext>
  );
  return { client, controller, ...view };
}

function read({ url }: SentRequest) {
  const [path] = url.split('?');
  if (path === scoped) return json(200, scope);
  if (path === `${scoped}/observations`) return json(200, metadata);
  if (path === `${root}/history`) return json(200, { entries: [entry] });
  if (path === `${root}/definitions`)
    return json(200, { definitions: [{ definitionId: 'def_1', definition }] });
  if (path === `${scoped}/verify`) {
    return json(200, {
      scope,
      observations: [{ observationId: id, enabled: true, status: 'no_data_yet' }],
    });
  }
  throw new Error(`Unexpected request: ${url}`);
}

it('follows the catalog and scoped cursors, reads definitions and keeps the exact ID and filters', async () => {
  const sent = stubServer((request) => {
    const [path, query] = request.url.split('?');
    const params = new URLSearchParams(query);
    if (path === root) {
      return json(
        200,
        params.has('cursor') ? { rows: [row], nextCursor: null } : { rows: [], nextCursor: 'a+b' }
      );
    }
    if (
      path === `${scoped}/observations` &&
      !params.has('includeDefinitions') &&
      !params.has('cursor')
    ) {
      return json(200, { ...metadata, observations: [], nextCursor: 'next' });
    }
    return read(request);
  });
  const { client } = open('/observations?q=finish&service=worker');
  const link = await screen.findByRole('link', { name: /job\/done%2F/ });
  expect(link).toHaveAttribute('href', detail);
  expect(screen.queryByText('Add observation')).toBeNull();
  expect(sent.map((r) => r.url)).toEqual([
    `${root}?previews=exclude&limit=200`,
    `${root}?previews=exclude&limit=200&cursor=a%2Bb`,
    `${scoped}/observations?includeDefinitions=true&limit=50`,
  ]);
  fireEvent.click(link);
  expect(await screen.findByText('No data yet')).toBeVisible();
  expect(await screen.findByText('API key')).toBeVisible();
  expect(screen.getByRole('link', { name: 'Observations' })).toHaveAttribute(
    'href',
    '/observations?q=finish&service=worker'
  );
  expect(sent.map((r) => r.url)).toEqual(
    expect.arrayContaining([
      `${scoped}/observations?limit=500&cursor=next`,
      `${root}/definitions?id=def_1`,
      `${root}/history?scopeId=scope-a&observationId=job%2Fdone%252F`,
      `${scoped}/verify?observation_id=job%2Fdone%252F&since_seconds=86400`,
    ])
  );
  expect(sent.every(({ init }) => init.method === 'GET' && init.signal)).toBe(true);
  expect(screen.queryByRole('button', { name: 'Stop' })).toBeNull();
  expect(document.body.textContent).not.toContain('not-for-display');
  expect(
    JSON.stringify(
      client
        .getQueryCache()
        .getAll()
        .map(({ queryKey }) => queryKey)
    )
  ).not.toContain('test-only');
});

it('shows an ended preview without a definition, verification or action', async () => {
  const sent = stubServer((request) => {
    if (request.url.startsWith(`${root}?`)) {
      return json(200, {
        rows: [{ ...row, preview: { state: 'ended', matches: 27 } }],
        nextCursor: null,
      });
    }
    if (request.url.startsWith(`${scoped}/observations?`))
      return json(200, { ...metadata, observations: [] });
    return read(request);
  });
  open('/observations?previews=1', 'admin');
  expect(await screen.findByText('27')).toBeVisible();
  fireEvent.click(await screen.findByRole('link', { name: /job\/done%2F/ }));
  expect(await screen.findByText('This preview has ended.')).toBeVisible();
  expect(sent[0].url).toBe(`${root}?previews=only&limit=200`);
  expect(sent.map(({ url }) => url)).toContain(
    `${root}?q=job%2Fdone%252F&service=worker&environment=test&previews=only`
  );
  expect(sent.some(({ url }) => url.includes('/verify') || url.includes('/definitions'))).toBe(
    false
  );
  expect(screen.queryByText('Stop')).toBeNull();
});

it('keeps the earlier History entries and retries the failed cursor, without looking up people', async () => {
  let attempts = 0;
  const sent = stubServer(({ url }) => {
    if (url === `${root}/history`) return json(200, { entries: [entry], nextCursor: 'a/b' });
    if (++attempts === 1) return json(503, { detail: 'private failure' });
    return json(200, {
      entries: [
        { ...entry, revision: 6, id: 'earlier', operations: { counts: { stopObservation: 1 } } },
      ],
    });
  });
  open('/observations/history');
  expect(screen.getByRole('heading', { name: 'History' })).toBeVisible();
  expect(screen.getByRole('link', { name: 'Observations' })).toHaveAttribute(
    'href',
    '/observations'
  );
  fireEvent.click(await screen.findByRole('button', { name: 'Load more' }));
  expect(await screen.findByRole('alert')).toHaveTextContent('Struct is busy');
  expect(screen.getByText('Published revision 7')).toBeVisible();
  expect(document.body.textContent).not.toContain('private failure');
  fireEvent.click(screen.getByRole('button', { name: 'Retry' }));
  expect(await screen.findByText('Stopped revision 6')).toBeVisible();
  expect(sent.map(({ url }) => url)).toEqual([
    `${root}/history`,
    `${root}/history?cursor=a%2Fb`,
    `${root}/history?cursor=a%2Fb`,
  ]);
});

const riley = {
  userId: 'user-riley',
  email: 'riley@example.test',
  name: ' Riley Example ',
  role: 'admin',
  joinedAt: '2026-01-01T00:00:00Z',
};
const unnamed = { ...riley, userId: 'user-unnamed', email: 'unnamed@example.test', name: null };

function by(userId: string, channel: string, revision: number) {
  return { ...entry, id: `by-${revision}`, revision, actor: { kind: 'person', channel, userId } };
}
const throughClient = {
  kind: 'mcp_client',
  channel: 'mcp',
  userId: riley.userId,
  clientId: 'client-not-for-display',
  clientName: '  Editor  ',
};

function shownActors() {
  return screen.getAllByRole('listitem').map((item) => item.querySelectorAll('p')[1].textContent);
}

/** An Observation whose first publication `actor` made, and an API key's later one. */
function addedBy(actor: object, members: () => Response | Promise<Response>) {
  return stubServer((request) => {
    if (request.url === '/api/members') return members();
    if (request.url.startsWith(`${root}/history?`)) {
      return json(200, { entries: [entry, { ...entry, id: 'first', revision: 1, actor }] });
    }
    return read(request);
  });
}

it('names the people in History, never by email, from one read of the members', async () => {
  const sent = stubServer((request) => {
    if (request.url === '/api/members') return json(200, { members: [riley, unnamed] });
    if (request.url === `${root}/history`) {
      return json(200, {
        entries: [
          { ...entry, id: 'client', revision: 13, actor: throughClient },
          by(riley.userId, 'web', 12),
          by(riley.userId, 'cli', 11),
          by(unnamed.userId, 'web', 10),
          by('user-removed', 'unknown', 9),
          { ...entry, id: 'none', revision: 8, actor: null },
          entry,
        ],
      });
    }
    return read(request);
  });
  open('/observations/history');
  expect(await screen.findByText('Riley Example via web')).toBeVisible();
  expect(shownActors()).toEqual([
    'Riley Example via MCP (Editor)',
    'Riley Example via web',
    'Riley Example via CLI',
    'Workspace member via web',
    'Workspace member',
    'Unknown actor',
    'API key',
  ]);
  expect(sent.filter(({ url }) => url === '/api/members')).toHaveLength(1);
  expect(document.body.textContent).not.toMatch(/@example\.test|user-|not-for-display/);
});

it.each([
  ['web', { kind: 'person', channel: 'web', userId: riley.userId }, 'Riley Example via web'],
  ['CLI', { kind: 'person', channel: 'cli', userId: riley.userId }, 'Riley Example via CLI'],
  ['MCP client', throughClient, 'Riley Example via MCP (Editor)'],
])('names who added an Observation through the %s', async (_, actor, text) => {
  const sent = addedBy(actor, () => json(200, { members: [riley] }));
  open(detail);
  expect(await screen.findByText(text)).toBeVisible();
  expect(screen.getByText('Added by').nextSibling).toHaveTextContent(text);
  expect(screen.queryByRole('img', { name: 'Added by Struct Agent' })).toBeNull();
  expect(sent.filter(({ url }) => url === '/api/members')).toHaveLength(1);
  expect(document.body.textContent).not.toMatch(/@example\.test|user-|not-for-display/);
});

it('says what made a change no person made, and marks what Struct agent added, without reading the members', async () => {
  const agent = { kind: 'struct_agent', channel: 'agent', agentId: 'not-for-display' };
  const sent = stubServer((request) => {
    if (request.url !== `${root}/history`) return read(request);
    const actors = [
      agent,
      { kind: 'workspace_key', channel: 'api', credentialId: 'not-for-display' },
      { kind: 'struct_staff', channel: 'admin' },
      { kind: 'legacy_credential', channel: 'unknown', credentialId: 'not-for-display' },
      { kind: 'a_later_kind', channel: 'web' },
    ];
    return json(200, {
      entries: actors.map((actor, n) => ({ ...entry, id: `a-${n}`, revision: 9 - n, actor })),
    });
  });
  const history = open('/observations/history');
  expect(await screen.findByText(/Struct agent via agent/)).toBeVisible();
  expect(shownActors()).toEqual([
    'Struct agent via agent',
    'Workspace key via API',
    'Struct staff via admin',
    'Credential',
    'Unknown actor',
  ]);
  expect(document.body.textContent).not.toContain('not-for-display');
  history.unmount();

  const reads = addedBy(agent, () => json(200, { members: [riley] }));
  open(detail);
  expect(await screen.findByText('Struct agent via agent')).toBeVisible();
  expect(screen.getByText('Added by').nextSibling).toHaveTextContent('Struct agent via agent');
  expect(screen.getByRole('img', { name: 'Added by Struct Agent' })).toBeVisible();
  expect([...sent, ...reads].filter(({ url }) => url === '/api/members')).toEqual([]);
});

it.each([
  ['refused', () => json(403, { detail: { code: 'admin_required', message: 'Private reason.' } })],
  ['unavailable', () => json(503, { detail: 'Private reason.' })],
  ['not a list', () => json(200, {})],
  ['unreachable', () => Promise.reject(new TypeError('Private reason.'))],
])('keeps both pages usable once the read of the members is %s', async (_, answer) => {
  const settled = (client: QueryClient) =>
    waitFor(() => expect(client.getQueryState(['members'])?.status).toBe('error'));
  stubServer((request) => {
    if (request.url === '/api/members') return answer();
    if (request.url === `${root}/history`) {
      return json(200, { entries: [by(riley.userId, 'web', 6), entry] });
    }
    return read(request);
  });
  const history = open('/observations/history');
  await settled(history.client);
  expect(shownActors()).toEqual(['Workspace member via web', 'API key']);
  expect(screen.queryByRole('alert')).toBeNull();
  expect(document.body.textContent).not.toMatch(/@example\.test|user-|Private reason/);
  history.unmount();

  addedBy({ kind: 'person', channel: 'web', userId: riley.userId }, answer);
  const page = open(detail);
  await settled(page.client);
  expect(screen.getByText('Added by').nextSibling).toHaveTextContent('Workspace member via web');
  expect(screen.getByRole('heading', { name: id })).toBeVisible();
  expect(screen.queryByRole('alert')).toBeNull();
  expect(document.body.textContent).not.toMatch(/@example\.test|user-|Private reason/);
});

it.each([
  [401, 'Your session has ended. Sign in again.'],
  [403, 'Your role does not allow this.'],
  [501, 'Unavailable on this server.'],
  [503, 'Struct is busy. Try again later.'],
] as const)('distinguishes a %i refusal from an empty catalog', async (status, message) => {
  const sent = stubServer(() => json(status, { detail: 'private failure' }));
  open('/observations');
  expect(await screen.findByRole('alert')).toHaveTextContent(message);
  expect(sent).toHaveLength(1);
  expect(screen.queryByText('No observations yet')).toBeNull();
});

it('distinguishes a missing scope from a missing route', async () => {
  const sent = stubServer(() => json(404, { detail: { code: 'scope_not_found' } }));
  const view = open(detail);
  expect(await screen.findByText("This Observation doesn't exist.")).toBeVisible();
  expect(screen.queryByText('Try again')).toBeNull();
  expect(sent).toHaveLength(1);
  view.unmount();
  stubServer(() => json(404, { detail: { code: 'not_available' } }));
  open(detail);
  expect(await screen.findByText('Unavailable on this server.')).toBeVisible();
  expect(screen.getByText('Try again')).toBeVisible();
});

it('keeps verified delivery facts when separate telemetry reads are forbidden', async () => {
  stubServer((request) => {
    if (request.url.startsWith(`${scoped}/verify`)) {
      return json(200, {
        scope,
        observations: [{ observationId: id, enabled: true, status: 'delivering', logCount: 7 }],
      });
    }
    if (request.url === '/api/telemetry/query')
      return json(403, { detail: { code: 'api_key_scope_required' } });
    return read(request);
  });
  open(detail);
  expect(await screen.findByText('Could not load the latest events')).toBeVisible();
  expect(await screen.findByText('Could not load events and spans')).toBeVisible();
  expect(screen.getAllByText('Your role does not allow this.')).toHaveLength(2);
  expect(screen.getByText('Events · 24 h').nextSibling).toHaveTextContent('7');
  expect(screen.queryByText('No events in the last day')).toBeNull();
});

it('cancels a scoped page without starting the next page after the cache clears', async () => {
  let finish!: (answer: Response) => void;
  const delayed = new Promise<Response>((resolve) => {
    finish = resolve;
  });
  const sent = stubServer((request) => (request.url === scoped ? json(200, scope) : delayed));
  const { client, unmount } = open(detail);
  await waitFor(() => expect(sent).toHaveLength(2));
  await act(async () => {
    client.clear();
    unmount();
    finish(json(200, { ...metadata, observations: [], nextCursor: 'next' }));
    await delayed;
  });
  expect(sent[1].init.signal?.aborted).toBe(true);
  expect(sent).toHaveLength(2);
});

it('shows delivery and trace context, and opens the observation’s records in Explore', async () => {
  const sent = stubServer((request) => {
    if (request.url.startsWith(`${scoped}/verify`)) {
      return json(200, {
        scope,
        observations: [{ observationId: id, enabled: true, status: 'delivering', logCount: 2 }],
      });
    }
    if (request.url !== '/api/telemetry/query') return read(request);
    const { document } = request.body as { document: { result: string } };
    if (document.result === 'time_series') return json(200, { ok: true, result: { points: [] } });
    if (document.result === 'trace')
      return json(200, { ok: true, result: { spans: [{ id: 'span-one', name: 'Process job' }] } });
    return json(200, {
      ok: true,
      result: {
        rows: [
          {
            id: 'record',
            fields: {
              timestamp: entry.at,
              'log.event_name': 'job.finished',
              'attributes.count': 3,
              trace_id: 'trace-one',
              span_id: 'span-one',
            },
          },
        ],
      },
    });
  });
  open(detail);
  const records = await screen.findByRole('table', { name: 'Latest events' });
  expect(within(records).getByText('processed')).toBeVisible();
  fireEvent.click(within(records).getByRole('button', { name: /Open job.finished/ }));
  expect(await screen.findByText('Process job')).toBeVisible();
  expect(screen.getByRole('link', { name: 'Open in Explore' })).toHaveAttribute(
    'href',
    observationExploreLink('logs', observationFilter(scope, id))
  );
  expect(sent.filter(({ init }) => init.method === 'POST')).toHaveLength(4);
});

const draft = { id: 'draft-one', serviceName: scope.serviceName, environment: scope.environment };

async function stop() {
  fireEvent.click(await screen.findByRole('button', { name: 'Stop' }));
  const dialog = await screen.findByRole('dialog');
  fireEvent.click(within(dialog).getByRole('button', { name: 'Stop' }));
}

it('publishes only after confirmation and keeps the same draft until a matching receipt arrives', async () => {
  let tries = 0;
  const sent = stubServer((request) => {
    if (request.url === `${root}/drafts`) return json(201, draft);
    if (request.url === `${root}/drafts/draft-one/publish`) {
      return json(200, {
        draftId: ++tries === 1 ? 'wrong-draft' : draft.id,
        publicationRevision: 9,
      });
    }
    return read(request);
  });
  const { controller } = open(detail, 'admin');
  fireEvent.click(await screen.findByRole('button', { name: 'Stop' }));
  const dialog = await screen.findByRole('dialog');
  expect(sent.every(({ init }) => init.method === 'GET')).toBe(true);
  const confirm = within(dialog).getByRole('button', { name: 'Stop' });
  fireEvent.click(confirm);
  expect(await within(dialog).findByRole('alert')).toHaveTextContent('Could not publish');
  fireEvent.click(confirm);
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  const writes = sent.filter(({ init }) => init.method === 'POST');
  expect(writes.map(({ url }) => url)).toEqual([
    `${root}/drafts`,
    `${root}/drafts/draft-one/publish`,
    `${root}/drafts/draft-one/publish`,
  ]);
  expect(writes[0].body).toEqual({
    serviceName: scope.serviceName,
    environment: scope.environment,
    target: { kind: 'baseline' },
    expectedTargetRevision: 7,
    operations: [{ kind: 'stopObservation', observationId: id }],
  });
  expect(writes[1].body).toBeUndefined();
  expect(writes.every(({ init }) => init.signal === controller.signal)).toBe(true);
});

it('does not publish a delayed draft after sign-out', async () => {
  let finish!: (answer: Response) => void;
  const delayed = new Promise<Response>((resolve) => {
    finish = resolve;
  });
  const sent = stubServer((request) =>
    request.url === `${root}/drafts` ? delayed : read(request)
  );
  const { unmount, client, controller } = open(detail, 'admin');
  await stop();
  await waitFor(() => expect(sent.at(-1)?.url).toBe(`${root}/drafts`));
  controller.abort();
  client.clear();
  unmount();
  await act(async () => {
    finish(json(201, draft));
    await delayed;
  });
  expect(sent.filter(({ init }) => init.method === 'POST')).toHaveLength(1);
  expect(sent.at(-1)?.init.signal?.aborted).toBe(true);
});
