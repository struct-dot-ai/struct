import { durationSeconds, epochMicros } from '../charts/telemetry-chart-time';
import type {
  DashboardQueryDoc,
  DashboardSubQuery,
  DashboardV1,
  TimeRange,
  Variable,
} from './dashboard-v1';
import { groupFields } from '../telemetry/telemetry-group-fields';
import type { TelemetryQueryVariable } from './models';

export type Choice = TelemetryQueryVariable['value'];
type Scalar = Exclude<Choice, unknown[]>;
const limits = durationSeconds('366d');
const timeKeys = ['range', 'from', 'to'];
// Names the viewer's own parameters take (the window's and the open tab's); a variable named one of
// them is kept as `v.<name>`, so it never clears or takes them.
const reservedKeys = [...timeKeys, 'tab'];

function isObject(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === 'object' && !Array.isArray(value);
}

export function parseDashboard(text: string): DashboardV1 {
  const value: unknown = JSON.parse(text);
  if (
    !isObject(value) ||
    value.format !== 'struct.dashboard/v1' ||
    typeof value.title !== 'string' ||
    !isObject(value.time) ||
    !isObject(value.panels) ||
    !parseWindow(
      typeof value.time.range === 'string' ? value.time.range : null,
      typeof value.time.from === 'string' ? value.time.from : null,
      typeof value.time.to === 'string' ? value.time.to : null
    ) ||
    !(Array.isArray(value.layout) || Array.isArray(value.sections) || Array.isArray(value.tabs))
  ) {
    throw new Error('Unsupported dashboard document');
  }
  return value as DashboardV1;
}

export function parseWindow(
  range: string | null,
  from: string | null,
  to: string | null
): TimeRange | undefined {
  if (range && !from && !to && durationSeconds(range) <= limits) {
    return { range };
  }
  if (!range && from && to) {
    const start = epochMicros(from);
    const end = epochMicros(to);
    if (start !== undefined && end !== undefined && start < end) {
      return { from, to };
    }
  }
  return undefined;
}

export function queryDuration(value: string) {
  return value.endsWith('w') ? `${durationSeconds(value) / durationSeconds('1d')}d` : value;
}

/** A window as a query's range: a relative one as `last`, weeks in days; an absolute one as written. */
function queryRange(time: TimeRange) {
  return time.range === undefined
    ? { start: time.from, end: time.to }
    : { last: queryDuration(time.range) };
}

/** An absolute time `seconds` earlier, in UTC with microseconds, or null when `value` isn't one. */
function earlierStamp(value: string, seconds: number) {
  const micros = epochMicros(value);
  if (micros === undefined) {
    return null;
  }
  const shifted = micros - BigInt(seconds) * 1_000_000n;
  const fraction = ((shifted % 1_000_000n) + 1_000_000n) % 1_000_000n;
  const stamp = new Date(Number((shifted - fraction) / 1000n)).toISOString();
  return `${stamp.slice(0, -5)}.${String(fraction).padStart(6, '0')}Z`;
}

export function readWindow(params: URLSearchParams, fallback: TimeRange) {
  return parseWindow(params.get('range'), params.get('from'), params.get('to')) ?? fallback;
}

export function writeWindow(params: URLSearchParams, value: TimeRange, fallback: TimeRange) {
  const next = new URLSearchParams(params);
  timeKeys.forEach((key) => next.delete(key));
  if (value.range !== undefined) {
    if (durationSeconds(value.range) !== durationSeconds(fallback.range ?? '')) {
      next.set('range', value.range);
    }
  } else if (
    epochMicros(value.from) !== epochMicros(fallback.from ?? '') ||
    epochMicros(value.to) !== epochMicros(fallback.to ?? '')
  ) {
    next.set('from', value.from);
    next.set('to', value.to);
  }
  return next;
}

const choiceKey = (name: string) => (reservedKeys.includes(name) ? `v.${name}` : name);
function defaultChoice(variable: Variable): Choice {
  const value = variable.default ?? 'all';
  return variable.multi && value !== 'all' && !Array.isArray(value) ? [value] : value;
}

