/**
 * `struct telemetry query`, `describe`, `guide`, `span` and `log`: read telemetry with Struct's
 * query language. `span` and `log` read one stored row in full: each builds a `raw` query document
 * with `select: ["*"]` and runs it like `query`.
 *
 * `struct telemetry services`: which services have telemetry records in the window, and the
 * age of the newest record for each signal (traces, logs, metrics). The window uses the
 * records' own timestamps (when the service produced them), not when Struct received them.
 * A read over `GET /api/telemetry/services`; any member may run it. Exits 1 with
 * `no_telemetry` when no records fall in the window, so a setup script can wait on it.
 */

import {
  describeTelemetry,
  getTelemetryGuide,
  listTelemetryServicesTelemetryServicesGet,
  queryTelemetry,
} from '../observability/client.js';
import type {
  TelemetryQueryResponse,
  DescribeTelemetryLookback,
  DescribeTelemetrySignal,
  TelemetrySignalArrival,
} from '../generated/cloud.js';
import { once } from 'node:events';
import { setTimeout as sleep } from 'node:timers/promises';
import { ApiError } from '../api/errors.js';
import { readTextInput } from '../cli/input.js';
import { TIMEOUTS } from '../observability/timeouts.js';
import { type Credential, edition, resolveCredential } from '../observability/edition.js';
import { CliError, info, isJsonOutput, plainText, result, usageError } from '../cli/runtime.js';
import { integerOption, parseSince } from '../cli/validation.js';
import { selectedCommand, terminalCommand } from '../config/target.js';

const MIN_WINDOW_SECONDS = 60;
const MAX_WINDOW_SECONDS = 30 * 86_400;

export interface TelemetryServicesOptions {
  since?: string;
}

/** `--since` as a window in whole seconds back from `now` (default 24 hours). */
export function sinceSeconds(value: string | undefined, now = Date.now()): number {
  if (value === undefined) return 86_400;
  // Check the exact age before rounding, so 59.5 seconds ago is refused, not sent as 60.
  const seconds = (now - Date.parse(parseSince(value, now))) / 1000;
  if (seconds < MIN_WINDOW_SECONDS || seconds > MAX_WINDOW_SECONDS) {
    throw usageError('--since must be between 1 minute and 30 days ago (Struct keeps 30 days).');
  }
  return Math.ceil(seconds);
}

function windowLabel(seconds: number): string {
  if (seconds % 86_400 === 0) return seconds === 86_400 ? '24 hours' : `${seconds / 86_400} days`;
  if (seconds % 3600 === 0) return seconds === 3600 ? '1 hour' : `${seconds / 3600} hours`;
  const minutes = Math.round(seconds / 60);
  return minutes === 1 ? '1 minute' : `${minutes} minutes`;
}

/** "just now", "5m ago", "3h ago", "2d ago"; "none" when the signal has no records in the window. */
export function age(signal: TelemetrySignalArrival | null | undefined, now = Date.now()): string {
  if (!signal) return 'none';
  const seconds = Math.max(0, Math.floor((now - Date.parse(signal.lastSeenAt)) / 1000));
  if (seconds < 60) return 'just now';
  if (seconds < 3600) return `${Math.floor(seconds / 60)}m ago`;
  if (seconds < 86_400) return `${Math.floor(seconds / 3600)}h ago`;
  return `${Math.floor(seconds / 86_400)}d ago`;
}

export async function telemetryServicesCommand(options: TelemetryServicesOptions): Promise<void> {
  const window = sinceSeconds(options.since);
  const credential = await resolveCredential();
  const response = await edition().call(
    (request) => listTelemetryServicesTelemetryServicesGet({ since_seconds: window }, request),
    credential,
    'observability'
  );
  if (response.services.length === 0) {
    throw new CliError(
      'no_telemetry',
      `Struct has no telemetry records with timestamps in the last ${windowLabel(window)}. ` +
        'Check the ingest key and endpoint: https://docs.struct.ai/send-your-data'
    );
  }
  if (response.truncated) {
    info(`Showing the first ${response.services.length} services by name.`);
  }
  if (isJsonOutput()) {
    result(response);
    return;
  }
  const rows = [
    ['SERVICE', 'TRACES', 'LOGS', 'METRICS'],
    ...response.services.map((service) => [
      plainText(service.serviceName) || '(no name)',
      age(service.traces),
      age(service.logs),
      age(service.metrics),
    ]),
  ];
  const widths = rows[0].map((_, column) => Math.max(...rows.map((row) => row[column].length)));
  result(
    null,
    rows
      .map((row) =>
        row
          .map((cell, column) => cell.padEnd(widths[column]))
          .join('  ')
          .trimEnd()
      )
      .join('\n')
  );
}

