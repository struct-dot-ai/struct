import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { MemoryRouter, Route, Routes } from 'react-router-dom';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { SessionContext } from '../session';
import { json, ME, stubServer, type SentRequest } from '../test/server';
import { SettingsPage } from './SettingsPage';

const RILEY = { ...ME, user: { ...ME.user, email: 'riley@example.test' } };
const MEMBER = { ...RILEY, role: 'member', permission: 'member' as const };
const TOKEN = `pk-v2.${'a'.repeat(43)}`;
const createdAt = '2026-12-01T00:00:00Z';

const keys = [
  {
    id: 'k1',
    name: 'reporting',
    description: null,
    prefix: 'sk-abcde',
    tokenType: 'api_key',
    expiresAt: null,
    createdBy: 'admin',
    createdAt,
    updatedAt: createdAt,
    scopes: ['telemetry:read', 'monitors:read', 'dashboards:read'],
    observationReads: 'none',
    observationGrants: [],
  },
  {
    id: 'k2',
    name: 'checkout',
    description: null,
    prefix: 'pk-v2.demo',
    tokenType: 'ingest_key',
    expiresAt: null,
    createdBy: 'admin',
    createdAt,
    updatedAt: createdAt,
    scopes: ['telemetry:write', 'observations:read'],
    observationReads: 'granted_pairs',
    observationGrants: [{ id: 'g1', serviceName: 'api', environment: 'prod', createdAt }],
  },
];

function answer({ url, init }: SentRequest) {
  const method = init.method ?? 'GET';
  if (url.startsWith('/api/api-keys/?') && method === 'GET') {
    return json(200, { data: keys, pagination: { total_items: keys.length } });
  }
  if (url === '/api/ingest-keys/' && method === 'POST') {
    return json(200, { ...keys[1], id: 'k3', name: 'orders', token: TOKEN });
  }
  if (/^\/api\/(api|ingest)-keys\//.test(url) && method === 'DELETE') {
    return json(200, { deleted: true });
  }
  if (url === '/api/ingest-keys/k2/observation-grants' && method === 'POST') {
    return json(200, { id: 'g2', serviceName: 'api', environment: 'dev', createdAt });
  }
  if (url === '/api/auth/password') return json(200, { changed: true });
  return json(404, {});
}

function visit(path: string, me = RILEY) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  render(
    <SessionContext
      value={{ csrf: 'csrf-sample', me, signOut: vi.fn(), signal: new AbortController().signal }}
    >
      <QueryClientProvider client={client}>
        <MemoryRouter initialEntries={[path]}>
          <Routes>
            <Route path="/settings" element={<SettingsPage />} />
          </Routes>
        </MemoryRouter>
      </QueryClientProvider>
    </SessionContext>
  );
  return client;
}

const tabs = () => screen.getAllByRole('tab').map((tab) => tab.textContent);
const changes = (sent: SentRequest[]) =>
  sent
    .filter(({ init }) => (init.method ?? 'GET') !== 'GET')
    .map(({ url, init, body }) => ({
      sent: `${init.method} ${url}`,
      body,
      csrf: new Headers(init.headers).get('x-struct-csrf'),
    }));

afterEach(() => {
  localStorage.clear();
  sessionStorage.clear();
  vi.restoreAllMocks();
});

describe('Settings', () => {
  it('opens on Account, and offers API Keys and Ingestion to the admin role', () => {
    const sent = stubServer(answer);
    visit('/settings');
    expect(tabs()).toEqual(['Account', 'API Keys', 'Ingestion']);
    expect(screen.getByRole('tab', { name: 'Account' })).toHaveAttribute('aria-selected', 'true');
    expect(screen.getByRole('region', { name: 'Your account' })).toHaveTextContent(
      'Riley Exampleriley@example.test'
    );
    expect(sent).toEqual([]);
  });

  it.each(['member', 'configure'] as const)(
    'offers the %s role Account alone, and reads no keys for a link to them',
    (permission) => {
      const sent = stubServer(answer);
      visit('/settings', { ...MEMBER, permission });
      expect(tabs()).toEqual(['Account']);
      visit('/settings?tab=api-keys', { ...MEMBER, permission });
      expect(screen.getByText('Only an admin can manage API keys.')).toBeInTheDocument();
      expect(sent).toEqual([]);
    }
  );
});

