import { describe, expect, it, vi } from 'vitest';
import {
  canUseBuilder,
  changeResult,
  starterLogs,
  templateDeclaration,
  volumeDocument,
  type ExploreWindow,
} from '../../telemetry/explore-document';
import { ExploreHeld } from '../../telemetry/explore-results';
import {
  namesKey,
  readComparison,
  renameKey,
  topLevelClauses,
  withoutClause,
  withoutClauses,
} from './filter-clauses';
import {
  facetedRun,
  facetFieldsFull,
  facetFilter,
  isPicked,
  logFacetsDocument,
  shareText,
} from './log-facets';
import {
  groupValues,
  keptPattern,
  patternClause,
  patternsDocument,
  readPatterns,
  withoutPattern,
  withPattern,
} from './log-patterns';
import { observeLogRead } from './log-read-telemetry';
import { tailDocument } from './logs-documents';
import { logger } from '../test/source';

const window: ExploreWindow = {
  start: '2026-11-28T10:00:00.000001Z',
  end: '2026-11-28T11:00:00.000001Z',
  span: 3_600_000_000n,
};
const withFilter = (filter?: string) => {
  const starter = starterLogs();
  return { ...starter, queries: [{ ...starter.queries[0], filter }] } as typeof starter;
};

describe('topLevelClauses', () => {
  it('splits on AND outside quotes and brackets, and refuses a top-level OR or unbalanced text', () => {
    expect(topLevelClauses('')).toEqual([]);
    expect(topLevelClauses("a = 'x AND y' and (b = 1 OR c = 2) && d = 3")).toEqual([
      "a = 'x AND y'",
      '(b = 1 OR c = 2)',
      'd = 3',
    ]);
    expect(topLevelClauses("brand = 'x' AND x.and = 1")).toEqual(["brand = 'x'", 'x.and = 1']);
    expect(topLevelClauses('a = 1 OR b = 2')).toBeNull();
    expect(topLevelClauses("a = 'unclosed")).toBeNull();
    expect(topLevelClauses('(a = 1')).toBeNull();
    expect(topLevelClauses('a = 1 AND')).toBeNull();
    expect(withoutClause("(a = 1 OR b = 2) AND k = 'v'", "k = 'v'")).toBe('(a = 1 OR b = 2)');
    expect(withoutClause("k = 'v'", "k = 'w'")).toBeNull();
  });
});

describe('log facets', () => {
  it('reads the run’s filter, its pattern field and eight values of each field over its window', () => {
    const run = {
      ...withFilter("severity_text = 'ERROR'"),
      derived: [templateDeclaration] as [typeof templateDeclaration],
    };
    expect(logFacetsDocument(run, window, ['severity_text', 'user.id'])).toEqual({
      version: 'struct-condition/1',
      kind: 'query',
      result: 'fields',
      range: { start: window.start, end: window.end },
      derived: [templateDeclaration],
      queries: [
        {
          name: 'logs',
          signal: 'logs',
          filter: "severity_text = 'ERROR'",
          select: ['severity_text', 'user.id'],
          limit: 8,
        },
      ],
    });
    expect(facetedRun(starterLogs())).not.toBeNull();
    expect(facetedRun(changeResult(starterLogs(), 'time_series'))).toBeNull();
  });

  it('adds a value, takes a picked one out again, and excludes in place of a pick', () => {
    expect(facetFilter('', 'severity_text', 'ERROR', false)).toBe("severity_text = 'ERROR'");
    expect(facetFilter("body = 'x' OR body = 'y'", 'k8s.pod.name', 'p-1', false)).toBe(
      "(body = 'x' OR body = 'y') AND k8s.pod.name = 'p-1'"
    );
    expect(facetFilter("a = 1 AND severity_text = 'ERROR'", 'severity_text', 'ERROR', false)).toBe(
      'a = 1'
    );
    expect(facetFilter("severity_text = 'ERROR'", 'severity_text', 'ERROR', true)).toBe(
      "severity_text != 'ERROR'"
    );
    expect(facetFilter('a = 1', 'http.route', '/v1', true)).toBe("a = 1 AND http.route != '/v1'");
    // The service picker's clause is a pick of that service.
    const picked = "service.name = 'checkout' AND (a = 1)";
    expect(isPicked(picked, 'service.name', 'checkout')).toBe(true);
    expect(facetFilter(picked, 'service.name', 'checkout', false)).toBe('a = 1');
    expect(facetFilter(picked, 'severity_text', 'WARN', false)).toBe(
      "service.name = 'checkout' AND (a = 1 AND severity_text = 'WARN')"
    );
    expect(isPicked("a = 1 OR severity_text = 'ERROR'", 'severity_text', 'ERROR')).toBe(false);
    expect(facetFilter('', 'attributes.feature flag', 'on', false)).toBeNull();
    // At 100 fields (5 starting, 95 added) Add a field is full; one fewer and it isn't.
    expect(facetFieldsFull(Array.from({ length: 100 }, (_, i) => `f${i}`))).toBe(true);
    expect(facetFieldsFull(Array.from({ length: 99 }, (_, i) => `f${i}`))).toBe(false);
    expect([shareText(0.004), shareText(0.42), shareText(1)]).toEqual(['<1%', '42%', '100%']);
  });
});

