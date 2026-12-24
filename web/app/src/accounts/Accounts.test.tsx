import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { beforeEach, expect, it } from 'vitest';
import { App } from '../App';
import {
  accountServer,
  json,
  ME,
  PASSWORD,
  RILEY,
  renderSignedIn,
  signInAs,
  stubServer,
  type SentRequest,
} from '../test/server';
import { MembersPage } from './MembersPage';

const TOKEN = 'synthetic-link-token';

beforeEach(() => {
  window.history.replaceState(null, '', '/');
});

function services({ url }: SentRequest) {
  if (url === '/api/telemetry/query') return json(200, { ok: true, result: { rows: [] } });
  if (url === '/api/monitors/') return json(200, { monitors: [] });
  if (url.startsWith('/api/monitors/firings?')) {
    return json(200, { firings: [], hasMore: false, limit: 200, offset: 0 });
  }
  return json(404, {});
}

it.each([
  ['/join', 'Join Struct', 'Create account'],
  ['/reset-password', 'Reset your password', 'Set password'],
])(
  '%s takes the token from the fragment, removes it from the address and sends it only to accept',
  async (path, title, button) => {
    const server = accountServer(services);
    const sent = stubServer((request) => {
      if (request.url === '/api/auth/links/accept') {
        const { token, password } = request.body as { token: string; password: string };
        if (token !== TOKEN) {
          return json(404, {
            detail: { code: 'link_invalid', message: 'This link does not work.' },
          });
        }
        return server.handler({
          url: '/api/auth/sign-in',
          init: { method: 'POST' },
          body: { email: RILEY, password },
        });
      }
      return server.handler(request);
    });
    window.history.replaceState(null, '', `${path}#token=${TOKEN}`);
    render(<App />);
    expect(screen.getByRole('heading', { name: title })).toBeInTheDocument();
    expect(window.location.hash).toBe('');
    expect(window.location.href).not.toContain(TOKEN);
    if (path === '/join') {
      fireEvent.change(screen.getByLabelText('Your name'), { target: { value: 'Riley Example' } });
    }
    fireEvent.change(screen.getByLabelText(path === '/join' ? 'Password' : 'New password'), {
      target: { value: PASSWORD },
    });
    fireEvent.click(screen.getByRole('button', { name: button }));
    expect(await screen.findByRole('heading', { name: 'Services' })).toBeInTheDocument();
    const accepts = sent.filter(({ url }) => url === '/api/auth/links/accept');
    expect(accepts).toHaveLength(1);
    expect(accepts[0].body).toEqual({
      token: TOKEN,
      password: PASSWORD,
      ...(path === '/join' ? { name: 'Riley Example' } : {}),
    });
    expect(
      sent.filter(
        ({ url, body }) =>
          url !== '/api/auth/links/accept' && JSON.stringify(body ?? '').includes(TOKEN)
      )
    ).toEqual([]);
    expect(document.documentElement.outerHTML).not.toContain(TOKEN);
  }
);

it('keeps Continue dark like Cloud and says what is missing instead of sending an empty sign-in', async () => {
  const sent = stubServer(accountServer(services).handler);
  render(<App />);
  const button = await screen.findByRole('button', { name: 'Continue' });
  expect(button).toBeEnabled();
  fireEvent.click(button);
  expect(await screen.findByRole('alert')).toHaveTextContent(
    'Enter your email address and password.'
  );
  expect(sent.filter(({ url }) => url === '/api/auth/sign-in')).toEqual([]);
});

it('says so when a link has lost its token', () => {
  stubServer(() => json(500, {}));
  window.history.replaceState(null, '', '/join');
  render(<App />);
  expect(screen.getByRole('alert')).toHaveTextContent('This link is missing its token.');
});