function decode(value: string): Scalar {
  if (!value.startsWith('~')) {
    return value;
  }
  const parsed: unknown = JSON.parse(value.slice(1));
  if (
    typeof parsed === 'string' ||
    typeof parsed === 'boolean' ||
    (typeof parsed === 'number' && Number.isFinite(parsed))
  ) {
    return parsed;
  }
  throw new Error('Invalid dashboard variable');
}

function encode(value: Scalar) {
  return typeof value === 'string' &&
    value &&
    value !== 'all' &&
    !value.startsWith('~') &&
    !/[\uD800-\uDFFF]/u.test(value)
    ? value
    : `~${JSON.stringify(value)}`;
}

export function readChoice(params: URLSearchParams, variable: Variable): Choice {
  const value = params.get(choiceKey(variable.name));
  if (value === null || value === 'all') {
    return value ?? defaultChoice(variable);
  }
  try {
    return variable.multi
      ? value.split(',').map((part) => decode(decodeURIComponent(part)))
      : decode(value);
  } catch {
    return defaultChoice(variable);
  }
}

function sameChoice(left: Choice, right: Choice) {
  if (!Array.isArray(left) || !Array.isArray(right)) {
    return left === right;
  }
  const a = new Set(left);
  const b = new Set(right);
  return a.size === b.size && [...a].every((value) => b.has(value));
}

export function writeChoice(params: URLSearchParams, variable: Variable, value: Choice) {
  const next = new URLSearchParams(params);
  const key = choiceKey(variable.name);
  if (sameChoice(value, defaultChoice(variable))) {
    next.delete(key);
  } else if (Array.isArray(value)) {
    if (value.length > 0) {
      next.set(key, value.map((item) => encodeURIComponent(encode(item))).join(','));
    }
  } else {
    next.set(key, value === 'all' ? 'all' : encode(value));
  }
  return next;
}

function variableNames(filter?: string) {
  const tokens = filter?.match(
    /"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^ \t\r\n=()'"<>!,[\]]+(?:\[\*?\])*/gs
  );
  return (tokens ?? []).flatMap((token) =>
    /^\$[A-Za-z_]\w*$/.test(token) ? [token.slice(1)] : []
  );
}

export type PickerSource = Pick<DashboardSubQuery, 'signal' | 'metric'>;

export function pickerSource(queries: DashboardV1['queries'], name: string): PickerSource {
  for (const query of Object.values(queries ?? {})) {
    const source = query.queries?.find((sub) => variableNames(sub.filter).includes(name));
    if (source) {
      return source.signal === 'metrics'
        ? { signal: source.signal, metric: source.metric }
        : { signal: source.signal };
    }
  }
  return { signal: 'logs' };
}

export function pickerOptions(
  variable: Variable,
  signal: DashboardSubQuery['signal'],
  discovered: readonly string[],
  current: Choice
): Scalar[] {
  const scalars = (choice: Choice): Scalar[] => {
    if (Array.isArray(choice)) {
      return choice;
    }
    return choice === 'all' ? [] : [choice];
  };
  const defaults = scalars(defaultChoice(variable));
  const known = new Set([...scalars(current), ...defaults]);
  const types = new Set(defaults.map((item) => typeof item));
  const numeric =
    (signal === 'logs' && variable.field === 'severity_number') ||
    (signal === 'traces' && variable.field === 'duration') ||
    (types.size === 1 && types.has('number'));
  for (const text of discovered) {
    if ((!variable.multi && text === 'all') || [...known].some((item) => String(item) === text)) {
      continue;
    }
    const timestamp =
      variable.field === 'timestamp' && signal !== 'metrics' ? epochMicros(text) : undefined;
    if (timestamp !== undefined) {
      known.add(Number(timestamp) / 1_000_000);
    } else if (types.size === 1 && types.has('boolean') && (text === 'true' || text === 'false')) {
      known.add(text === 'true');
    } else if (
      numeric &&
      /^-?\d+(\.\d+)?(e[+-]?\d+)?$/i.test(text) &&
      Number.isFinite(Number(text))
    ) {
      known.add(Number(text));
    } else {
      known.add(text);
    }
  }
  return [...known];
}