describe('typed clauses', () => {
  it('reads a comparison however it was typed, and leaves other clauses alone', () => {
    const error = { key: 'severity_text', op: '=', value: 'ERROR', number: false };
    expect(readComparison("severity_text='ERROR'")).toEqual(error);
    expect(readComparison('severity_text = "ERROR"')).toEqual(error);
    expect(readComparison("severity_text == 'ERROR'")).toEqual(error);
    expect(readComparison("( severity_text = 'ERROR' )")).toEqual(error);
    expect(readComparison(String.raw`body != 'it\'s'`)).toEqual({
      key: 'body',
      op: '!=',
      value: "it's",
      number: false,
    });
    expect(readComparison('severity_number = 17')).toEqual({
      key: 'severity_number',
      op: '=',
      value: '17',
      number: true,
    });
    expect(readComparison("(a = 'x') OR (a = 'y')")).toBeNull();
    expect(readComparison("severity_text LIKE 'ERR%'")).toBeNull();
    expect(withoutClauses('a = 1 and b = 2 && c = 3', (clause) => clause === 'b = 2')).toBe(
      'a = 1 AND c = 3'
    );
    expect(withoutClauses('a = 1', (clause) => clause === 'b = 2')).toBeNull();
  });

  it('takes out or leaves out a value typed in any ordinary form, and keeps OR branches', () => {
    for (const typed of [
      "severity_text='ERROR'",
      'severity_text = "ERROR"',
      "severity_text == 'ERROR'",
    ]) {
      const filter = `http.route = '/v1' AND ${typed}`;
      expect(isPicked(filter, 'severity_text', 'ERROR')).toBe(true);
      expect(facetFilter(filter, 'severity_text', 'ERROR', false)).toBe("http.route = '/v1'");
      expect(facetFilter(filter, 'severity_text', 'ERROR', true)).toBe(
        "http.route = '/v1' AND severity_text != 'ERROR'"
      );
    }
    const branches = "(severity_text = 'ERROR' OR body = 'x') AND a = 1";
    expect(isPicked(branches, 'severity_text', 'ERROR')).toBe(false);
    expect(facetFilter(branches, 'severity_text', 'ERROR', false)).toBe(
      `${branches} AND severity_text = 'ERROR'`
    );
  });

  it('tells a number from quoted text on an attribute, and not on a numeric standard field', () => {
    // On an attribute `= 17` compares numbers ("17.0" matches too) and `= '17'` text: two picks.
    const numeric = 'attributes.customer.id = 17';
    expect(isPicked(numeric, 'attributes.customer.id', '17')).toBe(false);
    expect(facetFilter(numeric, 'attributes.customer.id', '17', false)).toBe(
      "attributes.customer.id = 17 AND attributes.customer.id = '17'"
    );
    expect(isPicked('attributes.customer.id = "17"', 'attributes.customer.id', '17')).toBe(true);
    expect(
      facetFilter("a = 1 AND attributes.customer.id = '17'", 'attributes.customer.id', '17', false)
    ).toBe('a = 1');
    // Struct QL compares `severity_number` as a number however it is written.
    for (const typed of [
      'severity_number = 17',
      "severity_number = '17'",
      'severity_number == 17.0',
    ]) {
      expect(isPicked(typed, 'severity_number', '17')).toBe(true);
      expect(facetFilter(`a = 1 AND ${typed}`, 'severity_number', '17', false)).toBe('a = 1');
    }
    expect(isPicked('severity_number = 9', 'severity_number', '17')).toBe(false);
  });

  it('renames a whole key outside quotes only', () => {
    const text = "#template = 'a' AND body = '#template' AND attributes.#template = 'b'";
    expect(renameKey(text, '#template', 'attributes.#template')).toBe(
      "attributes.#template = 'a' AND body = '#template' AND attributes.#template = 'b'"
    );
    expect(namesKey("body = '#template'", '#template')).toBe(false);
    expect(namesKey("(#template = 'a')", '#template')).toBe(true);
  });

  it('renames the key only where Struct QL reads a field, never a bare value or searched text', () => {
    const rename = (text: string) => renameKey(text, '#template', 'attributes.#template');
    // Fields: a comparison's key, however it compares, and has()'s first argument.
    expect(rename("#template!='a' AND (#template LIKE 'b%') AND NOT #template EXISTS")).toBe(
      "attributes.#template!='a' AND (attributes.#template LIKE 'b%') AND NOT attributes.#template EXISTS"
    );
    expect(rename("#template not in ('a') AND has(#template, 'b') AND x = 1 #template = 'c'")).toBe(
      "attributes.#template not in ('a') AND has(attributes.#template, 'b') AND x = 1 attributes.#template = 'c'"
    );
    // Values and searched text: a comparison's bare value, a bare IN list or value, has()'s value.
    for (const text of [
      'tag = #template',
      'tag != #template',
      'tag IN (#template, other)',
      'tag NOT IN [#template]',
      'tag IN #template',
      'x BETWEEN #template AND y',
      'has(tag, #template)',
      '#template',
    ]) {
      expect(rename(text)).toBe(text);
      expect(namesKey(text, '#template')).toBe(false);
    }
    expect(rename('tag = #template AND #template = 1')).toBe(
      'tag = #template AND attributes.#template = 1'
    );
  });
});