export interface TelemetryQueryOptions {
  document?: string;
  file?: string;
  /** Removed in CLI 5: kept so the old flag gets a pointer to the replacement. */
  sql?: string;
  /** Follow `nextCursor` to the end of a raw, table or trace_summary result, one row per stdout line. */
  all?: boolean;
  /** With `--all`: stop once this many rows are written (checked after each page). */
  maxRows?: string;
}

/** `--all` stops after the page that reaches this many rows unless `--max-rows` says otherwise. */
export const DEFAULT_MAX_ROWS = 10_000;
export const MAX_MAX_ROWS = 1_000_000;
/** `--all` waits out a 429 or 503 at most this many times in a row for one page... */
export const MAX_PAGE_RETRIES = 5;
/** ...each time for its `Retry-After`, or 5 s without one; a longer wait stops the command instead. */
export const MAX_RETRY_WAIT_SECONDS = 60;
export const DEFAULT_RETRY_WAIT_SECONDS = 5;
/** The results that page with `nextCursor`; every other result is whole in one response. */
const PAGED_RESULTS = new Set(['raw', 'table', 'trace_summary']);

const QUERY_LANGUAGE_DOCS = 'https://docs.struct.ai/observability/query-language';
const MAX_QUERY_DOCUMENT_CHARS = 65_536;

function parseQueryDocument(text: string): Record<string, unknown> {
  if (!text.trim() || Array.from(text).length > MAX_QUERY_DOCUMENT_CHARS) {
    throw usageError('A query document must contain 1–65,536 characters.');
  }
  let document: unknown;
  try {
    document = JSON.parse(text);
  } catch {
    throw usageError(`The query document isn't valid JSON. See ${QUERY_LANGUAGE_DOCS}`);
  }
  if (!document || typeof document !== 'object' || Array.isArray(document)) {
    throw usageError(`A query document is a JSON object. See ${QUERY_LANGUAGE_DOCS}`);
  }
  return document as Record<string, unknown>;
}

export async function telemetryQueryCommand(options: TelemetryQueryOptions): Promise<void> {
  if (options.sql !== undefined) {
    throw usageError(
      `Struct no longer runs SQL queries. Write a query document with --document or --file: ${QUERY_LANGUAGE_DOCS}`
    );
  }
  if ((options.document === undefined) === (options.file === undefined)) {
    throw usageError('Provide exactly one of --document <json> or --file <path> (- reads stdin).');
  }
  if (options.maxRows !== undefined && !options.all) {
    throw usageError('--max-rows applies only with --all.');
  }
  const maxRows = integerOption('--max-rows', options.maxRows, 1, MAX_MAX_ROWS) ?? DEFAULT_MAX_ROWS;
  const document = parseQueryDocument(options.document ?? (await readTextInput(options.file!)));
  if (options.all) {
    await queryEveryPage(document, maxRows);
    return;
  }
  const [response, text] = await runQueryDocument(document);
  printHistoryNotes(response);
  if (typeof response.result?.nextCursor === 'string') {
    // Still a result (exit 0); the note goes to stderr so stdout stays the response.
    info(
      'More rows match than this page holds. For the next page, run the same document with ' +
        '"cursor" set to result.nextCursor in one of its queries.'
    );
  }
  result(response, text);
}

/** Each `plan.historyNotes` line on stderr: part of a query's range is older than Struct holds, or
 * couldn't be checked. Still a result (exit 0). */
function printHistoryNotes(response: TelemetryQueryResponse): void {
  const historyNotes = response.plan?.historyNotes;
  for (const note of Array.isArray(historyNotes) ? historyNotes : []) {
    if (typeof note === 'string') info(`Query history: ${plainText(note)}`);
  }
}

/** Run a query document; refusals become CLI errors, names Struct couldn't check a warning. */
async function runQueryDocument(
  document: Record<string, unknown>
): Promise<[TelemetryQueryResponse, string]> {
  const credential = await resolveCredential();
  const response = await edition().call(
    (request) => queryTelemetry({ document }, { ...request, timeout: TIMEOUTS.TELEMETRY_QUERY_MS }),
    credential,
    'observability'
  );
  return [checkedResponse(response), JSON.stringify(response, null, 2)];
}

