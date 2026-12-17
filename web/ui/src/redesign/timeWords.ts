/**
 * Time ranges as people type and read them: the words a time bar understands, the
 * relative ranges a link holds, and times written in UTC. Every time is UTC for now, and nothing
 * reaches further back than the 30 days telemetry is kept.
 *
 * All instants are epoch milliseconds.
 */

export const SECOND = 1_000;
export const MINUTE = 60 * SECOND;
export const HOUR = 60 * MINUTE;
export const DAY = 24 * HOUR;
export const WEEK = 7 * DAY;

/** The furthest back a range reaches. */
export const MAX_LOOKBACK = 30 * DAY;

/** The shortest range: one second. */
export const MIN_SPAN = SECOND;

/** A window of time: `from` up to `to`. */
export type TimeWindow = { from: number; to: number };

/** One thing typed words could mean: what it is called and the window it covers. */
export type TimeWordReading = TimeWindow & { label: string };

/** The ranges offered with one press, as the time bar names them and as a link holds them. */
export const TIME_PRESETS = [
  { range: '15m', label: 'Last 15 minutes' },
  { range: '1h', label: 'Last 1 hour' },
  { range: '4h', label: 'Last 4 hours' },
  { range: '1d', label: 'Last 1 day' },
  { range: '7d', label: 'Last 7 days' },
  { range: '30d', label: 'Last 30 days' },
] as const;

const RANGE_UNITS = { s: SECOND, m: MINUTE, h: HOUR, d: DAY, w: WEEK } as const;
type RangeUnit = keyof typeof RANGE_UNITS;

/** `15m`, `4h`, `7d`: how long a relative range is, or null when it is not one. */
export function rangeDuration(range: string): number | null {
  // Seven digits: 30 days is 2,592,000 seconds, which `rangeFromDuration` can write.
  const match = /^(\d{1,7})([smhdw])$/.exec(range.trim());
  if (!match) {
    return null;
  }
  const duration = Number(match[1]) * RANGE_UNITS[match[2] as RangeUnit];
  return duration >= MIN_SPAN && duration <= MAX_LOOKBACK ? duration : null;
}

/**
 * A duration as a relative range, in the largest unit that divides it: 2 hours is `2h`. Never in
 * weeks (14 days is `14d`): Explore's links carry the range to StructQL, which reads s, m, h and d.
 */
export function rangeFromDuration(duration: number): string {
  const whole = Math.max(SECOND, Math.round(duration / SECOND) * SECOND);
  for (const unit of ['d', 'h', 'm'] as const) {
    if (whole % RANGE_UNITS[unit] === 0) {
      return `${whole / RANGE_UNITS[unit]}${unit}`;
    }
  }
  return `${whole / SECOND}s`;
}

/** `Last 4 hours`, `Last 90 minutes`: a relative range in words. */
export function rangeLabel(range: string): string {
  const preset = TIME_PRESETS.find((item) => item.range === range);
  if (preset) {
    return preset.label;
  }
  const match = /^(\d+)([smhdw])$/.exec(range);
  if (!match) {
    return range;
  }
  const names = { s: 'second', m: 'minute', h: 'hour', d: 'day', w: 'week' } as const;
  const count = Number(match[1]);
  return `Last ${count} ${names[match[2] as RangeUnit]}${count === 1 ? '' : 's'}`;
}

const MONTHS = ['jan', 'feb', 'mar', 'apr', 'may', 'jun', 'jul', 'aug', 'sep', 'oct', 'nov', 'dec'];

const utcDayAndClock = new Intl.DateTimeFormat('en-US', {
  timeZone: 'UTC',
  month: 'short',
  day: 'numeric',
  hour: '2-digit',
  minute: '2-digit',
  hourCycle: 'h23',
});

const utcDayAndClockWithSeconds = new Intl.DateTimeFormat('en-US', {
  timeZone: 'UTC',
  month: 'short',
  day: 'numeric',
  hour: '2-digit',
  minute: '2-digit',
  second: '2-digit',
  hourCycle: 'h23',
});

/** `Dec 8 14:05` in UTC (with seconds when asked), as the time bar's From and To show a time. */
export function formatUtcTime(at: number, withSeconds = false): string {
  const format = withSeconds ? utcDayAndClockWithSeconds : utcDayAndClock;
  return format.format(new Date(at)).replace(',', '');
}

function startOfUtcDay(at: number) {
  return Math.floor(at / DAY) * DAY;
}

function startOfUtcHour(at: number) {
  return Math.floor(at / HOUR) * HOUR;
}

/**
 * A time typed into From or To, read in UTC: `Dec 8 14:05`, `Dec 8, 14:05:30 UTC`, `14:05` (today),
 * or an ISO 8601 time. A day without a year more than a day ahead uses the previous year. Null when
 * the text is not a time.
 */