describe('log patterns', () => {
  it('reads the 50 patterns with the most logs from one table of severity and template', () => {
    expect(patternsDocument(withFilter("service.name = 'checkout'"), window)).toEqual({
      version: 'struct-condition/1',
      kind: 'query',
      result: 'table',
      range: { start: window.start, end: window.end },
      derived: [templateDeclaration],
      queries: [
        {
          name: 'logs',
          signal: 'logs',
          filter: "service.name = 'checkout'",
          aggregation: 'count()',
          groupBy: ['severity_text', '#template'],
          order: [{ by: 'logs', direction: 'desc' }],
          limit: 50,
        },
      ],
    });
    expect(groupValues(String.raw`#template=a\=b \| c\\d|severity_text=ERROR`)).toEqual({
      '#template': String.raw`a=b | c\d`,
      severity_text: 'ERROR',
    });
    expect(
      readPatterns([
        { group: '#template=took <*> ms|severity_text=INFO', values: { logs: 12 } },
        { group: '#template=|severity_text=INFO', values: { logs: 3 } },
        { group: '#template=no level', values: { logs: 2 } },
        { group: '#template=gone|severity_text=WARN', values: { logs: null } },
      ])
    ).toEqual([
      { severity: 'INFO', template: 'took <*> ms', count: 12 },
      { severity: '', template: 'no level', count: 2 },
    ]);
  });

  it('keeps one pattern in the filter with its field declared, and clears it', () => {
    const pattern = { severity: 'ERROR', template: "user's <*> failed" };
    const clause = String.raw`(severity_text = 'ERROR' AND #template = 'user\'s <*> failed')`;
    expect(patternClause(pattern)).toBe(clause);
    // Struct QL returns no group for a blank severity; a pattern written with one keeps it anyway.
    expect(patternClause({ severity: '', template: 'x <*>' })).toBe(
      "(severity_text = '' AND #template = 'x <*>')"
    );

    const kept = withPattern(withFilter("service.name = 'checkout' AND (a = 1)"), pattern);
    expect(kept?.derived).toEqual([templateDeclaration]);
    expect(kept?.queries[0].filter).toBe(`service.name = 'checkout' AND (a = 1 AND ${clause})`);
    expect(kept && canUseBuilder(kept)).toBe(true);
    expect(keptPattern(kept ?? undefined)).toEqual(pattern);
    // Without the declaration `#template` would name an attribute, so nothing is kept.
    expect(keptPattern({ ...kept, derived: undefined })).toBeNull();

    const other = kept && withPattern(kept, { severity: '', template: 'y' });
    expect(other?.queries[0].filter).toBe(
      "service.name = 'checkout' AND (a = 1 AND (severity_text = '' AND #template = 'y'))"
    );
    expect(keptPattern(other ?? undefined)).toEqual({ severity: '', template: 'y' });
    const cleared = kept && withoutPattern(kept);
    expect(cleared?.queries[0].filter).toBe("service.name = 'checkout' AND (a = 1)");
    expect(cleared && 'derived' in cleared).toBe(false);
    // A version 0 draft becomes version 1, the first that takes `derived`.
    expect(withPattern({ ...withFilter(), version: 'struct-condition/0' }, pattern)?.version).toBe(
      'struct-condition/1'
    );
  });

  it('keeps an undeclared #template key a log attribute beside the declared pattern field', () => {
    const attribute = withFilter("#template = 'purchase'");
    expect(patternsDocument(attribute, window).queries).toMatchObject([
      { filter: "attributes.#template = 'purchase'" },
    ]);
    const kept = withPattern(attribute, { severity: 'INFO', template: 'paid <*>' });
    expect(kept?.queries[0].filter).toBe(
      "attributes.#template = 'purchase' AND (severity_text = 'INFO' AND #template = 'paid <*>')"
    );
    // Clearing keeps the attribute clause, and the declaration goes with the pattern's clause.
    const cleared = kept && withoutPattern(kept);
    expect(cleared?.queries[0].filter).toBe("attributes.#template = 'purchase'");
    expect(cleared && 'derived' in cleared).toBe(false);
  });

  it('leaves a bare #template value as text beside the attribute it qualifies', () => {
    const own = "tag = #template AND tag IN (#template, x) AND attributes.#template = 'purchase'";
    const draft = withFilter(
      "tag = #template AND tag IN (#template, x) AND #template = 'purchase'"
    );
    expect(patternsDocument(draft, window).queries).toMatchObject([{ filter: own }]);
    const kept = withPattern(draft, { severity: 'INFO', template: 'paid <*>' });
    expect(kept?.queries[0].filter).toBe(
      `${own} AND (severity_text = 'INFO' AND #template = 'paid <*>')`
    );
    const cleared = kept && withoutPattern(kept);
    expect(cleared?.queries[0].filter).toBe(own);
    expect(cleared && 'derived' in cleared).toBe(false);
  });

  it('carries a kept pattern into live tail reads, and drops it once cleared', () => {
    const kept = withPattern(withFilter('a = 1'), { severity: 'INFO', template: 'paid <*>' });
    const tail =
      kept &&
      tailDocument(kept, Date.parse('2026-11-28T10:59:00Z'), Date.parse('2026-11-28T11:00:00Z'));
    expect(tail).toMatchObject({ derived: [templateDeclaration] });
    expect(tail?.queries).toMatchObject([
      { filter: "a = 1 AND (severity_text = 'INFO' AND #template = 'paid <*>')" },
    ]);
    const cleared = kept && tailDocument(withoutPattern(kept), 0, 60_000);
    expect(cleared && 'derived' in cleared).toBe(false);
    expect(cleared?.queries).toMatchObject([{ filter: 'a = 1' }]);
  });

  it('sends one outcome event per companion read, without log content', async () => {
    const track = vi.spyOn(logger, 'trackEvent').mockImplementation(() => undefined);
    const signal = new AbortController().signal;
    await observeLogRead('facets', signal, () => Promise.resolve('rows'));
    await expect(
      observeLogRead('patterns', signal, () => Promise.reject(new Error('refused')))
    ).rejects.toThrow('refused');
    // A read the page held for an earlier refusal sent nothing: it is cancelled, not a failure.
    const held = new ExploreHeld({ messages: ['Query budget used'], retryIn: 3, held: true });
    await expect(observeLogRead('facets', signal, () => Promise.reject(held))).rejects.toBe(held);
    expect(track.mock.calls).toEqual([
      [
        'explore.log_read_outcome',
        { read: 'facets', outcome: 'success', durationMs: expect.any(Number) },
      ],
      [
        'explore.log_read_outcome',
        { read: 'patterns', outcome: 'failure', durationMs: expect.any(Number) },
      ],
      [
        'explore.log_read_outcome',
        { read: 'facets', outcome: 'cancelled', durationMs: expect.any(Number) },
      ],
    ]);
    track.mockRestore();
  });

  it('lets the builder keep only the pattern declaration, on logs, through a result change and the volume', () => {
    const kept = withPattern(withFilter(), { severity: 'INFO', template: 't' });
    expect(kept && canUseBuilder(changeResult(kept, 'time_series'))).toBe(true);
    expect(kept && changeResult(kept, 'time_series').derived).toEqual([templateDeclaration]);
    expect(
      canUseBuilder({ ...starterLogs(), derived: [{ ...templateDeclaration, field: 'x' }] })
    ).toBe(false);
    expect(volumeDocument('a = 1', window, [templateDeclaration]).derived).toEqual([
      templateDeclaration,
    ]);
    expect('derived' in volumeDocument('a = 1', window)).toBe(false);
  });
});
