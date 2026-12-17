import { errorStatus, refusal } from '../dashboards/source';
import type { TelemetryAllowancePlanKind } from '../dashboards/models';
import type { TelemetryUsage } from '../dashboards/models';
import type { TelemetryUsageSeriesGranularity } from '../dashboards/models';

/**
 * Display helpers for the telemetry usage section of Settings › Usage.
 * Sizes are decimal, as the allowance is defined: 1 GB is 1,000,000,000 metered bytes.
 */

/** How many billing periods before the current one a period may be read: the server's
 * `services/telemetry_usage/usage_service.py:MONTHS_BACK`. */
export const TELEMETRY_USAGE_PERIODS_BACK = 24;

/** The period picker's value for the current billing period: the request sends `period: 0`.
 * Radix Select items cannot have an empty value. */
export const CURRENT_PERIOD = 'current';

const SIZE_STEPS: Array<{ unit: string; size: number; digits: number }> = [
  { unit: 'B', size: 1, digits: 0 },
  { unit: 'kB', size: 1e3, digits: 1 },
  { unit: 'MB', size: 1e6, digits: 1 },
  { unit: 'GB', size: 1e9, digits: 2 },
  { unit: 'TB', size: 1e12, digits: 2 },
];

function rounded(value: number, digits: number): number {
  const scale = 10 ** digits;
  return Math.round(value * scale) / scale;
}

/** `970 MB`, `1 GB`, `1.25 GB`, `512 B`: decimal units, trailing zeros dropped. */
export function formatBytes(bytes: number): string {
  let index = 0;
  for (let i = SIZE_STEPS.length - 1; i > 0; i--) {
    if (bytes >= SIZE_STEPS[i].size) {
      index = i;
      break;
    }
  }
  // 999,960,000 bytes rounds to 1,000.0 MB: say 1 GB instead.
  if (
    index < SIZE_STEPS.length - 1 &&
    rounded(bytes / SIZE_STEPS[index].size, SIZE_STEPS[index].digits) >= 1000
  ) {
    index += 1;
  }
  const step = SIZE_STEPS[index];
  const value = rounded(bytes / step.size, step.digits);
  return `${new Intl.NumberFormat(undefined, { maximumFractionDigits: step.digits }).format(value)} ${step.unit}`;
}

/** The server's `NEAR_LIMIT_PERCENT`: from this share of the included amount the level is near. */
const NEAR_LIMIT_PERCENT = 80;

/** As the server's `usage_level`: over from the whole included amount, near from 80% of it. */
export function usageLevel(
  usedBytes: number,
  includedBytes: number | null
): 'ok' | 'near' | 'over' {
  if (includedBytes == null || includedBytes <= 0) {
    return 'ok';
  }
  if (usedBytes >= includedBytes) {
    return 'over';
  }
  return usedBytes * 100 >= includedBytes * NEAR_LIMIT_PERCENT ? 'near' : 'ok';
}

/** `$9.60`: US cents as dollars. */
export function formatCents(cents: number): string {
  return new Intl.NumberFormat(undefined, { style: 'currency', currency: 'USD' }).format(
    cents / 100
  );
}

/** The whole percent of the included amount used, rounded down, so 99.9% never reads 100%. */
export function usedPercent(usedBytes: number, includedBytes: number): number {
  return includedBytes > 0 ? Math.floor((usedBytes * 100) / includedBytes) : 0;
}

export function formatCount(value: number): string {
  return value.toLocaleString();
}

const utcMonthFormat = new Intl.DateTimeFormat(undefined, {
  month: 'long',
  year: 'numeric',
  timeZone: 'UTC',
});

/** `November 2026`: the calendar month in UTC that an instant falls in. */
export function formatUtcMonth(iso: string): string {
  return utcMonthFormat.format(new Date(iso));
}

export type PeriodOption = { value: string; label: string };

function daysInUtcMonth(year: number, monthIndex: number): number {
  return new Date(Date.UTC(year, monthIndex + 1, 0)).getUTCDate();
}

/** Shift an anchor instant (UTC) by `months` calendar months, clamping the day to the target
 * month's last day without chaining from previous clamped months. */
