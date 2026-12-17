import { isRecord } from '../services/documents';

/**
 * The span list's columns: each field the Spans starter selects, in order, with its name in a
 * column picker. What a row shows (its start, service, name, kind, status and duration) and what
 * opening it needs (its trace and span).
 */
export const spanColumns = [
  ['timestamp', 'Time'],
  ['service.name', 'Service'],
  ['span.name', 'Span name'],
  ['kind', 'Kind'],
  ['status', 'Status'],
  ['duration', 'Duration (ms)'],
  ['trace_id', 'Trace ID'],
  ['span_id', 'Span ID'],
] as const;

export type SpansDocument<R> = {
  version: 'struct-condition/1';
  kind: 'query';
  range: R;
  result: 'raw';
  queries: [{ name: string; signal: 'traces'; select: string[]; limit: number }];
};

/**
 * The Spans starter: raw span rows over `range` with the span list's columns, 100 at most. It sets
 * no `order`, so the newest rows come first.
 */
export function starterSpans<R>(range: R): SpansDocument<R> {
  return {
    version: 'struct-condition/1',
    kind: 'query',
    range,
    result: 'raw',
    queries: [
      {
        name: 'spans',
        signal: 'traces',
        select: spanColumns.map(([field]) => field),
        limit: 100,
      },
    ],
  };
}

/** One row of a raw result: its id, and its fields by the names the query selected. */
export type RawRow = { id: string; fields: Record<string, unknown> };

function isRawRow(value: unknown): value is RawRow {
  return isRecord(value) && typeof value.id === 'string' && isRecord(value.fields);
}

/** A paged answer's `nextCursor`, when it has one. */
export function nextCursor(payload: Record<string, unknown>): string | undefined {
  return typeof payload.nextCursor === 'string' && payload.nextCursor
    ? payload.nextCursor
    : undefined;
}

/**
 * A raw result's rows, whether more rows matched than it holds (`truncated`), and the cursor of
 * its next page; null for any other payload.
 */
export function readRawRows(
  payload: unknown
): { rows: RawRow[]; truncated: boolean; cursor: string | undefined } | null {
  if (isRecord(payload) && Array.isArray(payload.rows) && payload.rows.every(isRawRow)) {
    return {
      rows: payload.rows,
      truncated: payload.truncated === true,
      cursor: nextCursor(payload),
    };
  }
  return null;
}

const spanListFields = new Set<string>(spanColumns.map(([field]) => field));

/**
 * Raw span rows fit the span list when the document's one query reads traces and selects the
 * Spans starter's columns, in any order, and every row has its `timestamp`. Any other raw result,
 * a narrower or a wider projection among them, does not.
 */
export function fitsSpanList(
  document: Record<string, unknown> | undefined,
  rows: readonly RawRow[]
) {
  const queries = document?.queries;
  const query = Array.isArray(queries) && queries.length === 1 ? (queries[0] as unknown) : null;
  if (!isRecord(query) || query.signal !== 'traces' || !Array.isArray(query.select)) {
    return false;
  }
  const select = query.select as unknown[];
  return (
    select.length === spanListFields.size &&
    select.every((field) => typeof field === 'string' && spanListFields.has(field)) &&
    new Set(select).size === spanListFields.size &&
    rows.every((row) => 'timestamp' in row.fields)
  );
}

/** A raw value as text: a cut value's kept text with its full length, a string, or JSON. */
export function formatExploreValue(value: unknown): { text: string; originalLength?: number } {
  if (isRecord(value) && value.truncated === true && typeof value.content === 'string') {
    return {
      text: value.content,
      originalLength: typeof value.original_length === 'number' ? value.original_length : undefined,
    };
  }
  if (typeof value === 'string') {
    return { text: value };
  }
  return { text: value == null ? '—' : JSON.stringify(value) };
}

/** A raw value as text, with nothing for a missing or null one. */
export function readValue(value: unknown): { text: string; originalLength?: number } {
  return value == null ? { text: '' } : formatExploreValue(value);
}

/** A row's value under its projected name or, for `select: ['*']`, its stored column name. */
export function rowText(row: RawRow, projected: string, stored: string): string {
  return readValue(row.fields[projected]).text || readValue(row.fields[stored]).text;
}

/** React keys for rows by their ids: a repeated id gets `#2`, `#3` and so on. */
export function uniqueKeys(ids: readonly string[]): string[] {
  const seen = new Map<string, number>();
  return ids.map((id) => {
    const n = (seen.get(id) ?? 0) + 1;
    seen.set(id, n);
    return n === 1 ? id : `${id}#${n}`;
  });
}

const months = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];

/** A start's day (`Nov 28`) and time of day in UTC to the millisecond (`10:30:00.100Z`). */
export function startParts(start: string): { day: string; time: string } {
  const at = new Date(Date.parse(start));
  if (!Number.isFinite(at.getTime())) {
    return { day: '', time: start };
  }
  return {
    day: `${months[at.getUTCMonth()]} ${at.getUTCDate()}`,
    time: `${at.toISOString().slice(11, 23)}Z`,
  };
}

/** A start time in UTC to the millisecond: `Nov 28 10:30:00.100Z`. */
export function startText(start: string): string {
  const { day, time } = startParts(start);
  return day ? `${day} ${time}` : time;
}

/** A duration in milliseconds as the lists show it. */
export function durationText(ms: number): string {
  if (!Number.isFinite(ms)) {
    return '';
  }
  if (ms >= 1000) {
    return `${Number((ms / 1000).toFixed(3))} s`;
  }
  return `${Number(ms.toFixed(3))} ms`;
}

/** A span status that reads in the status red. */
export function isErrorStatus(status: string): boolean {
  return status.toLowerCase() === 'error';
}
