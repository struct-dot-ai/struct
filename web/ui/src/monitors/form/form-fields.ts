/**
 * The monitor form's fields in the design's words: the choices each menu
 * offers, how a stored value reads, and what saving does to open firings. No React here.
 *
 * Every menu offers the design's choices plus the value the monitor opened with and the current
 * one, so a stored value the design does not list (a one-hour cadence, a 20-minute no-data wait)
 * reads in words, can be picked again after another, and is saved unchanged.
 */

import type { MonitorFiringListItem, MonitorThreshold } from '../models';
import type { DispatchConfig } from './dispatchConfigs';
import type { NoDataBehavior } from './monitorTemplateCatalog';

export type Comparator = MonitorThreshold['comparator'];

export type Choice<Value extends string = string> = { value: Value; label: string };

/** How the rule's comparison reads after "Fires when it is". */
export const COMPARATOR_WORDS: Record<Comparator, string> = {
  gt: 'above',
  lt: 'below',
  gte: 'at or above',
  lte: 'at or below',
  eq: 'equal to',
  neq: 'not equal to',
};

/**
 * The design offers above and below; a monitor that compares otherwise keeps its own, offered
 * still after another is picked (`opened`, what the monitor read when the form opened).
 */
export function comparatorChoices(
  current: Comparator,
  opened?: Comparator
): Array<Choice<Comparator>> {
  const values: Comparator[] = ['gt', 'lt'];
  for (const kept of [opened, current]) {
    if (kept && !values.includes(kept)) {
      values.push(kept);
    }
  }
  return values.map((value) => ({ value, label: COMPARATOR_WORDS[value] }));
}

/**
 * What Clears after waits for: the value back on the quiet side of the limit; for a rule with no
 * single limit to cross back over (equal to, not equal to, an anomaly, several conditions, each
 * new row), the rule no longer met.
 */
export function clearsWord(comparator: Comparator | null): string {
  switch (comparator) {
    case 'gt':
      return 'back at or under the limit';
    case 'gte':
      return 'back under the limit';
    case 'lt':
      return 'back at or over the limit';
    case 'lte':
      return 'back over the limit';
    case 'eq':
    case 'neq':
    case null:
      return 'with the rule no longer met';
  }
}

/** "1 min", "90 s", "1 hour", "2 hours", "1 day". */
export function durationWords(seconds: number): string {
  if (seconds > 0 && seconds % 86_400 === 0) {
    const days = seconds / 86_400;
    return days === 1 ? '1 day' : `${days} days`;
  }
  if (seconds > 0 && seconds % 3600 === 0) {
    const hours = seconds / 3600;
    return hours === 1 ? '1 hour' : `${hours} hours`;
  }
  if (seconds > 0 && seconds % 60 === 0) {
    return `${seconds / 60} min`;
  }
  return `${seconds} s`;
}

/** A hold of zero: the first check decides. */
export const SINGLE_CHECK = 'a single check';

/** "a single check" for no hold, else "5 min": the for and Clears after fields. */
export function holdWords(seconds: number): string {
  return seconds === 0 ? SINGLE_CHECK : durationWords(seconds);
}

/** The menu's values, with the current one and the one the monitor opened with, in order. */
function secondsChoices(
  values: readonly number[],
  current: number,
  words: (seconds: number) => string,
  opened?: number
): Choice[] {
  const all = [...new Set([...values, current, ...(opened === undefined ? [] : [opened])])].sort(
    (a, b) => a - b
  );
  return all.map((seconds) => ({ value: String(seconds), label: words(seconds) }));
}

/** "for": how long a breach must hold before it fires (`forSeconds`). */
export const HOLD_SECONDS = [0, 300, 600, 900, 1800] as const;
/** "checking every" (`cadenceSeconds`). */
export const CADENCE_SECONDS = [60, 300, 900] as const;
/** "Looks at the last" (`evaluationWindowSeconds`). */
export const WINDOW_SECONDS = [60, 300, 600, 900, 3600] as const;
/** "Clears after", back on the right side of the limit (`recoveryForSeconds`). */
export const CLEAR_SECONDS = [0, 300, 600, 900] as const;

export const holdChoices = (current: number, opened?: number) =>
  secondsChoices(HOLD_SECONDS, current, holdWords, opened);
export const cadenceChoices = (current: number, opened?: number) =>
  secondsChoices(CADENCE_SECONDS, current, durationWords, opened);
export const windowChoices = (current: number, opened?: number) =>
  secondsChoices(WINDOW_SECONDS, current, durationWords, opened);
export const clearChoices = (current: number, opened?: number) =>
  secondsChoices(CLEAR_SECONDS, current, holdWords, opened);

/** What happens when data stops: the monitor's no-data behaviour and how long it waits. */
export type NoDataSetting = { behavior: NoDataBehavior; thresholdSeconds: number };

export function noDataWords({ behavior, thresholdSeconds }: NoDataSetting): string {
  if (behavior === 'ignore') {
    return 'Keep its last state';
  }
  const wait = durationWords(thresholdSeconds);
  return behavior === 'alert' ? `Alert after ${wait}` : `Resolve after ${wait}`;
}

