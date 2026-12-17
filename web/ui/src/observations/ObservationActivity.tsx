import { useObservations } from './source';
import { useQuery } from '@tanstack/react-query';
import { LoadingState } from '../redesign/states';
import { ObservationError as ErrorState } from './ObservationError';
import { readActivity } from './observationTelemetry';
import type { ObservationScopeRef } from './observationTelemetry';

/**
 * "Events and spans per minute · Last hour" on one observation's page: what it
 * captured, read from telemetry with `struct.observation.id`.
 */
export function ObservationActivity({
  scope,
  observationId,
}: {
  scope: ObservationScopeRef;
  observationId: string;
}) {
  const { cacheId, api, RangeChart } = useObservations();
  const activity = useQuery({
    queryKey: ['observation-activity', cacheId, scope.id, observationId],
    enabled: Boolean(cacheId),
    retry: false,
    queryFn: ({ signal }) => readActivity(api.query, scope, observationId, signal),
  });
  let body;
  if (activity.data) {
    body = (
      <RangeChart
        label={`${observationId}, events and spans per minute over the last hour`}
        window={activity.data.window}
        series={[{ name: 'Events and spans', points: activity.data.points }]}
        height={130}
      />
    );
  } else if (activity.isError) {
    body = (
      <ErrorState
        size="panel"
        error={activity.error}
        title="Could not load events and spans"
        onRetry={() => void activity.refetch()}
        retrying={activity.isFetching}
      />
    );
  } else {
    body = <LoadingState size="panel" label="Loading events and spans" />;
  }
  return (
    <section aria-label="Events and spans per minute">
      <div className="mb-2 flex items-baseline gap-2 text-[12px]">
        <span className="text-ink font-medium">Events and spans per minute</span>
        <span className="text-ink-mid">Last hour</span>
      </div>
      {activity.isError && activity.data ? (
        // A failed refresh says so above the chart it last drew.
        <ErrorState
          size="panel"
          error={activity.error}
          title="Could not refresh events and spans"
          onRetry={() => void activity.refetch()}
          retrying={activity.isFetching}
        />
      ) : null}
      {body}
    </section>
  );
}
