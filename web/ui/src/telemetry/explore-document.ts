import { spanColumns, starterSpans } from '../explore/spans';
import { durationSeconds, epochMicros } from '../charts/telemetry-chart-time';
import type { DashboardSubQuery } from '../dashboards/dashboard-v1';

export type ExploreDocument = Record<string, unknown>;
export type FixedExploreRange = { start: string; end: string };
export type ExploreRange = { last: string } | FixedExploreRange;

export const logColumns = [
  ['timestamp', 'Time'],
  ['severity_text', 'Severity'],
  ['severity_number', 'Severity number'],
  ['service.name', 'Service'],
  ['body', 'Message'],
  ['trace_id', 'Trace ID'],
  ['span_id', 'Span ID'],
] as const;
export const logGroups = ['service.name', 'severity_text', 'severity_number'] as const;
export const logAggregations = [
  ['count()', 'Count'],
  ['count_distinct(trace_id)', 'Distinct traces'],
  ['avg(severity_number)', 'Average severity number'],
  ['p95(severity_number)', 'P95 severity number'],
] as const;
/** The Spans starter's columns. */
export const traceColumns = spanColumns;
export const traceGroups = ['service.name', 'span.name', 'kind', 'status'] as const;
export const traceAggregations = [
  ['count()', 'Count'],
  ['p50(duration)', 'P50 duration'],
  ['p95(duration)', 'P95 duration'],
  ['p99(duration)', 'P99 duration'],
] as const;

/** The signals with a builder tab, and what each tab offers. */
export type ExploreSignal = 'logs' | 'traces';
export const signalFields = {
  logs: { columns: logColumns, groups: logGroups, aggregations: logAggregations },
  traces: { columns: traceColumns, groups: traceGroups, aggregations: traceAggregations },
} as const;

/** A log pattern's field: the body with numbers and IDs masked, Struct QL's `template`. */
export const TEMPLATE_FIELD = '#template';
export type TemplateDeclaration = {
  name: typeof TEMPLATE_FIELD;
  signal: 'logs';
  kind: 'template';
  field: 'body';
};
export const templateDeclaration: TemplateDeclaration = {
  name: TEMPLATE_FIELD,
  signal: 'logs',
  kind: 'template',
  field: 'body',
};

/** Whether `derived` declares exactly the log pattern field: the only `derived` the builder keeps. */
export function declaresTemplate(derived: unknown): derived is [TemplateDeclaration] {
  if (!Array.isArray(derived) || derived.length !== 1 || !isExploreRecord(derived[0])) {
    return false;
  }
  const [declared] = derived as ExploreDocument[];
  return (
    Object.keys(declared).length === 4 &&
    declared.name === TEMPLATE_FIELD &&
    declared.signal === 'logs' &&
    declared.kind === 'template' &&
    declared.field === 'body'
  );
}

export type BuilderDocument = {
  version?: 'struct-condition/0' | 'struct-condition/1';
  kind: 'query';
  range: ExploreRange;
  result: 'raw' | 'time_series' | 'trace_summary';
  queries: [DashboardSubQuery];
  step?: string;
  /** A Logs draft that keeps a log pattern declares its field (`TEMPLATE_FIELD`). */
  derived?: [TemplateDeclaration];
};

