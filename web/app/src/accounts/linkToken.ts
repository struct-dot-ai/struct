/** The two link pages and their paths. */
export type LinkKind = 'join' | 'reset';

const PATHS: Record<string, LinkKind> = { '/join': 'join', '/reset-password': 'reset' };

export function linkKindOf(pathname: string): LinkKind | null {
  return PATHS[pathname.replace(/\/+$/, '')] ?? null;
}

let captured: string | null = null;

/**
 * An invitation or reset link (`/join#token=…`) carries its token in the fragment, which the
 * browser never sends to a server. The app moves it out of the address bar before anything else
 * runs, so history and a copied address never keep it.
 */
export function captureLinkToken() {
  if (!linkKindOf(window.location.pathname)) return;
  const fragment = new URLSearchParams(window.location.hash.replace(/^#/, ''));
  const token = fragment.get('token');
  if (token === null) return;
  captured = token.trim().slice(0, 256);
  window.history.replaceState(window.history.state, '', window.location.pathname);
}

export function readLinkToken(): string | null {
  return captured;
}

export function clearLinkToken() {
  captured = null;
}
