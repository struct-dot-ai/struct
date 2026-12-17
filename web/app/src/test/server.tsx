import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { render } from '@testing-library/react';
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
export function renderSignedIn(page: ReactNode, key = 'test-key') {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const view = render(
    <SessionContext value={{ key, me: ME, signal: new AbortController().signal, signOut: vi.fn() }}>
      <QueryClientProvider client={client}>
        <MemoryRouter>{page}</MemoryRouter>
      </QueryClientProvider>
    </SessionContext>
  );
  return { ...view, client };
}