export function parseUtcTime(text: string, now: number): number | null {
  const source = text.trim();
  if (/^\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}/.test(source)) {
    const iso = source.replace(' ', 'T');
    const parsed = Date.parse(/(z|[+-]\d{2}:?\d{2})$/i.test(iso) ? iso : `${iso}Z`);
    return Number.isNaN(parsed) ? null : parsed;
  }
  const match =
    /^(?:([a-z]{3})[a-z]*\.?\s+(\d{1,2})[,\s]+)?(\d{1,2}):(\d{2})(?::(\d{2}))?\s*(?:utc|z)?$/i.exec(
      source
    );
  if (!match) {
    return null;
  }
  const [, monthName, dayText, hourText, minuteText, secondText] = match;
  const hour = Number(hourText);
  const minute = Number(minuteText);
  const second = secondText ? Number(secondText) : 0;
  if (hour > 23 || minute > 59 || second > 59) {
    return null;
  }
  const today = new Date(now);
  if (!monthName) {
    return startOfUtcDay(now) + hour * HOUR + minute * MINUTE + second * SECOND;
  }
  const month = MONTHS.indexOf(monthName.toLowerCase());
  const day = Number(dayText);
  if (month < 0 || day < 1 || day > 31) {
    return null;
  }
  const at = (year: number) => Date.UTC(year, month, day, hour, minute, second);
  const thisYear = today.getUTCFullYear();
  const candidate = at(thisYear);
  if (new Date(candidate).getUTCDate() !== day) {
    return null;
  }
  return candidate > now + DAY ? at(thisYear - 1) : candidate;
}

/** What has been typed into From and To and not yet applied. */
export type TimeDrafts = { from?: string; to?: string };

/**
 * The two ends that drafts typed into From and To give (the prototype's rule, P:4898): a start
 * typed past the end, or an end before the start, keeps the range's length; a range that would end
 * after now moves back to end now. Null when a draft is not a time or the range is under a second.
 */
export function windowFromDrafts(
  drafts: TimeDrafts,
  window: TimeWindow,
  now: number
): TimeWindow | null {
  const span = window.to - window.from;
  let from = drafts.from === undefined ? window.from : parseUtcTime(drafts.from, now);
  let to = drafts.to === undefined ? window.to : parseUtcTime(drafts.to, now);
  if (from === null || to === null) {
    return null;
  }
  if (drafts.to === undefined && from >= to) {
    to = from + span;
  }
  if (drafts.from === undefined && to <= from) {
    from = to - span;
  }
  if (to > now) {
    from -= to - now;
    to = now;
  }
  return to - from >= MIN_SPAN ? { from, to } : null;
}

type WordUnit = {
  name: 'second' | 'minute' | 'hour' | 'day' | 'week';
  size: number;
  short: string[];
};

const WORD_UNITS: WordUnit[] = [
  { name: 'second', size: SECOND, short: ['s', 'sec', 'secs'] },
  { name: 'minute', size: MINUTE, short: ['m', 'min', 'mins'] },
  { name: 'hour', size: HOUR, short: ['h', 'hr', 'hrs'] },
  { name: 'day', size: DAY, short: ['d'] },
  { name: 'week', size: WEEK, short: ['w', 'wk', 'wks'] },
];

/**
 * What typed words could mean, the likeliest first (the prototype's reading, P:4867): today,
 * yesterday, a number and a unit (`3 days`, `15m`, `last 2 hours`, `3 days ago`), a unit after
 * last or past (`last hour`), and a number alone, which could be minutes, hours or days. A unit
 * may be cut short while it is being typed. Nothing reaches past 30 days or ends after `now`.
 */
export function readTimeWords(text: string, now: number): TimeWordReading[] {
  const source = text.trim().toLowerCase().replace(/\s+/g, ' ');
  const readings: TimeWordReading[] = [];
  if (!source) {
    return readings;
  }
  const dayStart = startOfUtcDay(now);
  const hourStart = startOfUtcHour(now);
  const add = (label: string, from: number, to: number) => {
    if (to > from && to <= now && from >= now - MAX_LOOKBACK && to - from >= MIN_SPAN) {
      readings.push({ label, from, to });
    }
  };
  if (source.length >= 3 && 'today'.startsWith(source)) {
    add('Today so far', dayStart, now);
  }
  if (source.length >= 3 && 'yesterday'.startsWith(source)) {
    add('Yesterday, the whole day', dayStart - DAY, dayStart);
    add('Since yesterday began', dayStart - DAY, now);
  }
  const named = /^(?:the )?(?:last|past) ([a-z]+)$/.exec(source);
  const counted = /^(?:(?:the )?(?:last|past) )?(\d{1,3}) ?([a-z]*)( ago)?$/.exec(source);
  const parts = named ? { count: 1, unit: named[1], ago: false } : null;
  const reading =
    parts ??
    (counted ? { count: Number(counted[1]), unit: counted[2], ago: Boolean(counted[3]) } : null);
  if (!reading || reading.count < 1) {
    return readings;
  }
  const { count, unit, ago } = reading;
  const fits = unit
    ? WORD_UNITS.filter((item) => item.short.includes(unit) || `${item.name}s`.startsWith(unit))
    : WORD_UNITS.filter((item) => ['minute', 'hour', 'day'].includes(item.name));
  for (const item of fits) {
    const name = `${count} ${item.name}${count === 1 ? '' : 's'}`;
    const last = () => add(`The last ${name}`, now - count * item.size, now);
    const whole = () => {
      if (!unit) {
        return;
      }
      if (item.name === 'day') {
        add(`${name} ago, the whole day`, dayStart - count * DAY, dayStart - (count - 1) * DAY);
      }
      if (item.name === 'hour') {
        add(
          `${name} ago, the whole hour`,
          hourStart - count * HOUR,
          hourStart - (count - 1) * HOUR
        );
      }
    };
    if (ago) {
      whole();
      last();
    } else {
      last();
      whole();
    }
  }
  return readings;
}
