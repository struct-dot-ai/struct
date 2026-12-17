import { DAY, formatUtcTime, HOUR, MINUTE } from '../../redesign/timeWords';

/** A UTC clock time: "14:30" today, "Dec 9 09:00" on another day. Every time is UTC for now. */
export function utcClock(at: number, now: number = Date.now()): string {
  const sameDay = Math.floor(at / DAY) === Math.floor(now / DAY);
  return sameDay ? formatUtcTime(at).slice(-5) : formatUtcTime(at);
}

/** A span of time in few words: "45 s", "38 min", "2 h 5 min", "3 days". */
export function durationWords(ms: number): string {
  const span = Math.max(0, ms);
  if (span < MINUTE) {
    return `${Math.round(span / 1000)} s`;
  }
  if (span < HOUR) {
    return `${Math.floor(span / MINUTE)} min`;
  }
  if (span < 2 * DAY) {
    const hours = Math.floor(span / HOUR);
    const minutes = Math.floor((span % HOUR) / MINUTE);
    return minutes ? `${hours} h ${minutes} min` : `${hours} h`;
  }
  return `${Math.floor(span / DAY)} days`;
}
