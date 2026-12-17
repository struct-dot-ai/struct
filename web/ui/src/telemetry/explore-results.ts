import { nextCursor, readRawRows, type RawRow } from '../explore/spans';
import type { SeriesPoint } from '../charts/telemetry-chart';
import { traceTruncation, type TraceTruncation } from '../traces/trace-layout';
import type { ExploreRead } from './transport';
import { errorMessage, failedResponse } from './transport';
import { isExploreRecord, type ExploreDocument } from './explore-document';
import { observeTraceRead } from './trace-read-telemetry';

/** A raw row, its values as text and rows' keys. */
export { formatExploreValue, readValue, uniqueKeys, type RawRow } from '../explore/spans';

export type TraceSpan = {
  id: string;
  parent: string;
  name: string;
  service: string;
  /** ISO-8601 with microseconds. */
  start: string;
  duration: number;
  status: string;
};

/**
 * `invalid`: the server refused the document itself, so a shorter range wouldn't help. `status`:
 * the HTTP status of a refused read (429 when the workspace is out of requests, 503 when busy).
 * `held`: Explore didn't send the read, because an earlier refusal's delay still holds the page;
 * the messages and status are that refusal's, and `retryIn` is what is left of its delay.
 */
export type ExploreFailure = {
  messages: string[];
  retryIn: number;
  invalid?: boolean;
  status?: number;
  held?: true;
};

/** One `trace_summary` row: a trace with a matching span, summarized over its spans in the range. */
export type TraceSummary = {
  traceId: string;
  /** ISO-8601 with microseconds: its first span's start. */
  start: string;
  /** Milliseconds from its first span's start to its last span's end. */
  duration: number;
  rootName: string;
  rootService: string;
  hasRoot: boolean;
  spans: number;
  errors: number;
  services: string[];
};

export type ExploreResult =
  | { kind: 'raw'; rows: RawRow[]; truncated: boolean; cursor?: string }
  | { kind: 'trace_summary'; traces: TraceSummary[]; truncated: boolean; cursor?: string }
  | { kind: 'time_series'; points: SeriesPoint[]; otherGroups?: number }
  | { kind: 'distribution'; payload: ExploreDocument }
  | { kind: 'unsupported'; message: string };

function isSeriesPoint(value: unknown): value is SeriesPoint {
  return (
    isExploreRecord(value) &&
    typeof value.bucket === 'string' &&
    Number.isFinite(Date.parse(value.bucket)) &&
    typeof value.group === 'string' &&
    isExploreRecord(value.values) &&
    Object.values(value.values).every(
      (v) => v === null || (typeof v === 'number' && Number.isFinite(v))
    )
  );
}

function isTraceSummary(value: unknown): value is TraceSummary {
  return (
    isExploreRecord(value) &&
    typeof value.traceId === 'string' &&
    typeof value.start === 'string' &&
    typeof value.duration === 'number' &&
    typeof value.rootName === 'string' &&
    typeof value.rootService === 'string' &&
    typeof value.hasRoot === 'boolean' &&
    typeof value.spans === 'number' &&
    typeof value.errors === 'number' &&
    Array.isArray(value.services) &&
    value.services.every((service) => typeof service === 'string')
  );
}

