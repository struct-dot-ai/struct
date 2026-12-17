import { useCallback } from 'react';
import { useSearchParams } from 'react-router-dom';

/**
 * The open tab, kept in the link (`?tab=` by default) so a link reopens it. The first id is the
 * default and leaves the link without the parameter; an unknown value opens the first tab.
 * Choosing a tab adds a history entry and drops the parameters in `clear` (the old tab's search,
 * filters or open panel).
 */
export function usePageTab<Id extends string>(
  ids: readonly Id[],
  options: { param?: string; clear?: readonly string[] } = {}
): [Id, (id: Id) => void] {
  const { param = 'tab', clear } = options;
  const [params, setParams] = useSearchParams();
  const value = params.get(param);
  const current = ids.find((id) => id === value) ?? ids[0];
  const choose = useCallback(
    (id: Id) => {
      // The open tab again (a click, or Home on the first): its search and filters stay.
      if (id === current) {
        return;
      }
      setParams((existing) => {
        const next = new URLSearchParams(existing);
        for (const name of clear ?? []) {
          next.delete(name);
        }
        if (id === ids[0]) {
          next.delete(param);
        } else {
          next.set(param, id);
        }
        return next;
      });
    },
    [clear, current, ids, param, setParams]
  );
  return [current, choose];
}
