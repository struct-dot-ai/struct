import { MINUTE } from '../redesign/timeWords';
import type { RangePoint } from './parts';

/**
 * The Struct QL documents the Services pages read, and readers for their answers. Each document
 * is one telemetry read through `POST /api/telemetry/query`; the list stays within 3 reads and a detail within 8.
 * Struct runs every number: the page only adds rows up, sorts and formats.
 */

/** A query document as `POST /api/telemetry/query` takes it. */
export type QueryDocument = Record<string, unknown>;

/** A span of time in epoch milliseconds. */
export type TimeWindow = { from: number; to: number };

/** The spans that are a service's own requests: what it serves and what it consumes. */
export const SERVICE_SPANS = "kind IN ('server', 'consumer')";
/** How far back the inventory looks. */
export const LOOKBACK = '7d';
/** The most rows one table read returns: Struct QL's own cap on `limit`. */
export const ROWS_READ = 1000;

/** The steps a query may take, finest first. */
export const QUERY_STEPS =
  '1s 5s 10s 15s 30s 1m 5m 10m 15m 30m 1h 3h 6h 12h 1d 2d 3d 7d 14d 30d 61d 122d 366d'.split(' ');

const STEP_SECONDS: Record<string, number> = { s: 1, m: 60, h: 3600, d: 86400, w: 604800 };

/** A step's length in seconds: `5m` is 300; NaN when it isn't a step. */
export function durationSeconds(value: string) {
  return /^[1-9]\d{0,8}[smhdw]$/.test(value)
    ? Number(value.slice(0, -1)) * STEP_SECONDS[value.slice(-1)]
    : NaN;
}

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function quote(value: string): string {
  return `'${value.replace(/\\/g, '\\\\').replace(/'/g, "\\'")}'`;
}

const ISO_TIME = /^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2})(\.\d{1,9})?Z$/;

/** A filter key as the filter grammar lexes it; there is no quoted or escaped key. */
const FILTER_KEY_SEGMENT = '[a-zA-Z$_@{#][a-zA-Z0-9$_@#{}:\\-/]*';
const FILTER_KEY = new RegExp(
  `^${FILTER_KEY_SEGMENT}(?:\\.${FILTER_KEY_SEGMENT}|\\[\\]|\\[\\*\\]|\\.\\d+)*$`
);
/** Keywords the lexer reads before a key, so a key spelled exactly like one isn't a key. */
const FILTER_KEYWORDS =
  /^(?:i?like|between|exists?|regexp|contains?|in|not|and|or|has(?:token|any|all)?|search|catalog|true|false)$/i;

/** `field = 'value'` (or `!=`), quoted as the filter grammar reads it; null for a field no key can name. */
export function facetClause(field: string, value: string, exclude = false): string | null {
  if (!FILTER_KEY.test(field) || FILTER_KEYWORDS.test(field)) {
    return null;
  }
  const op = exclude ? '!=' : '=';
  if (field !== 'timestamp') {
    return `${field} ${op} ${quote(value)}`;
  }
  const match = ISO_TIME.exec(value);
  const seconds = match ? Date.parse(`${match[1]}Z`) / 1000 : NaN;
  return Number.isInteger(seconds) && match ? `${field} ${op} ${seconds}${match[2] ?? ''}` : null;
}

/**
 * A time-series group key's `label=value` pairs, unescaping the server's backslash, `|` and
 * `=` escapes; null when the key isn't in that form.
 */
export function groupFields(key: string): Array<[name: string, value: string]> | null {
  const fields = new Map<string, string>();
  let end = 0;
  const pairs = /((?:\\[\\|=]|[^\\|=])+)=((?:\\[\\|=]|[^\\|=])*)(?:\|(?=.)|$)/gsy;
  for (const pair of key.matchAll(pairs)) {
    const unescape = (text: string) => text.replace(/\\([\\|=])/g, '$1');
    fields.set(unescape(pair[1]), unescape(pair[2]));
    end += pair[0].length;
  }
  return end === key.length ? [...fields] : null;
}

