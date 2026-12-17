import { durationSeconds, epochMicros } from '../charts/telemetry-chart-time';
import type { Formula, FormulaUnit, MetricAggregation } from '../dashboards/dashboard-v1';
import {
  chooseStep,
  EXPLORE_STEPS,
  filterKey,
  isExploreRange,
  isExploreRecord,
  type ExploreDocument,
  type ExploreRange,
  type ExploreWindow,
} from './explore-document';
import { ExploreRejected } from './explore-results';

/** A copy of `value` without `key`. */
export function withoutKey<T extends object, K extends keyof T>(value: T, key: K): Omit<T, K> {
  const copy: Partial<T> = { ...value };
  delete copy[key];
  return copy as Omit<T, K>;
}

export type MetricType = 'counter' | 'updown_counter' | 'gauge' | 'histogram';
export type MetricTime = NonNullable<MetricAggregation['time']>;
export type MetricSpace = MetricAggregation['space'];
export type TopBy = 'avg' | 'max' | 'last';
export type MetricTop = { limit: number; by: TopBy; other: boolean };
export type CompareShift = '1d' | '7d';

/** One query the Metrics tab edits; `metric` is missing until a metric is picked. */
export type MetricQuery = {
  name: string;
  metric?: MetricAggregation;
  filter?: string;
  groupBy?: string[];
  top?: MetricTop;
};

/** What the Metrics tab edits; `writeMetrics` turns it into the StructQL document. */
export type MetricsModel = {
  version?: 'struct-condition/0' | 'struct-condition/1';
  range: ExploreRange;
  step: string;
  result: 'time_series' | 'distribution';
  queries: MetricQuery[];
  compare?: CompareShift;
  formulas: Formula[];
  output?: string[];
};

export const MAX_METRIC_QUERIES = 6;
/** StructQL's cap on a document's queries, compare copies included (`QueryDoc.queries`). */
const MAX_DOCUMENT_QUERIES = 6;
export const MAX_FORMULAS = 6;
export const MAX_GROUP_KEYS = 4;
const QUERY_NAMES = ['A', 'B', 'C', 'D', 'E', 'F'] as const;
/** The Top choices the Metrics tab offers; "All" drops `top`. A link may hold another. */
export const TOP_LIMITS = [1, 3, 5, 10] as const;
export const TOP_BY: ReadonlyArray<[TopBy, string]> = [
  ['avg', 'By average'],
  ['max', 'By highest'],
  ['last', 'By latest'],
];
export const COMPARE_SHIFTS: ReadonlyArray<[CompareShift, string]> = [
  ['1d', '1 day earlier'],
  ['7d', '1 week earlier'],
];
export const FORMULA_UNITS: FormulaUnit[] = [
  '1',
  '%',
  'ns',
  'us',
  'ms',
  's',
  'min',
  'h',
  'By',
  'KiBy',
  'MiBy',
  'GiBy',
  '{count}',
  '{count}/s',
  '{count}/min',
  'USD',
];

const ALL_TIMES: MetricTime[] = ['latest', 'avg', 'min', 'max', 'sum', 'count', 'increase', 'rate'];
const ALL_SPACES: MetricSpace[] = ['sum', 'avg', 'min', 'max', 'p50', 'p75', 'p90', 'p95', 'p99'];
const NAME = /^[A-Za-z][A-Za-z0-9_]{0,31}$/;

/**
 * The `time` values the builder offers for a type: the server's accepted values for counters and
 * gauges, none for a histogram (StructQL also accepts `increase` there), and all when the type
 * is unknown.
 */
export function metricTimes(type: MetricType | undefined): MetricTime[] {
  switch (type) {
    case 'histogram':
      return [];
    case 'counter':
      return ['latest', 'increase', 'rate'];
    case 'gauge':
      return ['latest', 'avg', 'min', 'max', 'sum', 'count'];
    case 'updown_counter':
    case undefined:
      return ALL_TIMES;
  }
}

/** The `space` values StructQL accepts for a type; a histogram takes no `sum`. */
export function metricSpaces(type: MetricType | undefined): MetricSpace[] {
  return type === 'histogram' ? ALL_SPACES.filter((space) => space !== 'sum') : ALL_SPACES;
}

/**
 * The aggregation values StructQL refuses for a type, as the server's metric checks read them:
 * a histogram takes no `time` but `increase` and no `space: sum`, a gauge no `increase` or
 * `rate`, a counter no gauge times, and every other type needs a `time`. A distribution counts
 * the histogram's buckets and ignores both.
 */
export function unacceptedAggregation(
  type: MetricType,
  metric: MetricAggregation,
  result: MetricsModel['result']
): string[] {
  if (result === 'distribution') {
    return [];
  }
  if (type === 'histogram') {
    return [
      ...(metric.time !== undefined && metric.time !== 'increase' ? [`time ${metric.time}`] : []),
      ...(metric.space === 'sum' ? ['space sum'] : []),
    ];
  }
  if (metric.time === undefined) {
    return ['a missing time'];
  }
  const refused: Partial<Record<MetricType, string[]>> = {
    gauge: ['increase', 'rate'],
    counter: ['avg', 'min', 'max', 'sum', 'count'],
  };
  return refused[type]?.includes(metric.time) ? [`time ${metric.time}`] : [];
}

