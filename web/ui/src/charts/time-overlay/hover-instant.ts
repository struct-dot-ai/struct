import { useSyncExternalStore } from 'react';

/** The instant under the pointer on one of several time charts, and which chart it is over. */
export type HoverInstant = { at: number; source: string } | null;

/**
 * One hover instant shared by every time chart on a page. It lives outside React
 * state, so a pointer move redraws only the hover lines that read it, never the charts.
 */
export type InstantStore = {
  get: () => HoverInstant;
  set: (next: HoverInstant) => void;
  /** Clears the instant when `source` set it, so leaving one chart never clears another's. */
  clear: (source: string) => void;
  subscribe: (listener: () => void) => () => void;
};

export function createInstantStore(): InstantStore {
  let current: HoverInstant = null;
  const listeners = new Set<() => void>();
  const emit = () => listeners.forEach((listener) => listener());
  return {
    get: () => current,
    set: (next) => {
      if (next?.at === current?.at && next?.source === current?.source) {
        return;
      }
      current = next;
      emit();
    },
    clear: (source) => {
      if (current?.source === source) {
        current = null;
        emit();
      }
    },
    subscribe: (listener) => {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
  };
}

export function useHoverInstant(store: InstantStore) {
  return useSyncExternalStore(store.subscribe, store.get, store.get);
}
