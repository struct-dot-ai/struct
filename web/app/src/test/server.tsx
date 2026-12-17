import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { fireEvent, render, screen } from '@testing-library/react';
import type { ReactNode } from 'react';
import { MemoryRouter } from 'react-router-dom';
import { vi } from 'vitest';
import type { MeResponse } from '../api';
import { SessionContext } from '../session';

/** A request the page sent: where, how, and its JSON body when it had one. */
export type SentRequest = { url: string; init: RequestInit; body: unknown };

export function json(status: number, body: unknown) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  });
}

/** Answers every `fetch` with `answer`, and keeps what was sent. */
export function stubServer(answer: (request: SentRequest) => Response | Promise<Response>) {
  const sent: SentRequest[] = [];
  vi.stubGlobal(
    'fetch',
    vi.fn(async (input: RequestInfo | URL, init: RequestInit = {}) => {
      const request = {
        url: String(input),
        init,
        body: typeof init.body === 'string' ? JSON.parse(init.body) : undefined,
      };
      sent.push(request);
      return answer(request);
    })
  );
  return sent;
}

export const ME: MeResponse = {
  user: { id: 'user-viewer', name: 'Riley Example', email: null },
  role: 'admin',
  permission: 'admin',
};

/** A page as a signed-in session shows it, with its own cache, which it returns as `client`. */
export function renderSignedIn(page: ReactNode, csrf = 'test-csrf', me: MeResponse = ME) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const view = render(
    <SessionContext value={{ csrf, me, signal: new AbortController().signal, signOut: vi.fn() }}>
      <QueryClientProvider client={client}>
        <MemoryRouter>{page}</MemoryRouter>
      </QueryClientProvider>
    </SessionContext>
  );
  return { ...view, client };
}

export const PASSWORD = 'synthetic-password-12';
export const RILEY = 'riley@example.test';

type Person = { me: MeResponse; role: 'admin' | 'member' };

/**
 * A Struct server with accounts in front of `answer`: sign-in with `PASSWORD`, the session as the
 * cookie a browser would hold, a CSRF token per session, and sign-out. `answer` gets every other
 * request of a signed-in person, with who they are. No session gets 401; a change without the
 * session's CSRF token gets 403.
 */
export function accountServer(
  answer: (request: SentRequest, email: string) => Response | Promise<Response>,
  {
    people = { [RILEY]: { me: ME, role: 'admin' } },
    setupRequired = false,
  }: { people?: Record<string, Person>; setupRequired?: boolean } = {}
) {
  let session: { email: string; csrf: string } | null = null;
  let sessions = 0;
  const answerOf = (email: string, csrf: string) => {
    const { me, role } = people[email];
    return json(200, {
      user: {
        userId: me.user.id,
        email,
        name: me.user.name,
        role,
        joinedAt: '2026-12-01T00:00:00Z',
      },
      csrfToken: csrf,
      expiresAt: '2026-12-24T00:00:00Z',
    });
  };
  const handler = (request: SentRequest) => {
    const { url, init, body } = request;
    const method = init.method ?? 'GET';
    if (url === '/api/auth/state') return json(200, { setupRequired });
    if (url === '/api/auth/sign-in' && method === 'POST') {
      const { email, password } = body as { email: string; password: string };
      if (!people[email] || password !== PASSWORD) {
        return json(401, {
          detail: { code: 'invalid_credentials', message: 'The email or password is wrong.' },
        });
      }
      sessions += 1;
      session = { email, csrf: `csrf-${sessions}` };
      return answerOf(email, session.csrf);
    }
    if (!session) {
      return json(401, { detail: { code: 'auth_required', message: 'Sign in first.' } });
    }
    if (method !== 'GET' && new Headers(init.headers).get('x-struct-csrf') !== session.csrf) {
      return json(403, { detail: { code: 'csrf_token_invalid', message: 'No CSRF token.' } });
    }
    if (url === '/api/auth/session') return answerOf(session.email, session.csrf);
    if (url === '/api/auth/sign-out' && method === 'POST') {
      session = null;
      return json(200, { signedOut: true });
    }
    if (url === '/api/me') return json(200, people[session.email].me);
    return answer(request, session.email);
  };
  return { handler, signedIn: () => session?.email ?? null };
}

/** Sign in on the sign-in page, as a person types it. */
export async function signInAs(email = RILEY, password = PASSWORD) {
  fireEvent.change(await screen.findByLabelText('Email address'), { target: { value: email } });
  fireEvent.change(screen.getByLabelText('Password'), { target: { value: password } });
  fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
}

/** Sign out from the account menu. */
export async function signOutFromMenu() {
  fireEvent.keyDown(screen.getByRole('button', { name: 'Account' }), { key: 'Enter' });
  fireEvent.click(await screen.findByRole('menuitem', { name: 'Sign out' }));
}
