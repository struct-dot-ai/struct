/**
 * The parts of a condition's rule the monitor form changes:
 * the limit of a threshold step, how often it checks, and the window the document sets for every
 * query. Anything else in the document is shown as written and left as it is.
 */

import type { MonitorThreshold } from '../models';
import {
  chartThresholdFor,
  isThresholdDetect,
  type ConditionComparator,
  type ConditionMonitorDocument,
} from '../condition/conditionDocument';
import { conditionCadence } from '../condition/describeCondition';

const UNIT_SECONDS: Record<string, number> = { s: 1, m: 60, h: 3600, d: 86_400 };

/** Seconds in a condition duration ("90s", "5m", "1h", "1d"); `null` for anything else. */
export function conditionDurationSeconds(duration: string | null | undefined): number | null {
  const match = /^(\d+)([smhd])$/.exec((duration ?? '').trim());
  return match ? Number(match[1]) * UNIT_SECONDS[match[2]] : null;
}

/** Whole seconds as a condition duration, in the largest unit that divides them: 300 → "5m". */
export function conditionDuration(seconds: number): string {
  for (const unit of ['d', 'h', 'm'] as const) {
    if (seconds > 0 && seconds % UNIT_SECONDS[unit] === 0) {
      return `${seconds / UNIT_SECONDS[unit]}${unit}`;
    }
  }
  return `${seconds}s`;
}

const THRESHOLD_TO_CONDITION: Record<MonitorThreshold['comparator'], ConditionComparator> = {
  gt: '>',
  gte: '>=',
  lt: '<',
  lte: '<=',
  eq: '==',
  neq: '!=',
};

/** What the form's fields show of a condition's rule; `null` where a field cannot show it. */
export type ConditionRule = {
  /** A single threshold step's comparison; null for anomaly, forecast, compound and share steps. */
  threshold: MonitorThreshold | null;
  cadenceSeconds: number | null;
  /** The document's own window, when no query sets a window of its own. */
  windowSeconds: number | null;
};

export function conditionRuleOf(doc: ConditionMonitorDocument): ConditionRule {
  const ownWindows = doc.queries.some((query) => typeof query.window === 'string' && query.window);
  return {
    // Each new row alerts on every batch of new rows: its trigger (`> 0`) is fixed by the server.
    threshold: doc.mode === 'each_new_row' ? null : chartThresholdFor(doc),
    cadenceSeconds: conditionDurationSeconds(conditionCadence(doc)),
    windowSeconds:
      !ownWindows && typeof doc.window === 'string' ? conditionDurationSeconds(doc.window) : null,
  };
}

/**
 * The document with the form's rule written in. A field the document cannot take (no threshold
 * step, windows set per query) is ignored, and an unchanged rule returns the same document.
 */
export function withConditionRule(
  doc: ConditionMonitorDocument,
  rule: ConditionRule
): ConditionMonitorDocument {
  const current = conditionRuleOf(doc);
  let next = doc;
  if (
    rule.threshold &&
    current.threshold &&
    isThresholdDetect(doc.detect) &&
    (rule.threshold.comparator !== current.threshold.comparator ||
      rule.threshold.value !== current.threshold.value)
  ) {
    next = {
      ...next,
      detect: {
        ...doc.detect,
        op: THRESHOLD_TO_CONDITION[rule.threshold.comparator],
        value: rule.threshold.value,
      },
    };
  }
  if (
    rule.cadenceSeconds !== null &&
    current.cadenceSeconds !== null &&
    rule.cadenceSeconds !== current.cadenceSeconds
  ) {
    next = { ...next, cadence: conditionDuration(rule.cadenceSeconds) };
  }
  if (
    rule.windowSeconds !== null &&
    current.windowSeconds !== null &&
    rule.windowSeconds !== current.windowSeconds
  ) {
    next = { ...next, window: conditionDuration(rule.windowSeconds) };
  }
  return next;
}
