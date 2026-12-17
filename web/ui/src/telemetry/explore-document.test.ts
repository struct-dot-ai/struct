import { expect, it } from 'vitest';
import {
  addFilterClause,
  canUseBuilder,
  canZoomLogsDraft,
  durationClause,
  durationDocument,
  effectiveWindow,
  facetClause,
  facetsDocument,
  printDocument,
  readExploreLink,
  starterLogs,
  starterTraces,
  switchTracesMode,
  timeRangeFromSelection,
  tracesMode,
  withRawCursor,
  writeExploreLink,
} from './explore-document';

const window = {
  start: '2026-11-28T10:00:00.654322Z',
  end: '2026-11-28T11:00:00.654322Z',
  span: 3_600_000_000n,
};

it('maps Log volume selections to the shown bounds without losing microseconds', () => {
  const expected = {
    start: '2026-11-28T10:15:00.654322Z',
    end: '2026-11-28T10:45:00.654322Z',
  };
  expect(timeRangeFromSelection(window, 0.25, 0.75)).toEqual(expected);
  expect(timeRangeFromSelection(window, 0.75, 0.25)).toEqual(expected);
  expect(timeRangeFromSelection(window, -2, 2)).toEqual({
    start: window.start,
    end: window.end,
  });
  expect(timeRangeFromSelection(window, 0.5, 0.5)).toBeNull();
  expect(timeRangeFromSelection(window, 1, 2)).toBeNull();
  expect(timeRangeFromSelection(window, Number.NaN, 0.25)).toBeNull();
});

it('normalizes a selected fixed range to UTC across the epoch and rejects an empty range', () => {
  const authored = effectiveWindow(
    {
      start: '1969-12-31T18:59:59.999997-05:00',
      end: '1969-12-31T19:00:00.000001-05:00',
    },
    null
  );
  expect(authored).not.toBeNull();
  if (!authored) {
    return;
  }
  expect(timeRangeFromSelection(authored, 0, 0.5)).toEqual({
    start: '1969-12-31T23:59:59.999997Z',
    end: '1969-12-31T23:59:59.999999Z',
  });
  expect(timeRangeFromSelection(authored, 0, 0.1)).toBeNull();
});

it('requires a compatible raw Logs draft with valid authored range and row options to zoom', () => {
  const logs = starterLogs();
  expect(canZoomLogsDraft(logs)).toBe(true);
  expect(canZoomLogsDraft(starterTraces())).toBe(false);
  expect(canZoomLogsDraft(starterLogs({ last: '6w' }))).toBe(false);
  expect(canZoomLogsDraft(starterLogs({ last: '367d' }))).toBe(false);
  expect(canZoomLogsDraft(starterLogs({ start: window.end, end: window.start }))).toBe(false);
  expect(canZoomLogsDraft({ ...logs, queries: [{ ...logs.queries[0], limit: 0 }] })).toBe(false);
});

it('ANDs a clause onto the reader filter, wrapping it only when a top-level OR would bind looser', () => {
  expect(addFilterClause('', "kind = 'server'")).toBe("kind = 'server'");
  expect(addFilterClause('  ', "kind = 'server'")).toBe("kind = 'server'");
  expect(addFilterClause("status = 'error'", "kind = 'server'")).toBe(
    "status = 'error' AND kind = 'server'"
  );
  expect(addFilterClause("status = 'error' OR kind = 'client'", 'duration >= 1')).toBe(
    "(status = 'error' OR kind = 'client') AND duration >= 1"
  );
  expect(addFilterClause('a = 1 or b = 2', 'c = 3')).toBe('(a = 1 or b = 2) AND c = 3');
  expect(addFilterClause('a = 1 || b = 2', 'c = 3')).toBe('(a = 1 || b = 2) AND c = 3');
  expect(addFilterClause('(a = 1 OR b = 2) AND c = 3', 'd = 4')).toBe(
    '(a = 1 OR b = 2) AND c = 3 AND d = 4'
  );
  expect(addFilterClause("span.name = 'read OR write'", 'd = 4')).toBe(
    "span.name = 'read OR write' AND d = 4"
  );
  expect(addFilterClause("span.name = 'it\\'s OR' AND order_id EXISTS", 'd = 4')).toBe(
    "span.name = 'it\\'s OR' AND order_id EXISTS AND d = 4"
  );
});