/** A query response that answered: `ok: false` and `error` become CLI errors, unchecked names a warning. */
export function checkedResponse(
  response: TelemetryQueryResponse,
  warnUnchecked = true
): TelemetryQueryResponse {
  if (!response.ok) {
    const errors = response.errors ?? [];
    throw new CliError('query_invalid', errors.join('\n') || 'The query document is invalid.', 1, {
      errors,
    });
  }
  if (response.error) throw new CliError('telemetry_query_rejected', response.error);
  const unchecked = response.namesUnchecked?.names ?? [];
  if (unchecked.length && warnUnchecked) {
    // Still a result (exit 0), but a misspelled unchecked name would read as no data.
    const names = unchecked
      .map((name) => plainText(`${name.name} (${name.signal}, ${name.reason})`))
      .join(', ');
    info(
      `Struct couldn't check these names against your telemetry: ${names}. ` +
        `Confirm them with \`${selectedCommand()} telemetry describe\` before trusting an empty result.`
    );
  }
  return response;
}

/**
 * `telemetry query --all`: read a raw, table or trace_summary result to its end, following `nextCursor` as the
 * paging decision has it: the same document, with each page's `nextCursor` as
 * `cursor` in one query (the one that already carries a `cursor` string, else the first). Each row goes to
 * stdout as one JSON line as its page arrives, in the result's order. A 429 or 503 is waited out
 * (`Retry-After`, at most `MAX_PAGE_RETRIES` times a page, each wait at most
 * `MAX_RETRY_WAIT_SECONDS`). It ends with one stderr line, and with `--json` one last stdout
 * line: `{"complete": true, ...}` at the end (exit 0), or the error at the row cap, on a failure
 * (its own exit code) or on SIGINT/SIGTERM, with the `cursor` to continue from when one exists. A
 * failure other than a signal on the first request of a document without a starting cursor is
 * thrown as the command without `--all` would report it.
 */
async function queryEveryPage(document: Record<string, unknown>, maxRows: number): Promise<void> {
  if (typeof document.result === 'string' && !PAGED_RESULTS.has(document.result)) {
    throw usageError(
      `--all reads raw, table and trace_summary results page by page; a ${plainText(document.result)} result ` +
        'comes back whole in one response, so run it without --all.'
    );
  }
  const queries = Array.isArray(document.queries) ? (document.queries as unknown[]) : [];
  const carrier = Math.max(
    0,
    queries.findIndex((query) => isObject(query) && typeof query.cursor === 'string')
  );
  const query = isObject(queries[carrier]) ? queries[carrier] : {};
  const queryName = typeof query.name === 'string' ? query.name : String(carrier);
  let cursor = typeof query.cursor === 'string' ? query.cursor : undefined;
  const credential = await resolveCredential();
  const stop = new AbortController();
  const onSignal = () => stop.abort();
  process.on('SIGINT', onSignal);
  process.on('SIGTERM', onSignal);
  let rows = 0;
  let pages = 0;
  const count = () =>
    `${rows} ${rows === 1 ? 'row' : 'rows'} in ${pages} ${pages === 1 ? 'page' : 'pages'}`;
  const resume = () =>
    cursor === undefined
      ? 'To continue, run it again as it was.'
      : `To continue, run the same document with --all and "cursor": ${JSON.stringify(cursor)} ` +
        `in query ${JSON.stringify(queryName)}.`;
  const stopped = (error: CliError, why: string, continuable = true): CliError => {
    const message = `${why} after ${count()}.${continuable ? ` ${resume()}` : ''}`;
    if (isJsonOutput()) info(message); // the stdout line is the JSON error; this is the line for people
    return new CliError(error.code, message, error.exitCode, {
      ...error.details,
      rows,
      pages,
      ...(continuable && cursor !== undefined ? { cursor, cursorQuery: queryName } : {}),
    });
  };
  try {
    for (;;) {
      let page: TelemetryQueryResponse;
      try {
        page = await queryPage(credential, withCursor(document, carrier, cursor), pages + 1, stop);
        page = checkedResponse(page, pages === 0);
        // Every page reads the first page's window, so its history notes are said once.
        if (pages === 0) printHistoryNotes(page);
      } catch (error) {
        if (stop.signal.aborted) {
          throw stopped(new CliError('cancelled', 'Stopped by a signal'), 'Stopped by a signal');
        }
        // Nothing read yet and nothing to resume: the error as the command without --all reports it.
        if (!(error instanceof CliError) || (pages === 0 && cursor === undefined)) throw error;
        throw stopped(error, `${error.message.replace(/\.?\s*$/u, '')}. Stopped`);
      }
      pages++;
      const found = page.result?.rows ?? page.result?.traces; // a trace_summary result's rows are `traces`
      const list = Array.isArray(found) ? found : [];
      const next = page.result?.nextCursor;
      // The page's rows are handed to stdout whole; once handed over they are written (the entry point
      // flushes stdout before it exits), so they count, and the cursor moves past them.
      const handed = list.length
        ? process.stdout.write(`${list.map((row) => JSON.stringify(row)).join('\n')}\n`)
        : true;
      rows += list.length;
      if (typeof next === 'string') cursor = next;
      if (!handed) {
        // Backpressure: read no further page until a slow reader has taken this one.
        try {
          await once(process.stdout, 'drain', { signal: stop.signal });
        } catch (error) {
          if (stop.signal.aborted) {
            // The page's rows still reach stdout: continue from its nextCursor, or from nothing when it had none.
            throw stopped(
              new CliError('cancelled', 'Stopped by a signal'),
              'Stopped by a signal',
              typeof next === 'string'
            );
          }
          throw error;
        }
      }
      if (typeof next !== 'string') {
        if (page.result?.truncated === true) {
          throw stopped(
            new CliError('telemetry_query_incomplete', ''),
            'Struct cannot continue this result: more rows match, but the last page has no nextCursor ' +
              '(narrow the filter or range to read them). Stopped',
            false
          );
        }
        info(`End of result: ${count()}.`);
        result({ complete: true, rows, pages });
        return;
      }
      if (rows >= maxRows) {
        throw stopped(
          new CliError('row_cap_reached', ''),
          `Stopped at the row cap (--max-rows ${maxRows}) with more rows to read`
        );
      }
    }
  } finally {
    process.off('SIGINT', onSignal);
    process.off('SIGTERM', onSignal);
  }
}

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