describe('API Keys', () => {
  it('makes an ingest key for an SDK, shows its secret once and keeps it nowhere else', async () => {
    const logged = (['log', 'info', 'warn', 'error', 'debug'] as const).map((level) =>
      vi.spyOn(console, level).mockImplementation(() => undefined)
    );
    const sent = stubServer(answer);
    const client = visit('/settings?tab=api-keys');
    await screen.findByText('reporting');
    expect(sent[0].url).toBe('/api/api-keys/?active_only=true&include_ingest=true&page=0&limit=20');
    fireEvent.click(screen.getByRole('button', { name: 'Create API key' }));
    const dialog = screen.getByRole('dialog');
    fireEvent.change(within(dialog).getByLabelText('Name'), { target: { value: 'orders' } });
    fireEvent.change(within(dialog).getByLabelText('Service'), { target: { value: 'api' } });
    fireEvent.change(within(dialog).getByLabelText('Environment'), { target: { value: 'prod' } });
    fireEvent.click(within(dialog).getByRole('button', { name: 'Create' }));
    expect(await screen.findByText(TOKEN)).toBeInTheDocument();
    expect(changes(sent)).toEqual([
      {
        sent: 'POST /api/ingest-keys/',
        body: { name: 'orders', observationGrants: [{ serviceName: 'api', environment: 'prod' }] },
        csrf: 'csrf-sample',
      },
    ]);
    // The list is read again, and the secret is only in the dialog.
    await waitFor(() => expect(sent.filter(({ url }) => url.includes('?'))).toHaveLength(2));
    fireEvent.click(screen.getByRole('button', { name: 'Done' }));
    expect(document.body.innerHTML).not.toContain(TOKEN);
    const kept = [
      ...client
        .getQueryCache()
        .getAll()
        .map(({ state }) => state),
      ...client
        .getMutationCache()
        .getAll()
        .map(({ state }) => state),
      window.location.href,
      logged.map(({ mock }) => mock.calls),
    ];
    expect(JSON.stringify(kept)).not.toContain(TOKEN);
    expect(localStorage.length + sessionStorage.length).toBe(0);
  });

  it('offers only the purposes and permissions whose keys work in every issuance mode', async () => {
    stubServer(answer);
    visit('/settings?tab=api-keys');
    fireEvent.click(screen.getByRole('button', { name: 'Create API key' }));
    const purposes = screen.getByRole('radiogroup', { name: 'Purpose' });
    expect(
      within(purposes)
        .getAllByRole('radio')
        .map((radio) => radio.getAttribute('aria-label'))
    ).toEqual(['SDK & instrumentation', 'Read-only', 'Automation & MCP', 'Custom']);
    fireEvent.click(within(purposes).getByRole('radio', { name: 'Custom' }));
    expect(screen.getAllByRole('checkbox').map((box) => box.id.split('scope-')[1])).toEqual([
      'telemetry:read',
      'monitors:read',
      'monitors:write',
      'observations:publish',
      'dashboards:read',
      'dashboards:write',
    ]);
  });

  it('manages each key through the routes of its own kind', async () => {
    const sent = stubServer(answer);
    visit('/settings?tab=api-keys');
    for (const name of ['reporting', 'checkout']) {
      fireEvent.click(await screen.findByRole('button', { name: `Revoke ${name}` }));
      const dialog = screen.getByRole('dialog');
      fireEvent.click(within(dialog).getByRole('button', { name: 'Revoke Key' }));
      await waitFor(() => expect(dialog).not.toBeInTheDocument());
    }
    fireEvent.click(
      screen.getByRole('button', { name: 'Add a service and environment to checkout' })
    );
    const adding = screen.getByRole('dialog');
    fireEvent.change(within(adding).getByLabelText('Service'), { target: { value: 'api' } });
    fireEvent.change(within(adding).getByLabelText('Environment'), { target: { value: 'dev' } });
    fireEvent.click(within(adding).getByRole('button', { name: 'Add' }));
    await waitFor(() => expect(adding).not.toBeInTheDocument());
    fireEvent.click(screen.getByRole('button', { name: 'Remove api / prod' }));
    const removing = screen.getByRole('dialog');
    fireEvent.click(within(removing).getByRole('button', { name: 'Remove' }));
    await waitFor(() => expect(removing).not.toBeInTheDocument());
    expect(changes(sent).map(({ sent }) => sent)).toEqual([
      'DELETE /api/api-keys/k1',
      'DELETE /api/ingest-keys/k2',
      'POST /api/ingest-keys/k2/observation-grants',
      'DELETE /api/ingest-keys/k2/observation-grants/g1',
    ]);
    expect(changes(sent).every(({ csrf }) => csrf === 'csrf-sample')).toBe(true);
  });
});