function addUtcMonths(anchor: Date, months: number): Date {
  const total = anchor.getUTCFullYear() * 12 + anchor.getUTCMonth() + months;
  const year = Math.floor(total / 12);
  const monthIndex = ((total % 12) + 12) % 12;
  const day = Math.min(anchor.getUTCDate(), daysInUtcMonth(year, monthIndex));
  return new Date(
    Date.UTC(
      year,
      monthIndex,
      day,
      anchor.getUTCHours(),
      anchor.getUTCMinutes(),
      anchor.getUTCSeconds(),
      anchor.getUTCMilliseconds()
    )
  );
}

/** Monthly billing period `[start, end)` in UTC for `now` anchored at `anchorIso`, floored to
 * the hour to match the server's `usage_period()`. Rollover is evaluated against the exact
 * `anchorIso` timestamp first so requests during the final hour before reset remain in the active
 * period instead of advancing early. */
export function usagePeriod(
  now: Date,
  anchorIso: string,
  periodsBack = 0
): { start: Date; end: Date } {
  const anchor = new Date(anchorIso);
  let offset =
    (now.getUTCFullYear() - anchor.getUTCFullYear()) * 12 +
    (now.getUTCMonth() - anchor.getUTCMonth());
  while (addUtcMonths(anchor, offset).getTime() > now.getTime()) {
    offset -= 1;
  }
  while (addUtcMonths(anchor, offset + 1).getTime() <= now.getTime()) {
    offset += 1;
  }
  const target = offset - periodsBack;
  const floorToUtcHour = (d: Date) =>
    new Date(
      Date.UTC(d.getUTCFullYear(), d.getUTCMonth(), d.getUTCDate(), d.getUTCHours(), 0, 0, 0)
    );
  return {
    start: floorToUtcHour(addUtcMonths(anchor, target)),
    end: floorToUtcHour(addUtcMonths(anchor, target + 1)),
  };
}

/** Short grace window for client-ahead clock skew so reopening the picker within staleTime does
 * not repeat GETs, while stale pre-reset server scopes still expire promptly once the server rolls. */
export const CLOCK_SKEW_GRACE_MS = 60_000;

export type ConfirmedServerReference = {
  anchorAt: string;
  instant: Date;
  updatedAt: number;
  clientStartMs: number;
};

/** Whether a remembered server reference still governs client `now` for `anchorAt` (either recorded
 * at or after `now`, or within `CLOCK_SKEW_GRACE_MS` in the same client billing period). Shared
 * between picker reconciliation and Refresh so expiration never splits their scope checks. */
export function isFreshServerReference(
  clientNow: Date,
  anchorAt: string,
  ref: ConfirmedServerReference | null
): ref is ConfirmedServerReference {
  if (ref?.anchorAt !== anchorAt) {
    return false;
  }
  const nowMs = clientNow.getTime();
  if (ref.updatedAt >= nowMs) {
    return true;
  }
  const clientStartMs = usagePeriod(clientNow, anchorAt, 0).start.getTime();
  return ref.clientStartMs === clientStartMs && nowMs - ref.updatedAt < CLOCK_SKEW_GRACE_MS;
}

/** Reconcile the effective current-period reference instant and scope key from client time and
 * the latest verified server reference for `anchorAt`. Shared between picker reconciliation and
 * Refresh so client-clock lag never disagrees on whether the period scope changed. */
export function resolvePeriodScope(
  clientNow: Date,
  anchorAt: string,
  serverReference: Date | null
): { effectiveNow: Date; effectiveStart: Date; scopeKey: string } {
  const clientStart = usagePeriod(clientNow, anchorAt, 0).start;
  if (serverReference) {
    const serverStart = usagePeriod(serverReference, anchorAt, 0).start;
    if (serverStart.getTime() > clientStart.getTime()) {
      return {
        effectiveNow: serverReference,
        effectiveStart: serverStart,
        scopeKey: `${anchorAt}|${serverStart.toISOString()}`,
      };
    }
  }
  return {
    effectiveNow: clientNow,
    effectiveStart: clientStart,
    scopeKey: `${anchorAt}|${clientStart.toISOString()}`,
  };
}

const localShortDateFormat = new Intl.DateTimeFormat(undefined, {
  month: 'short',
  day: 'numeric',
});
const localShortDateYearFormat = new Intl.DateTimeFormat(undefined, {
  month: 'short',
  day: 'numeric',
  year: 'numeric',
});

/** `Jan 2, 2027, 2:17 PM PST`: next reset date, year, and time in the viewer's local time zone. */
export function formatResetDateTime(iso: string): string {
  return formatLocalDateTime(iso);
}

