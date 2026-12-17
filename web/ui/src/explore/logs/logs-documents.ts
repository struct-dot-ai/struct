import type { SeriesPoint } from '../../charts/telemetry-chart';
import type { RangePoint } from '../../redesign/rangeChartSpec';
import {
  isExploreRecord,
  logColumns,
  starterLogs,
  type BuilderDocument,
  type ExploreDocument,
} from '../../telemetry/explore-document';
import { readValue, type RawRow } from '../../telemetry/explore-results';

const listFields = new Set<string>(logColumns.map(([field]) => field));

function quote(value: string): string {
  return `'${value.replace(/\\/g, '\\\\').replace(/'/g, "\\'")}'`;
}

/**
 * A raw logs result fits the log list when it returns `timestamp` and `body` and only the
 * starter's columns; any other raw result shows in the raw table.
 */
export function fitsLogList(document: ExploreDocument | undefined, rows: readonly RawRow[]) {
  const queries = document?.queries;
  const query = Array.isArray(queries) && queries.length === 1 ? (queries[0] as unknown) : null;
  if (!isExploreRecord(query) || query.signal !== 'logs' || !Array.isArray(query.select)) {
    return false;
  }
  const select = query.select as unknown[];
  return (
    select.every((field) => typeof field === 'string' && listFields.has(field)) &&
    select.includes('timestamp') &&
    select.includes('body') &&
    rows.every((row) => 'timestamp' in row.fields)
  );
}

/** A log's time, kept as written (nanoseconds and all) when it is a valid time. */
export function logTime(row: RawRow): string | null {
  const text = readValue(row.fields.timestamp).text;
  return row.id && Number.isFinite(Date.parse(text)) ? text : null;
}

/** The key a listed log's own reads use (its full read, trace, Nearby and span details). */
export function detailKey(row: RawRow): string | null {
  const at = logTime(row);
  return at ? JSON.stringify([row.id, at]) : null;
}

/** Of the logs' reads, those of the logs still `listed`: a log that left takes its reads along. */
export function keepListed<T>(
  reads: Record<string, T>,
  listed: ReadonlySet<string>
): Record<string, T> {
  return Object.fromEntries(Object.entries(reads).filter(([key]) => listed.has(key)));
}

/** The log volume's buckets as the range chart reads them: each bucket's count, summed over groups. */
export function volumePoints(points: readonly SeriesPoint[]): RangePoint[] {
  const byBucket = new Map<number, number>();
  for (const point of points) {
    const at = Date.parse(point.bucket);
    const count = Object.values(point.values).reduce<number>((sum, v) => sum + (v ?? 0), 0);
    byBucket.set(at, (byBucket.get(at) ?? 0) + count);
  }
  return [...byBucket.entries()].sort(([a], [b]) => a - b).map(([at, value]) => ({ at, value }));
}

/** Nearby: what a log's neighbours share with it. A scope the log has no value for is hidden. */
export type NearScope = 'pod' | 'service' | 'trace';
export const NEAR_SCOPES: ReadonlyArray<{ scope: NearScope; label: string }> = [
  { scope: 'pod', label: 'pod' },
  { scope: 'service', label: 'service' },
  { scope: 'trace', label: 'trace' },
];
/** Logs Nearby shows on each side at first, and how many more Earlier or Later adds. */
export const NEARBY_FIRST = 4;
export const NEARBY_STEP = 5;
/** The most logs Nearby reads on one side: a query's largest row limit. */
export const NEARBY_MOST = 1_000;
/** How far either side of the log Nearby looks. */
export const NEARBY_WINDOW_MS = 3_600_000;

/** One side's row limit after `steps` choices of Earlier or Later. */
export function nearbyLimit(steps: number): number {
  return Math.min(NEARBY_FIRST + steps * NEARBY_STEP, NEARBY_MOST);
}

/**
 * A log's time cut to the microsecond, the finest time a query's range takes, in UTC; null when it
 * is not a time. Nearby splits its two reads there, so a log earlier in the same millisecond reads
 * before the selected one.
 */