export function isExploreRecord(value: unknown): value is ExploreDocument {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function onlyKeys(record: ExploreDocument, keys: readonly string[]) {
  return Object.keys(record).every((key) => keys.includes(key));
}

export function isExploreRange(value: unknown): value is ExploreRange {
  return (
    isExploreRecord(value) &&
    (typeof value.last === 'string' && onlyKeys(value, ['last'])
      ? true
      : typeof value.start === 'string' &&
        typeof value.end === 'string' &&
        onlyKeys(value, ['start', 'end']))
  );
}

export function parseExploreDocument(text: string): ExploreDocument | null {
  try {
    const value: unknown = JSON.parse(text);
    return isExploreRecord(value) ? value : null;
  } catch {
    return null;
  }
}

export function starterLogs(range: ExploreRange = { last: '1h' }): BuilderDocument {
  return {
    version: 'struct-condition/1',
    kind: 'query',
    range,
    result: 'raw',
    queries: [
      {
        name: 'logs',
        signal: 'logs',
        select: [
          'timestamp',
          'severity_text',
          'severity_number',
          'service.name',
          'body',
          'trace_id',
          'span_id',
        ],
        limit: 100,
      },
    ],
  };
}

/** The Traces tab lists traces (`trace_summary`) or spans (raw rows). */
export type TracesMode = 'traces' | 'spans';
/** The mode a new Traces tab draft starts in. */
export const DEFAULT_TRACES_MODE: TracesMode = 'traces';

/** Spans mode's draft is the Spans starter the open web app's Recent spans page reads too. */
export function starterTraces(
  range: ExploreRange = { last: '1h' },
  mode: TracesMode = DEFAULT_TRACES_MODE
): BuilderDocument {
  if (mode !== 'traces') {
    return starterSpans(range);
  }
  return {
    version: 'struct-condition/1',
    kind: 'query',
    range,
    result: 'trace_summary',
    queries: [{ name: 'spans', signal: 'traces', limit: 100 }],
  };
}

export function starterFor(
  signal: ExploreSignal,
  range?: ExploreRange,
  mode?: TracesMode
): BuilderDocument {
  return signal === 'traces' ? starterTraces(range, mode) : starterLogs(range);
}

/** A Traces tab draft's mode: `trace_summary` lists traces, raw rows list spans; others have none. */
export function tracesMode(document: BuilderDocument): TracesMode | null {
  if (builderSignal(document) !== 'traces') {
    return null;
  }
  if (document.result === 'trace_summary') {
    return 'traces';
  }
  return document.result === 'raw' ? 'spans' : null;
}

/** The draft in the other mode, keeping its window, filter and limit. */
export function switchTracesMode(document: BuilderDocument, mode: TracesMode): BuilderDocument {
  const { name, filter, limit } = document.queries[0];
  const starter = starterTraces(document.range, mode);
  return {
    ...starter,
    version: document.version,
    queries: [
      {
        ...starter.queries[0],
        name,
        ...(filter !== undefined ? { filter } : {}),
        ...(limit !== undefined ? { limit } : {}),
      },
    ],
  };
}

export function builderSignal(document: BuilderDocument): ExploreSignal {
  return document.queries[0].signal === 'traces' ? 'traces' : 'logs';
}

export function printDocument(document: ExploreDocument): string {
  return JSON.stringify(document, null, 2);
}

export function isLiveExploreSearch(search: string): boolean {
  const params = new URLSearchParams(search);
  return !params.has('execution') && (params.has('q') || params.size === 0);
}

/** A document link: `q` and an optional separate window. It carries no companion flags; an old `volume=1` is ignored. */
export type ExploreLink = { text: string; problem?: string };

export function readExploreLink(params: URLSearchParams): ExploreLink {
  const query = params.get('q');
  const last = params.get('range');
  const start = params.get('from');
  const end = params.get('to');
  const text = query ?? printDocument(starterLogs());
  if (query !== null && !parseExploreDocument(query)) {
    return { text, problem: 'This link does not contain a StructQL JSON document.' };
  }
  if (last === null && start === null && end === null) {
    return { text };
  }
  if (last && start === null && end === null) {
    return { text: printDocument({ ...parseExploreDocument(text), range: { last } }) };
  }
  if (last === null && start && end) {
    return { text: printDocument({ ...parseExploreDocument(text), range: { start, end } }) };
  }
  return {
    text,
    problem:
      'This link has an incomplete or conflicting time range. Check the document before running.',
  };
}

export function writeExploreLink(document: ExploreDocument): URLSearchParams {
  return new URLSearchParams({ q: JSON.stringify(document) });
}

/** The longest Explore link, origin included, that Struct offers to open a document. */
export const EXPLORE_LINK_MAX_CHARS = 8000;

/** `origin/explore?q=<document>`. */
export function exploreUrl(origin: string, document: ExploreDocument): string {
  return `${origin}/explore?${writeExploreLink(document).toString()}`;
}

function quote(value: string): string {
  return `'${value.replace(/\\/g, '\\\\').replace(/'/g, "\\'")}'`;
}

/** The logs filter: `service.name = 'x' AND (<filter>)`, either part alone, or none. */
export function combineFilter(service: string | null, filter: string): string {
  const own = filter.trim() ? filter : '';
  if (service === null) {
    return own;
  }
  const clause = `service.name = ${quote(service)}`;
  return own ? `${clause} AND (${own})` : clause;
}

const SERVICE_CLAUSE = /^service\.name = '((?:[^'\\]|\\.)*)'(?: AND \(([\s\S]*)\))?$/;

