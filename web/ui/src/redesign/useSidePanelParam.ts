import { useCallback } from 'react';
import { useSearchParams } from 'react-router-dom';

/**
 * A panel's open state, kept in the link (`?firing=<id>`), so a link reopens it and Back closes
 * it. Opening adds a history entry; closing drops the parameter and those in `clear`.
 */
export function useSidePanelParam(
  param: string,
  options: { clear?: readonly string[] } = {}
): { value: string | null; open: (value: string) => void; close: () => void } {
  const { clear } = options;
  const [params, setParams] = useSearchParams();
  const value = params.get(param);
  const open = useCallback(
    (next: string) =>
      setParams((existing) => {
        const updated = new URLSearchParams(existing);
        updated.set(param, next);
        return updated;
      }),
    [param, setParams]
  );
  const close = useCallback(
    () =>
      setParams((existing) => {
        const updated = new URLSearchParams(existing);
        updated.delete(param);
        for (const name of clear ?? []) {
          updated.delete(name);
        }
        return updated;
      }),
    [clear, param, setParams]
  );
  return { value: value === '' ? null : value, open, close };
}
