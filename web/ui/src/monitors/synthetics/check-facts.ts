import { MINUTE } from '../../redesign/timeWords';
import { isSilenced, MONITOR_STATE_WORDS, type StateLookKey } from '../shared/monitor-state';
import { openFiringsByMonitor } from '../shared/open-firings';
import { silenceNote } from '../shared/silence';
import { durationWords, utcClock } from '../shared/time';
import type { Monitor, MonitorFiringListItem } from '../models';
import type { SyntheticMonitor, SyntheticMonitorRunResult } from './models';

/**
 * A rule's open firings, or `undefined` while they are not known: before the read, without a
 * rule, or when none was found in a read cut short (`complete` false), where it may still have one.
 */
export function openFiringsOf(
  read: { firings: readonly MonitorFiringListItem[]; complete: boolean } | undefined,
  ruleId: string | null | undefined
): readonly MonitorFiringListItem[] | undefined {
  if (!read || !ruleId) {
    return undefined;
  }
  return openFiringsByMonitor(read.firings).get(ruleId) ?? (read.complete ? [] : undefined);
}

/**
 * How late a check's next run may be before it counts as stopped. Runs are due on a
 * one-minute tick and take up to a minute, so a run three minutes past its due time is not coming.
 */
export const RUN_GRACE = 3 * MINUTE;

/** A check's state as its row shows it: the dot's look, the word and a short note. */
export type CheckState = { look: StateLookKey; word: string; note: string | null };

/** Firing, recovering and failing first, then the rest in this order; then by name. */
const LOOK_RANK: Record<StateLookKey, number> = {
  firing: 0,
  recovering: 1,
  pending: 2,
  cantrun: 3,
  evalerror: 4,
  nodata: 5,
  stale: 6,
  ok: 7,
  silenced: 8,
  off: 9,
  resolved: 10,
  expired: 11,
};

function at(value: string | null | undefined): number {
  return value ? Date.parse(value) : Number.NaN;
}

function runs(n: number): string {
  return `${n.toLocaleString('en-US')} ${n === 1 ? 'run' : 'runs'}`;
}

/**
 * When an enabled check's last run (or, if it never ran, its creation) was, when its next run is
 * more than `RUN_GRACE` overdue; null while it runs on time. A check with no next run waiting is
 * due a minute after it was last changed: a new check, or one just turned on.
 */
export function stoppedSince(check: SyntheticMonitor, now: number): number | null {
  if (!check.enabled) {
    return null;
  }
  const next = at(check.nextRunAt);
  const due = Number.isFinite(next) ? next : at(check.updatedAt ?? check.createdAt) + MINUTE;
  if (!Number.isFinite(due) || now - due <= RUN_GRACE) {
    return null;
  }
  const last = at(check.lastRunAt);
  if (Number.isFinite(last)) {
    return last;
  }
  const created = at(check.createdAt);
  return Number.isFinite(created) ? created : due;
}

/**
 * One state per check, in this order: Off; then its alert rule's Firing or Recovering; Can’t run
 * when its runs stopped ("no run for 42 min", or every run while the workspace's observability
 * is off); Failing when its last run failed ("failed 3 runs in a row", red once it is 2 or
 * more); the rule's Silenced; "No run yet"; OK. `rule` is its alert rule from the monitor list,
 * undefined when it has none or the list has not loaded: then only its runs decide.
 */
export function checkStateOf(
  check: SyntheticMonitor,
  rule: Monitor | undefined,
  now: number
): CheckState {
  if (!check.enabled) {
    return { look: 'off', word: MONITOR_STATE_WORDS.off, note: null };
  }
  const failed = check.consecutiveFailures;
  const failedNote = failed > 0 ? `failed ${runs(failed)} in a row` : null;
  // The alert's own state comes first, whatever its silence or health say: the shared monitor
  // order puts those first, which is right for a monitor's row but not for a check's.
  const lifecycle = rule?.enabled ? rule.currentState : undefined;
  if (lifecycle === 'firing') {
    return { look: 'firing', word: MONITOR_STATE_WORDS.firing, note: failedNote };
  }
  if (lifecycle === 'recovering') {
    return { look: 'recovering', word: MONITOR_STATE_WORDS.recovering, note: null };
  }
  const stopped = stoppedSince(check, now);
  if (stopped !== null) {
    return {
      look: 'cantrun',
      word: MONITOR_STATE_WORDS.cantrun,
      note: `no run for ${durationWords(now - stopped)}`,
    };
  }
  if (failed > 0) {
    return { look: failed >= 2 ? 'firing' : 'pending', word: 'Failing', note: failedNote };
  }
  if (rule?.silencedUntil && isSilenced(rule, now)) {
    return {
      look: 'silenced',
      word: MONITOR_STATE_WORDS.silenced,
      note: silenceNote(rule.silencedUntil, now),
    };
  }
  if (!check.lastRunAt) {
    return { look: 'nodata', word: 'No run yet', note: null };
  }
  return { look: 'ok', word: MONITOR_STATE_WORDS.ok, note: null };
}

