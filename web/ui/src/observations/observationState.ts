import type { ObservationListRow } from './source';

/**
 * The states an observation shows in the Observations list and on its page, in the
 * order the list's state dots show them. Five come from the server; "unknown" is a row the server
 * has no evidence for.
 */
export const OBSERVATION_STATES = [
  'unhealthy',
  'delivering',
  'no_data_yet',
  'artifact_pending',
  'stopped',
  'unknown',
] as const;

export type ObservationState = (typeof OBSERVATION_STATES)[number];

export const STATE_WORDS: Record<ObservationState, string> = {
  unhealthy: 'Unhealthy',
  delivering: 'Delivering',
  no_data_yet: 'No data yet',
  artifact_pending: 'Artifact pending',
  stopped: 'Stopped',
  unknown: 'Unknown',
};

/**
 * The dot at the left of a row: red and filled when unhealthy (red is the only colour of status),
 * filled when delivering, and a ring for every other state; the two that wait on something to
 * happen (no data yet, artifact pending) have a quieter ring.
 */
export const STATE_DOT: Record<ObservationState, string> = {
  unhealthy: 'border-status bg-status',
  delivering: 'border-dot bg-dot',
  no_data_yet: 'border-ink-muted bg-transparent',
  artifact_pending: 'border-ink-muted bg-transparent',
  stopped: 'border-dot bg-transparent',
  unknown: 'border-dot bg-transparent',
};

export function isObservationState(value: string | null): value is ObservationState {
  return value !== null && (OBSERVATION_STATES as readonly string[]).includes(value);
}

/** A row's state. */
export function observationState(row: Pick<ObservationListRow, 'status'>): ObservationState {
  return row.status ?? 'unknown';
}

/** What the list counts as needing attention: unhealthy, or no data yet. */
export function needsAttention(state: ObservationState) {
  return state === 'unhealthy' || state === 'no_data_yet';
}

/** The words a dot shows on hover, with the reason when the server gives one. */
export function stateText(state: ObservationState, healthReason?: string | null) {
  if (state === 'unhealthy' && healthReason) {
    return `${STATE_WORDS.unhealthy}: ${healthReason}`;
  }
  return STATE_WORDS[state];
}