it('approves a device code from its link only after the person signs in and presses Approve', async () => {
  const decided: unknown[] = [];
  const sent = stubServer(
    accountServer((request) => {
      if (request.url === '/api/oauth/device/verify') {
        expect(request.body).toEqual({ userCode: 'BCDF-GHJK' });
        return json(200, {
          userCode: 'BCDF-GHJK',
          clientId: 'struct-cli',
          deviceName: 'Struct CLI on laptop',
          createdAt: '2026-12-17T09:00:00Z',
          expiresAt: '2026-12-17T09:10:00Z',
        });
      }
      if (request.url === '/api/oauth/device/approve') {
        decided.push(request.body);
        return json(200, request.body);
      }
      return json(404, {});
    }).handler
  );
  window.history.replaceState(null, '', '/device?user_code=bcdf-ghjk');
  render(<App />);
  expect(window.location.search).toBe('');
  await signInAs();
  expect(await screen.findByRole('heading', { name: 'Connect a device' })).toBeInTheDocument();
  expect(window.location.pathname).toBe('/device');
  expect(screen.getByLabelText('Device code')).toHaveValue('BCDF-GHJK');
  fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
  expect(await screen.findByRole('heading', { name: 'Approve this device?' })).toBeInTheDocument();
  expect(
    screen.getByText(/Struct CLI on laptop asks to sign in to Struct as Riley Example/)
  ).toBeInTheDocument();
  expect(decided).toEqual([]);
  fireEvent.click(screen.getByRole('button', { name: 'Approve' }));
  expect(await screen.findByRole('heading', { name: 'Device approved' })).toBeInTheDocument();
  expect(decided).toEqual([{ userCode: 'BCDF-GHJK', approved: true }]);
  const changes = sent.filter(({ url }) => url.startsWith('/api/oauth/'));
  expect(changes.map(({ init }) => new Headers(init.headers).get('x-struct-csrf'))).toEqual([
    'csrf-1',
    'csrf-1',
  ]);
});

it('denies a typed device code, and explains a code the server does not know', async () => {
  const decided: unknown[] = [];
  stubServer(
    accountServer((request) => {
      if (request.url === '/api/oauth/device/verify') {
        const { userCode } = request.body as { userCode: string };
        if (userCode !== 'BCDF-GHJK') {
          return json(400, { detail: { code: 'invalid_user_code', message: 'Unknown.' } });
        }
        return json(200, {
          userCode,
          clientId: 'struct-cli',
          deviceName: null,
          createdAt: '2026-12-17T09:00:00Z',
          expiresAt: '2026-12-17T09:10:00Z',
        });
      }
      if (request.url === '/api/oauth/device/approve') {
        decided.push(request.body);
        return json(200, request.body);
      }
      return json(404, {});
    }).handler
  );
  window.history.replaceState(null, '', '/device');
  render(<App />);
  await signInAs();
  const field = await screen.findByLabelText('Device code');
  fireEvent.change(field, { target: { value: 'zzzz zzzz' } });
  expect(field).toHaveValue('ZZZZ-ZZZZ');
  fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
  expect(await screen.findByRole('alert')).toHaveTextContent('That code is not valid');
  expect(document.body).not.toHaveTextContent('struct login');
  fireEvent.change(field, { target: { value: 'bcdfghjk' } });
  fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
  fireEvent.click(await screen.findByRole('button', { name: 'Deny' }));
  expect(await screen.findByRole('heading', { name: 'Device login canceled' })).toBeInTheDocument();
  expect(decided).toEqual([{ userCode: 'BCDF-GHJK', approved: false }]);
});

const PEOPLE = [
  {
    userId: ME.user.id,
    email: RILEY,
    name: 'Riley Example',
    role: 'admin',
    joinedAt: '2026-12-01T00:00:00Z',
  },
  {
    userId: 'user-grace',
    email: 'grace@example.test',
    name: 'Grace',
    role: 'member',
    joinedAt: '2026-12-02T00:00:00Z',
  },
];

