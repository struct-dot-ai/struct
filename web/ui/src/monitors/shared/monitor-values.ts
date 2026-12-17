import type { Monitor, MonitorThreshold } from '../models';
import {
  chartThresholdFor,
  detectTargets,
  isShareOfGroups,
  readConditionSource,
} from '../condition/conditionDocument';
import { formatFiringShare, formatFiringValue, unitOf } from '../condition/describeCondition';

/**
 * Values in the unit of what the rule compares, when it compares one thing, rounded for reading
 * (`19.5402298850575` → `19.54%`); a share of groups reads as a share.
 */
export function monitorValueFormatter(
  monitor: Pick<Monitor, 'sourceType' | 'sourceConfig'>,
  /** The unit the server gave the values (a timeseries' `unitLabel`), for a rule without one. */
  fallbackUnit: string | null = null
): (value: number) => string {
  const condition = readConditionSource(monitor);
  if (condition?.status !== 'ok') {
    return (value) => formatFiringValue(value, fallbackUnit);
  }
  const doc = condition.config.condition;
  if (isShareOfGroups(doc.detect)) {
    return (value) => formatFiringShare(value);
  }
  const targets = [...new Set(detectTargets(doc.detect))];
  const unit = (targets.length === 1 ? unitOf(doc, targets[0]) : null) ?? fallbackUnit;
  return (value) => formatFiringValue(value, unit);
}

/**
 * The one limit a chart can draw: the template's threshold, or a condition's single threshold.
 * A rule with no single line (`all`/`any`, a share of groups, anomaly, forecast) has none.
 */
export function monitorLimit(
  monitor: Pick<Monitor, 'sourceType' | 'sourceConfig' | 'threshold'>
): MonitorThreshold | null {
  const condition = readConditionSource(monitor);
  if (!condition) {
    return monitor.threshold ?? null;
  }
  return condition.status === 'ok' ? chartThresholdFor(condition.config.condition) : null;
}
