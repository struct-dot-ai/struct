import {
  builderSignal,
  canUseBuilder,
  chooseStep,
  isExploreRecord,
  type ExploreDocument,
  type ExploreWindow,
} from '../../telemetry/explore-document';

/**
 * The span list's fit and its text. A raw result
 * that doesn't fit the list shows in the raw table with the fields it returned.
 */
export {
  durationText,
  fitsSpanList,
  isErrorStatus,
  rowText,
  startParts,
  startText,
} from '../spans';

/**
 * The query a run's companions read (the count chart, facets, the duration histogram): a raw
 * spans or Traces-mode query the Traces tab can edit. A query only StructQL can show reads alone.
 */
export function companionQuery(document: ExploreDocument | undefined) {
  if (
    !document ||
    !canUseBuilder(document) ||
    (document.result !== 'raw' && document.result !== 'trace_summary') ||
    builderSignal(document) !== 'traces'
  ) {
    return null;
  }
  return document.queries[0];
}

/**
 * The trace count chart: one time series with the rows query's filter over the run's
 * window, at the step that fits the window in 120 buckets. In Traces mode it counts distinct
 * traces (`count_distinct(trace_id)`; a trace whose spans fall in two buckets counts in both), and
 * in Spans mode spans (`count()`).
 */
export function traceCountDocument(
  filter: string | undefined,
  window: ExploreWindow,
  countTraces: boolean
): ExploreDocument {
  return {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'time_series',
    step: chooseStep(window),
    range: { start: window.start, end: window.end },
    queries: [
      {
        name: 'spans',
        signal: 'traces',
        ...(filter ? { filter } : {}),
        aggregation: countTraces ? 'count_distinct(trace_id)' : 'count()',
      },
    ],
  };
}

/**
 * The query whose rows a document returns: its only query, or the one `output` names.
 */
export function returnedQuery(document: ExploreDocument | undefined): unknown {
  const queries = document?.queries;
  if (!Array.isArray(queries)) {
    return undefined;
  }
  if (queries.length === 1) {
    return queries[0];
  }
  const output =
    Array.isArray(document?.output) && document.output.length === 1
      ? document.output[0]
      : document?.output;
  return typeof output === 'string'
    ? queries.find((query: unknown) => isExploreRecord(query) && query.name === output)
    : undefined;
}

/** Matching spans the trace panel lists before "and N more". */
export const MATCHES_SHOWN = 6;
