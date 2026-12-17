import { useState } from 'react';
import type { UseQueryResult } from '@tanstack/react-query';

type ReadState<T> = Pick<UseQueryResult<T>, 'data' | 'isPlaceholderData' | 'dataUpdatedAt'>;

/**
 * A read's data, or, once a later read for the same `scope` (a monitor, a firing) fails, the last
 * data it loaded. `keepPreviousData` holds the old data only while a new key loads: a chart whose
 * window moved on, or changed after a write, would otherwise drop what it showed when that read
 * failed. Data shown as a placeholder is not kept, since it is already the last loaded. What is kept
 * changes only when the read loads (`dataUpdatedAt`), never on a render alone.
 */
export function useKeptData<T>(scope: string, read: ReadState<T>): T | undefined {
  const { data, isPlaceholderData, dataUpdatedAt } = read;
  const [kept, setKept] = useState<{ scope: string; at: number; data: T } | null>(null);
  if (
    data !== undefined &&
    !isPlaceholderData &&
    (kept?.scope !== scope || kept.at !== dataUpdatedAt)
  ) {
    setKept({ scope, at: dataUpdatedAt, data });
  }
  if (data !== undefined) {
    return data;
  }
  return kept?.scope === scope ? kept.data : undefined;
}