function readExploreResult(document: ExploreDocument, payload: unknown): ExploreResult {
  if (document.result === 'trace_summary') {
    if (
      isExploreRecord(payload) &&
      Array.isArray(payload.traces) &&
      payload.traces.every(isTraceSummary)
    ) {
      return {
        kind: 'trace_summary',
        traces: payload.traces,
        truncated: payload.truncated === true,
        cursor: nextCursor(payload),
      };
    }
    return { kind: 'unsupported', message: 'The query did not return the expected trace format.' };
  }
  if (document.result === 'raw') {
    const raw = readRawRows(payload);
    if (raw) {
      return { kind: 'raw', ...raw };
    }
    return { kind: 'unsupported', message: 'The query did not return the expected row format.' };
  }
  if (document.result === 'time_series') {
    if (
      isExploreRecord(payload) &&
      Array.isArray(payload.points) &&
      payload.points.every(isSeriesPoint)
    ) {
      return {
        kind: 'time_series',
        points: payload.points,
        ...(typeof payload.otherGroups === 'number' ? { otherGroups: payload.otherGroups } : {}),
      };
    }
    return {
      kind: 'unsupported',
      message: 'The query did not return the expected time-series format.',
    };
  }
  if (
    document.result === 'distribution' &&
    readsMetrics(document) &&
    isExploreRecord(payload) &&
    Array.isArray(payload.buckets)
  ) {
    return { kind: 'distribution', payload };
  }
  const label = typeof document.result === 'string' ? document.result : 'this result type';
  return {
    kind: 'unsupported',
    message: `The query ran, but Explore cannot display ${label} yet.`,
  };
}

/** Every query of the document reads metrics. */
export function readsMetrics(document: ExploreDocument): boolean {
  return (
    Array.isArray(document.queries) &&
    document.queries.length > 0 &&
    (document.queries as unknown[]).every(
      (query) => isExploreRecord(query) && query.signal === 'metrics'
    )
  );
}

export class ExploreRejected extends Error {
  constructor(
    readonly problems: string[],
    readonly invalid = false
  ) {
    super(problems.join(' '));
  }
}

/** A read Explore didn't send while a refusal's delay holds the page (`useExploreDraft`). */
export class ExploreHeld extends Error {
  constructor(readonly failure: ExploreFailure) {
    super(failure.messages.join(' '));
  }
}

async function queryExplore(document: ExploreDocument, signal: AbortSignal, read: ExploreRead) {
  const data = await read(signal, (options, api) => api.queryTelemetry({ document }, options));
  if (data.error) {
    throw new ExploreRejected([data.error]);
  }
  if (!data.ok) {
    throw new ExploreRejected(
      data.errors?.length ? data.errors : ['The StructQL document is not valid.'],
      true
    );
  }
  return data;
}

function text(value: unknown): string {
  return typeof value === 'string' || typeof value === 'number' ? String(value) : '';
}

/** A trace read's spans, and how much of the trace they are when the read was cut. */
export type ExploreTrace = { spans: TraceSpan[]; truncated?: TraceTruncation };

/** A log's trace, as the `trace` result returns it: spans parent before child. */
export async function readExploreTrace(
  document: ExploreDocument,
  signal: AbortSignal,
  read: ExploreRead
): Promise<ExploreTrace> {
  const { result } = await queryExplore(document, signal, read);
  const spans = isExploreRecord(result) && Array.isArray(result.spans) ? result.spans : [];
  return {
    spans: spans.filter(isExploreRecord).map((span) => ({
      id: text(span.id),
      parent: text(span.parent),
      name: text(span.name),
      service: text(span.service),
      start: text(span.start),
      duration: typeof span.duration === 'number' ? span.duration : Number.NaN,
      status: text(span.status),
    })),
    truncated: traceTruncation(result),
  };
}

export type FacetValue = { value: string; count: number; share: number };
export type ExploreFacets = {
  /** `existsOnly`: a filter can only test the field with EXISTS, so its values only read. */
  fields: Array<{ name: string; values: FacetValue[]; existsOnly: boolean }>;
  matched: number;
  truncated: boolean;
  /** The fields that had more values than the read kept, when the server names them. */
  truncatedFields: string[];
  omittedFields: string[];
};

