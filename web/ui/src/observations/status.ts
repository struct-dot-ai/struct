import { CircleCheck, CircleDashed, CircleStop, Hourglass, TriangleAlert } from 'lucide-react';
import type { LucideIcon } from 'lucide-react';
import type { ObservationListRowStatus } from '../dashboards/models';

type KnownStatus = NonNullable<ObservationListRowStatus>;

export const observationStatuses = {
  delivering: { label: 'Delivering', icon: CircleCheck, color: 'text-emerald-600' },
  unhealthy: { label: 'Unhealthy', icon: TriangleAlert, color: 'text-destructive' },
  artifact_pending: { label: 'Artifact pending', icon: Hourglass, color: 'text-blue-600' },
  no_data_yet: { label: 'No data yet', icon: CircleDashed, color: 'text-amber-600' },
  stopped: { label: 'Stopped', icon: CircleStop, color: 'text-muted-foreground' },
} satisfies Record<KnownStatus, { label: string; icon: LucideIcon; color: string }>;

export function isObservationStatus(status: string): status is KnownStatus {
  return Object.prototype.hasOwnProperty.call(observationStatuses, status);
}
