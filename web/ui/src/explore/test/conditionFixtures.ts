/** Sample condition monitors in the shapes of the condition language's examples, for tests. */

import type { ConditionMonitorDocument } from '../../monitors/condition/conditionDocument';
import type { Monitor } from '../../monitors/models';

/** 5xx share per route over 15 minutes, ignoring routes under 100 requests. */
export const ERROR_PERCENT_BY_ROUTE: ConditionMonitorDocument = {
  version: 'struct-condition/1',
  kind: 'monitor',
  queries: [
    {
      name: 'A',
      signal: 'traces',
      filter: "service.name = 'checkout' AND kind = 'server' AND http.response.status_code >= 500",
      aggregation: 'count()',
      groupBy: ['http.route'],
    },
    {
      name: 'B',
      signal: 'traces',
      filter: "service.name = 'checkout' AND kind = 'server'",
      aggregation: 'count()',
      groupBy: ['http.route'],
      having: 'count() >= 100',
    },
  ],
  formulas: [{ name: 'F1', expression: 'A / B * 100', unit: '%' }],
  window: '15m',
  cadence: '5m',
  detect: { kind: 'threshold', on: 'F1', op: '>', value: 5 },
};

/** The 5xx share as a share of groups: one alert when at least a quarter of routes are over 5%. */
export const ROUTES_OVER_ERROR_SHARE: ConditionMonitorDocument = {
  ...ERROR_PERCENT_BY_ROUTE,
  detect: { kind: 'threshold', on: 'F1', op: '>', value: 5, minShareOfGroups: 0.25 },
};

/** fast SLO burn on both the 5-minute and 1-hour windows (99.9% objective). */
export const SLO_BURN: ConditionMonitorDocument = {
  version: 'struct-condition/1',
  kind: 'monitor',
  queries: [
    {
      name: 'bad_5m',
      signal: 'traces',
      filter: "service.name = 'api' AND kind = 'server' AND status = 'error'",
      aggregation: 'count()',
      window: '5m',
    },
    {
      name: 'all_5m',
      signal: 'traces',
      filter: "service.name = 'api' AND kind = 'server'",
      aggregation: 'count()',
      window: '5m',
    },
    {
      name: 'bad_1h',
      signal: 'traces',
      filter: "service.name = 'api' AND kind = 'server' AND status = 'error'",
      aggregation: 'count()',
      window: '1h',
    },
    {
      name: 'all_1h',
      signal: 'traces',
      filter: "service.name = 'api' AND kind = 'server'",
      aggregation: 'count()',
      window: '1h',
    },
  ],
  formulas: [
    { name: 'burn_5m', expression: '(bad_5m / all_5m) / 0.001', unit: '1' },
    { name: 'burn_1h', expression: '(bad_1h / all_1h) / 0.001', unit: '1' },
  ],
  cadence: '1m',
  detect: {
    kind: 'all',
    conditions: [
      { kind: 'threshold', on: 'burn_5m', op: '>', value: 14.4 },
      { kind: 'threshold', on: 'burn_1h', op: '>', value: 14.4 },
    ],
  },
};

/** heartbeat, fewer than one log line in 10 minutes. */
export const HEARTBEAT: ConditionMonitorDocument = {
  version: 'struct-condition/1',
  kind: 'monitor',
  queries: [
    {
      name: 'A',
      signal: 'logs',
      filter: "service.name = 'billing-worker'",
      aggregation: 'count()',
    },
  ],
  window: '10m',
  cadence: '1m',
  detect: { kind: 'threshold', on: 'A', op: '<', value: 1 },
};

/** Freshness: the last successful backup is over 26 hours old, or there was none. */
export const BACKUP_FRESHNESS: ConditionMonitorDocument = {
  version: 'struct-condition/0',
  kind: 'monitor',
  queries: [
    {
      name: 'A',
      signal: 'logs',
      filter: "job.name = 'db-backup' AND outcome = 'success'",
      aggregation: 'max(timestamp)',
    },
    {
      name: 'C',
      signal: 'logs',
      filter: "job.name = 'db-backup' AND outcome = 'success'",
      aggregation: 'count()',
    },
  ],
  formulas: [{ name: 'F1', expression: 'now() - A', unit: 's' }],
  window: '7d',
  cadence: '5m',
  detect: {
    kind: 'any',
    conditions: [
      { kind: 'threshold', on: 'F1', op: '>', value: 93600 },
      { kind: 'threshold', on: 'C', op: '<', value: 1 },
    ],
  },
};

/**
 * A Monitor row as ``GET /monitors`` returns a condition monitor. The server's read-only
 * ``threshold`` copy is left out: the pages never read it for a condition.
 */
export function conditionMonitor(
  condition: unknown,
  overrides: Record<string, unknown> & { preset?: unknown } = {}
): Monitor {
  const { preset = null, ...fields } = overrides;
  return {
    id: 'cond-1',
    name: 'Checkout 5xx share by route',
    description: null,
    severity: 'critical',
    sourceType: 'condition',
    sourceConfig: { condition, preset },
    evaluationWindowSeconds: 900,
    cadenceSeconds: 300,
    forSeconds: 0,
    enabled: true,
    silencedUntil: null,
    currentState: 'firing',
    nextEvalAt: '2026-10-29T21:05:00Z',
    lastEvaluatedAt: '2026-10-29T21:00:00Z',
    labels: {},
    groupByKeys: ['http.route'],
    deliveryConfigs: [],
    noDataBehavior: 'ignore',
    noDataThresholdSeconds: 600,
    createdAt: '2026-10-29T20:00:00Z',
    updatedAt: '2026-10-29T20:00:00Z',
    ...fields,
  } as unknown as Monitor;
}