/** The type-fit aggregation a picked metric starts with. */
export function defaultAggregation(
  metric: string,
  type: MetricType | undefined
): MetricAggregation {
  if (type === 'histogram') {
    return { metric, space: 'p95' };
  }
  if (type === 'gauge') {
    return { metric, time: 'avg', space: 'avg' };
  }
  return { metric, time: 'rate', space: 'sum' };
}

/** `other` combines groups by adding them, which only `space: sum` values allow. */
export function isAdditive(metric: MetricAggregation | undefined): boolean {
  return metric?.space === 'sum';
}

export function defaultTop(metric: MetricAggregation | undefined): MetricTop {
  return { limit: 10, by: 'avg', other: isAdditive(metric) };
}

/**
 * Each query's compare copy name: `<query>_<shift>`, cut to StructQL's 32 characters and
 * numbered past any name the document already uses, so it stays unique and reads back the same.
 */
export function compareNames(model: Pick<MetricsModel, 'queries' | 'formulas' | 'compare'>) {
  const names = Object.create(null) as Record<string, string>;
  const { compare } = model;
  if (!compare) {
    return names;
  }
  const taken = new Set([
    ...model.queries.map(({ name }) => name),
    ...model.formulas.map(({ name }) => name),
  ]);
  for (const { name } of model.queries) {
    let candidate = '';
    for (let index = 1; !candidate || taken.has(candidate); index++) {
      const suffix = `_${compare}${index > 1 ? index : ''}`;
      candidate = name.slice(0, 32 - suffix.length) + suffix;
    }
    taken.add(candidate);
    names[name] = candidate;
  }
  return names;
}

/** Every name the document uses: queries, their compare copies and formulas. */
function takenNames(model: MetricsModel): Set<string> {
  return new Set([
    ...model.queries.map(({ name }) => name),
    ...Object.values(compareNames(model)),
    ...model.formulas.map(({ name }) => name),
  ]);
}

function nextQueryName(model: MetricsModel): string | undefined {
  if (model.queries.length >= MAX_METRIC_QUERIES || (model.compare && !canCompare(model, 1))) {
    return undefined;
  }
  const taken = takenNames(model);
  return QUERY_NAMES.find((name) => !taken.has(name));
}

export function canAddQuery(model: MetricsModel): boolean {
  return nextQueryName(model) !== undefined;
}

/** Room for a comparison: each query gains a copy, and the document holds six queries. */
export function canCompare(model: MetricsModel, extraQueries = 0): boolean {
  return (model.queries.length + extraQueries) * 2 <= MAX_DOCUMENT_QUERIES;
}

/** The smallest step from `step` up that divides the shift, or null when none fits. */
function alignedStep(step: string, shift: CompareShift): string | null {
  const seconds = durationSeconds(step);
  const shiftSeconds = durationSeconds(shift);
  return (
    EXPLORE_STEPS.find(
      (candidate) =>
        durationSeconds(candidate) >= seconds && shiftSeconds % durationSeconds(candidate) === 0
    ) ?? null
  );
}

/** The step that fits a range in at most 120 buckets (`chooseStep`), or null for a bad range. */
export function stepFor(range: ExploreRange): string | null {
  if ('last' in range) {
    const seconds = durationSeconds(range.last);
    return Number.isFinite(seconds) && seconds > 0
      ? chooseStep({ start: '', end: '', span: BigInt(seconds) * 1_000_000n })
      : null;
  }
  const start = epochMicros(range.start);
  const end = epochMicros(range.end);
  return start !== undefined && end !== undefined && start < end
    ? chooseStep({ start: range.start, end: range.end, span: end - start })
    : null;
}

function writeQuery(query: MetricQuery, shift?: CompareShift, name = query.name): ExploreDocument {
  return {
    name,
    signal: 'metrics',
    ...(query.metric ? { metric: query.metric } : {}),
    ...(query.filter ? { filter: query.filter } : {}),
    ...(query.groupBy?.length ? { groupBy: query.groupBy } : {}),
    ...(query.top && !shift ? { top: query.top } : {}),
    ...(shift ? { shift } : {}),
  };
}

export function writeMetrics(model: MetricsModel): ExploreDocument {
  const { compare } = model;
  const copies = compareNames(model);
  return {
    ...(model.version ? { version: model.version } : {}),
    kind: 'query',
    range: model.range,
    result: model.result,
    step: model.step,
    queries: [
      ...model.queries.map((query) => writeQuery(query)),
      ...(compare
        ? model.queries.map((query) => writeQuery(query, compare, copies[query.name]))
        : []),
    ],
    ...(model.formulas.length ? { formulas: model.formulas } : {}),
    ...(model.output ? { output: model.output } : {}),
  };
}