function membersServer(changes: SentRequest[]) {
  return stubServer((request) => {
    const { url, init } = request;
    const method = init.method ?? 'GET';
    if (method !== 'GET') changes.push(request);
    if (url === '/api/members' && method === 'GET') return json(200, { members: PEOPLE });
    if (url === '/api/members/invitations' && method === 'GET') {
      return json(200, {
        invitations: [
          {
            id: 'inv_1',
            email: 'old@example.test',
            role: 'member',
            status: 'pending',
            createdAt: '2026-12-10T00:00:00Z',
            expiresAt: '2026-12-17T00:00:00Z',
          },
        ],
      });
    }
    if (url === '/api/members/invitations' && method === 'POST') {
      return json(201, {
        id: 'inv_2',
        email: 'new@example.test',
        role: 'admin',
        status: 'pending',
        createdAt: '2026-12-17T00:00:00Z',
        expiresAt: '2026-12-24T00:00:00Z',
        url: 'http://struct.example.test/join#token=synthetic-new',
        token: 'synthetic-new',
      });
    }
    if (url === '/api/members/user-grace' && method === 'DELETE') {
      return json(409, {
        detail: { code: 'last_admin', message: 'Struct needs at least one admin.' },
      });
    }
    return json(200, {});
  });
}

it('lets an admin invite by link, revoke, change a role, make a reset link and remove after confirming', async () => {
  const changes: SentRequest[] = [];
  const sent = membersServer(changes);
  renderSignedIn(<MembersPage />, 'csrf-members');
  expect(await screen.findByText('Grace')).toBeInTheDocument();
  expect(screen.getByText('(you)')).toBeInTheDocument();
  const people = screen.getByRole('table', { name: 'Members' });
  expect(within(people).getAllByRole('combobox')).toHaveLength(1);

  fireEvent.click(screen.getByRole('button', { name: 'Invite' }));
  const form = screen.getByRole('form', { name: 'Invite' });
  fireEvent.change(within(form).getByLabelText('Email address'), {
    target: { value: 'new@example.test' },
  });
  fireEvent.change(within(form).getByLabelText('Role'), { target: { value: 'admin' } });
  fireEvent.click(within(form).getByRole('button', { name: 'Make invitation link' }));
  expect(await screen.findByLabelText('Link')).toHaveValue(
    'http://struct.example.test/join#token=synthetic-new'
  );
  expect(screen.getByRole('button', { name: 'Copy link' })).toBeInTheDocument();

  fireEvent.click(screen.getByRole('button', { name: 'Revoke' }));
  fireEvent.change(screen.getByLabelText('Role of grace@example.test'), {
    target: { value: 'admin' },
  });
  await waitFor(() => expect(changes).toHaveLength(3));
  fireEvent.click(screen.getByRole('button', { name: 'Reset password' }));
  await waitFor(() => expect(changes).toHaveLength(4));

  fireEvent.click(screen.getByRole('button', { name: 'Remove' }));
  const dialog = await screen.findByRole('dialog');
  expect(changes).toHaveLength(4);
  fireEvent.click(within(dialog).getByRole('button', { name: 'Remove' }));
  expect(await within(dialog).findByText('Struct needs at least one admin.')).toBeInTheDocument();

  expect(changes.map(({ url, init, body }) => [init.method, url, body ?? null])).toEqual([
    ['POST', '/api/members/invitations', { email: 'new@example.test', role: 'admin' }],
    ['DELETE', '/api/members/invitations/inv_1', null],
    ['PATCH', '/api/members/user-grace', { role: 'admin' }],
    ['POST', '/api/members/user-grace/password-reset', null],
    ['DELETE', '/api/members/user-grace', null],
  ]);
  for (const { init } of changes) {
    expect(new Headers(init.headers).get('x-struct-csrf')).toBe('csrf-members');
  }
  expect(sent.every(({ init }) => init.credentials === 'same-origin')).toBe(true);
});

it('shows a member the list only', async () => {
  const changes: SentRequest[] = [];
  const sent = membersServer(changes);
  renderSignedIn(<MembersPage />, 'test-csrf', { ...ME, role: 'member', permission: 'member' });
  expect(await screen.findByText('Grace')).toBeInTheDocument();
  expect(screen.queryByRole('button', { name: 'Invite' })).not.toBeInTheDocument();
  expect(screen.queryByRole('combobox')).not.toBeInTheDocument();
  expect(screen.queryByRole('button', { name: 'Remove' })).not.toBeInTheDocument();
  expect(sent.map(({ url }) => url)).toEqual(['/api/members']);
});
