import type { QueryTelemetry } from './source';
import type { RangePoint } from '../redesign/RangeChart';
import { HOUR, MINUTE } from '../redesign/timeWords';
import type { TimeWindow } from '../redesign/timeWords';
import { facetClause, serviceClause } from '../services/documents';

export type ObservationScopeRef = { id: string; serviceName: string; environment: string };

/** The environment as a filter reads it from either resource key the records carry. */
const ENVIRONMENT_FIELD = 'resource.deployment.environment.name';

/**
 * The filter that finds one observation's records: its service and environment (an observation
 * belongs to one scope) and its ID, which `struct.observation.id` reads from each record. Without
 * `environment`, it matches the ID in every environment of the service. `extra` narrows it further
 * (one record).
 */
export function observationFilter(
  scope: Omit<ObservationScopeRef, 'id'>,
  observationId: string,
  environment = true,
  extra: string | null = null
) {
  const clauses = [
    environment ? facetClause(ENVIRONMENT_FIELD, scope.environment) : null,
    facetClause('struct.observation.id', observationId),
    extra,
  ].filter((clause): clause is string => clause !== null);
  return `${serviceClause(scope.serviceName)} AND (${clauses.join(' AND ')})`;
}

/** The server refused the document: `errors` say why (a field it does not know, say). */
class QueryRefused extends Error {}

/** The document was accepted but the read could not run. Never a reason to drop a clause. */
export class QueryFailed extends Error {}

/**
 * Runs `read` with the environment's clause, and again without it only if the server refused that
 * field. Says which filter answered, so a link onward uses the same one.
 */
async function withEnvironment<T>(
  scope: ObservationScopeRef,
  observationId: string,
  read: (filter: string) => Promise<T>,
  extra: string | null = null
) {
  const filter = observationFilter(scope, observationId, true, extra);
  try {
    return { value: await read(filter), filter };
  } catch (error) {
    if (!(error instanceof QueryRefused) || !error.message.includes(ENVIRONMENT_FIELD)) {
      throw error;
    }
    const wider = observationFilter(scope, observationId, false, extra);
    return { value: await read(wider), filter: wider };
  }
}

/**
 * One telemetry read. A refused document throws `QueryRefused`; a read that could not run (the
 * answer is `ok` with an `error` and no `result`) throws `QueryFailed`, so it shows as a failed read
 * with Try again, never as no records.
 */
async function runQuery(
  query: QueryTelemetry,
  document: Record<string, unknown>,
  signal: AbortSignal
) {
  const data = await query(document, signal);
  if (!data.ok) {
    throw new QueryRefused(data.errors?.join(' ') || data.error || 'The query was refused.');
  }
  if (data.error || data.result == null) {
    throw new QueryFailed(data.error || 'The read returned no result.');
  }
  return data.result;
}

function countDocument(signal: 'logs' | 'traces', filter: string) {
  return {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'time_series',
    step: '1m',
    range: { last: '1h' },
    queries: [{ name: signal, signal, filter, aggregation: 'count()' }],
  };
}

function bucketTotals(result: unknown, totals: Map<number, number>) {
  const points =
    result && typeof result === 'object' && Array.isArray((result as { points?: unknown }).points)
      ? (result as { points: unknown[] }).points
      : [];
  for (const point of points) {
    if (!point || typeof point !== 'object') {
      continue;
    }
    const { bucket, values } = point as { bucket?: unknown; values?: unknown };
    const at = typeof bucket === 'string' ? Date.parse(bucket) : Number.NaN;
    if (Number.isNaN(at) || !values || typeof values !== 'object') {
      continue;
    }
    const sum = Object.values(values).reduce<number>(
      (total, value) => total + (typeof value === 'number' && Number.isFinite(value) ? value : 0),
      0
    );
    totals.set(at, (totals.get(at) ?? 0) + sum);
  }
}

async function countPerMinute(query: QueryTelemetry, filter: string, signal: AbortSignal) {
  const totals = new Map<number, number>();
  for (const kind of ['logs', 'traces'] as const) {
    bucketTotals(await runQuery(query, countDocument(kind, filter), signal), totals);
  }
  return totals;
}

