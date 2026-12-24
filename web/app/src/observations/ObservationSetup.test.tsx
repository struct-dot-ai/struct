import { fireEvent, screen, waitFor, within } from '@testing-library/react';
import { Navigate, Route, Routes } from 'react-router-dom';
import { afterEach, expect, it, vi } from 'vitest';
import { json, renderSignedIn, stubServer } from '../test/server';
import { ObservationHistory, ObservationPage, ObservationsListPage } from './ObservationsPage';

afterEach(() => {
  vi.restoreAllMocks();
});

const root = '/api/observations';

function row(serviceName: string, observationId: string, status: string | null) {
  return {
    scopeId: `scope-${serviceName}`,
    serviceName,
    environment: 'test',
    observationId,
    description: '',
    status,
    volume24h: null,
    expiresAt: null,
    preview: null,
    healthReason: null,
  };
}

function observed(observationId: string, module: string, symbol: string, event: string) {
  return {
    observationId,
    enabled: true,
    baselineRevision: 1,
    versions: [
      {
        definitionId: `def-${observationId}`,
        content: { runtime: 'python', definition: { target: { module, symbol }, at: { event } } },
      },
    ],
  };
}

it('narrows a populated list through Services and the full code point tree before copying setup', async () => {
  const write = vi.spyOn(navigator.clipboard, 'writeText').mockResolvedValue(undefined);
  const definitions = new Map([
    [
      'scope-checkout',
      [
        observed('token.issue', 'auth.tokens', 'Tokens.issue', 'enter'),
        observed('token.done', 'auth.tokens', 'Tokens.issue', 'return'),
      ],
    ],
    ['scope-worker', [observed('ack.wait', 'queue.consume', 'Broker.ack', 'return')]],
  ]);
  const sent = stubServer(({ url }) => {
    if (url === `${root}?previews=exclude&limit=200`) {
      return json(200, {
        rows: [
          row('checkout', 'token.issue', 'unhealthy'),
          row('checkout', 'token.done', 'delivering'),
          row('worker', 'ack.wait', 'no_data_yet'),
        ],
        nextCursor: '1',
      });
    }
    if (url === `${root}?previews=exclude&limit=200&cursor=1`) {
      return json(200, { rows: [row('billing', 'bill.run', null)] });
    }
    const scopeId = url.match(
      /\/scopes\/([^/]+)\/observations\?includeDefinitions=true&limit=50$/
    )?.[1];
    if (!scopeId) throw new Error(`Unexpected request: ${url}`);
    return json(200, { scopeId, revision: 1, observations: definitions.get(scopeId) ?? [] });
  });
  renderSignedIn(<ObservationsListPage />);
  await screen.findByText('Broker.ack');
  expect(screen.getByText('4 observations')).toBeVisible();
  fireEvent.click(screen.getByRole('button', { name: 'Services All' }));
  const service = screen.getByRole('checkbox', { name: /^checkout.*needs attention.*2$/ });
  fireEvent.click(service);
  expect(service).toBeChecked();
  expect(screen.getByText('2 observations')).toBeVisible();
  expect(screen.getByRole('checkbox', { name: /^worker.*1$/ })).not.toBeChecked();

  const code = screen.getByRole('button', { name: 'Code point All' });
  if (code.getAttribute('aria-expanded') === 'false') fireEvent.click(code);
  const tree = within(screen.getByRole('list', { name: 'Code points' }));
  fireEvent.click(tree.getByRole('button', { name: 'Open auth' }));
  fireEvent.click(tree.getByRole('button', { name: 'Open tokens' }));
  fireEvent.click(tree.getByRole('button', { name: 'Open Tokens.issue' }));
  expect(tree.getByRole('button', { name: /^is called.*needs attention.*1$/ })).toBeVisible();
  fireEvent.click(tree.getByRole('button', { name: 'returns 1' }));
  expect(tree.getByRole('button', { name: 'returns 1' })).toHaveAttribute('aria-pressed', 'true');
  expect(screen.getByText('auth.tokens Tokens.issue returns')).toBeVisible();
  expect(screen.getByText('1 observation')).toBeVisible();
  expect(screen.getByRole('link', { name: /^token\.done/ })).toHaveAttribute(
    'href',
    '/observations/scope-checkout/token.done'
  );
  expect(screen.queryByRole('link', { name: /^token\.issue/ })).toBeNull();

  fireEvent.click(screen.getByRole('button', { name: 'Add observation' }));
  const panel = await screen.findByRole('dialog', { name: 'Add an observation' });
  expect(panel).toHaveTextContent(
    `struct login --profile local --mode self-hosted --server ${window.location.origin}`
  );
  expect(panel).toHaveTextContent('signed-in Struct CLI');
  expect(within(panel).queryByRole('link')).toBeNull();
  fireEvent.click(within(panel).getByRole('button', { name: 'Copy the prompt' }));
  fireEvent.click(within(panel).getByRole('button', { name: 'Copy the commands' }));
  expect(write).toHaveBeenNthCalledWith(
    1,
    expect.stringMatching(
      /^Target our Struct server .* Add a Struct observation to checkout on auth\.tokens Tokens\.issue\. I want to see$/
    )
  );
  expect(write.mock.calls[0][0]).toContain(`\`${window.location.origin}\` with CLI 7`);
  expect(write).toHaveBeenNthCalledWith(
    2,
    [
      'struct --profile local profile show',
      'struct --profile local observations guide',
      'struct --profile local observations draft --file draft.json --document observations.json',
      'struct --profile local observations preview <draft-id> --for 5m',
      'struct --profile local observations publish <draft-id>',
    ].join('\n')
  );
  expect(write).toHaveBeenCalledTimes(2);
  expect(sent).toHaveLength(5);
  expect(sent.every(({ init }) => init.method === 'GET')).toBe(true);
});