/** A metrics time series over the last hour with no metric yet; it can't run until one is picked. */
export function starterMetrics(range: ExploreRange = { last: '1h' }): ExploreDocument {
  return writeMetrics({
    version: 'struct-condition/1',
    range,
    step: stepFor(range) ?? '1m',
    result: 'time_series',
    queries: [{ name: 'A' }],
    formulas: [],
  });
}

function onlyKeys(record: ExploreDocument, keys: readonly string[]) {
  return Object.keys(record).every((key) => keys.includes(key));
}

function readAggregation(value: unknown): MetricAggregation | null {
  if (
    !isExploreRecord(value) ||
    !onlyKeys(value, ['metric', 'time', 'space']) ||
    typeof value.metric !== 'string' ||
    !value.metric ||
    !ALL_SPACES.includes(value.space as MetricSpace) ||
    (value.time !== undefined && !ALL_TIMES.includes(value.time as MetricTime))
  ) {
    return null;
  }
  return value as MetricAggregation;
}

function readTop(value: unknown): MetricTop | null {
  if (
    !isExploreRecord(value) ||
    !onlyKeys(value, ['limit', 'by', 'other']) ||
    typeof value.limit !== 'number' ||
    !Number.isInteger(value.limit) ||
    value.limit < 1 ||
    value.limit > 100 ||
    !TOP_BY.some(([by]) => by === value.by) ||
    typeof value.other !== 'boolean'
  ) {
    return null;
  }
  return value as MetricTop;
}

function readQuery(value: unknown): (MetricQuery & { shift?: string }) | null {
  if (
    !isExploreRecord(value) ||
    !onlyKeys(value, ['name', 'signal', 'metric', 'filter', 'groupBy', 'top', 'shift']) ||
    value.signal !== 'metrics' ||
    typeof value.name !== 'string' ||
    !NAME.test(value.name) ||
    (value.filter !== undefined && typeof value.filter !== 'string') ||
    (value.shift !== undefined && typeof value.shift !== 'string') ||
    (value.groupBy !== undefined &&
      (!Array.isArray(value.groupBy) ||
        value.groupBy.length > MAX_GROUP_KEYS ||
        !value.groupBy.every((key: unknown) => typeof key === 'string' && key)))
  ) {
    return null;
  }
  const metric = value.metric === undefined ? undefined : readAggregation(value.metric);
  const top = value.top === undefined ? undefined : readTop(value.top);
  if (metric === null || top === null) {
    return null;
  }
  return {
    name: value.name,
    ...(metric ? { metric } : {}),
    ...(typeof value.filter === 'string' ? { filter: value.filter } : {}),
    ...(Array.isArray(value.groupBy) ? { groupBy: value.groupBy as string[] } : {}),
    ...(top ? { top } : {}),
    ...(typeof value.shift === 'string' ? { shift: value.shift } : {}),
  };
}

function readFormula(value: unknown): Formula | null {
  return isExploreRecord(value) &&
    onlyKeys(value, ['name', 'expression', 'unit']) &&
    typeof value.name === 'string' &&
    NAME.test(value.name) &&
    typeof value.expression === 'string' &&
    FORMULA_UNITS.includes(value.unit as FormulaUnit)
    ? (value as Formula)
    : null;
}

/** Key-order-blind JSON equality. */
function sameJson(a: unknown, b: unknown): boolean {
  if (Array.isArray(a) || Array.isArray(b)) {
    return (
      Array.isArray(a) &&
      Array.isArray(b) &&
      a.length === b.length &&
      a.every((item, index) => sameJson(item, b[index]))
    );
  }
  if (isExploreRecord(a) && isExploreRecord(b)) {
    const keys = Object.keys(a).filter((key) => a[key] !== undefined);
    return (
      keys.length === Object.keys(b).filter((key) => b[key] !== undefined).length &&
      keys.every((key) => sameJson(a[key], b[key]))
    );
  }
  return a === b;
}

/**
 * The Metrics tab's model of a document, or null when the tab can't show it as written: every
 * query reads metrics, and writing the model back gives the same document.
 */