/**
 * The last hour's events and spans per minute, as one series with a zero for a quiet minute.
 * Where the records carry no environment key the server refuses the environment's clause; the
 * read then matches the ID across the service's environments rather than showing nothing.
 */
export async function readActivity(
  query: QueryTelemetry,
  scope: ObservationScopeRef,
  observationId: string,
  signal: AbortSignal
) {
  const to = Math.floor(Date.now() / MINUTE) * MINUTE;
  const window: TimeWindow = { from: to - HOUR, to };
  const { value: totals } = await withEnvironment(scope, observationId, (filter) =>
    countPerMinute(query, filter, signal)
  );
  const points: RangePoint[] = [];
  for (let at = window.from; at <= window.to; at += MINUTE) {
    points.push({ at, value: totals.get(at) ?? 0 });
  }
  return { window, points };
}

type Definition = Record<string, unknown>;

const record = (value: unknown): Definition =>
  value && typeof value === 'object' && !Array.isArray(value) ? (value as Definition) : {};

/** The most values a record's read selects; the list shows the first three of them. */
export const MAX_VALUES = 10;

/** What the latest-records list reads: events when the definition sends one, else its spans. */
export type LatestPlan = {
  signal: 'logs' | 'traces';
  nameField: 'log.event_name' | 'span.name';
  /** `key` is the field the read selects (`attributes.<name>`), `label` its capture alias. */
  columns: Array<{ key: string; label: string }>;
};

/** Every output of one kind a definition declares, in each phase (`start`, `on`, the root). */
function outputs(definition: Definition, kinds: readonly string[]) {
  const phases = [
    definition,
    record(definition.start),
    ...(Array.isArray(definition.on) ? definition.on : []).map(record),
  ];
  return phases.flatMap((phase) =>
    kinds.map((kind) => record(record(phase.emit)[kind])).filter((o) => Object.keys(o).length > 0)
  );
}

const KINDS = {
  logs: { kinds: ['event'], nameField: 'log.event_name' },
  traces: { kinds: ['span', 'span_update'], nameField: 'span.name' },
} as const;

/**
 * What one observation's latest records read, from every version it offers (a process installs
 * the first that fits its code, so any of them may be what ran): its events when a version sends
 * an event and Verify counted events, else its spans (and span updates) when Verify counted spans.
 * The values are every attribute those outputs send, each once, first version first, at most
 * `MAX_VALUES`; a record shows the ones it carries.
 */
export function latestPlan(
  definitions: ReadonlyArray<Definition | null>,
  captured: { logs: boolean; traces: boolean }
): LatestPlan | null {
  const readable = definitions.filter((item): item is Definition => item !== null);
  const choose = (signal: 'logs' | 'traces') => {
    const emitted = readable.flatMap((definition) => outputs(definition, KINDS[signal].kinds));
    return emitted.length > 0 ? { signal, emitted } : null;
  };
  const chosen =
    (captured.logs ? choose('logs') : null) ?? (captured.traces ? choose('traces') : null);
  if (!chosen) {
    return null;
  }
  const columns = new Map<string, string>();
  for (const output of chosen.emitted) {
    for (const [name, value] of Object.entries(record(output.attributes))) {
      const field = record(value).field;
      const key = `attributes.${name}`;
      if (!columns.has(key) && columns.size < MAX_VALUES) {
        columns.set(key, typeof field === 'string' ? field : name);
      }
    }
  }
  return {
    signal: chosen.signal,
    nameField: KINDS[chosen.signal].nameField,
    columns: [...columns].map(([key, label]) => ({ key, label })),
  };
}

export type LatestRecord = {
  id: string;
  at: string;
  name: string;
  /** Per column: the captured value, `""` when it captured an empty string, `null` when absent. */
  values: Array<string | null>;
  traceId: string;
  spanId: string;
  codeFunction: string;
  codeFile: string;
  codeLine: string;
  /** Where this record says it ran, or an empty string when it does not say. */
  environment: string;
  /** The publication this record's capture came from, for this observation, or empty. */
  revision: string;
};