/** The values a picker lists, as a Fields result does without a `limit` (`DEFAULT_FIELDS_VALUES`). */
const PICKER_VALUES = 10;
/** How far back a picker reads values a rollup serves: as far as every picker read before pickers read by week. */
const PICKER_ROLLUP_RANGE = '7d';
export const PICKER_ROLLUP_WINDOW: TimeRange = { range: PICKER_ROLLUP_RANGE };
export const PICKER_ROLLUP_SECONDS = durationSeconds(PICKER_ROLLUP_RANGE);
/** The longest window a picker reads that no rollup serves: the last 24 hours. */
const PICKER_RAW_LIMIT = '24h';

/** The window a picker reads values over when no rollup serves its field: the window the dashboard shows, or its last 24
 * hours when it is longer. No panel's own window counts. */
export function pickerWindow(time: TimeRange): TimeRange {
  const most = durationSeconds(PICKER_RAW_LIMIT);
  if (time.range !== undefined) {
    return durationSeconds(time.range) > most ? { range: PICKER_RAW_LIMIT } : time;
  }
  const start = epochMicros(time.from);
  const end = epochMicros(time.to);
  const from =
    start !== undefined && end !== undefined && end - start > BigInt(most) * 1_000_000n
      ? earlierStamp(time.to, most)
      : null;
  return from === null ? time : { from, to: time.to };
}

/**
 * The name a picker's count groups a traces or logs field by: the field itself, except a logs `kind` or `status`,
 * which is an attribute there, written `attributes.kind` or `attributes.status`. A table writes the groups of a field
 * named `kind` or `status` as it writes a span's kind and status (`Server` as `server`), on every signal, so log
 * values that differ only in case would be one group, labelled with neither stored value, while `kind = $v` compares
 * the stored text there. Under its `attributes.` name the same attribute's groups are its stored values.
 */
function pickerGroup(field: string, signal: PickerSource['signal']) {
  return signal === 'logs' && (field === 'kind' || field === 'status')
    ? `attributes.${field}`
    : field;
}

/** A traces or logs `timestamp` group, which a table labels with ClickHouse's text of the stored time in UTC
 * (`2026-11-27 23:28:11.123456789`), as a Fields result writes that time: RFC 3339 to the microsecond
 * (`2026-11-27T23:28:11.123456Z`), the precision `timestamp = $v` compares. Any other text stays as it is. */
function fieldsTime(label: string) {
  const match = /^(\d{4}-\d{2}-\d{2}) (\d{2}:\d{2}:\d{2})(?:\.(\d{1,9}))?$/.exec(label);
  return match ? `${match[1]}T${match[2]}.${(match[3] ?? '').slice(0, 6).padEnd(6, '0')}Z` : label;
}

/**
 * A picker's read of its field's values over `time`. On traces and logs it counts rows by the field
 * ({@link pickerGroup}), most first and ties by the group's text: an aggregate, so the planner serves a field the
 * workspace's rollups keep from rollups, and the answer's plan says which. A metric's points have no rollup a query
 * reads, so a metric field is read as a Fields result.
 */
export function pickerRequest(variable: Variable, source: PickerSource, time: TimeRange) {
  const query = { name: 'options', ...source };
  const group = pickerGroup(variable.field, source.signal);
  return {
    document: {
      kind: 'query' as const,
      range: queryRange(time),
      ...(source.signal === 'metrics'
        ? { result: 'fields' as const, queries: [{ ...query, select: [variable.field] }] }
        : {
            result: 'table' as const,
            queries: [
              {
                ...query,
                aggregation: 'count()',
                groupBy: [group],
                order: [
                  { by: query.name, direction: 'desc' as const },
                  { by: group, direction: 'asc' as const },
                ],
                // One group more than the picker lists: the field's empty value is a group, which Fields leaves out.
                limit: PICKER_VALUES + 1,
              },
            ],
          }),
    },
  };
}

/**
 * The values a picker's read found, most rows first, without the empty value, at most {@link PICKER_VALUES}, each as a
 * Fields result writes the stored value `field = $v` compares: a Fields result's values as they are, and a count's
 * group labels under the name it grouped by ({@link pickerGroup}), a traces or logs `timestamp` as RFC 3339
 * ({@link fieldsTime}).
 */