function noDataKey(setting: NoDataSetting): string {
  // "Keep its last state" ignores the wait, so every ignore is one choice.
  return setting.behavior === 'ignore'
    ? 'ignore'
    : `${setting.behavior}:${setting.thresholdSeconds}`;
}

/**
 * Alert after 10 or 30 min, keep its last state, or resolve. Keeping or resolving keeps
 * the monitor's own wait, so choosing them changes nothing else.
 */
export function noDataChoices(
  current: NoDataSetting,
  opened?: NoDataSetting
): Array<Choice & { setting: NoDataSetting }> {
  const settings: NoDataSetting[] = [
    { behavior: 'alert', thresholdSeconds: 600 },
    { behavior: 'alert', thresholdSeconds: 1800 },
    { behavior: 'ignore', thresholdSeconds: current.thresholdSeconds },
    { behavior: 'resolve', thresholdSeconds: current.thresholdSeconds },
  ];
  // The monitor's own setting stays offered after another is picked.
  for (const kept of [opened, current]) {
    if (kept && !settings.some((setting) => noDataKey(setting) === noDataKey(kept))) {
      settings.splice(2, 0, kept);
    }
  }
  return settings.map((setting) => ({
    value: noDataKey(setting),
    label: noDataWords(setting),
    setting,
  }));
}

/** One field as it reads now and as it read when the form opened. */
export type FieldReading = { key: string; label: string; was: string; now: string };

/** The fields whose reading changed, in the form's order. */
export function changedFields(fields: readonly FieldReading[]): FieldReading[] {
  return fields.filter((field) => field.was !== field.now);
}

function sameKeys(a: readonly string[], b: ReadonlySet<string>): boolean {
  return a.length === b.size && a.every((key) => b.has(key));
}

/**
 * The open firings a save closes. A save that sends group keys, or a new condition, closes each
 * open alert whose group can no longer be returned: its dimension keys differ from the keys the
 * monitor groups by after the save (`MonitorService._close_active_firing`, a grouping edit). A
 * no-data alert and a firing of a group that stays are kept.
 */
export function firingsClosedBySave(
  open: readonly MonitorFiringListItem[],
  groupByKeysAfter: readonly string[]
): MonitorFiringListItem[] {
  const keys = new Set(groupByKeysAfter);
  return open.filter((firing) => {
    if (firing.endedAt || (firing.state !== 'firing' && firing.state !== 'pending')) {
      return false;
    }
    if ((firing.evaluationDetails as Record<string, unknown> | undefined)?.no_data_alert) {
      return false;
    }
    return !sameKeys(Object.keys(firing.groupDimensions ?? {}), keys);
  });
}

/** "a and b", "a, b and c". */
export function listWords(items: readonly string[]): string {
  if (items.length <= 1) {
    return items.join('');
  }
  return `${items.slice(0, -1).join(', ')} and ${items[items.length - 1]}`;
}

/** "1 firing", "3 open firings". */
export function countWords(count: number, noun: string): string {
  return `${count.toLocaleString('en-US')} ${noun}${count === 1 ? '' : 's'}`;
}

/** Where a firing is, by its group's values: "us-west-2", or nothing for an ungrouped monitor. */
export function firingPlace(firing: MonitorFiringListItem): string | null {
  const values = Object.values(firing.groupDimensions ?? {})
    .map(String)
    .filter(Boolean);
  return values.length ? values.join(' · ') : null;
}

/** "2 firings, in us-west-2 and us-east-1". */
export function firingsWords(firings: readonly MonitorFiringListItem[], noun = 'firing'): string {
  const places = firings.map(firingPlace).filter((place): place is string => place !== null);
  const where = places.length > 0 ? `, in ${listWords(places.slice(0, 3))}` : '';
  const more = places.length > 3 ? ` and ${places.length - 3} more` : '';
  return `${countWords(firings.length, noun)}${where}${more}`;
}

/** What saving does to the monitor's open firings, for the preview's "After saving". */
export function afterSavingWords(open: number, closes: number): string {
  if (closes === 0) {
    return open === 1 ? 'It stays open' : 'They stay open';
  }
  if (closes === open) {
    if (open === 1) {
      return 'It closes';
    }
    return open === 2 ? 'Both close' : `All ${open} close`;
  }
  return `${closes} close, ${open - closes} stay open`;
}

/** The name a duplicate starts with. */
export function duplicateName(name: string): string {
  return `${name} copy`;
}

/** A monitor's own channel, read-only on the form: it can only be removed. */
export function channelWords(config: DispatchConfig): string {
  switch (config.type) {
    case 'slack':
      return 'Own Slack channel';
    case 'webhook':
      return 'Own webhook';
    case 'email':
      return 'Own email';
    case 'sms':
      return 'Own text messages';
    case 'pagerduty':
      return 'Own PagerDuty';
    default:
      return 'Own channel';
  }
}