/** Rows by state (firing and failing first), then by name. */
export function sortChecks<T extends { check: SyntheticMonitor; state: CheckState }>(
  rows: readonly T[]
): T[] {
  return [...rows].sort(
    (a, b) =>
      LOOK_RANK[a.state.look] - LOOK_RANK[b.state.look] ||
      a.check.name.localeCompare(b.check.name, 'en-US')
  );
}

/** Search on the name and the URL. */
export function matchesSearch(check: Pick<SyntheticMonitor, 'name' | 'url'>, q: string): boolean {
  const needle = q.trim().toLowerCase();
  return !needle || `${check.name} ${check.url}`.toLowerCase().includes(needle);
}

/** "GET api.example.com/health": the method and the URL without its scheme. */
export function requestText(check: Pick<SyntheticMonitor, 'method' | 'url'>): string {
  return `${check.method} ${check.url.replace(/^https?:\/\//i, '')}`;
}

/** "1 min", "5 min", "15 min", "60 min". */
export function everyText(intervalSeconds: number): string {
  return `${Math.round(intervalSeconds / 60)} min`;
}

/** "120 ms", "2.1 s". */
export function msText(ms: number): string {
  const rounded = Math.max(0, Math.round(ms));
  return rounded >= 1000 ? `${(rounded / 1000).toFixed(1)} s` : `${rounded} ms`;
}

/** "Not running", "Due within a minute", "42 min ago" (stopped), or "200 in 140 ms". */
export function lastRunText(check: SyntheticMonitor, now: number): string {
  if (!check.enabled) {
    return 'Not running';
  }
  const stopped = stoppedSince(check, now);
  if (!check.lastRunAt) {
    return stopped === null ? 'Due within a minute' : 'No run yet';
  }
  if (stopped !== null) {
    return `${durationWords(now - stopped)} ago`;
  }
  const status = check.lastStatusCode ?? 'No answer';
  return check.lastDurationMs !== null && check.lastDurationMs !== undefined
    ? `${status} in ${msText(check.lastDurationMs)}`
    : String(status);
}

/** The last run's time in UTC and, when it failed, why: the "Last run" cell's hover note. */
export function lastRunNote(check: SyntheticMonitor): string | undefined {
  const last = at(check.lastRunAt);
  if (!Number.isFinite(last)) {
    return undefined;
  }
  const when = `Ran ${new Date(last).toISOString().slice(0, 16).replace('T', ' ')} UTC`;
  return check.lastError ? `${when}. ${check.lastError}` : when;
}

/** What a run said, in few words: "200 in 120 ms, 1 try" or "No answer in 10.0 s, 2 tries". */
export function runSummary(result: SyntheticMonitorRunResult): string {
  const took = msText(result.durationSeconds * 1000);
  const answer = result.statusCode ? `${result.statusCode} in ${took}` : `No answer in ${took}`;
  return `${answer}, ${result.attempts === 1 ? '1 try' : `${result.attempts} tries`}`;
}

/** Why a run failed, as a sentence: the runner writes "the body does not contain …". */
export function failureText(result: SyntheticMonitorRunResult): string {
  const error = result.error?.trim();
  if (result.passed || !error) {
    return '';
  }
  return error.charAt(0).toUpperCase() + error.slice(1);
}

/**
 * The line Run now leaves under its row: "Ran now, 11:30: passed. 200 in 120 ms, 1 try",
 * and on a fail the reason after it.
 */
export function ranNowText(result: SyntheticMonitorRunResult, ranAt: number, now: number): string {
  const word = result.passed ? 'passed' : 'failed';
  const why = failureText(result) ? `. ${failureText(result)}` : '';
  return `Ran now, ${utcClock(ranAt, now)}: ${word}. ${runSummary(result)}${why}`;
}
