import { createContext, useContext } from 'react';
import type { MeResponse } from './api';

/** A signed-in key and whose it is. It lives in the page's memory and nowhere else. */
export type Session = { key: string; me: MeResponse };

export type SignedIn = Session & { signal: AbortSignal; signOut: () => void };

export const SessionContext = createContext<SignedIn | null>(null);

export function useSession(): SignedIn {
  const session = useContext(SessionContext);
  if (!session) {
    throw new Error('useSession is for pages shown after sign-in');
  }
  return session;
}
