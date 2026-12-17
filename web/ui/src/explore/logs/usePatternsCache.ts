import { useEffect } from 'react';
import { useQueryClient } from '@tanstack/react-query';
import type { ExploreTabProps } from '../tab-types';

/** The patterns table's query key: `[PATTERNS_QUERY, instanceId, run id, document]`. */
export const PATTERNS_QUERY = 'explore-log-patterns';

/**
 * Keeps the shown run's patterns only. The Logs tab calls it: a run's patterns read stays while it
 * is the run, so showing **Patterns** or the Logs tab again reads nothing, and goes when another
 * run takes its place or Explore closes (the tab stays mounted, hidden, while another is open).
 */
export function usePatternsCache({ instanceId, current }: ExploreTabProps['draft']): void {
  const queryClient = useQueryClient();
  const runId = current?.id;
  useEffect(() => {
    queryClient.removeQueries({
      queryKey: [PATTERNS_QUERY, instanceId],
      predicate: (query) => query.queryKey[2] !== runId,
    });
  }, [queryClient, instanceId, runId]);
  useEffect(
    () => () => queryClient.removeQueries({ queryKey: [PATTERNS_QUERY, instanceId] }),
    [queryClient, instanceId]
  );
}