export function readMetrics(document: ExploreDocument | null): MetricsModel | null {
  if (
    document?.kind !== 'query' ||
    (document.result !== 'time_series' && document.result !== 'distribution') ||
    (document.version !== undefined &&
      document.version !== 'struct-condition/0' &&
      document.version !== 'struct-condition/1') ||
    !isExploreRange(document.range) ||
    typeof document.step !== 'string' ||
    !onlyKeys(document, [
      'kind',
      'version',
      'result',
      'range',
      'step',
      'queries',
      'formulas',
      'output',
    ]) ||
    !Array.isArray(document.queries) ||
    (document.formulas !== undefined && !Array.isArray(document.formulas)) ||
    (document.output !== undefined &&
      (!Array.isArray(document.output) ||
        !document.output.every((name: unknown) => typeof name === 'string')))
  ) {
    return null;
  }
  const queries = (document.queries as unknown[]).map(readQuery);
  const formulas = ((document.formulas ?? []) as unknown[]).map(readFormula);
  if (queries.some((query) => query === null) || formulas.some((formula) => formula === null)) {
    return null;
  }
  const read = queries as Array<MetricQuery & { shift?: string }>;
  const sources = read
    .filter((query) => query.shift === undefined)
    .map((query) => withoutKey(query, 'shift'));
  const shifts = [...new Set(read.flatMap((query) => query.shift ?? []))];
  const compare = COMPARE_SHIFTS.find(([shift]) => shifts.length === 1 && shifts[0] === shift)?.[0];
  if (
    !sources.length ||
    sources.length > MAX_METRIC_QUERIES ||
    read.length > MAX_DOCUMENT_QUERIES ||
    formulas.length > MAX_FORMULAS ||
    (shifts.length > 0 && !compare)
  ) {
    return null;
  }
  const model: MetricsModel = {
    ...(document.version ? { version: document.version } : {}),
    range: document.range,
    step: document.step,
    result: document.result,
    queries: sources,
    ...(compare ? { compare } : {}),
    formulas: formulas.filter((formula) => formula !== null),
    ...(document.output ? { output: document.output } : {}),
  };
  if (
    model.result === 'distribution' &&
    (model.queries.length !== 1 ||
      model.compare ||
      model.formulas.length ||
      model.output ||
      model.queries[0].groupBy ||
      model.queries[0].top)
  ) {
    return null;
  }
  return sameJson(writeMetrics(model), document) ? model : null;
}