export function pickerValues(
  field: string,
  signal: PickerSource['signal'],
  result: Record<string, unknown> | undefined
): string[] {
  const rows = result?.rows;
  const group = pickerGroup(field, signal);
  const time = field === 'timestamp' && signal !== 'metrics';
  const found: unknown = Array.isArray(rows)
    ? rows.map((row: { group?: unknown }) => {
        const label =
          typeof row.group === 'string'
            ? groupFields(row.group)?.find(([name]) => name === group)?.[1]
            : undefined;
        return label !== undefined && time ? fieldsTime(label) : label;
      })
    : (result?.fields as Record<string, unknown> | undefined)?.[field];
  return (Array.isArray(found) ? found : [])
    .filter((value): value is string => typeof value === 'string' && value !== '')
    .slice(0, PICKER_VALUES);
}

/**
 * A metric label's values from the metric label read's answer (`values`, read with the label as `valuesOf`), most points
 * first and at most {@link PICKER_VALUES}; undefined when it lists none: `values` is null (no rolled-up hour of the
 * window holds the metric, or the values read stopped at a limit), or the read couldn't confirm the metric (`error`).
 * Then nothing has read the label's values.
 */
export function metricLabelValues(answer: unknown): string[] | undefined {
  const { values, error } = (answer ?? {}) as { values?: unknown; error?: unknown };
  if (error || !Array.isArray(values)) {
    return undefined;
  }
  return values
    .filter((value): value is string => typeof value === 'string' && value !== '')
    .slice(0, PICKER_VALUES);
}

export function queryRequest(
  query: DashboardQueryDoc,
  time: TimeRange,
  choices: TelemetryQueryVariable[]
) {
  const used = new Set(query.queries?.flatMap((sub) => variableNames(sub.filter)));
  const variables = choices.filter(({ name }) => used.has(name));
  return {
    document: {
      ...query,
      range: queryRange(time),
      step: query.step ? queryDuration(query.step) : undefined,
      queries: query.queries?.map((sub) => ({
        ...sub,
        shift: sub.shift ? queryDuration(sub.shift) : undefined,
      })),
    },
    ...(variables.length ? { variables } : {}),
  };
}

export function compareQueryRequest(
  query: DashboardQueryDoc,
  time: TimeRange,
  choices: TelemetryQueryVariable[],
  shift: string
) {
  const offset = durationSeconds(shift);
  if (!Number.isFinite(offset) || offset > limits) {
    return null;
  }
  if (time.range !== undefined) {
    return shiftedQueryRequest(query, time, choices, shift);
  }
  const earlier = parseWindow(null, earlierStamp(time.from, offset), earlierStamp(time.to, offset));
  return earlier ? queryRequest(query, earlier, choices) : null;
}

export function shiftedQueryRequest(
  query: DashboardQueryDoc,
  time: TimeRange,
  choices: TelemetryQueryVariable[],
  shift: string
) {
  const offset = durationSeconds(shift);
  const queries = query.queries?.map((sub) => ({
    ...sub,
    shift: `${offset + (sub.shift ? durationSeconds(sub.shift) : 0)}s`,
  }));
  return !(offset <= limits) || queries?.some((sub) => !(durationSeconds(sub.shift) <= limits))
    ? null
    : queryRequest({ ...query, queries }, time, choices);
}

const gridWeightScale = 1_000_000_000_000_000n;

export function gridRow(row: string[]): {
  columns: Array<[string, number]>;
  overflowed: boolean;
} {
  const cells = row.map((cell) => cell.split(':'));
  const columns = cells.map(([id, share = '1']): [string, number] => [id, Number(share)]);
  if (!columns.some(([, weight]) => weight === Infinity)) {
    return { columns, overflowed: false };
  }
  const shares = cells.map(([, share = '1']) => (/^[1-9]\d*$/.test(share) ? BigInt(share) : 1n));
  const largest = shares.reduce((max, share) => (share > max ? share : max), 1n);
  return {
    columns: columns.map(([id], index) => [
      id,
      Number((shares[index] * gridWeightScale) / largest) / Number(gridWeightScale),
    ]),
    overflowed: true,
  };
}