/** `Nov 2 – Dec 2, 2026` (or `Dec 2, 2026 – Jan 2, 2027` across years) in the viewer's local zone. */
export function formatPeriodRange(startIso: string, endIso: string): string {
  const start = new Date(startIso);
  const end = new Date(endIso);
  if (start.getFullYear() === end.getFullYear()) {
    return `${localShortDateFormat.format(start)} – ${localShortDateYearFormat.format(end)}`;
  }
  return `${localShortDateYearFormat.format(start)} – ${localShortDateYearFormat.format(end)}`;
}

/** Current period, then each of the `periodsBack` billing periods before it, newest first. */
export function periodOptions(
  now: Date,
  anchorIso: string | null,
  periodsBack: number = TELEMETRY_USAGE_PERIODS_BACK
): PeriodOption[] {
  const options: PeriodOption[] = [{ value: CURRENT_PERIOD, label: 'Current period' }];
  if (!anchorIso) {
    return options;
  }
  for (let back = 1; back <= periodsBack; back++) {
    const { start, end } = usagePeriod(now, anchorIso, back);
    options.push({
      value: String(back),
      label: formatPeriodRange(start.toISOString(), end.toISOString()),
    });
  }
  return options;
}

/** The request for a period picker value: `{ period: 0 }` for current period, else `{ period: back }`.
 * Passing `period: 0` explicitly opts into `current_period` while legacy clients omitting `period`
 * keep `current_month` during rolling deploys. */
export function usageParams(period: string): { period: number } {
  if (period === CURRENT_PERIOD) {
    return { period: 0 };
  }
  const offset = Number(period);
  return Number.isInteger(offset) && offset > 0 ? { period: offset } : { period: 0 };
}

const utcDayFormat = new Intl.DateTimeFormat(undefined, {
  month: 'short',
  day: 'numeric',
  timeZone: 'UTC',
});
const localHourFormat = new Intl.DateTimeFormat(undefined, {
  month: 'short',
  day: 'numeric',
  hour: 'numeric',
});

/** A chart point: a UTC day is named by its UTC date; an hour in the browser's time zone. */
export function formatPointLabel(
  iso: string,
  granularity: TelemetryUsageSeriesGranularity
): string {
  return granularity === 'day'
    ? utcDayFormat.format(new Date(iso))
    : localHourFormat.format(new Date(iso));
}

const localDateTimeFormat = new Intl.DateTimeFormat(undefined, {
  month: 'short',
  day: 'numeric',
  year: 'numeric',
  hour: 'numeric',
  minute: '2-digit',
  timeZoneName: 'short',
});
const utcDateTimeFormat = new Intl.DateTimeFormat(undefined, {
  month: 'short',
  day: 'numeric',
  hour: '2-digit',
  minute: '2-digit',
  hourCycle: 'h23',
  timeZone: 'UTC',
});

/** `Nov 30, 2026, 4:00 PM PST`: in the browser's time zone, named. */
export function formatLocalDateTime(iso: string): string {
  return localDateTimeFormat.format(new Date(iso));
}

/** `Dec 1, 00:00 UTC`. */
export function formatUtcDateTime(iso: string): string {
  return `${utcDateTimeFormat.format(new Date(iso))} UTC`;
}

/** Why there is no included amount, in plain words, for every plan kind but `free`. */
export const NO_ALLOWANCE_REASON: Record<
  Exclude<TelemetryAllowancePlanKind, 'free'>,
  { title: string; text: string }
> = {
  paid: {
    title: 'Paid plan',
    text: 'No included limit on paid plans.',
  },
  exempt: {
    title: 'Billing exempt',
    text: 'Billing is exempt for this workspace.',
  },
  billing_disabled: {
    title: 'Billing off',
    text: 'Billing is off in this environment.',
  },
  unclaimed: {
    title: 'Unclaimed workspace',
    text: 'Claim this workspace to enable the Free plan allowance.',
  },
  unknown: {
    title: 'Plan unavailable',
    text: "Plan details aren't available right now.",
  },
};

/** The words for a plan without an included amount; a free plan without one (not something the
 * server answers) reads as unconfirmed. */
export function noAllowanceReason(planKind: TelemetryAllowancePlanKind): {
  title: string;
  text: string;
} {
  return NO_ALLOWANCE_REASON[planKind === 'free' ? 'unknown' : planKind];
}

