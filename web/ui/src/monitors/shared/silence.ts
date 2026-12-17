import { HOUR } from '../../redesign/timeWords';
import { utcClock } from './time';

export type SilenceChoice = 'hour' | 'four-hours' | 'tomorrow';

export const SILENCE_CHOICES: ReadonlyArray<{ id: SilenceChoice; label: string }> = [
  { id: 'hour', label: 'Silence for 1 hour' },
  { id: 'four-hours', label: 'Silence for 4 hours' },
  { id: 'tomorrow', label: 'Silence until tomorrow 9:00 UTC' },
];

/** When a silence chosen now runs out. "Tomorrow 9:00" is 09:00 UTC on the next UTC day. */
export function silenceUntil(choice: SilenceChoice, now: number = Date.now()): Date {
  switch (choice) {
    case 'hour':
      return new Date(now + HOUR);
    case 'four-hours':
      return new Date(now + 4 * HOUR);
    case 'tomorrow': {
      const day = new Date(now);
      return new Date(
        Date.UTC(day.getUTCFullYear(), day.getUTCMonth(), day.getUTCDate() + 1, 9, 0, 0)
      );
    }
  }
}

/** "until 14:30", or "until Dec 9 09:00" when it runs past today (UTC). */
export function silenceNote(until: string | Date, now: number = Date.now()): string {
  const at = typeof until === 'string' ? Date.parse(until) : until.getTime();
  return Number.isFinite(at) ? `until ${utcClock(at, now)}` : '';
}
