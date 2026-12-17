import { describe, expect, it } from 'vitest';
import { combineFilter, starterLogs, type ExploreDocument } from '../../telemetry/explore-document';
import { readMetrics, starterMetrics, writeMetrics } from '../../telemetry/explore-metrics';
import {
  RECENT_RUN_MAX_CHARS,
  RECENT_RUNS_PER_TAB,
  mergeRuns,
  parseRecentRuns,
  withRun,
  type RecentRun,
} from './recent-runs';
import {
  autoName,
  freeName,
  overRange,
  querySummary,
  sameQuery,
  SAVED_NAME_MAX,
  withoutRange,
} from './saved-documents';

function logs(filter: string, range = { last: '1h' }): ExploreDocument {
  const starter = starterLogs(range);
  return { ...starter, queries: [{ ...starter.queries[0], filter }] };
}

function metric(
  name: string,
  range = { last: '1h' },
  groupBy?: string[],
  filter?: string
): ExploreDocument {
  const model = readMetrics(starterMetrics(range));
  if (!model) {
    throw new Error('starter');
  }
  return writeMetrics({
    ...model,
    queries: [{ name: 'A', metric: { metric: name, time: 'avg', space: 'avg' }, groupBy, filter }],
  });
}

describe('a saved query keeps the query, not the range', () => {
  it('drops the range, and opens over the range in view with the step that fits it', () => {
    const saved = withoutRange(metric('queue_depth', { last: '1h' }));
    expect(saved).not.toHaveProperty('range');
    const opened = overRange(saved, { last: '7d' });
    expect(opened.range).toEqual({ last: '7d' });
    expect(opened.step).toBe(metric('queue_depth', { last: '7d' }).step);
    expect(opened.step).not.toBe(saved.step);
  });

  it('counts a new range as no edit, and a changed filter, metric or group as one', () => {
    const saved = withoutRange(logs("service.name = 'checkout-api'"));
    expect(sameQuery(saved, logs("service.name = 'checkout-api'", { last: '30d' }))).toBe(true);
    expect(sameQuery(saved, logs("service.name = 'payments-worker'"))).toBe(false);
    expect(sameQuery(saved, null)).toBe(false);

    const series = withoutRange(metric('queue_depth', { last: '1h' }));
    expect(sameQuery(series, metric('queue_depth', { last: '7d' }))).toBe(true);
    expect(sameQuery(series, metric('queue_depth', { last: '7d' }, ['region']))).toBe(false);
  });

  it('ignores key order, as a document read back from the server may differ only in that', () => {
    const draft = logs('severity_number >= 17');
    const reordered = Object.fromEntries(Object.entries(withoutRange(draft)).reverse());
    expect(sameQuery(reordered, draft)).toBe(true);
  });
});

describe('names and summaries', () => {
  it('names a save by the service or metric it reads, or by its tab', () => {
    expect(autoName('logs', logs(combineFilter('checkout-api', 'severity_number >= 17')))).toBe(
      'checkout-api logs'
    );
    expect(autoName('logs', logs(''))).toBe('All logs');
    expect(autoName('metrics', metric('queue_depth', undefined, ['region']))).toBe(
      'queue_depth by region'
    );
    expect(autoName('metrics', starterMetrics())).toBe('Metrics query');
    expect(autoName('traces', { kind: 'query', queries: [] })).toBe('Traces query');
    expect(autoName('logs', null)).toBe('Logs query');
  });

  it('summarises a saved query without its range', () => {
    expect(
      querySummary(withoutRange(logs(combineFilter('checkout-api', "body CONTAINS 'x'"))))
    ).toBe("checkout-api · body CONTAINS 'x'");
    expect(querySummary(withoutRange(logs('')))).toBe('All services');
    expect(querySummary(withoutRange(metric('queue_depth', undefined, ['region'])))).toBe(
      'queue_depth · by region'
    );
    expect(querySummary({ kind: 'query', queries: [] })).toBe('StructQL');
  });

  it('numbers a name the list already holds, within the name limit', () => {
    expect(freeName(' Errors ', [])).toBe('Errors');
    expect(freeName('Errors', ['Errors', 'Errors 2'])).toBe('Errors 3');
    const long = 'x'.repeat(SAVED_NAME_MAX);
    expect(freeName(long, [long])).toBe(`${'x'.repeat(SAVED_NAME_MAX - 2)} 2`);
  });
});