/** What one `fields` answer holds, in `select` order. */
function readFacets(names: string[], result: unknown, omittedFields: string[]): ExploreFacets {
  const top = isExploreRecord(result) && isExploreRecord(result.top) ? result.top : {};
  const existsOnly =
    isExploreRecord(result) && Array.isArray(result.existsOnlyFields)
      ? result.existsOnlyFields
      : [];
  return {
    fields: names.map((name) => {
      const values: unknown = top[name];
      return {
        name,
        existsOnly: existsOnly.includes(name),
        values: (Array.isArray(values) ? values : []).flatMap((entry: unknown) =>
          isExploreRecord(entry) &&
          typeof entry.value === 'string' &&
          typeof entry.count === 'number' &&
          typeof entry.share === 'number'
            ? [{ value: entry.value, count: entry.count, share: entry.share }]
            : []
        ),
      };
    }),
    matched: isExploreRecord(result) && typeof result.matched === 'number' ? result.matched : 0,
    truncated: isExploreRecord(result) && result.truncated === true,
    omittedFields,
    truncatedFields:
      isExploreRecord(result) && Array.isArray(result.truncatedFields)
        ? result.truncatedFields.filter((name): name is string => typeof name === 'string')
        : [],
  };
}

const UNKNOWN_FIELD = /unknown field '([^']+)'/;

/**
 * A `fields` read with `select`: each selected field's top values, in `select` order. When the
 * server refuses it only because some of the `optional` names aren't fields of this workspace's
 * telemetry, it reads once more without them, and they show with no values. Any other refusal,
 * an unknown name the reader added included, stands.
 */
export async function readExploreFacets(
  document: ExploreDocument,
  signal: AbortSignal,
  read: ExploreRead,
  { optional = [], omitted = [] }: { optional?: readonly string[]; omitted?: string[] } = {}
): Promise<ExploreFacets> {
  const query: unknown = Array.isArray(document.queries) ? document.queries[0] : undefined;
  const select: unknown[] =
    isExploreRecord(query) && Array.isArray(query.select) ? query.select : [];
  const names = select.filter((name): name is string => typeof name === 'string');
  const request =
    omitted.length && isExploreRecord(query)
      ? {
          ...document,
          queries: [{ ...query, select: names.filter((name) => !omitted.includes(name)) }],
        }
      : document;
  try {
    return readFacets(names, (await queryExplore(request, signal, read)).result, omitted);
  } catch (error) {
    const unknown =
      error instanceof ExploreRejected
        ? error.problems.map((problem) => UNKNOWN_FIELD.exec(problem)?.[1])
        : [];
    const kept = names.filter((name) => !unknown.includes(name));
    if (
      !isExploreRecord(query) ||
      !unknown.length ||
      !kept.length ||
      unknown.some((name) => name === undefined || !optional.includes(name))
    ) {
      throw error;
    }
    const retry = { ...document, queries: [{ ...query, select: kept }] };
    return readFacets(
      names,
      (await queryExplore(retry, signal, read)).result,
      names.filter((name) => !kept.includes(name))
    );
  }
}

/** One `table` row: its group (`name=value` pairs joined by `|`) and each output's value. */
export type TableRow = { group: string; values: Record<string, number | null> };

/** A `table` read: its rows in the server's order, and whether more groups matched than `limit`. */
export async function readExploreTable(
  document: ExploreDocument,
  signal: AbortSignal,
  read: ExploreRead
): Promise<{ rows: TableRow[]; truncated: boolean }> {
  const { result } = await queryExplore(document, signal, read);
  const rows: unknown[] = isExploreRecord(result) && Array.isArray(result.rows) ? result.rows : [];
  return {
    rows: rows.flatMap((row) =>
      isExploreRecord(row) && typeof row.group === 'string' && isExploreRecord(row.values)
        ? [
            {
              group: row.group,
              values: Object.fromEntries(
                Object.entries(row.values).map(([name, value]) => [
                  name,
                  typeof value === 'number' && Number.isFinite(value) ? value : null,
                ])
              ),
            },
          ]
        : []
    ),
    truncated: isExploreRecord(result) && result.truncated === true,
  };
}