type Range = { start: string; end: string };

function fixedRange(window: TimeWindow): Range {
  return { start: new Date(window.from).toISOString(), end: new Date(window.to).toISOString() };
}

/** The finest step that cuts `window` into at most `buckets` steps. */
export function stepFor(window: TimeWindow, buckets: number): string {
  const span = Math.max(1, window.to - window.from);
  return (
    QUERY_STEPS.find((step) => Math.ceil(span / (durationSeconds(step) * 1000)) <= buckets) ??
    QUERY_STEPS[QUERY_STEPS.length - 1]
  );
}

/** `service.name = '<name>'`, quoted as the filter grammar reads it. */
export function serviceClause(service: string): string {
  return facetClause('service.name', service) ?? 'service.name = ""';
}

function and(...clauses: string[]): string {
  return clauses.join(' AND ');
}

const ERROR = "status = 'error'";

/** requests, errors and their share: two queries and one formula, grouped by `groupBy`. */
function trafficQueries(filter: string, groupBy: string[], suffix = '', shift?: string) {
  const grouped = groupBy.length ? { groupBy } : {};
  const shifted = shift ? { shift } : {};
  return {
    queries: [
      {
        name: `requests${suffix}`,
        signal: 'traces',
        aggregation: 'rate()',
        filter,
        ...grouped,
        ...shifted,
      },
      {
        name: `errors${suffix}`,
        signal: 'traces',
        aggregation: 'rate()',
        filter: and(filter, ERROR),
        ...grouped,
        ...shifted,
      },
    ],
    formula: {
      name: `error_rate${suffix}`,
      expression: `errors${suffix} / requests${suffix} * 100`,
      unit: '%',
    },
  };
}

function p95Query(filter: string, groupBy: string[]) {
  return {
    name: 'p95',
    signal: 'traces',
    aggregation: 'p95(duration)',
    filter,
    ...(groupBy.length ? { groupBy } : {}),
  };
}

/**
 * Requests per second, the share in error and p95 per `groupBy` value, over the window: the
 * `ROWS_READ` values with the most requests, `truncated` when there were more.
 */
function trafficTable(filter: string, groupBy: string[], window: TimeWindow): QueryDocument {
  const traffic = trafficQueries(filter, groupBy);
  const [requests, errors] = traffic.queries;
  return {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'table',
    range: fixedRange(window),
    queries: [
      { ...requests, order: [{ by: requests.name, direction: 'desc' }], limit: ROWS_READ },
      errors,
      p95Query(filter, groupBy),
    ],
    formulas: [traffic.formula],
    output: ['requests', 'error_rate', 'p95'],
  };
}

export function servicesTableDocument(window: TimeWindow): QueryDocument {
  return trafficTable(SERVICE_SPANS, ['service.name'], window);
}
/** Every service that sent spans over the last 7 days, busiest first. */
export function inventoryDocument(): QueryDocument {
  return {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'table',
    range: { last: LOOKBACK },
    queries: [
      {
        name: 'spans',
        signal: 'traces',
        aggregation: 'count()',
        groupBy: ['service.name'],
        order: [{ by: 'spans', direction: 'desc' }],
        limit: ROWS_READ,
      },
    ],
  };
}

/** The error share of each service that needs attention, for the list's small charts. */
export function sparklinesDocument(services: string[], window: TimeWindow): QueryDocument {
  const named = services.map(serviceClause).join(' OR ');
  const traffic = trafficQueries(and(`(${named})`, SERVICE_SPANS), ['service.name']);
  return {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'time_series',
    range: fixedRange(window),
    step: stepFor(window, 60),
    queries: traffic.queries,
    formulas: [traffic.formula],
    output: ['error_rate'],
  };
}

/** Whether a table read stopped at its limit: more rows exist than it returned. */
export function isTruncated(result: unknown): boolean {
  return isRecord(result) && result.truncated === true;
}

