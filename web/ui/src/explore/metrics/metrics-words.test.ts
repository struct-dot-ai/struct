import { describe, expect, it } from 'vitest';
import type { MetricsModel } from '../../telemetry/explore-metrics';
import {
  chartName,
  formulaWords,
  outputWord,
  shownExpression,
  writtenExpression,
} from './metrics-words';

const requests = { metric: 'http.server.requests', time: 'rate', space: 'sum' } as const;
const errors = { metric: 'http.server.errors', time: 'rate', space: 'sum' } as const;

function model(patch: Partial<MetricsModel> = {}): MetricsModel {
  return {
    version: 'struct-condition/1',
    range: { last: '1h' },
    step: '1m',
    result: 'time_series',
    queries: [
      { name: 'A', metric: errors },
      { name: 'B', metric: requests },
    ],
    formulas: [{ name: 'F1', expression: 'A / B * 100', unit: '%' }],
    ...patch,
  };
}

describe('formula words', () => {
  it('names each query by its metric and reads typed metric names back to the letters', () => {
    const words = formulaWords(model());
    expect(shownExpression(words, 'A / B * 100')).toBe(
      'http.server.errors / http.server.requests * 100'
    );
    expect(writtenExpression(words, '(http.server.errors / http.server.requests) * 100')).toBe(
      '(A / B) * 100'
    );
    // A letter typed for a query is already the document's name, and a function call is left alone.
    expect(writtenExpression(words, 'A + abs(http.server.requests)')).toBe('A + abs(B)');
  });

  it('keeps letters where two queries read the same metric or one has none yet', () => {
    const same = formulaWords(
      model({
        queries: [
          { name: 'A', metric: requests },
          { name: 'B', metric: { ...requests, space: 'avg' } },
          { name: 'C' },
        ],
      })
    );
    expect([...same.values()]).toEqual(['A', 'B', 'C']);
    expect(writtenExpression(same, 'A - B')).toBe('A - B');
  });

  it('names a comparison copy by its query’s metric and the copy’s suffix, longest match first', () => {
    const compared = model({
      queries: [{ name: 'A', metric: requests }],
      compare: '1d',
      formulas: [],
    });
    const words = formulaWords(compared);
    expect(words.get('A_1d')).toBe('http.server.requests_1d');
    expect(writtenExpression(words, 'http.server.requests / http.server.requests_1d')).toBe(
      'A / A_1d'
    );
    expect(shownExpression(words, 'A / A_1d')).toBe(
      'http.server.requests / http.server.requests_1d'
    );
  });

  it('keeps a copy’s own name when its alias is a name the document already uses', () => {
    const cpu = { metric: 'cpu', time: 'avg', space: 'avg' } as const;
    const named = model({
      queries: [{ name: 'A', metric: cpu }],
      compare: '1d',
      formulas: [
        { name: 'cpu_1d', expression: 'A * 2', unit: '1' },
        { name: 'F2', expression: 'cpu_1d + A_1d', unit: '1' },
      ],
    });
    const words = formulaWords(named);
    expect(words.get('A_1d')).toBe('A_1d');
    const shown = shownExpression(words, 'cpu_1d + A_1d');
    expect(shown).toBe('cpu_1d + A_1d');
    // Reading the shown text back (as an edit of its spaces does) keeps both operands apart.
    expect(writtenExpression(words, shown.replace(/ /g, ''))).toBe('cpu_1d+A_1d');
  });

  it('keeps the letter of a metric name a formula cannot hold', () => {
    const odd = formulaWords(
      model({ queries: [{ name: 'A', metric: { ...requests, metric: 'queue-depth' } }] })
    );
    expect(odd.get('A')).toBe('A');
  });

  it('calls one formula "Formula" and names the chart by what it shows and groups by', () => {
    const one = model();
    expect(outputWord(one, formulaWords(one), 'F1')).toBe('Formula');
    expect(outputWord(one, formulaWords(one), 'B')).toBe('http.server.requests');
    expect(
      chartName(
        model({
          queries: [{ name: 'A', metric: requests, groupBy: ['service.name'] }],
          formulas: [],
        })
      )
    ).toBe('rate sum http.server.requests by service.name');
    expect(chartName(model({ output: ['A', 'B'] }))).toBe(
      'http.server.errors and http.server.requests'
    );
  });

  it('names the groups of what is shown, not of the first query', () => {
    const apart = model({
      queries: [
        { name: 'A', metric: errors, groupBy: ['host.name'] },
        { name: 'B', metric: requests, groupBy: ['service.name', 'http.route'] },
      ],
      formulas: [{ name: 'F1', expression: 'B * 2', unit: '1' }],
    });
    expect(chartName({ ...apart, output: ['B'] })).toBe(
      'rate sum http.server.requests by service.name, http.route'
    );
    // A formula groups as its grouped operand does.
    expect(chartName({ ...apart, output: ['F1'] })).toBe('Formula by service.name, http.route');
    expect(chartName({ ...apart, output: ['A'] })).toBe('rate sum http.server.errors by host.name');
    // A shown comparison copy groups as its query.
    expect(chartName({ ...apart, compare: '1d', output: ['B_1d'] })).toBe(
      'Metrics by service.name, http.route'
    );
  });
});
