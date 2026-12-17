import { useObservations } from './source';
import { useQuery } from '@tanstack/react-query';
import { readLatest } from './observationTelemetry';
import type { LatestPlan, ObservationScopeRef } from './observationTelemetry';

/** The observation's latest records and the filter that found them, read once a plan says what to read. */
export function useLatestRecords(
  scope: ObservationScopeRef,
  observationId: string,
  plan: LatestPlan | null
) {
  const { cacheId, api } = useObservations();
  return useQuery({
    queryKey: [
      'observation-latest',
      cacheId,
      scope.id,
      observationId,
      plan?.signal,
      plan?.columns.map((column) => column.key).join(','),
    ],
    enabled: Boolean(cacheId && plan),
    retry: false,
    queryFn: ({ signal }) => {
      if (!plan) {
        throw new Error('Nothing to read');
      }
      return readLatest(api.query, scope, observationId, plan, signal);
    },
  });
}

export type LatestRecordsQuery = ReturnType<typeof useLatestRecords>;