export type TableRow = { group: Record<string, string>; values: Record<string, number | null> };

function readGroup(key: string): Record<string, string> {
  return Object.fromEntries(groupFields(key) ?? []);
}

function numberOrNull(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null;
}

function readValues(value: unknown): Record<string, number | null> {
  if (!isRecord(value)) {
    return {};
  }
  return Object.fromEntries(Object.entries(value).map(([key, v]) => [key, numberOrNull(v)]));
}

/** A `table` or `scalar` answer's rows. */
export function readTable(result: unknown): TableRow[] {
  if (!isRecord(result) || !Array.isArray(result.rows)) {
    return [];
  }
  return result.rows.flatMap((row: unknown) =>
    isRecord(row) && typeof row.group === 'string'
      ? [{ group: readGroup(row.group), values: readValues(row.values) }]
      : []
  );
}

/** A `time_series` answer as points per output, per group (`''` when it isn't grouped). */
export function readSeries(
  result: unknown,
  fields: readonly string[] = []
): Map<string, Map<string, RangePoint[]>> {
  const byGroup = new Map<string, Map<string, RangePoint[]>>();
  if (!isRecord(result) || !Array.isArray(result.points)) {
    return byGroup;
  }
  for (const point of result.points as unknown[]) {
    if (!isRecord(point) || typeof point.bucket !== 'string') {
      continue;
    }
    const at = Date.parse(point.bucket);
    if (!Number.isFinite(at)) {
      continue;
    }
    const group =
      typeof point.group === 'string' && fields.length
        ? (readGroup(point.group)[fields[0]] ?? '')
        : '';
    const outputs = byGroup.get(group) ?? new Map<string, RangePoint[]>();
    byGroup.set(group, outputs);
    for (const [output, value] of Object.entries(readValues(point.values))) {
      const points = outputs.get(output) ?? [];
      points.push({ at, value });
      outputs.set(output, points);
    }
  }
  for (const outputs of byGroup.values()) {
    for (const points of outputs.values()) {
      points.sort((a, b) => a.at - b.at);
    }
  }
  return byGroup;
}

/** The spans that are its calls out: what it asks of a database, a queue or another service. */
export const CALL_SPANS = "kind IN ('client', 'producer')";
export const VERSION_FIELD = 'resource.service.version';
/** The span of a deploy's comparison on either side. */
export const DEPLOY_SIDE_MS = 15 * MINUTE;
/** A document holds at most six queries, so one read compares at most three deploys. */
export const DEPLOYS_COMPARED = 3;

function versionClause(version: string): string {
  return facetClause(VERSION_FIELD, version) ?? `${VERSION_FIELD} = ""`;
}

/** One service's routes: its server spans by `http.route`. */
export function routesDocument(service: string, window: TimeWindow): QueryDocument {
  return trafficTable(and(serviceClause(service), "kind = 'server'"), ['http.route'], window);
}

/**
 * What one service calls: its client and producer spans by the address they call and the span's
 * name. Every output of a document shares one grouping and a span without a group field is left
 * out, so the grouping is the two fields every client and producer span carries.
 */
export function callsDocument(service: string, window: TimeWindow): QueryDocument {
  return trafficTable(
    and(serviceClause(service), CALL_SPANS),
    ['server.address', 'span.name'],
    window
  );
}

/**
 * When each version of one service was first seen over the last 7 days, newest first.
 * Spans without a version are left out, as a group needs every field.
 */
export function versionStartsDocument(service: string): QueryDocument {
  return {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'table',
    range: { last: LOOKBACK },
    queries: [
      {
        name: 'first_seen',
        signal: 'traces',
        aggregation: 'min(timestamp)',
        filter: serviceClause(service),
        groupBy: ['service.name', VERSION_FIELD],
        order: [{ by: 'first_seen', direction: 'desc' }],
        limit: ROWS_READ,
      },
    ],
  };
}

