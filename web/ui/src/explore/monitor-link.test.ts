import { describe, expect, it } from 'vitest';
import type { Monitor } from '../monitors/models';
import { parseExploreDocument, readExploreLink } from '../telemetry/explore-document';
import { monitorExploreHref } from './monitor-link';
import {
  BACKUP_FRESHNESS,
  ERROR_PERCENT_BY_ROUTE,
  HEARTBEAT,
  ROUTES_OVER_ERROR_SHARE,
  SLO_BURN,
  conditionMonitor,
} from './test/conditionFixtures';

const NOW = Date.parse('2026-12-08T12:00:00Z');
const window = { from: NOW - 3_600_000, to: NOW };

function template(more: Partial<Monitor> = {}): Monitor {
  return {
    ...conditionMonitor(ERROR_PERCENT_BY_ROUTE),
    sourceType: 'template',
    sourceConfig: { template_id: 'tool_error_rate' },
    ...more,
  } as Monitor;
}

/** The document Explore reads from a link, as it would open it. */
function openedDocument(href: string | null) {
  expect(href).toMatch(/^\/explore\?q=/);
  const link = readExploreLink(new URL(href ?? '', 'https://x').searchParams);
  expect(link.problem).toBeUndefined();
  return parseExploreDocument(link.text);
}

describe('Open in Explore', () => {
  it('opens the rule as a time series stepped by its window, returning what it compares', () => {
    const document = openedDocument(
      monitorExploreHref(conditionMonitor(ERROR_PERCENT_BY_ROUTE), window, 'https://x')
    );
    expect(document).toEqual({
      version: 'struct-condition/1',
      kind: 'query',
      result: 'time_series',
      range: { start: '2026-12-08T11:00:00.000Z', end: '2026-12-08T12:00:00.000Z' },
      step: '15m',
      queries: ERROR_PERCENT_BY_ROUTE.queries,
      formulas: ERROR_PERCENT_BY_ROUTE.formulas,
      output: 'F1',
    });
  });

  it('takes a window every query sets as the step, and drops it from the queries', () => {
    const queries = HEARTBEAT.queries.map((query) => ({ ...query, window: '10m' }));
    const document = openedDocument(
      monitorExploreHref(
        conditionMonitor({ ...HEARTBEAT, window: undefined, queries }),
        window,
        'https://x'
      )
    );
    expect(document).toMatchObject({ step: '10m', output: 'A' });
    expect(document?.queries).toEqual(HEARTBEAT.queries);
  });

  it('has no link when no Explore query computes the rule’s values', () => {
    // A multi-window SLO: its 5-minute and 1-hour burn rates read different windows.
    expect(monitorExploreHref(conditionMonitor(SLO_BURN), window, 'https://x')).toBeNull();
    // A shift that is not a whole number of windows would not line up with the steps.
    const shifted = {
      ...HEARTBEAT,
      queries: [{ ...HEARTBEAT.queries[0], shift: '15m' }],
    };
    expect(monitorExploreHref(conditionMonitor(shifted), window, 'https://x')).toBeNull();
  });

  it('has no link where Explore would show what the rule reads, not what it compares', () => {
    const link = (doc: Parameters<typeof conditionMonitor>[0]) =>
      monitorExploreHref(conditionMonitor(doc), window, 'https://x');
    const forecast = {
      kind: 'forecast' as const,
      on: 'A',
      method: 'linear' as const,
      horizon: '1h',
      op: '<' as const,
      value: 1,
    };
    // A share of groups compares how many routes are past 5%, not each route's percentage.
    expect(link(ROUTES_OVER_ERROR_SHARE)).toBeNull();
    // A forecast compares a projection, alone or as one step of `any`.
    expect(link({ ...HEARTBEAT, detect: forecast })).toBeNull();
    expect(
      link({
        ...HEARTBEAT,
        detect: {
          kind: 'any',
          conditions: [{ kind: 'threshold', on: 'A', op: '<', value: 1 }, forecast],
        },
      })
    ).toBeNull();
    // `now() - A` is read at each check's time, but at the request's time for every bucket.
    expect(link({ ...BACKUP_FRESHNESS, version: 'struct-condition/1' })).toBeNull();
    // Each new row counts rows as they arrive, after a cursor, not by their time.
    expect(link({ ...HEARTBEAT, mode: 'each_new_row' })).toBeNull();
    // The same rule over its window, aggregated, still links.
    expect(link({ ...HEARTBEAT, mode: 'aggregate' })).not.toBeNull();
  });

  it('has no link for a template monitor, which has no StructQL rule', () => {
    expect(monitorExploreHref(template(), window, 'https://x')).toBeNull();
  });
});
