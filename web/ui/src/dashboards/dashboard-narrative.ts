import { epochMicros } from '../charts/telemetry-chart-time';
import type { DashboardQueryDoc, NarrativeFormatter, NarrativeValueName } from './dashboard-v1';
import { formatBytes } from '../telemetry/telemetry-usage';

const reductions = ['first', 'last', 'min', 'max', 'avg', 'sum', 'count', 'change'] as const;
const formatters = new Set<NarrativeFormatter>([
  'number',
  'compact',
  'pct',
  'duration',
  'rate',
  'bytes',
  'time',
  'date',
  'delta',
]);

type Reduction = (typeof reductions)[number];
type ValueName = Exclude<NarrativeValueName, 'top.<field>'> | `top.${string}`;
type Problem =
  | 'missing'
  | 'empty'
  | 'ambiguous'
  | 'incomplete'
  | 'incompatible'
  | 'failed'
  | 'unbound';
type Reading = { value: string | number; utcTimestamp?: true } | { problem: Problem };
export type NarrativeToken = {
  query: string;
  value: ValueName;
  formatter?: NarrativeFormatter;
};

export const narrativeProblems: Record<Problem, string> = {
  missing: 'This value is not available.',
  empty: 'No data in this window.',
  ambiguous: 'This value has more than one output or group.',
  incomplete: 'This query returned only part of the result.',
  incompatible: 'This value cannot use this formatter.',
  failed: 'This query could not run.',
  unbound: 'This query needs a variable selection.',
};

export function narrativeToken(raw: string, queries: Record<string, DashboardQueryDoc>) {
  const [expression, formatter, extra] = raw
    .trim()
    .split('|')
    .map((part) => part.trim());
  if (
    extra !== undefined ||
    (formatter !== undefined && !formatters.has(formatter as NarrativeFormatter))
  ) {
    return undefined;
  }
  const dot = expression.indexOf('.');
  if (dot < 1) {
    return undefined;
  }
  const query = expression.slice(0, dot);
  const value = expression.slice(dot + 1);
  const result = Object.prototype.hasOwnProperty.call(queries, query)
    ? queries[query].result
    : undefined;
  const reduction = (reductions as readonly string[]).includes(value);
  if (
    !(
      (result === 'raw' && value === 'count') ||
      (result === 'scalar' && reduction) ||
      (result === 'time_series' && (reduction || value === 'min_at' || value === 'max_at')) ||
      (result === 'table' && (reduction || (value.startsWith('top.') && value.length > 4)))
    )
  ) {
    return undefined;
  }
  return {
    query,
    value: value as ValueName,
    formatter: formatter as NarrativeFormatter | undefined,
  };
}

type Row = { group: string; values: Record<string, number | null>; bucket?: string };
type Result = { rows?: Row[]; points?: Row[]; ordered?: boolean; truncated?: boolean };
const finite = (value: unknown): value is number =>
  typeof value === 'number' && Number.isFinite(value);
const problem = (issue: Problem) => ({ problem: issue });
const numeric = (value: unknown): Reading => (finite(value) ? { value } : problem('missing'));

function groupValue(group: string, field: string) {
  for (const pair of group.matchAll(/((?:\\.|[^\\|=])+)=(?<label>(?:\\.|[^\\|])*)(?:\||$)/gs)) {
    if (pair[1].replace(/\\(.)/gs, '$1') === field) {
      return pair.groups?.label.replace(/\\(.)/gs, '$1');
    }
  }
}