/** One service's requests and error share, each with the same a day earlier (dashed). */
export function trafficDocument(service: string, window: TimeWindow): QueryDocument {
  const filter = and(serviceClause(service), SERVICE_SPANS);
  const now = trafficQueries(filter, []);
  const before = trafficQueries(filter, [], '_1d', '1d');
  return {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'time_series',
    range: fixedRange(window),
    step: stepFor(window, 120),
    queries: [...now.queries, ...before.queries],
    formulas: [now.formula, before.formula],
    output: ['requests', 'requests_1d', 'error_rate', 'error_rate_1d'],
  };
}

/** One service's p50, p95 and p99 latency. */
export function latencyDocument(service: string, window: TimeWindow): QueryDocument {
  const filter = and(serviceClause(service), SERVICE_SPANS);
  return {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'time_series',
    range: fixedRange(window),
    step: stepFor(window, 120),
    queries: [
      ...(['p50', 'p95', 'p99'] as const).map((name) => ({
        name,
        signal: 'traces',
        aggregation: `${name}(duration)`,
        filter,
      })),
      { name: 'p95_1d', signal: 'traces', aggregation: 'p95(duration)', filter, shift: '1d' },
    ],
    output: ['p50', 'p95', 'p99', 'p95_1d'],
  };
}

export type Deploy = { version: string; at: number; previous: string | null };

/**
 * The length of each side of a deploy's comparison: 15 minutes, or the time since the newest deploy
 * when that is shorter, so both sides always cover the same length. `asOf` is when the version
 * starts were read.
 */
export function deploySide(newest: number, asOf: number): number {
  return Math.min(DEPLOY_SIDE_MS, Math.floor((asOf - newest) / 1000) * 1000);
}

/**
 * Errors and p95 either side of each deploy: the old version over the side before its
 * successor was first seen, the new version over the side after. The read covers the newest deploy;
 * each older one is shifted back to its own time, and its filter keeps each version to its own side
 * of its own deploy, so old instances still serving after the deploy are not counted as before.
 * Null when there is nothing to compare yet.
 */
export function deployWindowsDocument(
  service: string,
  deploys: Deploy[],
  asOf: number
): QueryDocument | null {
  const compared = deploys.slice(0, DEPLOYS_COMPARED);
  if (!compared.length) {
    return null;
  }
  const anchor = compared[0].at;
  const side = deploySide(anchor, asOf);
  if (side < MINUTE) {
    return null;
  }
  const queries = compared.flatMap((deploy, index) => {
    const shift = Math.round((anchor - deploy.at) / 1000);
    const shifted = shift > 0 ? { shift: `${shift}s` } : {};
    const at = deploy.at / 1000;
    const after = `(${versionClause(deploy.version)} AND timestamp >= ${at})`;
    const sides =
      deploy.previous === null
        ? after
        : `((${versionClause(deploy.previous)} AND timestamp < ${at}) OR ${after})`;
    const filter = and(serviceClause(service), SERVICE_SPANS, sides);
    return [
      {
        name: `d${index}_err`,
        signal: 'traces',
        aggregation: 'avg(#failed)',
        filter,
        groupBy: [VERSION_FIELD],
        ...shifted,
      },
      {
        name: `d${index}_p95`,
        signal: 'traces',
        aggregation: 'p95(duration)',
        filter,
        groupBy: [VERSION_FIELD],
        ...shifted,
      },
    ];
  });
  return {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'scalar',
    range: {
      start: new Date(anchor - side).toISOString(),
      end: new Date(anchor + side).toISOString(),
    },
    derived: [
      {
        name: '#failed',
        signal: 'traces',
        field: 'status',
        kind: 'map',
        values: { error: '1' },
        default: '0',
      },
    ],
    queries,
    output: queries.map(({ name }) => name),
  };
}