describe('recent runs', () => {
  const at = (n: number, tab: RecentRun['tab'] = 'logs', filter = `f${n}`): RecentRun => ({
    tab,
    document: logs(filter),
    at: n,
  });

  it('puts a run first, moves a repeated query up, and keeps each tab’s newest twenty', () => {
    let runs: RecentRun[] = [];
    for (let n = 0; n < RECENT_RUNS_PER_TAB + 5; n += 1) {
      runs = withRun(runs, at(n));
    }
    runs = withRun(runs, at(100, 'traces', 'x'));
    expect(runs.filter((r) => r.tab === 'logs')).toHaveLength(RECENT_RUNS_PER_TAB);
    expect(runs[0].at).toBe(100);
    runs = withRun(runs, { ...at(200), document: logs('f10', { last: '7d' }) });
    expect(runs[0]).toMatchObject({ at: 200, tab: 'logs' });
    expect(runs[0].document).not.toHaveProperty('range');
    expect(runs.filter((r) => querySummary(r.document) === 'All services · f10')).toHaveLength(1);
  });

  it('moves a metrics query rerun over another range up, whatever step that range took', () => {
    const ran = (n: number, document: ExploreDocument): RecentRun => ({
      tab: 'metrics',
      document,
      at: n,
    });
    let runs = withRun([], ran(1, metric('queue_depth', { last: '1h' })));
    runs = withRun(runs, ran(2, metric('error_rate')));
    expect(metric('queue_depth', { last: '7d' }).step).not.toBe(runs[1].document.step);
    runs = withRun(runs, ran(3, metric('queue_depth', { last: '7d' })));
    expect(runs.map((r) => [r.at, querySummary(r.document)])).toEqual([
      [3, 'queue_depth'],
      [2, 'error_rate'],
    ]);
    // Another group or filter is another query.
    runs = withRun(runs, ran(4, metric('queue_depth', { last: '7d' }, ['region'])));
    runs = withRun(runs, ran(5, metric('queue_depth', { last: '7d' }, undefined, "region = 'eu'")));
    expect(runs.map((r) => r.at)).toEqual([5, 4, 3, 2]);
  });

  it('keeps apart two runs of a query that chose its own step', () => {
    const series = (step: string): RecentRun => ({
      tab: 'logs',
      document: {
        version: 'struct-condition/1',
        kind: 'query',
        result: 'time_series',
        step,
        queries: [{ name: 'A', signal: 'logs', aggregation: 'count()' }],
      },
      at: step === '1m' ? 1 : 2,
    });
    expect(withRun(withRun([], series('1m')), series('5m'))).toHaveLength(2);
  });

  it('puts the runs the browser would not store back among what it holds, newest first', () => {
    const stored = [at(5, 'logs', 'from-another-tab'), at(1, 'logs', 'f1')];
    expect(mergeRuns(stored, [at(3, 'logs', 'f1'), at(2)]).map((r) => r.at)).toEqual([5, 3, 2]);
    expect(mergeRuns([], [])).toEqual([]);
  });

  it('keeps no document past the size limit, and reads past entries that are not runs', () => {
    const huge = at(1, 'logs', 'x'.repeat(RECENT_RUN_MAX_CHARS));
    expect(withRun([], huge)).toEqual([]);
    expect(parseRecentRuns('not json')).toEqual([]);
    expect(
      parseRecentRuns(JSON.stringify([at(1), { tab: 'spans', document: {}, at: 1 }, 4]))
    ).toEqual([{ ...at(1) }]);
  });
});
