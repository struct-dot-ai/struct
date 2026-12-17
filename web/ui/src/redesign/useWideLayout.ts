import { useCallback, useRef, useState, useSyncExternalStore } from 'react';

/** The redesign's wide layout: a side pane beside the results from 1024 px wide. */
export const WIDE_LAYOUT = '(min-width: 1024px)';

function subscribeToWidth(onChange: () => void): () => void {
  if (typeof window.matchMedia !== 'function') {
    return () => undefined;
  }
  const query = window.matchMedia(WIDE_LAYOUT);
  query.addEventListener('change', onChange);
  return () => query.removeEventListener('change', onChange);
}

/** Whether the window is wide (`WIDE_LAYOUT`); wide where `matchMedia` is missing and on the server. */
export function useWideLayout(): boolean {
  return useSyncExternalStore(
    subscribeToWidth,
    () => typeof window.matchMedia !== 'function' || window.matchMedia(WIDE_LAYOUT).matches,
    () => true
  );
}

/**
 * Whether the element given `ref` is at least `minWidth` px wide, as it resizes (a side panel
 * opening beside it, the sidebar collapsing). Until it is measured, and where nothing is laid out
 * (tests), the window decides (`useWideLayout`).
 */
export function useWideElement(
  minWidth: number
): [ref: (node: HTMLElement | null) => void, wide: boolean] {
  const wideWindow = useWideLayout();
  const [width, setWidth] = useState(0);
  const observer = useRef<ResizeObserver | null>(null);
  const ref = useCallback((node: HTMLElement | null) => {
    observer.current?.disconnect();
    observer.current = null;
    if (!node) {
      return;
    }
    setWidth(node.getBoundingClientRect().width);
    if (typeof ResizeObserver !== 'undefined') {
      observer.current = new ResizeObserver(([entry]) => setWidth(entry.contentRect.width));
      observer.current.observe(node);
    }
  }, []);
  return [ref, width > 0 ? width >= minWidth : wideWindow];
}