/**
 * The saturation metrics, in the order of preference within each row.
 * - CPU and memory as a share are the pod's use of its limit: one series per pod, so the busiest
 *   pod is the row. A usage and a limit read apart could come from different pods or containers.
 * - Without a memory share, memory is the most any one process uses, in bytes, with no share.
 * - Process and host CPU are left out: they come split by CPU mode (Struct's Rust SDK labels
 *   `cpu.mode`, host CPU includes idle), and one read can't add a pod's modes up first.
 */
export const SATURATION_METRICS = {
  cpu: ['k8s.pod.cpu.limit_utilization', 'k8s.pod.cpu_limit_utilization'],
  memory: ['k8s.pod.memory.limit_utilization', 'k8s.pod.memory_limit_utilization'],
  memoryBytes: ['process.memory.usage'],
  poolUsed: ['db.client.connection.count'],
  poolMax: ['db.client.connection.max'],
  inFlight: ['http.server.active_requests'],
} as const;

/**
 * The label that tells a pool's used connections from its idle ones: Struct's SDKs and current
 * conventions name it `db.client.connection.state`, older instrumentation `state`. StructQL refuses
 * a label a metric does not have, so the page uses the one the catalog lists.
 */
export const POOL_STATE_LABELS = ['db.client.connection.state', 'state'] as const;

export type SaturationKey = keyof typeof SATURATION_METRICS;

/** A metric the service sends, from the telemetry catalog (`describe`). */
export type SentMetric = { name: string; type: string; unit: string; labels: string[] };

export type SaturationPick = Partial<Record<SaturationKey, string>> & { poolState?: string };

/** The first metric of each row the service sends, and the pool's state label. */
export function saturationMetrics(sent: readonly SentMetric[]): SaturationPick {
  const byName = new Map(sent.map((metric) => [metric.name, metric]));
  const picked: SaturationPick = {};
  for (const [key, names] of Object.entries(SATURATION_METRICS) as Array<
    [SaturationKey, readonly string[]]
  >) {
    const name = names.find((candidate) => byName.has(candidate));
    if (name) {
      picked[key] = name;
    }
  }
  if (picked.memory) {
    delete picked.memoryBytes;
  }
  if (picked.poolUsed) {
    const labels = byName.get(picked.poolUsed)?.labels ?? [];
    const label = POOL_STATE_LABELS.find((candidate) => labels.includes(candidate));
    if (label) {
      picked.poolState = label;
    } else {
      // Without a state label, used and idle connections can't be told apart.
      delete picked.poolUsed;
    }
  }
  return picked;
}

/**
 * How each row's series are combined. The pool takes the most connections any one pool has in use
 * and the largest pool's size: a sum would average a full pool away among idle ones. When the
 * service's pools differ in size, the share can understate the fullest pool, never overstate it.
 */
const SATURATION_AGGREGATION: Record<SaturationKey, { time: string; space: string }> = {
  cpu: { time: 'avg', space: 'max' },
  memory: { time: 'avg', space: 'max' },
  memoryBytes: { time: 'avg', space: 'max' },
  poolUsed: { time: 'latest', space: 'max' },
  poolMax: { time: 'latest', space: 'max' },
  inFlight: { time: 'latest', space: 'sum' },
};

/** One service's saturation metrics over the window, or null when it sends none of them. */
export function saturationDocument(
  service: string,
  window: TimeWindow,
  metrics: SaturationPick
): QueryDocument | null {
  const keys = (Object.keys(SATURATION_AGGREGATION) as SaturationKey[]).filter(
    (key) => metrics[key]
  );
  if (!keys.length) {
    return null;
  }
  const filter = serviceClause(service);
  return {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'time_series',
    range: fixedRange(window),
    step: stepFor(window, 60),
    queries: keys.map((key) => ({
      name: key,
      signal: 'metrics',
      metric: { metric: metrics[key], ...SATURATION_AGGREGATION[key] },
      filter:
        key === 'poolUsed' && metrics.poolState
          ? and(filter, `${metrics.poolState} = 'used'`)
          : filter,
    })),
    output: keys,
  };
}