/** The inverse of `combineFilter` for text it wrote; any other filter is the person's own. */
export function splitFilter(text: string): { service: string | null; filter: string } {
  const match = SERVICE_CLAUSE.exec(text.trim());
  if (!match || combineFilter(match[1].replace(/\\(.)/g, '$1'), match[2] ?? '') !== text) {
    return { service: null, filter: text };
  }
  return { service: match[1].replace(/\\(.)/g, '$1'), filter: match[2] ?? '' };
}

/** Whether `text` has an `OR` outside quotes and parentheses, so `AND` would bind tighter. */
function hasTopLevelOr(text: string): boolean {
  let depth = 0;
  for (let i = 0; i < text.length; i++) {
    const c = text[i];
    if (c === "'" || c === '"') {
      for (i++; i < text.length && text[i] !== c; i++) {
        if (text[i] === '\\') {
          i++;
        }
      }
    } else if (c === '(') {
      depth++;
    } else if (c === ')') {
      depth--;
    } else if (
      depth === 0 &&
      /^(?:or\b|\|\|)/i.test(text.slice(i)) &&
      !/\w/.test(text[i - 1] ?? '')
    ) {
      return true;
    }
  }
  return false;
}

/** The filter with `clause` ANDed on, keeping the reader's text and its meaning. */
export function addFilterClause(filter: string, clause: string): string {
  const own = filter.trim();
  if (!own) {
    return clause;
  }
  return hasTopLevelOr(own) ? `(${own}) AND ${clause}` : `${own} AND ${clause}`;
}

/** A filter key as `FilterQuery.g4`'s KEY token lexes it; there is no quoted or escaped key. */
const FILTER_KEY_SEGMENT = '[a-zA-Z$_@{#][a-zA-Z0-9$_@#{}:\\-/]*';
const FILTER_KEY = new RegExp(
  `^${FILTER_KEY_SEGMENT}(?:\\.${FILTER_KEY_SEGMENT}|\\[\\]|\\[\\*\\]|\\.\\d+)*$`
);
/** Keywords the lexer reads before KEY, so a key spelled exactly like one isn't a key. */
const FILTER_KEYWORDS =
  /^(?:i?like|between|exists?|regexp|contains?|in|not|and|or|has(?:token|any|all)?|search|catalog|true|false)$/i;

/**
 * A label as a filter key: as written, under `attributes.` when it is spelled like a keyword, or
 * null when no key can name it (whitespace, say).
 */
export function filterKey(label: string): string | null {
  if (!FILTER_KEY.test(label)) {
    return null;
  }
  return FILTER_KEYWORDS.test(label) ? `attributes.${label}` : label;
}

/**
 * An attribute's name in a query document, for a key taken from data rather than typed by a
 * person (a captured attribute, say): `attributes.<key>`. The field resolver strips that prefix
 * once, so a key spelled like a standard field (`service.name`) or starting with `resource.` or
 * `attributes.` still names the attribute itself. A raw result keys the value by this name.
 */
export function attributeField(key: string): string {
  return `attributes.${key}`;
}

/**
 * A facet value's clause: `<field> = '<value>'`, or `!=` to leave it out. A span's or log's
 * `timestamp` reads as ISO-8601 but filters by Unix seconds, so its value becomes a number with
 * the same fraction digits; one that isn't ISO UTC has no clause (null). A field the filter
 * language can't name, such as `attributes.feature flag`, has no clause either. Struct's shared
 * reading of the filter grammar.
 */
export { facetClause } from '../services/documents';

/**
 * A brushed duration range: `duration >= low AND duration < high`. For a point bucket,
 * such as exact zero, `inclusive` uses `<=` so its bound remains included.
 */
export function durationClause(low: number, high: number, inclusive: boolean): string {
  return `duration >= ${low} AND duration ${inclusive ? '<=' : '<'} ${high}`;
}

export function traceLogsFilter(traceId: string): string {
  return `trace_id = ${quote(traceId)}`;
}

export const EXPLORE_STEPS =
  '1s 5s 10s 15s 30s 1m 5m 10m 15m 30m 1h 3h 6h 12h 1d 2d 3d 7d 14d 30d 61d 122d 366d'.split(' ');

