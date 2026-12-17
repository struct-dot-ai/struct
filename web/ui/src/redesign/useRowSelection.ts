import { useState } from 'react';

export type RowSelection<K> = {
  /** The picked rows still on the list, in the list's order. Act on these. */
  selected: K[];
  count: number;
  /** At least one row is picked: every RowCheckbox shows. */
  anySelected: boolean;
  isSelected: (key: K) => boolean;
  /** Picks or unpicks one row; without `on`, flips it. */
  toggle: (key: K, on?: boolean) => void;
  /** The header box's state for the rows on the list. */
  headerState: boolean | 'indeterminate';
  /** Picks every row on the list, or none: what the header box does. */
  toggleAll: (on: boolean) => void;
  clear: () => void;
};

/**
 * The selection set for a table whose rows can be picked. Pass the keys of the rows on the list
 * now; a picked row that leaves the list (a new filter, another page) stops counting, so an
 * action never reaches a row the person cannot see.
 */
export function useRowSelection<K extends string | number>(rowKeys: readonly K[]): RowSelection<K> {
  const [picked, setPicked] = useState<ReadonlySet<K>>(() => new Set<K>());
  const selected = rowKeys.filter((key) => picked.has(key));
  const count = selected.length;

  const toggle = (key: K, on?: boolean) => {
    setPicked((current) => {
      const next = new Set(current);
      const pick = on ?? !current.has(key);
      if (pick) {
        next.add(key);
      } else {
        next.delete(key);
      }
      return next;
    });
  };

  const toggleAll = (on: boolean) => {
    setPicked(on ? new Set(rowKeys) : new Set<K>());
  };

  let headerState: boolean | 'indeterminate' = 'indeterminate';
  if (count === 0) {
    headerState = false;
  } else if (count === rowKeys.length) {
    headerState = true;
  }

  return {
    selected,
    count,
    anySelected: count > 0,
    isSelected: (key) => selected.includes(key),
    toggle,
    headerState,
    toggleAll,
    clear: () => setPicked(new Set<K>()),
  };
}