const SIGNALS: Record<string, string> = {
  traces: 'Traces',
  logs: 'Logs',
  metrics: 'Metrics',
  observations: 'Observations',
};
const ENCODINGS: Record<string, string> = {
  proto: 'Protobuf',
  json: 'JSON',
  compact: 'Compact',
};

function capitalized(value: string): string {
  return value ? value.charAt(0).toUpperCase() + value.slice(1) : 'Other';
}

export function signalLabel(signal: string): string {
  return SIGNALS[signal] ?? capitalized(signal);
}

export function encodingLabel(encoding: string): string {
  return ENCODINGS[encoding] ?? capitalized(encoding);
}

export type UsageProblem = { code: string | null; message: string };

const FALLBACK_PROBLEM = "Couldn't load telemetry usage. Try again in a few minutes.";

/** Why the usage could not be shown: the server's typed refusal when it gave one
 * (`telemetry_usage_unavailable`, `telemetry_usage_busy`, `invalid_period`, `admin_required`). */
export function usageProblem(error: unknown): UsageProblem {
  const typed = refusal(error);
  if (typed) {
    return { code: typed.code, message: typed.message };
  }
  return { code: null, message: FALLBACK_PROBLEM };
}

/** The bounds of a workspace's own monthly cap, as `GET /api/settings/billing/telemetry-cap`
 * answers them: from 1 GB to 1 PB, in whole megabytes. */
export type CapBounds = { minCapBytes: number; maxCapBytes: number; stepBytes: number };

const BYTES_PER_GB = 1e9;
const GB_TEXT = /^\d+(\.\d+)?$/;

/** A cap typed in GB, as metered bytes, or why it cannot be one. */
export function capFromGb(text: string, bounds: CapBounds): { bytes: number } | { error: string } {
  const trimmed = text.trim();
  if (!GB_TEXT.test(trimmed)) {
    return { error: 'Enter the cap in GB, such as 50 or 2.5.' };
  }
  const bytes = Math.round(Number(trimmed) * BYTES_PER_GB);
  if (bytes < bounds.minCapBytes || bytes > bounds.maxCapBytes) {
    return {
      error: `Enter a cap from ${formatBytes(bounds.minCapBytes)} to ${formatBytes(bounds.maxCapBytes)}.`,
    };
  }
  if (bytes % bounds.stepBytes !== 0) {
    return { error: 'Use at most three decimal places: a cap is a whole number of megabytes.' };
  }
  return { bytes };
}

/** Metered bytes as the GB a person types: `50`, `2.5`. */
export function gbText(bytes: number): string {
  return String(Math.round(bytes / 1e6) / 1000);
}

// Without the server's answer Struct cannot tell whether the save landed, so this says neither.
const FALLBACK_CAP_PROBLEM =
  "Couldn't confirm the change. It may have been saved; try again in a few minutes.";

/** Why a cap was not saved: the server's typed refusal (`telemetry_cap_not_available`,
 * `telemetry_cap_busy`, `telemetry_cap_refused`, `telemetry_cap_unavailable`) with its own
 * message, its bounds, or a generic failure. */
export function capProblem(error: unknown): UsageProblem {
  const typed = refusal(error);
  if (typed) {
    return { code: typed.code, message: typed.message };
  }
  if (errorStatus(error) === 422) {
    return {
      code: 'invalid_cap',
      message: 'Enter a cap from 1 GB to 1,000 TB, in whole megabytes.',
    };
  }
  return { code: null, message: FALLBACK_CAP_PROBLEM };
}

/**
 * Metered bytes counted against the workspace cap for UI bars and block-status notices.
 * Modern anchored responses explicitly send `cap.usedBytes: null` when no cap existed yet or when
 * billing-period anchor resolution failed transiently during an Autumn outage — return `null` so
 * neither the bar nor block notices fall back to `allowance.usedBytes`. Legacy responses omitting
 * `anchorAt` (or omitting `cap.usedBytes`) retain the `allowance.usedBytes` fallback.
 */
export function capUsageBytes(usage?: TelemetryUsage): number | null {
  if (!usage) {
    return null;
  }
  if (usage.cap.usedBytes === null && usage.allowance.anchorAt) {
    return null;
  }
  return usage.cap.usedBytes ?? usage.allowance.usedBytes;
}