/** `document` with `cursor` in its query at `index`; the first page sends the document as it was. */
function withCursor(
  document: Record<string, unknown>,
  index: number,
  cursor: string | undefined
): Record<string, unknown> {
  if (cursor === undefined || !Array.isArray(document.queries)) return document;
  const queries = (document.queries as unknown[]).map((query, i) =>
    i === index && isObject(query) ? { ...query, cursor } : query
  );
  return { ...document, queries };
}

/** One page, waiting out a 429 or 503 for its `Retry-After` (bounded); a signal stops the request or the wait. */
async function queryPage(
  credential: Credential,
  document: Record<string, unknown>,
  page: number,
  stop: AbortController
): Promise<TelemetryQueryResponse> {
  for (let retry = 1; ; retry++) {
    try {
      return await edition().call(
        (request) =>
          queryTelemetry(
            { document },
            { ...request, timeout: TIMEOUTS.TELEMETRY_QUERY_MS, signal: stop.signal }
          ),
        credential,
        'observability'
      );
    } catch (error) {
      const busy = error instanceof ApiError && (error.status === 429 || error.status === 503);
      if (!busy || stop.signal.aborted || retry > MAX_PAGE_RETRIES) throw error;
      const wait = error.retryAfterSeconds ?? DEFAULT_RETRY_WAIT_SECONDS;
      if (wait > MAX_RETRY_WAIT_SECONDS) throw error;
      info(
        `Struct answered HTTP ${error.status} (${error.code}) for page ${page}; waiting ${wait} s, ` +
          `then trying again (${retry} of ${MAX_PAGE_RETRIES}).`
      );
      await sleep(wait * 1000, undefined, { signal: stop.signal });
    }
  }
}

export interface TelemetryDescribeOptions {
  search?: string;
  service?: string;
  field?: string;
  lookback?: DescribeTelemetryLookback;
  page?: string;
  pageSize?: string;
}

export async function telemetryDescribeCommand(
  signal: DescribeTelemetrySignal,
  options: TelemetryDescribeOptions
): Promise<void> {
  const page = integerOption('--page', options.page, 1, 1_000_000);
  const pageSize = integerOption('--page-size', options.pageSize, 5, 100);
  const credential = await resolveCredential();
  const response = await edition().call(
    (request) =>
      describeTelemetry(
        {
          signal,
          search: options.search,
          service: options.service,
          field: options.field,
          lookback: options.lookback,
          page,
          pageSize,
        },
        { ...request, timeout: TIMEOUTS.MONITOR_QUERY_MS }
      ),
    credential,
    'observability'
  );
  if (response.error) throw new CliError('telemetry_query_rejected', response.error);
  result(response, JSON.stringify(response, null, 2));
}