const CODE_FIELDS = ['code.function.name', 'code.file.path', 'code.line.number'];
const REFS_FIELD = 'struct.capture.refs';

const text = (value: unknown) =>
  typeof value === 'string' || typeof value === 'number' || typeof value === 'boolean'
    ? String(value)
    : '';

/** The publication revision of this observation's reference among a record's capture refs. */
export function refRevision(refs: unknown, observationId: string) {
  let parsed = refs;
  if (typeof refs === 'string') {
    try {
      parsed = JSON.parse(refs);
    } catch {
      return '';
    }
  }
  const ref = (Array.isArray(parsed) ? parsed : [])
    .map(record)
    .find(
      (item) => item.observation_id === observationId && text(item.publication_revision) !== ''
    );
  return ref ? text(ref.publication_revision) : '';
}

/** Python's string escapes, as `repr` writes them. */
const ESCAPES: Record<string, string> = { n: '\n', r: '\r', t: '\t' };

/** A name the server quoted with Python's `repr` (as Struct QL does too), unquoted. */
function unrepr(quoted: string) {
  return quoted
    .slice(1, -1)
    .replace(/\\(x[0-9a-fA-F]{2}|u[0-9a-fA-F]{4}|U[0-9a-fA-F]{8}|.)/g, (_, escape: string) =>
      escape.length > 1
        ? String.fromCodePoint(Number.parseInt(escape.slice(1), 16))
        : (ESCAPES[escape] ?? escape)
    );
}

/**
 * `select: unknown field 'x'`: the selected fields the server does not know in the catalog.
 * The name is quoted as Python's `repr` quotes it: in double quotes when it holds an apostrophe,
 * with backslashes (and a quote of the same kind) escaped.
 */
export function unknownSelects(message: string) {
  return [...message.matchAll(/select: unknown field ('(?:[^'\\]|\\.)*'|"(?:[^"\\]|\\.)*")/g)].map(
    (match) => unrepr(match[1])
  );
}

/** A captured value as the page shows it: `""` for an empty string, an en dash when absent. */
export function shownValue(value: string | null) {
  if (value === null) {
    return '–';
  }
  return value === '' ? '""' : value;
}

/** A captured attribute's value: `null` when the record does not carry it. */
const capturedValue = (value: unknown): string | null => {
  if (value === null || value === undefined) {
    return null;
  }
  if (typeof value === 'string') {
    return value;
  }
  if (typeof value === 'number' || typeof value === 'boolean') {
    return String(value);
  }
  return JSON.stringify(value) ?? null;
};

/** The latest records and the filter that found them (an Explore link uses the same one). */
export type LatestRead = { rows: LatestRecord[]; filter: string };

async function readRecords(
  query: QueryTelemetry,
  scope: ObservationScopeRef,
  observationId: string,
  plan: LatestPlan,
  signal: AbortSignal,
  { limit, extra = null }: { limit: number; extra?: string | null }
): Promise<LatestRead> {
  const required = ['timestamp', plan.nameField, 'trace_id', 'span_id'];
  const optional = [
    ...plan.columns.map((column) => column.key),
    ...CODE_FIELDS,
    ENVIRONMENT_FIELD,
    REFS_FIELD,
  ];
  // A field no record in the catalog carries yet (a value only one version sends, `code.*`)
  // is refused by name; the read then goes without those fields rather than failing.
  const select = async (filter: string) => {
    let fields = [...required, ...optional];
    for (let attempt = 0; ; attempt += 1) {
      const document = {
        version: 'struct-condition/1',
        kind: 'query',
        result: 'raw',
        range: { last: '1d' },
        queries: [{ name: plan.signal, signal: plan.signal, filter, select: fields, limit }],
      };
      try {
        return await runQuery(query, document, signal);
      } catch (error) {
        const unknown = error instanceof QueryRefused ? unknownSelects(error.message) : [];
        const dropped = fields.filter(
          (field) => !optional.includes(field) || !unknown.includes(field)
        );
        if (attempt >= 2 || dropped.length === fields.length) {
          throw error;
        }
        fields = dropped;
      }
    }
  };
  const { value: result, filter } = await withEnvironment(scope, observationId, select, extra);
  const rows = Array.isArray(record(result).rows) ? (record(result).rows as unknown[]) : [];
  return {
    filter,
    rows: rows.map(record).map((row) => {
      const fields = record(row.fields);
      return {
        id: text(row.id),
        at: text(fields.timestamp),
        name: text(fields[plan.nameField]),
        values: plan.columns.map((column) => capturedValue(fields[column.key])),
        traceId: text(fields.trace_id),
        spanId: text(fields.span_id),
        codeFunction: text(fields['code.function.name']),
        codeFile: text(fields['code.file.path']),
        codeLine: text(fields['code.line.number']),
        environment: text(fields[ENVIRONMENT_FIELD]),
        revision: refRevision(fields[REFS_FIELD], observationId),
      };
    }),
  };
}