function isoFromMicros(micros: bigint): string {
  const fraction = ((micros % 1_000_000n) + 1_000_000n) % 1_000_000n;
  const seconds = new Date(Number((micros - fraction) / 1000n)).toISOString().slice(0, 19);
  return `${seconds}.${String(fraction).padStart(6, '0')}Z`;
}

export type ExploreWindow = FixedExploreRange & { span: bigint };

/**
 * The window the rows read covered, as a fixed range: a fixed range keeps its own strings, and a
 * relative one ends at the rows response's `evalTime`. A relative range is `(start, end]` and a
 * fixed one `[start, end)`, so the relative bounds move one microsecond later to match.
 */
export function effectiveWindow(
  range: unknown,
  evalTime: string | null | undefined
): ExploreWindow | null {
  if (!isExploreRange(range)) {
    return null;
  }
  if ('start' in range) {
    const start = epochMicros(range.start);
    const end = epochMicros(range.end);
    return start !== undefined && end !== undefined && start < end
      ? { start: range.start, end: range.end, span: end - start }
      : null;
  }
  const seconds = durationSeconds(range.last);
  const at = evalTime ? epochMicros(evalTime) : undefined;
  if (!Number.isFinite(seconds) || at === undefined) {
    return null;
  }
  const span = BigInt(seconds) * 1_000_000n;
  return { start: isoFromMicros(at + 1n - span), end: isoFromMicros(at + 1n), span };
}

export function timeRangeFromSelection(
  window: ExploreWindow,
  from: number,
  to: number
): FixedExploreRange | null {
  const start = epochMicros(window.start);
  if (start === undefined || !Number.isFinite(from) || !Number.isFinite(to)) {
    return null;
  }
  const at = (fraction: number) => {
    if (fraction <= 0) {
      return start;
    }
    if (fraction >= 1) {
      return start + window.span;
    }
    return start + BigInt(Math.round(Number(window.span) * fraction));
  };
  const low = at(Math.min(from, to));
  const high = at(Math.max(from, to));
  return low < high ? { start: isoFromMicros(low), end: isoFromMicros(high) } : null;
}

export function canZoomLogsDraft(draft: BuilderDocument): boolean {
  const {
    range,
    queries: [query],
  } = draft;
  return (
    draft.result === 'raw' &&
    query.signal === 'logs' &&
    /^[A-Za-z][A-Za-z0-9_]{0,31}$/.test(query.name) &&
    (query.limit === undefined || (query.limit >= 1 && query.limit <= 1000)) &&
    ('last' in range
      ? /^[1-9]\d{0,7}[smhd]$/.test(range.last) && durationSeconds(range.last) <= 366 * 86_400
      : effectiveWindow(range, null) !== null)
  );
}

/** The smallest step that fits the window in 120 epoch-aligned buckets. */
export function chooseStep(window: ExploreWindow): string {
  const span = Number(window.span / 1000n);
  return (
    EXPLORE_STEPS.find((step) => Math.ceil(span / (durationSeconds(step) * 1000)) + 1 <= 120) ??
    '366d'
  );
}

/**
 * Log volume: one `count()` series with the rows query's filter over the run's window, declaring
 * the run's log pattern field when it keeps a pattern (`derived`).
 */
export function volumeDocument(
  filter: string | undefined,
  window: ExploreWindow,
  derived?: [TemplateDeclaration]
): ExploreDocument {
  return {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'time_series',
    step: chooseStep(window),
    range: { start: window.start, end: window.end },
    ...(derived ? { derived } : {}),
    queries: [
      { name: 'logs', signal: 'logs', ...(filter ? { filter } : {}), aggregation: 'count()' },
    ],
  };
}

/** The Traces tab's facet fields; the reader can add more. */
export const traceFacetFields = [
  'service.name',
  'span.name',
  'kind',
  'status',
  'http.route',
  'http.response.status_code',
] as const;
/** Facet fields one `fields` read may name: the server's `MAX_FIELDS_SELECT`. */
export const MAX_FACET_FIELDS = 100;
/** Top values read per facet field. */
export const FACET_VALUES = 10;

/**
 * Facets: one `fields` read of the facet fields with the rows query's filter over the run's window.
 * `countTraces` (Traces mode) counts distinct traces instead of spans.
 */
