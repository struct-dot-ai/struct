/**
 * Option checks shared by commands. Most return the parsed value or signal a bad
 * shape, and the error text stays at the call site, which knows the option's wording.
 * `integerOption` throws itself: every caller words that refusal the same way.
 */

import { usageError } from './runtime.js';
import { terminalCommand } from '../config/target.js';

/** Opaque API ids stay a single path segment; never repeat invalid user input. */
export function resourceId(value: string, label: string): string {
  if (!/^[A-Za-z0-9_-]{1,255}$/.test(value)) throw usageError(`Invalid ${label} id.`);
  return value;
}

export function pageId(value: string): string {
  const hex = value.replace(/-/g, '');
  if (
    !/^[a-f\d]{32}$/i.test(hex) ||
    !/^(?:[a-f\d]{32}|[a-f\d]{8}(?:-[a-f\d]{4}){3}-[a-f\d]{12})$/i.test(value)
  ) {
    throw usageError(`Use a page id returned by \`${terminalCommand()} notion pages\`.`);
  }
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`.toLowerCase();
}

/**
 * A whole-number option such as `--limit <n>`: undefined when absent; a usage error
 * naming the flag and its range when it is not digits from `min` to `max`.
 */
export function integerOption(
  flag: string,
  value: string | undefined,
  min: number,
  max: number
): number | undefined {
  if (value === undefined) return undefined;
  const parsed = /^\d+$/.test(value) ? Number(value) : NaN;
  if (!Number.isSafeInteger(parsed) || parsed < min || parsed > max) {
    throw usageError(`${flag} must be a whole number from ${min} to ${max}.`);
  }
  return parsed;
}

/** A repeatable option's values, in order. */
export function collectValues(value: string, previous: unknown): string[] {
  return [...(Array.isArray(previous) ? (previous as string[]) : []), value];
}

/** `--timeout <seconds>` as milliseconds: the default when absent, null when not 1-3600 whole seconds. */
export function parseTimeoutSeconds(
  value: string | undefined,
  defaultSeconds: number
): number | null {
  if (value === undefined) {
    return defaultSeconds * 1000;
  }
  const seconds = Number(value);
  if (!Number.isInteger(seconds) || seconds < 1 || seconds > 3600) {
    return null;
  }
  return seconds * 1000;
}

const REPOSITORY = /^[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+$/;

/** A GitHub repository written as owner/name. */
export function isRepository(value: string): boolean {
  return REPOSITORY.test(value);
}

const RELATIVE_SINCE = /^(\d{1,6})([mhdw])$/;
/** A date, optionally with a time and zone; each component is range-checked below. */
const ABSOLUTE_SINCE =
  /^(\d{4})-(\d{2})-(\d{2})(?:T(\d{2}):(\d{2})(?::(\d{2})(?:\.\d{1,9})?)?(Z|[+-](\d{2}):?(\d{2})))?$/i;
const UNIT_MS = { m: 60_000, h: 3_600_000, d: 86_400_000, w: 604_800_000 } as const;

/**
 * `--since` takes a relative age (`30m`, `12h`, `7d`, `2w`), a date (`2026-10-01`, read as
 * UTC midnight), or a time with a zone (`2026-10-01T09:00:00+02:00`). Returns ISO 8601 UTC.
 */
export function parseSince(value: string, now = Date.now(), flag = '--since'): string {
  const relative = RELATIVE_SINCE.exec(value);
  if (relative) {
    return new Date(
      now - Number(relative[1]) * UNIT_MS[relative[2] as keyof typeof UNIT_MS]
    ).toISOString();
  }
  const invalid = () =>
    usageError(
      `${flag} must be an age such as 7d or 12h, a date such as 2026-10-01, or a time with a zone such as 2026-10-01T09:00:00Z.`
    );
  const parts = ABSOLUTE_SINCE.exec(value);
  if (!parts) throw invalid();
  const [
    ,
    year,
    month,
    dayOfMonth,
    hour = '0',
    minute = '0',
    second = '0',
    ,
    offsetH = '0',
    offsetM = '0',
  ] = parts;
  // Date.parse rolls impossible dates over (2026-02-30 becomes March 2): refuse them instead.
  const daysInMonth = new Date(Date.UTC(Number(year), Number(month), 0)).getUTCDate();
  if (
    Number(month) < 1 ||
    Number(month) > 12 ||
    Number(dayOfMonth) < 1 ||
    Number(dayOfMonth) > daysInMonth ||
    Number(hour) > 23 ||
    Number(minute) > 59 ||
    Number(second) > 59 ||
    Number(offsetH) > 23 ||
    Number(offsetM) > 59
  ) {
    throw invalid();
  }
  const parsed = Date.parse(parts[4] === undefined ? `${value}T00:00:00Z` : value);
  if (Number.isNaN(parsed)) throw invalid();
  return new Date(parsed).toISOString();
}