describe('Account', () => {
  function openPassword() {
    fireEvent.click(screen.getByRole('button', { name: 'Update password' }));
    const dialog = screen.getByRole('dialog', { name: 'Update password' });
    const fill = (current: string, next: string, again = next) => {
      for (const [label, value] of [
        ['Current password', current],
        ['New password', next],
        ['Confirm password', again],
      ]) {
        fireEvent.change(within(dialog).getByLabelText(label), { target: { value } });
      }
      fireEvent.click(within(dialog).getByRole('button', { name: 'Save' }));
    };
    return { dialog, fill };
  }

  it('changes a member’s own password, keeping neither password', async () => {
    const sent = stubServer(answer);
    const client = visit('/settings', MEMBER);
    const { dialog, fill } = openPassword();
    fill('old-sample-password', 'new-sample-password');
    await waitFor(() => expect(dialog).not.toBeInTheDocument());
    expect(changes(sent)).toEqual([
      {
        sent: 'POST /api/auth/password',
        body: { currentPassword: 'old-sample-password', newPassword: 'new-sample-password' },
        csrf: 'csrf-sample',
      },
    ]);
    const kept = client
      .getMutationCache()
      .getAll()
      .map(({ state }) => state);
    expect(JSON.stringify(kept)).not.toContain('sample-password');
    expect(localStorage.length + sessionStorage.length).toBe(0);
    fireEvent.click(screen.getByRole('button', { name: 'Update password' }));
    expect(screen.getByLabelText('Current password')).toHaveValue('');
  });

  it('sends nothing until every field is filled and the new password is typed twice alike', async () => {
    const sent = stubServer(answer);
    visit('/settings', MEMBER);
    const { dialog, fill } = openPassword();
    fill('old-sample-password', '');
    expect(within(dialog).getByRole('alert')).toHaveTextContent('Fill in every field.');
    fill('old-sample-password', 'new-sample-password', 'new-sample-passwore');
    expect(within(dialog).getByRole('alert')).toHaveTextContent("Passwords don't match.");
    expect(sent).toEqual([]);
  });

  it('shows the server’s reason for a refusal and stays open', async () => {
    let refusal = json(403, {
      detail: { code: 'invalid_credentials', message: 'The current password is wrong.' },
    });
    stubServer(() => refusal);
    visit('/settings', MEMBER);
    const { dialog, fill } = openPassword();
    fill('not-the-password', 'new-sample-password');
    expect(await within(dialog).findByRole('alert')).toHaveTextContent(
      'The current password is wrong.'
    );
    refusal = json(422, {
      detail: [{ msg: 'Value error, A password has at least 12 characters' }],
    });
    fill('old-sample-password', 'short');
    await waitFor(() =>
      expect(within(dialog).getByRole('alert')).toHaveTextContent(
        /^A password has at least 12 characters$/
      )
    );
    expect(within(dialog).getByLabelText('New password')).toHaveValue('short');
  });
});