// ---- Reading the answers -------------------------------------------------------------------

/**
 * Whether a refusal says only that the installation never received some of `fields`: StructQL refuses a
 * field it knows is absent (`queries[x].groupBy: unknown field '<name>' for traces; …`). For a
 * field the page can do without, that is an empty answer, not a failure.
 */
export function refusedAsAbsent(errors: readonly string[], fields: readonly string[]): boolean {
  return (
    errors.length > 0 &&
    errors.every((error) =>
      fields.some((field) => error.includes(`: unknown field '${field}' for `))
    )
  );
}

/** The last reading of a series that has a value. */
export function lastValue(points: readonly RangePoint[] | undefined): number | null {
  for (let index = (points?.length ?? 0) - 1; index >= 0; index--) {
    const value = points?.[index].value;
    if (value !== null && value !== undefined) {
      return value;
    }
  }
  return null;
}

/** The largest reading of a series, or null when it has none. */
export function peakValue(points: readonly RangePoint[] | undefined): number | null {
  const values = (points ?? []).flatMap(({ value }) => (value === null ? [] : [value]));
  return values.length ? Math.max(...values) : null;
}

export type ServiceVersions = { service: string; versions: Array<{ version: string; at: number }> };

/** Each service's versions by when each was first seen, oldest first. */
export function readVersionStarts(result: unknown): Map<string, ServiceVersions['versions']> {
  const byService = new Map<string, ServiceVersions['versions']>();
  for (const row of readTable(result)) {
    const service = row.group['service.name'];
    const version = row.group[VERSION_FIELD];
    const seconds = row.values.first_seen;
    if (!service || version === undefined || seconds === null || seconds === undefined) {
      continue;
    }
    const versions = byService.get(service) ?? [];
    versions.push({ version, at: seconds * 1000 });
    byService.set(service, versions);
  }
  for (const versions of byService.values()) {
    versions.sort((a, b) => a.at - b.at);
  }
  return byService;
}

/**
 * The earliest version seen is not counted as a deploy when its first span falls within this long
 * of the lookback's start: it was most likely running before the lookback began. A heuristic: a
 * version first deployed in that hour is missed, and a service quiet for the hour is not told apart.
 */
export const ALREADY_RUNNING_MS = 60 * MINUTE;

/**
 * A service's deploys, newest first: each version start but the first, and the first too when it
 * began well after the 7-day lookback did (the service started then). `since` is when the
 * lookback began.
 */
export function deploysOf(versions: ServiceVersions['versions'], since: number): Deploy[] {
  return versions
    .flatMap((entry, index) =>
      index > 0 || entry.at - since > ALREADY_RUNNING_MS
        ? [{ version: entry.version, at: entry.at, previous: versions[index - 1]?.version ?? null }]
        : []
    )
    .reverse();
}

export type DeployComparison = {
  errorsBefore: number | null;
  errorsAfter: number | null;
  p95Before: number | null;
  p95After: number | null;
};

/** Each compared deploy's errors (as a percentage) and p95, before and after, newest first. */
export function readDeployWindows(result: unknown, deploys: Deploy[]): DeployComparison[] {
  const rows = readTable(result);
  const value = (version: string | null, name: string) => {
    const row = version === null ? undefined : rows.find((r) => r.group[VERSION_FIELD] === version);
    return row?.values[name] ?? null;
  };
  return deploys.slice(0, DEPLOYS_COMPARED).map((deploy, index) => {
    const before = value(deploy.previous, `d${index}_err`);
    const after = value(deploy.version, `d${index}_err`);
    return {
      errorsBefore: before === null ? null : before * 100,
      errorsAfter: after === null ? null : after * 100,
      p95Before: value(deploy.previous, `d${index}_p95`),
      p95After: value(deploy.version, `d${index}_p95`),
    };
  });
}
