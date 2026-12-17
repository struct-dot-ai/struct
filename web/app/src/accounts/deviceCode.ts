/**
 * A device login link (`/device?user_code=…`) carries a live code. The app moves it out of the
 * address bar before anything else runs, so history, a sign-in or a copied address never keeps it,
 * and the device page reads it from here.
 */
let captured: string | null = null;

export function captureDeviceCode() {
  const url = new URL(window.location.href);
  if (url.pathname !== '/device' || !url.searchParams.has('user_code')) return;
  captured = url.searchParams.get('user_code')?.slice(0, 32) ?? null;
  url.searchParams.delete('user_code');
  window.history.replaceState(window.history.state, '', `${url.pathname}${url.search}${url.hash}`);
}

/** The captured code, until the page that used it clears it. */
export function readDeviceCode(): string | null {
  return captured;
}

export function clearDeviceCode() {
  captured = null;
}
