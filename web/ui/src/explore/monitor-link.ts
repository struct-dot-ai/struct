import { durationSeconds } from '../charts/telemetry-chart-time';
import {
  detectTargets,
  isCompoundDetect,
  isShareOfGroups,
  readConditionSource,
  type ConditionDetect,
  type ConditionMonitorDocument,
} from '../monitors/condition/conditionDocument';
import type { Monitor } from '../monitors/models';
import type { TimeWindow } from '../redesign/timeWords';
import {
  EXPLORE_LINK_MAX_CHARS,
  exploreUrl,
  type ExploreDocument,
} from '../telemetry/explore-document';
import { withoutKey } from '../telemetry/explore-metrics';

/** A duration's seconds when Explore's parser reads it, else its text, so `60m` and `1h` match. */
function durationKey(text: string): string {
  const seconds = durationSeconds(text);
  return Number.isNaN(seconds) ? text : String(seconds);
}

/**
 * The window every query of the rule reads (its own `window`, else the monitor's), or null when
 * they read different ones, as an SLO's 5-minute and 1-hour burn rates do.
 */
function oneWindow(doc: ConditionMonitorDocument): string | null {
  const windows = doc.queries.map((query) => query.window ?? doc.window ?? null);
  const first = windows[0];
  if (!first || windows.some((window) => !window || durationKey(window) !== durationKey(first))) {
    return null;
  }
  return first;
}

/**
 * A share of groups compares how many groups are past the line, and a forecast a projection: Explore
 * would show what they read, not what they compare.
 */
function comparesWhatItReads(detect: ConditionDetect): boolean {
  if (detect.kind === 'composite') {
    return true;
  }
  const leaves = isCompoundDetect(detect) ? detect.conditions : [detect];
  return leaves.every((leaf) => leaf.kind !== 'forecast' && !isShareOfGroups(leaf));
}

/**
 * `now()` anywhere in the rule: a check reads it at the check's time, Explore once, at the
 * request's time, for every bucket, so older buckets would read differently.
 */
function readsNow(doc: ConditionMonitorDocument): boolean {
  return /\bnow\s*\(/i.test(JSON.stringify([doc.queries, doc.traceOperators, doc.formulas]));
}

/**
 * The monitor's rule as an Explore query over a window: the same queries, formulas and trace
 * operators, read as a time series whose step is the rule's window; it returns what the rule
 * compares. Each bucket reads the rows of one window, as a check reads its window: the bucket that
 * ends where a check ran holds that check's value, while the checks between bucket ends are not
 * shown and the last bucket stops at the window's end. A query document takes no per-query
 * `window`, so they are dropped once they are the step.
 *
 * Null when Explore would show something other than the rule's values: a template monitor (no
 * StructQL rule), a rule that cannot be read, `each_new_row` (a check counts rows as they arrive,
 * not by their time), queries over different windows (a multi-window SLO), a `shift` that is not a
 * whole number of windows, several compared values in a `struct-condition/0` rule, a share of
 * groups or a forecast (`comparesWhatItReads`), or `now()` (`readsNow`).
 */
export function monitorExploreDocument(
  monitor: Pick<Monitor, 'sourceType' | 'sourceConfig'>,
  window: TimeWindow
): ExploreDocument | null {
  const condition = readConditionSource(monitor);
  if (condition?.status !== 'ok') {
    return null;
  }
  const doc = condition.config.condition;
  if (doc.mode === 'each_new_row' || !comparesWhatItReads(doc.detect) || readsNow(doc)) {
    return null;
  }
  const step = oneWindow(doc);
  if (!step) {
    return null;
  }
  const stepSeconds = durationSeconds(step);
  const shiftsLineUp = doc.queries.every(
    (query) => !query.shift || durationSeconds(query.shift) % stepSeconds === 0
  );
  if (!shiftsLineUp) {
    return null;
  }
  const targets = [...new Set(detectTargets(doc.detect))];
  const several = doc.queries.length + (doc.traceOperators?.length ?? 0) > 1;
  if (
    (targets.length > 1 && doc.version !== 'struct-condition/1') ||
    (targets.length === 0 && several && !doc.formulas?.length)
  ) {
    return null;
  }
  const document: ExploreDocument = {
    version: doc.version,
    kind: 'query',
    result: 'time_series',
    range: {
      start: new Date(window.from).toISOString(),
      end: new Date(window.to).toISOString(),
    },
    step,
    queries: doc.queries.map((query) => withoutKey(query, 'window')),
  };
  if (doc.traceOperators?.length) {
    document.traceOperators = doc.traceOperators;
  }
  if (doc.formulas?.length) {
    document.formulas = doc.formulas;
  }
  if (targets.length > 0) {
    document.output = targets.length === 1 ? targets[0] : targets;
  }
  return document;
}

/**
 * "Open in Explore" for a monitor over a window; null when no document computes the rule's values
 * (`monitorExploreDocument`) or the link would be too long.
 */
export function monitorExploreHref(
  monitor: Pick<Monitor, 'sourceType' | 'sourceConfig'>,
  window: TimeWindow,
  origin: string = currentOrigin()
): string | null {
  const document = monitorExploreDocument(monitor, window);
  if (!document) {
    return null;
  }
  const url = exploreUrl(origin, document);
  return url.length <= EXPLORE_LINK_MAX_CHARS ? url.slice(origin.length) : null;
}

function currentOrigin(): string {
  return typeof globalThis.location === 'undefined' ? '' : globalThis.location.origin;
}