export function facetsDocument(
  filter: string | undefined,
  window: ExploreWindow,
  fields: readonly string[],
  countTraces = false
): ExploreDocument {
  return {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'fields',
    ...(countTraces ? { count: 'traces' } : {}),
    range: { start: window.start, end: window.end },
    queries: [
      {
        name: 'spans',
        signal: 'traces',
        ...(filter ? { filter } : {}),
        select: [...fields],
        limit: FACET_VALUES,
      },
    ],
  };
}

/**
 * The duration histogram: one `distribution` of `duration` with the same filter and window.
 * `countTraces` (Traces mode) buckets each matching trace once, by its duration.
 */
export function durationDocument(
  filter: string | undefined,
  window: ExploreWindow,
  countTraces = false
): ExploreDocument {
  return {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'distribution',
    ...(countTraces ? { count: 'traces' } : {}),
    field: 'duration',
    scale: 'log',
    range: { start: window.start, end: window.end },
    queries: [{ name: 'spans', signal: 'traces', ...(filter ? { filter } : {}) }],
  };
}

/** One log in full: every stored column, read by its id over the second around its timestamp. */
export function rowDocument(id: string, timestamp: string): ExploreDocument {
  const at = new Date(timestamp).getTime();
  return {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'raw',
    range: { start: new Date(at - 1000).toISOString(), end: new Date(at + 1000).toISOString() },
    queries: [
      { name: 'log', signal: 'logs', filter: `id = ${quote(id)}`, select: ['*'], limit: 1 },
    ],
  };
}

/** Matching spans one Traces-mode row reads when it expands. */
export const TRACE_MATCHES_LIMIT = 100;

/** A listed trace's matching spans: its `trace_id` and the run's filter, over the run's window. */
export function traceMatchesDocument(
  traceId: string,
  filter: string | undefined,
  window: ExploreWindow,
  derived?: unknown
): ExploreDocument {
  const own = filter?.trim() ? ` AND (${filter})` : '';
  return {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'raw',
    range: { start: window.start, end: window.end },
    ...(derived === undefined ? {} : { derived }),
    queries: [
      {
        name: 'spans',
        signal: 'traces',
        filter: `${traceLogsFilter(traceId)}${own}`,
        select: traceColumns.map(([field]) => field),
        order: [{ by: 'timestamp', direction: 'asc' }],
        limit: TRACE_MATCHES_LIMIT,
      },
    ],
  };
}

/** One span in full: every stored column, by trace and span id, over the second around its start. */
export function spanRowDocument(traceId: string, spanId: string, start: string): ExploreDocument {
  const at = new Date(start).getTime();
  return {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'raw',
    range: { start: new Date(at - 1000).toISOString(), end: new Date(at + 1000).toISOString() },
    queries: [
      {
        name: 'span',
        signal: 'traces',
        filter: `${traceLogsFilter(traceId)} AND span_id = ${quote(spanId)}`,
        select: ['*'],
        limit: 1,
      },
    ],
  };
}

/** Logs one selected span's detail reads. */
export const SPAN_LOGS_LIMIT = 100;

export function spanLogsFilter(traceId: string, spanId: string): string {
  return `${traceLogsFilter(traceId)} AND span_id = ${quote(spanId)}`;
}

/** A span's logs, oldest first, over the window its trace was read in. */
export function spanLogsDocument(
  traceId: string,
  spanId: string,
  range: ExploreRange
): BuilderDocument {
  const starter = starterLogs(range);
  return {
    ...starter,
    queries: [
      {
        ...starter.queries[0],
        filter: spanLogsFilter(traceId, spanId),
        order: [{ by: 'timestamp', direction: 'asc' }],
        limit: SPAN_LOGS_LIMIT,
      },
    ],
  };
}

const TRACE_SEARCH_MS = 3_600_000;

/**
 * A log's trace, looked for from an hour before the log to an hour after, capped at now. A log
 * at least an hour ahead of now leaves no window, so there is nothing to read: null.
 */
export function traceDocument(traceId: string, around: string, now: Date): ExploreDocument | null {
  const at = new Date(around).getTime();
  const start = at - TRACE_SEARCH_MS;
  const end = Math.min(at + TRACE_SEARCH_MS, now.getTime());
  if (start >= end) {
    return null;
  }
  return {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'trace',
    traceId,
    range: { start: new Date(start).toISOString(), end: new Date(end).toISOString() },
  };
}

