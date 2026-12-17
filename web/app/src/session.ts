import { createContext, useContext } from 'react';
import type { MeResponse } from './api';

/**
 * A signed-in person: the CSRF token of their session and who they are. The session itself is the
 * server's cookie, which the page cannot read; the CSRF token lives in the page's memory only.
 */
export type Session = { csrf: string; me: MeResponse };

export type SignedIn = Session & { signal: AbortSignal; signOut: () => void };

export const SessionContext = createContext<SignedIn | null>(null);

export function useSession(): SignedIn {
  const session = useContext(SessionContext);
  if (!session) {
    throw new Error('useSession is for pages shown after sign-in');
  }
  return session;
}