export type DurationBucket = { lower: number; upper: number; count: number };

/** A duration distribution: server bounds and counts, with `[0, 0]` for exact zero. */
export async function readExploreDistribution(
  document: ExploreDocument,
  signal: AbortSignal,
  read: ExploreRead
): Promise<DurationBucket[]> {
  const { result } = await queryExplore(document, signal, read);
  const buckets: unknown = isExploreRecord(result) ? result.buckets : undefined;
  return (Array.isArray(buckets) ? buckets : []).flatMap((bucket: unknown) =>
    isExploreRecord(bucket) &&
    typeof bucket.lower === 'number' &&
    typeof bucket.upper === 'number' &&
    typeof bucket.count === 'number'
      ? [{ lower: bucket.lower, upper: bucket.upper, count: bucket.count }]
      : []
  );
}

async function runDocument(
  document: ExploreDocument,
  signal: AbortSignal,
  read: ExploreRead,
  continuing: boolean
) {
  const data = await queryExplore(document, signal, read);
  const result = readExploreResult(document, data.result);
  if (continuing && result.kind === 'unsupported') {
    throw new ExploreRejected([result.message]);
  }
  const names = data.namesUnchecked;
  return {
    result,
    evalTime: data.evalTime,
    namesUnchecked: names?.names.length
      ? `Some names could not be verified: ${names.names.map(({ name }) => name).join(', ')}. ${names.hint}`
      : undefined,
  };
}

export function runExploreDocument(
  document: ExploreDocument,
  signal: AbortSignal,
  read: ExploreRead,
  continuing: boolean,
  traceRead?: 'expansion' | 'span_detail'
) {
  const listType = continuing ? 'next_page' : 'list';
  const readType = traceRead ?? (document.result === 'trace_summary' ? listType : null);
  const run = () => runDocument(document, signal, read, continuing);
  return readType
    ? observeTraceRead(readType, signal, run, (error) => error instanceof ExploreHeld)
    : run();
}

/** A list line shows at most this many characters of a message; the full text is a click away. */
export const PREVIEW_CHARACTERS = 500;

export function previewText(text: string): string {
  return text.length > PREVIEW_CHARACTERS ? `${text.slice(0, PREVIEW_CHARACTERS)}…` : text;
}

export function fullRowEntries(fields: ExploreDocument): Array<[string, unknown]> {
  return Object.entries(fields).flatMap(
    ([key, value]): Array<[string, unknown]> =>
      isExploreRecord(value) && !(typeof value.content === 'string' && value.truncated === true)
        ? Object.entries(value).map(([inner, innerValue]) => [`${key}.${inner}`, innerValue])
        : [[key, value]]
  );
}

export function describeExploreFailure(error: unknown): ExploreFailure {
  if (error instanceof ExploreHeld) {
    return error.failure;
  }
  if (error instanceof ExploreRejected) {
    return { messages: error.problems, retryIn: 0, ...(error.invalid ? { invalid: true } : {}) };
  }
  let retryIn = 0;
  const response = failedResponse(error);
  if (response) {
    const data = response.data;
    const detail = isExploreRecord(data) && isExploreRecord(data.detail) ? data.detail : null;
    const seconds = detail?.retryAfterSeconds ?? Number(response.retryAfter);
    if (typeof seconds === 'number' && Number.isFinite(seconds)) {
      retryIn = Math.max(0, Math.ceil(seconds));
    }
    if (isExploreRecord(data) && Array.isArray(data.detail)) {
      const messages = (data.detail as unknown[]).flatMap((entry) =>
        isExploreRecord(entry) && typeof entry.msg === 'string' ? [entry.msg] : []
      );
      if (messages.length) {
        return { messages, retryIn, invalid: true };
      }
    }
  }
  return {
    messages: [errorMessage(error, 'Explore could not run the query. Try again.')],
    retryIn,
    ...(response ? { status: response.status } : {}),
  };
}