export async function telemetryGuideCommand(topic: string | undefined): Promise<void> {
  const credential = await resolveCredential();
  const response = await edition().call(
    (request) => getTelemetryGuide({ topic }, { ...request, timeout: TIMEOUTS.MONITOR_QUERY_MS }),
    credential,
    'observability'
  );
  if (response.error) {
    throw new CliError('unknown_topic', response.error, 1, { examples: response.examples });
  }
  const examples = Object.entries(response.examples ?? {})
    .map(([name, summary]) => `  ${name}: ${summary}`)
    .join('\n');
  const human = response.text ?? `${response.guide ?? ''}\n\nWorked examples:\n${examples}`;
  result(response, human);
}

export interface TelemetryRowOptions {
  since?: string;
  /** `log` only: the row's `timestamp`; reads the 2 seconds around it instead of `--since`. */
  at?: string;
}

/** `--at`: the absolute range [at - 1 s, at + 1 s), whatever the row's age within retention. */
function aroundRange(at: string): { start: string; end: string } {
  const refused = () =>
    usageError(
      "--at takes the row's `timestamp` from a raw query, an ISO-8601 time with a time zone (e.g. 2026-11-16T10:00:00.123456Z)."
    );
  // A time of day and a zone are required; parseSince refuses impossible calendar dates.
  if (!/T.*(Z|[+-]\d\d:?\d\d)$/iu.test(at)) throw refused();
  let ms: number;
  try {
    ms = Date.parse(parseSince(at));
  } catch {
    throw refused();
  }
  return {
    start: new Date(ms - 1000).toISOString(),
    end: new Date(ms + 1000).toISOString(),
  };
}

/** A trace, span or log row id as a query filter's quoted text: ids are letters, digits, `_` and `-`. */
function rowId(kind: string, id: string): string {
  if (!/^[A-Za-z0-9_-]{1,128}$/u.test(id)) {
    throw usageError(
      kind === 'log row'
        ? `Give a log row id: the \`id\` of a raw logs row from \`${terminalCommand()} telemetry query\`.`
        : `Give a ${kind} id from a telemetry query result.`,
      'invalid_id'
    );
  }
  return `'${id}'`;
}

/**
 * Read one stored row in full: a raw query with select ["*"] over the last `--since`.
 * A span is found through the TraceId index whatever the window; a log row's id is a hash
 * ClickHouse computes for every log in the window (about 3 s an hour on a busy workspace),
 * so `log` looks back 1 hour unless told otherwise, and `--at` reads only the row's own
 * 2 seconds, which reaches a row of any age.
 */
async function readFullRow(
  signal: 'traces' | 'logs',
  filter: string,
  what: string,
  options: TelemetryRowOptions
): Promise<void> {
  if (options.at !== undefined && options.since !== undefined) {
    throw usageError('Give --at or --since, not both.');
  }
  const around = options.at === undefined ? undefined : aroundRange(options.at);
  const seconds =
    options.since === undefined && signal === 'logs' ? 3600 : sinceSeconds(options.since);
  const document = {
    version: 'struct-condition/1',
    kind: 'query',
    range: around ?? { last: `${seconds}s` },
    result: 'raw',
    queries: [{ name: 'row', signal, filter, select: ['*'], limit: 1 }],
  };
  const [response, human] = await runQueryDocument(document);
  const rows = (response.result as { rows?: unknown[] } | null | undefined)?.rows ?? [];
  if (rows.length === 0) {
    throw new CliError(
      'not_found',
      around
        ? `No ${what} within a second of ${options.at}.`
        : signal === 'logs'
          ? `No ${what} in the last ${windowLabel(seconds)}. Pass --at with the row's timestamp ` +
            '(any age), or widen --since a few hours (each hour of logs adds a few seconds).'
          : `No ${what} in the last ${windowLabel(seconds)}. Widen the window with --since (up to 30 days).`
    );
  }
  result(response, human);
}

export async function telemetrySpanCommand(
  traceId: string,
  spanId: string,
  options: TelemetryRowOptions = {}
): Promise<void> {
  const filter = `trace_id = ${rowId('trace', traceId)} AND span_id = ${rowId('span', spanId)}`;
  await readFullRow('traces', filter, `span ${spanId} in trace ${traceId}`, options);
}

export async function telemetryLogCommand(
  id: string,
  options: TelemetryRowOptions = {}
): Promise<void> {
  await readFullRow('logs', `id = ${rowId('log row', id)}`, `log row ${id}`, options);
}