it('offers setup on an empty catalog without treating an opaque origin as a server', async () => {
  vi.spyOn(window.location, 'origin', 'get').mockReturnValue('null');
  stubServer(() => json(200, { rows: [] }));
  renderSignedIn(<ObservationsListPage />);
  expect(await screen.findByText('No observations yet')).toBeVisible();
  fireEvent.click(screen.getByRole('button', { name: 'Add observation' }));
  const panel = await screen.findByRole('dialog', { name: 'Add an observation' });
  expect(panel).toHaveTextContent('struct login --profile local --mode self-hosted --server <url>');
  expect(panel).toHaveTextContent('Add a Struct observation. I want to see');
});

it('shows publication time in the short local format and loads older changes', async () => {
  const at = '2026-02-01T12:34:56Z';
  stubServer(({ url }) =>
    url === `${root}/history`
      ? json(200, {
          entries: [{ kind: 'publication', id: 'p1', revision: 1, at }],
          nextCursor: 'older',
        })
      : json(200, { entries: [{ kind: 'draft', id: 'd1', at: 'invalid' }] })
  );
  renderSignedIn(<ObservationHistory />);
  const time = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'short' });
  const first = await screen.findByRole('listitem');
  expect(first.querySelector('time')).toHaveAttribute('datetime', at);
  expect(first.querySelector('time')?.textContent).toBe(time.format(new Date(at)));
  fireEvent.click(screen.getByRole('button', { name: 'Load more' }));
  expect(await screen.findByText('Draft created')).toBeVisible();
  expect(screen.getByText('—')).toBeVisible();
  expect(screen.queryByRole('button', { name: 'Load more' })).toBeNull();
});

function openDetail(overlay: { previewId: string | null } | null) {
  const scope = { id: 'scope-jobs', serviceName: 'jobs', environment: 'test', baselineRevision: 7 };
  const scoped = `${root}/scopes/${scope.id}`;
  const sent = stubServer(({ url }) => {
    if (url === scoped) return json(200, scope);
    if (url === `${scoped}/observations?limit=500`) {
      return json(200, {
        scopeId: scope.id,
        revision: 8,
        observations: [
          {
            observationId: 'done',
            enabled: Boolean(overlay),
            baselineRevision: overlay ? 0 : 3,
            overlayId: overlay ? 'temporary' : null,
            versions: [],
            description: '',
          },
        ],
        overlays: overlay
          ? [{ ...overlay, overlayId: 'temporary', revision: 5, expiresAt: '2099-01-01T00:00:00Z' }]
          : [],
      });
    }
    if (url.startsWith(`${scoped}/verify?`)) return json(200, { scope, observations: [] });
    if (url.startsWith(`${root}/history?`)) return json(200, { entries: [] });
    if (url === `${root}/drafts`) return json(201, { ...scope, id: 'draft-one' });
    if (url === `${root}/drafts/draft-one/publish`) {
      return json(200, { draftId: 'draft-one', publicationRevision: 9 });
    }
    throw new Error(`Unexpected request: ${url}`);
  });
  const { client } = renderSignedIn(
    <Routes>
      <Route path="/" element={<Navigate to="/observations/scope-jobs/done" />} />
      <Route path="/observations/:scopeId/:observationId" element={<ObservationPage />} />
    </Routes>
  );
  const historyKey = ['/observations/history', undefined, 'local'];
  client.setQueryData(historyKey, { pages: [] });
  return { sent, client, historyKey };
}

it('keeps a running preview read-only even when the key can change observations', async () => {
  const { sent } = openDetail({ previewId: 'counting' });
  expect(await screen.findByText('Preview')).toBeVisible();
  expect(screen.queryByRole('button', { name: /Stop|Start again|Extend|End now/ })).toBeNull();
  expect(sent.every(({ init }) => init.method === 'GET')).toBe(true);
});

it.each([
  {
    name: 'Start again',
    overlay: null,
    operation: { kind: 'restoreObservation', observationId: 'done' },
  },
  { name: 'End now', overlay: { previewId: null }, operation: { kind: 'endOverlay' } },
  {
    name: 'Extend',
    overlay: { previewId: null },
    operation: { kind: 'setOverlayExpiry', completion: { expiresAt: '2099-01-01T04:00:00.000Z' } },
  },
])('confirms $name at the correct revision', async ({ name, overlay, operation }) => {
  const { sent, client, historyKey } = openDetail(overlay);
  fireEvent.click(await screen.findByRole('button', { name }));
  const dialog = within(await screen.findByRole('dialog'));
  if (name === 'Extend') fireEvent.click(dialog.getByRole('radio', { name: /4 hours more/ }));
  expect(sent.every(({ init }) => init.method === 'GET')).toBe(true);
  fireEvent.click(dialog.getByRole('button', { name }));
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull());
  expect(client.getQueryState(historyKey)?.isInvalidated).toBe(true);
  const writes = sent.filter(({ init }) => init.method === 'POST');
  expect(writes.map(({ url }) => url)).toEqual([
    `${root}/drafts`,
    `${root}/drafts/draft-one/publish`,
  ]);
  expect(writes[0].body).toEqual({
    serviceName: 'jobs',
    environment: 'test',
    target: overlay ? { kind: 'overlay', id: 'temporary' } : { kind: 'baseline' },
    expectedTargetRevision: overlay ? 5 : 7,
    operations: [operation],
  });
});