/** How many of the latest records the page lists (newest first, over the last day). */
export const LATEST_LIMIT = 8;

/**
 * The observation's latest records over the last day, newest first (at most `LATEST_LIMIT`), with
 * the code point, environment and publication each carries.
 */
export function readLatest(
  query: QueryTelemetry,
  scope: ObservationScopeRef,
  observationId: string,
  plan: LatestPlan,
  signal: AbortSignal
) {
  return readRecords(query, scope, observationId, plan, signal, { limit: LATEST_LIMIT });
}

/**
 * One record a link names (`?event=`) that is no longer among the latest: a log by its `id`, a
 * span by its `span_id` (a span row's id), over the last day. No rows when it is gone.
 */
export function readRecord(
  query: QueryTelemetry,
  scope: ObservationScopeRef,
  observationId: string,
  plan: LatestPlan,
  id: string,
  signal: AbortSignal
) {
  const extra = facetClause(plan.signal === 'logs' ? 'id' : 'span_id', id);
  return readRecords(query, scope, observationId, plan, signal, { limit: 1, extra });
}

export type TraceSpanRow = {
  id: string;
  parent: string;
  name: string;
  service: string;
  duration: number;
};

/** The spans of the trace a record belongs to, parent before child, as Explore reads a trace. */
export async function readTraceAround(
  query: QueryTelemetry,
  traceId: string,
  around: string,
  signal: AbortSignal
) {
  const at = Date.parse(around);
  const start = at - HOUR;
  const end = Math.min(at + HOUR, Date.now());
  if (start >= end) {
    return { spans: [], totalSpans: 0, truncated: false };
  }
  const document = {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'trace',
    traceId,
    range: { start: new Date(start).toISOString(), end: new Date(end).toISOString() },
  };
  const result = record(await runQuery(query, document, signal));
  const spans = (Array.isArray(result.spans) ? result.spans : []).map(record).map(
    (span): TraceSpanRow => ({
      id: text(span.id),
      parent: text(span.parent),
      name: text(span.name),
      service: text(span.service),
      duration: typeof span.duration === 'number' ? span.duration : Number.NaN,
    })
  );
  const truncated = result.truncated === true;
  const totalSpans =
    truncated && typeof result.totalSpans === 'number' && Number.isSafeInteger(result.totalSpans)
      ? result.totalSpans
      : spans.length;
  return { spans, totalSpans, truncated };
}

/** The panel lists at most this many spans of a trace. */
export const TRACE_ROWS = 20;

/**
 * The spans the panel lists: all of a small trace; of a larger one, the record's own span and
 * its nearest ancestors, then the trace's first spans, `max` in all, in trace order.
 */
export function traceRows(spans: readonly TraceSpanRow[], selected: string, max = TRACE_ROWS) {
  if (spans.length <= max) {
    return [...spans];
  }
  const byId = new Map(spans.map((span) => [span.id, span]));
  const keep = new Set<string>();
  for (
    let span = byId.get(selected);
    span && !keep.has(span.id) && keep.size < max;
    span = byId.get(span.parent)
  ) {
    keep.add(span.id);
  }
  for (const span of spans) {
    if (keep.size >= max) {
      break;
    }
    keep.add(span.id);
  }
  return spans.filter((span) => keep.has(span.id));
}