/** A name a formula expression uses as an operand: not after a dot, and not called as a function. */
export const FORMULA_OPERAND = /(?<![\w.])[A-Za-z]\w*(?!\w)(?!\s*\()/g;

/** The query and formula names a formula's expression refers to. */
export function formulaRefs(model: MetricsModel, expression: string): string[] {
  const names = new Set([
    ...model.queries.map(({ name }) => name),
    ...Object.values(compareNames(model)),
    ...model.formulas.map(({ name }) => name),
  ]);
  const operands = expression.match(FORMULA_OPERAND) ?? [];
  return [...new Set(operands)].filter((word) => names.has(word));
}

/** The formulas whose expression refers to `name`, or to its compare copy when it is a query. */
export function dependents(model: MetricsModel, name: string): string[] {
  const copy = compareNames(model)[name];
  return model.formulas
    .filter((formula) => {
      const refs = formulaRefs(model, formula.expression);
      return (
        formula.name !== name &&
        (refs.includes(name) || (copy !== undefined && refs.includes(copy)))
      );
    })
    .map((formula) => formula.name);
}

/** The formulas that refer to a compare copy, so the comparison can't change under them. */
export function compareDependents(model: MetricsModel): string[] {
  const copies = new Set(Object.values(compareNames(model)));
  return model.formulas
    .filter((formula) => formulaRefs(model, formula.expression).some((name) => copies.has(name)))
    .map((formula) => formula.name);
}

export function shownOutputsUseComparison(model: MetricsModel): boolean {
  const used = new Set(outputNames(model));
  const copies = new Set(Object.values(compareNames(model)));
  const formulas = new Map(model.formulas.map(({ name, expression }) => [name, expression]));
  for (const name of used) {
    if (copies.has(name)) {
      return true;
    }
    const expression = formulas.get(name);
    if (expression !== undefined) {
      for (const operand of formulaRefs(model, expression)) {
        used.add(operand);
      }
    }
  }
  return false;
}

/**
 * Each output's group keys as StructQL infers them, in the order they were written: a query's own,
 * its copy's, and for a formula those of its first grouped operand (none for a constant such as
 * `42`).
 */
export function outputGroupKeys(model: MetricsModel): Map<string, string[]> {
  const groups = new Map<string, string[]>();
  const copies = compareNames(model);
  for (const query of model.queries) {
    const keys = query.groupBy ?? [];
    groups.set(query.name, keys);
    if (copies[query.name]) {
      groups.set(copies[query.name], keys);
    }
  }
  for (const formula of model.formulas) {
    const grouped = formulaRefs(model, formula.expression)
      .map((name) => groups.get(name))
      .find((keys) => keys !== undefined && keys.length > 0);
    groups.set(formula.name, grouped ?? []);
  }
  return groups;
}

/** Each output's group keys as a set, so two outputs that group alike compare equal. */
function outputGroups(model: MetricsModel): Map<string, string> {
  return new Map(
    [...outputGroupKeys(model)].map(([name, keys]) => [name, JSON.stringify([...keys].sort())])
  );
}

/** Why StructQL would refuse the document as the tab built it, or null when it can run. */
export function metricsProblem(
  model: MetricsModel,
  catalog?: Record<string, CatalogMetric | undefined>
): string | null {
  const metric = model.queries[0].metric?.metric;
  if (model.result === 'distribution' && metric && catalog?.[metric]?.exponential) {
    return 'This metric uses exponential buckets. Choose Time series to run it.';
  }
  const { compare } = model;
  if (compare && durationSeconds(compare) % durationSeconds(model.step) !== 0) {
    const label = COMPARE_SHIFTS.find(([shift]) => shift === compare)?.[1] ?? compare;
    return `Compare with ${label} needs a step that divides ${compare}, and this range uses ${model.step}. Choose a shorter range or remove the comparison.`;
  }
  const groups = outputGroups(model);
  const shown = outputNames(model);
  if (shown.length > 1 && new Set(shown.map((name) => groups.get(name))).size > 1) {
    return `The shown results group differently (${shown
      .map(
        (name) =>
          `${name} by ${(JSON.parse(groups.get(name) ?? '[]') as string[]).join(', ') || 'nothing'}`
      )
      .join('; ')}). Show results that group alike, or give the queries the same group by.`;
  }
  return null;
}

/** Every query has a metric and the builder's checks pass, so Run can submit the draft. */
export function metricsReady(
  model: MetricsModel,
  catalog?: Record<string, CatalogMetric | undefined>
): boolean {
  return model.queries.every((query) => query.metric) && metricsProblem(model, catalog) === null;
}

/** Each query, its compare copy and each formula, in document order. */
export function allOutputs(model: MetricsModel): string[] {
  const copies = compareNames(model);
  return [
    ...model.queries.map(({ name }) => name),
    ...model.queries.flatMap(({ name }) => copies[name] ?? []),
    ...model.formulas.map(({ name }) => name),
  ];
}

/** The names a time series returns: `output`, else the last formula, else the first query. */
export function outputNames(model: MetricsModel): string[] {
  if (model.output) {
    return model.output;
  }
  const formula = model.formulas[model.formulas.length - 1];
  return [formula?.name ?? model.queries[0].name];
}

/** Whether `top` can be set on this query: it is the document's single output. */
export function canTop(model: MetricsModel, name: string): boolean {
  const shown = outputNames(model);
  return shown.length === 1 && shown[0] === name;
}

/**
 * A model as the tab writes it: one query alone needs no `output`; more need it listed. `top`
 * ranks one returned query, so it stays only on a grouped query that is the single output.
 */
function normalize(model: MetricsModel, shown: string[]): MetricsModel {
  const several =
    model.queries.length > 1 || model.formulas.length > 0 || model.compare !== undefined;
  const listed = allOutputs(model).filter((name) => shown.includes(name));
  const output = listed.length ? listed : allOutputs(model);
  const next = { ...model, output: several ? output : undefined };
  const queries: MetricQuery[] = next.queries.map((query) => {
    if (!query.top || (query.groupBy?.length && canTop(next, query.name))) {
      return query;
    }
    return withoutKey(query, 'top');
  });
  const needsV1 = (next.output?.length ?? 0) > 1 || queries.some((query) => query.top);
  return {
    ...next,
    ...(next.version === 'struct-condition/0' && needsV1 ? { version: 'struct-condition/1' } : {}),
    queries,
  };
}

function shownOf(model: MetricsModel): string[] {
  return model.output ?? outputNames(model);
}

/** A range edit picks the step again; with a comparison, the next one up that divides its shift. */
export function setRange(model: MetricsModel, range: ExploreRange): MetricsModel {
  const step = stepFor(range) ?? model.step;
  return {
    ...model,
    range,
    step: (model.compare && alignedStep(step, model.compare)) || step,
  };
}

export function updateQuery(
  model: MetricsModel,
  name: string,
  change: (query: MetricQuery) => MetricQuery
): MetricsModel {
  return normalize(
    {
      ...model,
      queries: model.queries.map((query) => (query.name === name ? change(query) : query)),
    },
    shownOf(model)
  );
}

/** A picked metric gets its type-fit aggregation, and `top` its defaults for that value. */
export function pickMetric(
  model: MetricsModel,
  name: string,
  metric: string,
  type: MetricType | undefined
): MetricsModel {
  const aggregation = defaultAggregation(metric, type);
  const next = updateQuery(model, name, (query) => ({
    ...query,
    metric: aggregation,
    ...(query.groupBy?.length ? { top: defaultTop(aggregation) } : {}),
  }));
  return next.result === 'distribution' && type !== undefined && type !== 'histogram'
    ? setResult(next, 'time_series')
    : next;
}

/** Advanced time and space; `other` turns off when the value stops being additive. */
export function setAggregation(
  model: MetricsModel,
  name: string,
  metric: MetricAggregation
): MetricsModel {
  return updateQuery(model, name, (query) => ({
    ...query,
    metric,
    ...(query.top ? { top: { ...query.top, other: query.top.other && isAdditive(metric) } } : {}),
  }));
}

/**
 * A query's group-by keys. Every query shares them, since StructQL refuses outputs or formula
 * operands grouped differently. The first keys add `top`'s defaults.
 */
export function setGroupBy(model: MetricsModel, name: string, groupBy: string[]): MetricsModel {
  const shared = model.queries.length > 1 || model.formulas.length > 0;
  return normalize(
    {
      ...model,
      queries: model.queries.map((query) => {
        if (!shared && query.name !== name) {
          return query;
        }
        const { top } = query;
        const rest = withoutKey(withoutKey(query, 'top'), 'groupBy');
        return groupBy.length ? { ...rest, groupBy, top: top ?? defaultTop(query.metric) } : rest;
      }),
    },
    shownOf(model)
  );
}

/** The next free query name, A to F, with the first query's groups; it is shown. */
export function addQuery(model: MetricsModel): MetricsModel {
  const name = nextQueryName(model);
  if (!name) {
    return model;
  }
  const groupBy = model.queries[0].groupBy;
  const next = { ...model, queries: [...model.queries, { name, ...(groupBy ? { groupBy } : {}) }] };
  const copy = compareNames(next)[name];
  return normalize(next, [...shownOf(model), name, ...(copy ? [copy] : [])]);
}

/**
 * A removal can free a name a compare copy was numbered past, so the copy takes a shorter name.
 * Formula operands and shown outputs follow each renamed copy, and the removed names leave.
 */
function withoutName(model: MetricsModel, name: string): MetricsModel {
  const before = compareNames(model);
  const next = {
    ...model,
    queries: model.queries.filter((query) => query.name !== name),
    formulas: model.formulas.filter((formula) => formula.name !== name),
  };
  const after = compareNames(next);
  const renamed = new Map(
    Object.keys(after).flatMap((query) =>
      before[query] !== after[query] ? [[before[query], after[query]] as const] : []
    )
  );
  const removed = [name, ...(before[name] !== undefined ? [before[name]] : [])];
  const shown = shownOf(model)
    .filter((output) => !removed.includes(output))
    .map((output) => renamed.get(output) ?? output);
  return normalize(
    {
      ...next,
      formulas: next.formulas.map((formula) => ({
        ...formula,
        expression: formula.expression.replace(
          FORMULA_OPERAND,
          (word) => renamed.get(word) ?? word
        ),
      })),
    },
    shown
  );
}

/** A query no formula refers to; one always stays. */
export function removeQuery(model: MetricsModel, name: string): MetricsModel {
  if (model.queries.length < 2 || dependents(model, name).length) {
    return model;
  }
  return withoutName(model, name);
}

/** Compare adds, per query, a copy shifted earlier; a copy is shown with its query. */
export function setCompare(model: MetricsModel, compare: CompareShift | undefined): MetricsModel {
  if (
    (compare && !canCompare(model)) ||
    (compare !== model.compare && compareDependents(model).length)
  ) {
    return model;
  }
  const shown = shownOf(model);
  const next = {
    ...model,
    compare,
    step: (compare && alignedStep(model.step, compare)) || model.step,
  };
  const before = compareNames(model);
  const names = compareNames(next);
  const sources = new Map(Object.keys(before).map((query) => [before[query], query]));
  const kept = shown.map((name) => {
    const source = sources.get(name);
    return source === undefined ? name : (names[source] ?? source);
  });
  const copies = model.queries.flatMap(({ name }) =>
    shown.includes(name) && names[name] ? [names[name]] : []
  );
  return normalize(next, [...kept, ...copies]);
}

/** A new formula, shown; every query takes the first query's groups so the formula can join them. */
export function addFormula(model: MetricsModel): MetricsModel {
  if (model.formulas.length >= MAX_FORMULAS) {
    return model;
  }
  const taken = takenNames(model);
  let index = 1;
  while (taken.has(`F${index}`)) {
    index++;
  }
  const formula: Formula = { name: `F${index}`, expression: '', unit: '1' };
  const groupBy = model.queries[0].groupBy;
  return normalize(
    {
      ...model,
      queries: model.queries.map((query) => ({
        ...withoutKey(query, 'groupBy'),
        ...(groupBy?.length ? { groupBy } : {}),
      })),
      formulas: [...model.formulas, formula],
    },
    [...shownOf(model), formula.name]
  );
}

export function updateFormula(model: MetricsModel, name: string, formula: Formula): MetricsModel {
  return normalize(
    {
      ...model,
      formulas: model.formulas.map((current) => (current.name === name ? formula : current)),
    },
    shownOf(model)
  );
}

/** A formula no other formula refers to. */
export function removeFormula(model: MetricsModel, name: string): MetricsModel {
  if (dependents(model, name).length) {
    return model;
  }
  return withoutName(model, name);
}

/** Show or hide a query (with its compare copy) or a formula; one output always stays. */
export function toggleOutput(model: MetricsModel, name: string, shown: boolean): MetricsModel {
  const copy = compareNames(model)[name];
  const names = copy ? [name, copy] : [name];
  const current = shownOf(model);
  const next = shown ? [...current, ...names] : current.filter((output) => !names.includes(output));
  return next.length ? normalize(model, next) : model;
}

/** Time series, or for one histogram query its Distribution, without groups, top or compare. */
export function setResult(model: MetricsModel, result: MetricsModel['result']): MetricsModel {
  if (result === 'time_series') {
    return { ...model, result };
  }
  const [query] = model.queries;
  return {
    ...model,
    result,
    queries: [
      {
        name: query.name,
        ...(query.metric ? { metric: query.metric } : {}),
        ...(query.filter ? { filter: query.filter } : {}),
      },
    ],
    compare: undefined,
    formulas: [],
    output: undefined,
  };
}

function quote(value: string): string {
  return `'${value.replace(/\\/g, '\\\\').replace(/'/g, "\\'")}'`;
}

/** `label = 'value'` added to a filter with AND, or null when no filter key can name the label. */
export function addLabelFilter(
  filter: string | undefined,
  label: string,
  value: string
): string | null {
  const key = filterKey(label);
  if (key === null) {
    return null;
  }
  const clause = `${key} = ${quote(value)}`;
  return filter?.trim() ? `(${filter.trim()}) AND ${clause}` : clause;
}

/* -------------------------------------------------------------------- breakdowns */

/**
 * Whether a metrics read was refused for load: a busy server (503) or a workspace out of requests
 * (429). A shorter range wouldn't help, so the run's notice and a breakdown's leave that hint out.
 */
export function refusedForLoad(status: number | undefined): boolean {
  return status === 429 || status === 503;
}

/** Breakdowns a run reads at first and per **More breakdowns**, their top groups, and reads in flight. */
export const BREAKDOWN_PAGE = 6;
export const BREAKDOWN_TOP = 5;
export const BREAKDOWN_READS = 3;

/** The query a run breaks down: its only query, ungrouped, with a metric, no formula or comparison. */
export function breakdownQuery(model: MetricsModel): MetricQuery | null {
  const [query] = model.queries;
  return model.result === 'time_series' &&
    model.queries.length === 1 &&
    !model.formulas.length &&
    !model.compare &&
    query.metric &&
    !query.groupBy?.length
    ? query
    : null;
}

/** Why a time series gets no breakdowns, when the reader can change it: several outputs. */
export function breakdownsNote(model: MetricsModel): string | null {
  return model.result === 'time_series' &&
    (model.queries.length > 1 || model.formulas.length > 0 || model.compare)
    ? 'Breakdowns show for a single query without formulas or a comparison.'
    : null;
}

/**
 * One label of a metric over a run's window (`POST /api/telemetry/metric-labels`): its distinct
 * values in the rolled-up hours, or null when only the raw keys read of the rest found it.
 */
export type WindowLabel = { name: string; distinct: number | null };
export type WindowLabels = { labels: WindowLabel[]; partial: boolean; error?: string };

/** The metric labels response (`TelemetryMetricLabelsResponse`), keeping only named labels. */
export function readWindowLabels(response: unknown): WindowLabels {
  if (!isExploreRecord(response)) {
    return { labels: [], partial: false };
  }
  const labels = (Array.isArray(response.labels) ? (response.labels as unknown[]) : []).flatMap(
    (label): WindowLabel[] =>
      isExploreRecord(label) && typeof label.name === 'string' && label.name
        ? [
            {
              name: label.name,
              distinct: typeof label.distinctValues === 'number' ? label.distinctValues : null,
            },
          ]
        : []
  );
  return {
    labels,
    partial: isExploreRecord(response.discoveryNotice) && response.discoveryNotice.partial === true,
    ...(typeof response.error === 'string' && response.error ? { error: response.error } : {}),
  };
}

/**
 * The labels to break a metric down by, in panel order, from their distinct values over the run's
 * window: labels with fewer than 2 values are left out; the metric's own labels come before
 * `resource.` keys, then fewest values first, uncounted labels last, ties by name.
 */
export function breakdownLabels(labels: WindowLabel[]): string[] {
  const resource = (label: WindowLabel) => Number(label.name.startsWith('resource.'));
  const values = (label: WindowLabel) => label.distinct ?? Infinity;
  return labels
    .filter((label) => label.distinct === null || label.distinct >= 2)
    .sort(
      (a, b) =>
        resource(a) - resource(b) ||
        (values(a) === values(b) ? 0 : values(a) - values(b)) ||
        a.name.localeCompare(b.name, 'en')
    )
    .map((label) => label.name);
}

/** One breakdown: the query grouped by `label` alone, its top groups, over the run's window and step. */
export function breakdownDocument(
  model: MetricsModel,
  query: MetricQuery,
  label: string,
  window: ExploreWindow
): ExploreDocument {
  return writeMetrics({
    version: 'struct-condition/1',
    range: { start: window.start, end: window.end },
    step: model.step,
    result: 'time_series',
    queries: [
      {
        ...query,
        groupBy: [label],
        top: { limit: BREAKDOWN_TOP, by: 'avg', other: isAdditive(query.metric) },
      },
    ],
    formulas: [],
  });
}

/* ----------------------------------------------------------------------- catalog */

export type CatalogMetric = {
  name: string;
  type?: MetricType;
  exponential?: boolean;
  unit: string;
  description: string;
  labels: string[];
  lastSeen?: string;
  lastSeenHour: boolean;
};

/** The parts of a catalog answer that hit a read limit (`discovery_notice`), as `part (reason)`. */
export type CatalogListing = {
  metrics: CatalogMetric[];
  total: number;
  hint?: string;
  partial?: string[];
};

export type MetricLabel = { name: string; values: string[] };
export type MetricDetail = {
  metric?: CatalogMetric;
  /** Missing when the count read hit a limit: the server's 0 then means unknown. */
  series?: number;
  labels: MetricLabel[];
  exponential: boolean;
  partial?: string[];
};

/**
 * A catalog answer as the query's data, or a thrown error: a read the database refused comes back
 * as HTTP 200 with `error`, which must fail the query rather than cache as an empty success.
 */
export function catalogAnswer<T>(response: T): T {
  if (isExploreRecord(response) && typeof response.error === 'string' && response.error) {
    throw new ExploreRejected([response.error]);
  }
  return response;
}

function partialParts(response: ExploreDocument): string[] | undefined {
  const notice = response.discovery_notice;
  if (!isExploreRecord(notice) || notice.partial !== true || !Array.isArray(notice.failed_parts)) {
    return undefined;
  }
  return (notice.failed_parts as unknown[]).flatMap((part) =>
    isExploreRecord(part) && typeof part.part === 'string'
      ? [typeof part.reason === 'string' ? `${part.part} (${part.reason})` : part.part]
      : []
  );
}

const TYPES: MetricType[] = ['counter', 'updown_counter', 'gauge', 'histogram'];
const strings = (value: unknown): string[] =>
  Array.isArray(value) ? value.filter((item): item is string => typeof item === 'string') : [];

function readCatalogMetric(value: unknown): CatalogMetric | null {
  if (!isExploreRecord(value) || typeof value.name !== 'string' || !value.name) {
    return null;
  }
  const lastSeen =
    typeof value.last_seen === 'string' && Number.isFinite(Date.parse(value.last_seen))
      ? value.last_seen
      : undefined;
  return {
    name: value.name,
    type: TYPES.find((type) => type === value.type),
    unit: typeof value.unit === 'string' ? value.unit : '',
    description: typeof value.description === 'string' ? value.description : '',
    labels: strings(value.labels),
    ...(lastSeen ? { lastSeen } : {}),
    lastSeenHour: value.last_seen_precision === 'hour',
  };
}

/** The `describe` metrics listing, read defensively: the response is loosely typed. */
export function readCatalogListing(response: unknown): CatalogListing {
  if (!isExploreRecord(response)) {
    return { metrics: [], total: 0 };
  }
  const metrics = (Array.isArray(response.metrics) ? response.metrics : [])
    .map(readCatalogMetric)
    .filter((metric): metric is CatalogMetric => metric !== null);
  const partial = partialParts(response);
  return {
    metrics,
    total: typeof response.total === 'number' ? response.total : metrics.length,
    ...(typeof response.hint === 'string' ? { hint: response.hint } : {}),
    ...(partial?.length ? { partial } : {}),
  };
}

/** One metric's `describe` detail: its labels with top values, and its series count. */
export function readMetricDetail(response: unknown): MetricDetail {
  if (!isExploreRecord(response)) {
    return { labels: [], exponential: false };
  }
  const labels = (Array.isArray(response.labels) ? (response.labels as unknown[]) : []).flatMap(
    (label): MetricLabel[] =>
      isExploreRecord(label) && typeof label.name === 'string'
        ? [{ name: label.name, values: strings(label.values) }]
        : []
  );
  const metric = readCatalogMetric(response.metric);
  const partial = partialParts(response);
  const seriesUnknown = partial?.some((part) => part.startsWith('series'));
  return {
    ...(metric ? { metric } : {}),
    ...(typeof response.series === 'number' && !seriesUnknown ? { series: response.series } : {}),
    labels,
    exponential: response.buckets === 'exponential',
    ...(partial?.length ? { partial } : {}),
  };
}

/** `last_seen` for the picker: exact, or "about" when it is a rolled-up hour's end. */
export function lastSeenText(metric: CatalogMetric, now: number): string | null {
  if (!metric.lastSeen) {
    return null;
  }
  const minutes = Math.max(0, Math.round((now - Date.parse(metric.lastSeen)) / 60_000));
  let ago = 'just now';
  if (minutes >= 2880) {
    ago = `${Math.round(minutes / 1440)} d ago`;
  } else if (minutes >= 120) {
    ago = `${Math.round(minutes / 60)} h ago`;
  } else if (minutes >= 1) {
    ago = `${minutes} min ago`;
  }
  return `Last seen ${metric.lastSeenHour ? 'about ' : ''}${ago}`;
}