it('quotes facet values and writes brushed duration bounds exactly', () => {
  expect(facetClause('http.route', "/o'k\\x")).toBe("http.route = '/o\\'k\\\\x'");
  expect(facetClause('status', 'error', true)).toBe("status != 'error'");
  expect(facetClause('timestamp', '2026-11-28T10:00:00.654322Z')).toBe(
    'timestamp = 1795860000.654322'
  );
  expect(facetClause('timestamp', '2026-11-28T10:00:00Z', true)).toBe('timestamp != 1795860000');
  expect(facetClause('timestamp', '1970-01-01T00:00:00.000000001Z')).toBe(
    'timestamp = 0.000000001'
  );
  expect(facetClause('timestamp', '2026-11-28 10:00:00')).toBeNull();
  expect(facetClause('attributes.timestamp', '2026-11-28T10:00:00Z')).toBe(
    "attributes.timestamp = '2026-11-28T10:00:00Z'"
  );
  expect(facetClause('proto.user_objects[].name', 'a')).toBe("proto.user_objects[].name = 'a'");
  expect(facetClause('k8s.pod/name-1', 'a', true)).toBe("k8s.pod/name-1 != 'a'");
  for (const field of [
    'attributes.feature flag',
    'attributes.a=b',
    '1st',
    'attributes.',
    'not',
    'Exists',
    'true',
  ]) {
    expect(facetClause(field, 'enabled')).toBeNull();
    expect(facetClause(field, 'enabled', true)).toBeNull();
  }
  expect(durationClause(5, 5, true)).toBe('duration >= 5 AND duration <= 5');
  expect(durationClause(1.25, 2.5, false)).toBe('duration >= 1.25 AND duration < 2.5');
  expect(durationClause(0.0000015, 120, true)).toBe('duration >= 0.0000015 AND duration <= 120');
});

it('builds the facet and duration reads over the run window with the run filter, and none without one', () => {
  expect(facetsDocument("status = 'error'", window, ['kind', 'db.system'])).toEqual({
    version: 'struct-condition/1',
    kind: 'query',
    result: 'fields',
    range: { start: window.start, end: window.end },
    queries: [
      {
        name: 'spans',
        signal: 'traces',
        filter: "status = 'error'",
        select: ['kind', 'db.system'],
        limit: 10,
      },
    ],
  });
  expect(durationDocument(undefined, window)).toEqual({
    version: 'struct-condition/1',
    kind: 'query',
    result: 'distribution',
    field: 'duration',
    scale: 'log',
    range: { start: window.start, end: window.end },
    queries: [{ name: 'spans', signal: 'traces' }],
  });
});

it('writes a link with only q and ignores old companion flags beside a separate window', () => {
  const params = writeExploreLink(starterTraces());
  expect([...params.keys()]).toEqual(['q']);
  params.set('facets', '1');
  params.set('volume', '1');
  params.set('range', '4h');
  expect(readExploreLink(params)).toEqual({
    text: printDocument({ ...starterTraces(), range: { last: '4h' } }),
  });
});

it('edits Traces mode as a trace_summary draft of filter and limit only, and pages it by cursor', () => {
  const traces = starterTraces();
  expect(traces).toEqual({
    version: 'struct-condition/1',
    kind: 'query',
    range: { last: '1h' },
    result: 'trace_summary',
    queries: [{ name: 'spans', signal: 'traces', limit: 100 }],
  });
  expect(canUseBuilder(traces)).toBe(true);
  expect(tracesMode(traces)).toBe('traces');
  expect(
    canUseBuilder({ ...traces, queries: [{ ...traces.queries[0], select: ['span.name'] }] })
  ).toBe(false);
  expect(canUseBuilder({ ...traces, queries: [{ ...traces.queries[0], signal: 'logs' }] })).toBe(
    false
  );
  expect(withRawCursor(traces, 'c1')).toEqual({
    ...traces,
    queries: [{ ...traces.queries[0], cursor: 'c1' }],
  });
  const spans = switchTracesMode(
    { ...traces, queries: [{ ...traces.queries[0], filter: "status = 'error'", limit: 5 }] },
    'spans'
  );
  expect(tracesMode(spans)).toBe('spans');
  expect(spans.queries[0]).toMatchObject({ filter: "status = 'error'", limit: 5 });
  expect(switchTracesMode(spans, 'traces')).toEqual({
    ...traces,
    queries: [{ ...traces.queries[0], filter: "status = 'error'", limit: 5 }],
  });
});

it('counts traces on the facet and duration companions only when asked', () => {
  expect(facetsDocument(undefined, window, ['kind'], true)).toMatchObject({ count: 'traces' });
  expect(facetsDocument(undefined, window, ['kind'])).not.toHaveProperty('count');
  expect(durationDocument("kind = 'server'", window, true)).toMatchObject({
    count: 'traces',
    field: 'duration',
  });
  expect(durationDocument(undefined, window)).not.toHaveProperty('count');
});
