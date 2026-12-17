import type { TimeRange } from '../dashboard-v1';

/** Every time is UTC for now. */
const utc = new Intl.DateTimeFormat('en-US', {
  timeZone: 'UTC',
  month: 'short',
  day: 'numeric',
  hour: '2-digit',
  minute: '2-digit',
  hourCycle: 'h23',
});
const utcDay = new Intl.DateTimeFormat('en-US', {
  timeZone: 'UTC',
  year: 'numeric',
  month: 'short',
  day: 'numeric',
  hour: '2-digit',
  minute: '2-digit',
  hourCycle: 'h23',
});

/** A time to show, or nothing for one that doesn't parse. */
function moment(value: string | number | Date | undefined) {
  const date = value === undefined ? undefined : new Date(value);
  return date && !Number.isNaN(date.getTime()) ? date : undefined;
}

/**
 * `Dec 8, 14:05` in UTC, or `Jan 1, 2020, 00:00` for a time in another year; empty for a time that
 * doesn't parse.
 */
export function utcStamp(value: string | number | Date | undefined) {
  const date = moment(value);
  if (!date) {
    return '';
  }
  return date.getUTCFullYear() === new Date().getUTCFullYear()
    ? utc.format(date)
    : utcDay.format(date);
}

/** `Dec 8, 2026, 14:05 UTC`; empty for a time that doesn't parse. */
export function utcMoment(value: string | number | Date | undefined) {
  const date = moment(value);
  return date ? `${utcDay.format(date)} UTC` : '';
}

/** A window as its control says it: `Last 3h`, or its two ends in UTC. */
export function timeLabel(time: TimeRange) {
  if (time.range !== undefined) {
    return `Last ${time.range}`;
  }
  return `${utcStamp(time.from)} – ${utcStamp(time.to)} UTC`;
}

/** The relative windows offered with one press. */
export const RANGE_PRESETS = ['15m', '1h', '3h', '6h', '12h', '24h', '7d', '30d'] as const;