export function canUseBuilder(
  document: ExploreDocument
): document is ExploreDocument & BuilderDocument {
  const { kind, result, range, queries, step, version, derived } = document;
  // A Logs draft may declare its log pattern field, and nothing else derived.
  const declared = derived === undefined ? [] : ['derived'];
  if (
    kind !== 'query' ||
    (result !== 'raw' && result !== 'time_series' && result !== 'trace_summary') ||
    (version !== undefined &&
      version !== 'struct-condition/0' &&
      version !== 'struct-condition/1') ||
    !isExploreRange(range) ||
    (derived !== undefined && !declaresTemplate(derived)) ||
    !onlyKeys(
      document,
      result === 'time_series'
        ? ['kind', 'version', 'result', 'range', 'queries', 'step', ...declared]
        : ['kind', 'version', 'result', 'range', 'queries', ...declared]
    ) ||
    !Array.isArray(queries) ||
    queries.length !== 1
  ) {
    return false;
  }
  const [query] = queries as unknown[];
  if (
    !isExploreRecord(query) ||
    typeof query.name !== 'string' ||
    (query.signal !== 'logs' && query.signal !== 'traces') ||
    (derived !== undefined && query.signal !== 'logs') ||
    (query.filter !== undefined && typeof query.filter !== 'string')
  ) {
    return false;
  }
  const { columns, groups, aggregations } = signalFields[query.signal];
  if (result === 'trace_summary') {
    return (
      query.signal === 'traces' &&
      onlyKeys(query, ['name', 'signal', 'filter', 'limit']) &&
      (query.limit === undefined ||
        (typeof query.limit === 'number' && Number.isInteger(query.limit)))
    );
  }
  if (result === 'time_series') {
    return (
      typeof step === 'string' &&
      aggregations.some(([value]) => value === query.aggregation) &&
      onlyKeys(query, ['name', 'signal', 'filter', 'aggregation', 'groupBy']) &&
      (query.groupBy === undefined ||
        (Array.isArray(query.groupBy) &&
          query.groupBy.every((group: unknown) => groups.some((field) => field === group))))
    );
  }
  return (
    onlyKeys(query, ['name', 'signal', 'filter', 'select', 'order', 'limit']) &&
    (query.select === undefined ||
      (Array.isArray(query.select) &&
        ((query.select.length === 1 && query.select[0] === '*') ||
          query.select.every((field: unknown) => columns.some(([column]) => column === field))))) &&
    (query.limit === undefined ||
      (typeof query.limit === 'number' && Number.isInteger(query.limit))) &&
    (query.order === undefined ||
      (Array.isArray(query.order) &&
        query.order.length === 1 &&
        isExploreRecord(query.order[0]) &&
        onlyKeys(query.order[0], ['by', 'direction']) &&
        query.order[0].by === 'timestamp' &&
        (query.order[0].direction === 'asc' || query.order[0].direction === 'desc')))
  );
}

export function changeResult(
  document: BuilderDocument,
  result: 'raw' | 'time_series'
): BuilderDocument {
  const { name, signal, filter } = document.queries[0];
  const { version, kind, range, derived } = document;
  const query = { name, signal, ...(filter !== undefined ? { filter } : {}) };
  // The filter keeps a log pattern's clause, so the document keeps declaring its field.
  const declared = derived ? { derived } : {};
  return result === 'time_series'
    ? {
        version,
        kind,
        range,
        ...declared,
        result,
        queries: [{ ...query, aggregation: 'count()' }],
        step: '1m',
      }
    : {
        version,
        kind,
        range,
        ...declared,
        result,
        queries: [{ ...starterFor(builderSignal(document), range, 'spans').queries[0], ...query }],
      };
}

export function withRawCursor(document: ExploreDocument, cursor: string): ExploreDocument | null {
  const queries: unknown = document.queries;
  if (
    (document.result !== 'raw' && document.result !== 'trace_summary') ||
    !Array.isArray(queries) ||
    queries.length !== 1 ||
    !isExploreRecord(queries[0])
  ) {
    return null;
  }
  return { ...document, queries: [{ ...queries[0], cursor }] };
}
