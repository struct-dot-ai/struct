import { useSyncExternalStore } from 'react';

/** The wide layout: from 1024 px wide, as Tailwind's `lg`. */
export const WIDE_LAYOUT = '(min-width: 1024px)';

function subscribeToWidth(onChange: () => void): () => void {
  if (typeof window.matchMedia !== 'function') {
    return () => undefined;
  }
  const query = window.matchMedia(WIDE_LAYOUT);
  query.addEventListener('change', onChange);
  return () => query.removeEventListener('change', onChange);
}

/** Whether the window is wide (`WIDE_LAYOUT`); wide where `matchMedia` is missing. */
export function useWideLayout(): boolean {
  return useSyncExternalStore(
    subscribeToWidth,
    () => typeof window.matchMedia !== 'function' || window.matchMedia(WIDE_LAYOUT).matches,
    () => true
  );
}