function hasUtcTimestamp(query: DashboardQueryDoc, outputs: Array<string | undefined>) {
  type Source = 'none' | 'utc' | 'text';
  const sources = new Map<string, Source>();
  for (const sub of query.queries ?? []) {
    let source: Source = 'none';
    if (sub.groupBy?.includes('timestamp')) {
      source = sub.signal === 'logs' || sub.signal === 'traces' ? 'utc' : 'text';
    }
    sources.set(sub.name, source);
  }
  for (const formula of query.formulas ?? []) {
    let source: Source = 'none';
    const tokens = formula.expression.matchAll(
      /(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?|([A-Za-z][A-Za-z_0-9]*)(\s*\()?/g
    );
    for (const [, reference, call] of tokens) {
      if (!reference || call) {
        continue;
      }
      const input = sources.get(reference) ?? 'text';
      if (input === 'text') {
        source = 'text';
        break;
      }
      if (input === 'utc') {
        source = 'utc';
      }
    }
    sources.set(formula.name, source);
  }
  return outputs.every((name) => name !== undefined && sources.get(name) === 'utc');
}

export function narrativeValues(
  query: DashboardQueryDoc,
  wire: object
): (path: ValueName) => Reading {
  const result = wire as Result;
  if (query.result === 'raw') {
    const rows = result.rows;
    if (result.truncated) {
      return () => problem('incomplete');
    }
    if (!Array.isArray(rows)) {
      return () => problem('missing');
    }
    return () => (rows.length ? { value: rows.length } : problem('empty'));
  }

  const series = query.result === 'time_series';
  const table = query.result === 'table';
  const rows = series ? result.points : result.rows;
  if (!Array.isArray(rows)) {
    return () => problem('missing');
  }
  if (!rows.length) {
    return () => problem('empty');
  }
  if (
    (table && result.ordered !== true) ||
    rows.some(
      (row) => typeof row?.group !== 'string' || !row.values || typeof row.values !== 'object'
    )
  ) {
    return () => problem('missing');
  }
  const outputs = typeof query.output === 'string' ? [query.output] : query.output;
  const formulas = query.formulas;
  const names = outputs?.length
    ? [...new Set(outputs)]
    : [formulas?.[formulas.length - 1]?.name ?? query.queries?.[0]?.name];
  const [name] = names;
  const singleMeasure = name !== undefined && names.length === 1;
  const ambiguous = !singleMeasure || (!table && rows.some(({ group }) => group !== rows[0].group));
  const firstRow = rows[0];
  let summary: Partial<Record<Reduction | 'min_at' | 'max_at', string | number>> | undefined;
  let nonnegative = true;
  let utcTimestamp: boolean | undefined;
  return (path) => {
    if (table && path.startsWith('top.') && path !== 'top.share') {
      const field = path.slice(4);
      const label = groupValue(firstRow.group, field);
      if (names.includes(field)) {
        return label === undefined ? numeric(firstRow.values[field]) : problem('ambiguous');
      }
      if (!label) {
        return problem('missing');
      }
      if (field === 'timestamp' && (utcTimestamp ??= hasUtcTimestamp(query, names))) {
        return { value: label, utcTimestamp: true };
      }
      return { value: label };
    }
    if (ambiguous) {
      return problem('ambiguous');
    }
    if (result.truncated) {
      return problem('incomplete');
    }
    if (!summary) {
      let count = 0;
      let sum = 0;
      let first: number | undefined;
      let last: number | undefined;
      let min = Infinity;
      let max = -Infinity;
      let minAt: string | undefined;
      let maxAt: string | undefined;
      for (const row of rows) {
        const value = row.values?.[name];
        if (!finite(value)) {
          continue;
        }
        nonnegative &&= value >= 0;
        count++;
        sum += value;
        first ??= value;
        last = value;
        if (value < min) {
          min = value;
          minAt = row.bucket;
        }
        if (value > max) {
          max = value;
          maxAt = row.bucket;
        }
      }
      summary = {
        first,
        last,
        min,
        max,
        sum,
        count,
        avg: sum / count,
        min_at: minAt,
        max_at: maxAt,
      };
      if (count > 1 && first !== undefined && last !== undefined) {
        summary.change = last - first;
      }
    }
    if (path === 'top.share') {
      const sub = query.queries?.find((entry) => entry.name === name);
      const additive =
        sub?.aggregation &&
        !sub.perEntity &&
        (sub.signal === 'logs' || sub.signal === 'traces') &&
        /^(?:count\(\)|sum\(.+\))$/i.test(sub.aggregation.replace(/\s/g, ''));
      const { sum, count } = summary;
      const top = firstRow.values?.[name];
      return additive &&
        nonnegative &&
        count === rows.length &&
        finite(sum) &&
        sum > 0 &&
        finite(top)
        ? numeric((top / sum) * 100)
        : problem('missing');
    }
    if (path.startsWith('top.')) {
      return problem('missing');
    }
    if (!summary.count) {
      return problem('empty');
    }
    const value = summary[path as Reduction | 'min_at' | 'max_at'];
    return typeof value === 'string' ? { value } : numeric(value);
  };
}

const number = new Intl.NumberFormat(undefined, { maximumFractionDigits: 6 });
const compact = new Intl.NumberFormat(undefined, { notation: 'compact', maximumFractionDigits: 2 });
const delta = new Intl.NumberFormat(undefined, { signDisplay: 'always', maximumFractionDigits: 6 });
const percent = new Intl.NumberFormat(undefined, { style: 'percent', maximumFractionDigits: 6 });
const time = new Intl.DateTimeFormat(undefined, { timeStyle: 'short' });
const date = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium' });

export function formatNarrativeValue(reading: Reading, formatter?: NarrativeFormatter) {
  if ('problem' in reading) {
    return reading;
  }
  const { value } = reading;
  if (!formatter) {
    return { text: String(value) };
  }
  if (formatter === 'time' || formatter === 'date') {
    if (typeof value !== 'string') {
      return problem('incompatible');
    }
    const source =
      reading.utcTimestamp && /^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d(?:\.\d{1,9})?$/.test(value)
        ? `${value.replace(' ', 'T')}Z`
        : value.toUpperCase();
    const instant = epochMicros(source);
    return instant !== undefined
      ? { text: (formatter === 'time' ? time : date).format(Number(instant) / 1000) }
      : problem('incompatible');
  }
  if (
    typeof value !== 'number' ||
    ((formatter === 'duration' || formatter === 'bytes') && value < 0)
  ) {
    return problem('incompatible');
  }
  switch (formatter) {
    case 'number':
      return { text: number.format(value) };
    case 'compact':
      return { text: compact.format(value) };
    case 'pct':
      return { text: percent.format(value / 100) };
    case 'duration': {
      if (value >= 60_000) {
        return { text: `${number.format(value / 60_000)} min` };
      }
      return {
        text: value >= 1000 ? `${number.format(value / 1000)} s` : `${number.format(value)} ms`,
      };
    }
    case 'rate':
      return { text: `${number.format(value)}/s` };
    case 'bytes':
      return { text: formatBytes(value) };
    case 'delta':
      return { text: delta.format(value) };
  }
}
