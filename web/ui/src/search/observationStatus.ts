import {
  CircleCheck,
  CircleDashed,
  CircleStop,
  Hourglass,
  TriangleAlert,
  type LucideIcon,
} from 'lucide-react';
import { STATE_WORDS, type ObservationState } from '../observations/observationState';

type KnownStatus = Exclude<ObservationState, 'unknown'>;

export const observationStatuses = {
  delivering: { label: STATE_WORDS.delivering, icon: CircleCheck, color: 'text-emerald-600' },
  unhealthy: { label: STATE_WORDS.unhealthy, icon: TriangleAlert, color: 'text-destructive' },
  artifact_pending: {
    label: STATE_WORDS.artifact_pending,
    icon: Hourglass,
    color: 'text-blue-600',
  },
  no_data_yet: { label: STATE_WORDS.no_data_yet, icon: CircleDashed, color: 'text-amber-600' },
  stopped: { label: STATE_WORDS.stopped, icon: CircleStop, color: 'text-muted-foreground' },
} satisfies Record<KnownStatus, { label: string; icon: LucideIcon; color: string }>;

export function isObservationStatus(status: string): status is KnownStatus {
  return Object.prototype.hasOwnProperty.call(observationStatuses, status);
}