export function rangeInstant(text: string): string | null {
  const at = Date.parse(text);
  if (!Number.isFinite(at)) {
    return null;
  }
  const fraction = /\d{2}:\d{2}:\d{2}\.(\d+)/.exec(text)?.[1] ?? '';
  return `${new Date(at).toISOString().slice(0, 23)}${fraction.slice(3, 6).padEnd(3, '0')}Z`;
}

export function nearbyFilter(scope: NearScope, value: string): string {
  if (scope === 'pod') {
    return `resource.k8s.pod.name = ${quote(value)}`;
  }
  return scope === 'service' ? `service.name = ${quote(value)}` : `trace_id = ${quote(value)}`;
}

function nearbyQuery(filter: string, direction: 'asc' | 'desc', limit: number) {
  return {
    ...starterLogs().queries[0],
    name: direction === 'desc' ? 'before' : 'after',
    filter,
    // Logs at the same time keep one order, by id, on both sides and across reads.
    order: [
      { by: 'timestamp', direction },
      { by: 'id', direction },
    ],
    limit,
  };
}

/**
 * Nearby's two reads around a log at `at`: the `before` logs just earlier (newest first, within
 * the hour before) and the `after` logs from that moment on (oldest first, within the hour after,
 * without the log itself). Both share the scope's filter. They split at the log's own time to the
 * microsecond (`rangeInstant`): a log in the same microsecond reads after it, every time.
 */
export function nearbyDocuments(
  filter: string,
  id: string,
  at: string,
  before: number,
  after: number
): { before: ExploreDocument; after: ExploreDocument } {
  const moment = Date.parse(at);
  const iso = (ms: number) => new Date(ms).toISOString();
  const split = rangeInstant(at) ?? iso(moment);
  const base = { version: 'struct-condition/1', kind: 'query', result: 'raw' } as const;
  return {
    before: {
      ...base,
      range: { start: iso(moment - NEARBY_WINDOW_MS), end: split },
      queries: [nearbyQuery(filter, 'desc', before)],
    },
    after: {
      ...base,
      range: { start: split, end: iso(moment + NEARBY_WINDOW_MS) },
      queries: [nearbyQuery(`${filter} AND id != ${quote(id)}`, 'asc', after)],
    },
  };
}

/** "Open these in Logs": the scope's logs from the first shown to just after the last. */
export function nearbyLogsDocument(filter: string, first: string, last: string): BuilderDocument {
  const starter = starterLogs({
    start: new Date(Date.parse(first)).toISOString(),
    end: new Date(Date.parse(last) + 1).toISOString(),
  });
  return { ...starter, queries: [{ ...starter.queries[0], filter }] };
}

/** How often live tail asks for newer logs, for an open Logs tab. */
export const LIVE_INTERVAL_MS = 5_000;
/** The most rows one page of a live read returns. */
export const LIVE_LIMIT = 100;
/** The most new logs live tail keeps, as the design's prototype does; older ones leave the list. */
export const LIVE_KEEP = 240;
/**
 * The most pages one live read follows: enough to hold the `LIVE_KEEP` new logs the list keeps.
 * At most 3 requests every 5 seconds, 36 a minute; 12 while each first page reaches the known logs.
 */
export const LIVE_PAGES = Math.ceil(LIVE_KEEP / LIVE_LIMIT);

/**
 * Live tail's read: the run's query over the time since its newest shown log (and a minute more),
 * newest first. The range is relative, so the server's clock decides now; the caller keeps the
 * rows at or after that log that it has not shown yet.
 */
export function tailDocument(
  document: BuilderDocument,
  newest: number,
  now: number
): ExploreDocument {
  const [query] = document.queries;
  const seconds = Math.max(60, Math.ceil((now - newest) / 1000) + 60);
  return {
    ...document,
    range: { last: `${seconds}s` },
    queries: [{ ...query, order: [{ by: 'timestamp', direction: 'desc' }], limit: LIVE_LIMIT }],
  };
}

/** A log's time in ms, or null; nanoseconds past the millisecond are dropped. */
export function logMs(row: RawRow): number | null {
  const at = Date.parse(readValue(row.fields.timestamp).text);
  return Number.isFinite(at) ? at : null;
}
