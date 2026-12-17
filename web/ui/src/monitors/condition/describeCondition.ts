/**
 * Plain-English descriptions of a condition document, for people who never saw its JSON.
 *
 * Filters, ``having`` clauses and formula expressions stay as written: they are already
 * readable text, and paraphrasing them could change their meaning. The words around them
 * say what is counted, what is compared, over which window and how often. Unknown shapes
 * fall back to the authored text rather than failing.
 */

import {
  comparedGroupKeys,
  conditionGroupKeys,
  isCompoundDetect,
  isShareOfGroups,
  isThresholdDetect,
  type ConditionAnomalyDetect,
  type ConditionComparator,
  type ConditionDetect,
  type ConditionLeafDetect,
  type ConditionMetricAggregation,
  type ConditionMonitorDocument,
  type ConditionQuery,
  type ConditionSignal,
} from './conditionDocument';

/**
 * ``record[key]`` for the record's own keys only. Keys come from stored documents, so a
 * value like ``constructor`` must not reach ``Object.prototype``.
 */
function own<T>(record: Record<string, T>, key: unknown): T | undefined {
  return typeof key === 'string' && Object.prototype.hasOwnProperty.call(record, key)
    ? record[key]
    : undefined;
}

const DURATION = /^([1-9][0-9]*)(s|m|h|d)$/;
const DURATION_WORDS: Record<string, [string, string]> = {
  s: ['second', 'seconds'],
  m: ['minute', 'minutes'],
  h: ['hour', 'hours'],
  d: ['day', 'days'],
};

/** ``15m`` → ``15 minutes``. Text that isn't a language duration is returned as is. */
export function formatConditionDuration(duration: string): string {
  if (typeof duration !== 'string') {
    return String(duration ?? '');
  }
  const match = DURATION.exec(duration.trim());
  if (!match) {
    return duration;
  }
  const count = Number(match[1]);
  const [one, many] = DURATION_WORDS[match[2]];
  return `${count.toLocaleString('en-US')} ${count === 1 ? one : many}`;
}

/** The cadence the language uses when a document leaves it out. */
export const DEFAULT_CONDITION_CADENCE = '5m';

/** Text for any value, without calling its own ``toString`` (which may not exist). */
function safeText(value: unknown): string {
  if (typeof value === 'string') {
    return value;
  }
  if (typeof value === 'number' || typeof value === 'boolean' || value == null) {
    return String(value);
  }
  try {
    return JSON.stringify(value) ?? '';
  } catch {
    return '?';
  }
}

function formatNumber(value: number): string {
  if (typeof value !== 'number' || !Number.isFinite(value)) {
    return safeText(value);
  }
  // 15 significant digits show any stored value as written (0.0000001, 14.4) without
  // binary-float noise (0.1 + 0.2 reads 0.3).
  return value.toLocaleString('en-US', { maximumSignificantDigits: 15 });
}

// A measured value reads to 4 significant digits, but never loses a whole digit.
const FIRING_VALUE_DIGITS = 4;

/**
 * A measured value for reading: 4 significant digits, keeping every whole digit
 * (``99.4152046783626`` → ``99.42``, ``130.059126618197`` → ``130.1``, ``123456.7`` →
 * ``123,457``, ``0.000123456`` → ``0.0001235``). A rule's own values keep their stored
 * precision instead (``formatNumber``).
 */
function formatMeasured(value: number): string {
  if (typeof value !== 'number' || !Number.isFinite(value)) {
    return safeText(value);
  }
  const magnitude = Math.abs(value);
  const wholeDigits = magnitude >= 1 ? Math.floor(Math.log10(magnitude)) + 1 : 0;
  const digits = Math.min(21, Math.max(FIRING_VALUE_DIGITS, wholeDigits));
  return value.toLocaleString('en-US', { maximumSignificantDigits: digits });
}

/** A number in its declared unit: ``5`` with ``%`` → ``5%``, ``250`` with ``ms`` → ``250 ms``. */
export function formatConditionValue(value: number, unit: string | null): string {
  return withUnit(formatNumber(value), unit);
}

/** A firing's value in its unit, rounded for reading: ``19.5402298850575`` with ``%`` → ``19.54%``. */
export function formatFiringValue(value: number, unit: string | null): string {
  return withUnit(formatMeasured(value), unit);
}

function withUnit(number: string, unit: string | null): string {
  switch (unit) {
    case null:
    case '1':
    case '{count}':
      return number;
    case '%':
      return `${number}%`;
    case 'USD':
      return `$${number}`;
    case '{count}/s':
      return `${number}/s`;
    case '{count}/min':
      return `${number}/min`;
    default:
      return `${number} ${unit}`;
  }
}

const UNIT_WORDS: Record<string, string> = {
  '%': 'percent',
  '1': 'a plain number',
  ns: 'nanoseconds',
  us: 'microseconds',
  ms: 'milliseconds',
  s: 'seconds',
  min: 'minutes',
  h: 'hours',
  By: 'bytes',
  KiBy: 'KiB',
  MiBy: 'MiB',
  GiBy: 'GiB',
  '{count}': 'a count',
  '{count}/s': 'events per second',
  '{count}/min': 'events per minute',
  USD: 'US dollars',
};

/** A declared unit in words: ``%`` → ``percent``. Unknown units are returned as written. */
export function describeUnit(unit: string): string {
  return own(UNIT_WORDS, unit) ?? String(unit);
}

function capitalize(text: string): string {
  return text.length > 0 ? text.charAt(0).toUpperCase() + text.slice(1) : text;
}

// ---------------------------------------------------------------------------
// Queries
// ---------------------------------------------------------------------------

const SIGNAL_ROWS: Record<ConditionSignal, { one: string; many: string }> = {
  traces: { one: 'span', many: 'spans' },
  logs: { one: 'log line', many: 'log lines' },
  metrics: { one: 'sample', many: 'samples' },
};

function rowsOf(signal: ConditionSignal): { one: string; many: string } {
  return own(SIGNAL_ROWS, signal) ?? { one: 'row', many: 'rows' };
}

// A function name may hold a point: a percentile such as p99.9.
const CALL = /^\s*([A-Za-z_][A-Za-z0-9_.]*)\s*\(\s*(.*?)\s*\)\s*$/;

const PERCENTILE_NAME = 'p(?:[1-9][0-9]?(?:\\.[0-9]?[1-9])?|0\\.[0-9]?[1-9])';
const PERCENTILE = new RegExp(`^${PERCENTILE_NAME}$`);
const STARTS_WITH_PERCENTILE = new RegExp(`^${PERCENTILE_NAME}(?![0-9.])`);
const FIELD_AGGREGATION_WORDS = new Map([
  ['sum', 'sum of'],
  ['avg', 'average'],
  ['min', 'minimum'],
  ['max', 'maximum'],
]);

function parseCall(text: string): { fn: string; arg: string } | null {
  const match = CALL.exec(text);
  return match ? { fn: match[1].toLowerCase(), arg: match[2] } : null;
}

/**
 * What a query computes. ``authored`` marks text shown exactly as the author wrote it
 * (an aggregation this page has no words for), which is never re-capitalized.
 */
type Measure = { text: string; authored: boolean };

function generated(text: string): Measure {
  return { text, authored: false };
}

function asWritten(text: string): Measure {
  return { text, authored: true };
}

function eventMeasure(aggregation: string, signal: ConditionSignal): Measure {
  const rows = rowsOf(signal);
  const call = parseCall(aggregation);
  if (!call) {
    return asWritten(aggregation);
  }
  const { fn, arg } = call;
  if (arg === '') {
    if (fn === 'count') {
      return generated(`count of ${rows.many}`);
    }
    if (fn === 'rate') {
      return generated(`${rows.many} per second`);
    }
    return asWritten(aggregation);
  }
  if (fn === 'count_distinct') {
    return generated(`number of distinct ${arg} values`);
  }
  if (arg === 'timestamp' && (fn === 'max' || fn === 'min')) {
    return generated(`time of the ${fn === 'max' ? 'latest' : 'earliest'} ${rows.one}`);
  }
  const words = FIELD_AGGREGATION_WORDS.get(fn);
  if (words) {
    return generated(`${words} ${arg}`);
  }
  if (PERCENTILE.test(fn)) {
    return generated(`${fn} of ${arg}`);
  }
  return asWritten(aggregation);
}

function perEntityMeasure(query: ConditionQuery): Measure {
  const perEntity = query.perEntity;
  const outerText = typeof query.aggregation === 'string' ? query.aggregation : '';
  if (!perEntity) {
    return asWritten(outerText);
  }
  const inner = eventMeasure(String(perEntity.aggregation), query.signal).text;
  const by = Array.isArray(perEntity.by) ? perEntity.by.join(' and ') : String(perEntity.by);
  // The query's own aggregation then reduces the per-entity values.
  const outer = parseCall(outerText)?.fn ?? '';
  const phrase = new Map([
    ['max', `highest ${inner} for any one ${by}`],
    ['min', `lowest ${inner} for any one ${by}`],
    ['avg', `average ${inner} per ${by}`],
    ['sum', `${inner}, summed over every ${by}`],
    ['count', `number of distinct ${by} values`],
  ]).get(outer);
  if (phrase) {
    return generated(phrase);
  }
  if (PERCENTILE.test(outer)) {
    return generated(`${outer} of ${inner} per ${by}`);
  }
  return asWritten(`${outerText} of ${inner} per ${by}`);
}

const METRIC_TIME_WORDS: Record<string, string> = {
  latest: 'latest value',
  avg: 'average',
  min: 'minimum',
  max: 'maximum',
  sum: 'sum',
  count: 'number of samples',
  increase: 'increase',
  rate: 'per-second rate',
};
const METRIC_SPACE_WORDS: Record<string, string> = {
  sum: 'summed across series',
  avg: 'averaged across series',
  min: 'lowest across series',
  max: 'highest across series',
};

function metricMeasure(metric: ConditionMetricAggregation): Measure {
  const { space } = metric;
  if (!metric.time) {
    // Histograms leave ``time`` out: buckets are pooled across series first.
    if (PERCENTILE.test(space)) {
      return generated(`${space} of ${metric.metric} (histogram)`);
    }
    return space === 'avg'
      ? generated(`average of ${metric.metric} (histogram)`)
      : asWritten(`${space} of ${metric.metric}`);
  }
  const across = own(METRIC_SPACE_WORDS, space) ?? `${space} across series`;
  const time = own(METRIC_TIME_WORDS, metric.time);
  return time
    ? generated(`${time} of ${metric.metric}, ${across}`)
    : asWritten(`${metric.time} of ${metric.metric}, ${across}`);
}

export type QueryDescription = {
  /** What one query computes, e.g. "Count of spans" or "p95 of duration". */
  measure: string;
  /** The filter as written, or ``null`` when the query matches everything. */
  filter: string | null;
  groupBy: string[];
  /** The ``having`` clause as written: groups that fail it are dropped. */
  having: string | null;
  /** The query's own window, when it overrides the monitor's, in words. */
  window: string | null;
  /** How far back the query's window is moved, in words ("1 day"). */
  shift: string | null;
};

/** Trimmed text, or ``null`` for anything empty or not a string. */
function textOrNull(value: unknown): string | null {
  return typeof value === 'string' && value.trim() ? value.trim() : null;
}

/** A measure starts with a capital, unless it starts with a percentile name or is as written. */
function startMeasure(measure: Measure): string {
  if (measure.authored || STARTS_WITH_PERCENTILE.test(measure.text)) {
    return measure.text;
  }
  return capitalize(measure.text);
}

export function describeQuery(query: ConditionQuery): QueryDescription {
  let measure: Measure;
  if (query.signal === 'metrics' && query.metric) {
    measure = metricMeasure(query.metric);
  } else if (query.perEntity) {
    measure = perEntityMeasure(query);
  } else if (typeof query.aggregation === 'string' && query.aggregation) {
    measure = eventMeasure(query.aggregation, query.signal);
  } else {
    measure = generated(`matching ${rowsOf(query.signal).many}`);
  }
  const window = textOrNull(query.window);
  const shift = textOrNull(query.shift);
  return {
    measure: startMeasure(measure),
    filter: textOrNull(query.filter),
    groupBy: Array.isArray(query.groupBy) ? query.groupBy.map(String) : [],
    having: textOrNull(query.having),
    window: window ? formatConditionDuration(window) : null,
    shift: shift ? formatConditionDuration(shift) : null,
  };
}

// Aggregations whose result is in the unit of their field (and every percentile): a count of durations is a count.
const UNIT_PRESERVING = new Set(['sum', 'avg', 'min', 'max']);

/**
 * The unit a name's values are in, when the document says or the language fixes it: a
 * formula's declared ``unit``; ``ms`` for a span's ``duration`` field under an aggregation
 * that keeps its unit; ``s`` for ``max(timestamp)``/``min(timestamp)`` (seconds since the
 * epoch); per second for ``rate()``. ``null`` when unknown (a metric's unit is its
 * instrument's, which the document omits).
 */
export function unitOf(doc: ConditionMonitorDocument, name: string): string | null {
  const formula = doc.formulas?.find((f) => f.name === name);
  if (formula) {
    return formula.unit;
  }
  const query = doc.queries.find((q) => q.name === name);
  if (!query || query.signal === 'metrics' || query.perEntity) {
    return null;
  }
  const call = parseCall(typeof query.aggregation === 'string' ? query.aggregation : '');
  if (!call) {
    return null;
  }
  if (call.fn === 'rate' && call.arg === '') {
    return '{count}/s';
  }
  if (call.arg === 'timestamp' && (call.fn === 'max' || call.fn === 'min')) {
    return 's';
  }
  if (
    query.signal === 'traces' &&
    call.arg === 'duration' &&
    (UNIT_PRESERVING.has(call.fn) || PERCENTILE.test(call.fn))
  ) {
    return 'ms';
  }
  return null;
}

// ---------------------------------------------------------------------------
// Detect
// ---------------------------------------------------------------------------

const COMPARATOR_WORDS: Record<ConditionComparator, string> = {
  '>': 'above',
  '>=': 'at or above',
  '<': 'below',
  '<=': 'at or below',
  '==': 'equal to',
  '!=': 'not equal to',
};

function comparatorWords(op: ConditionComparator): string {
  return own(COMPARATOR_WORDS, op) ?? op;
}

/** A share as a percent, keeping its precision: ``0.2`` → ``20%``, ``0.0001`` → ``0.01%``. */
function formatShare(share: number): string {
  return isFiniteNumber(share) ? `${formatNumber(share * 100)}%` : safeText(share);
}

function isFiniteNumber(value: unknown): value is number {
  return typeof value === 'number' && Number.isFinite(value);
}

/**
 * The anomaly defaults (plan decision 10): sensitivity 3, and a trigger of 80% of the points
 * in the last 15 minutes. A step that leaves them out behaves exactly as if it set them.
 */
const ANOMALY_DEFAULTS = { sensitivity: 3, share: 0.8, within: '15m' };

function anomalyPhrase(leaf: ConditionAnomalyDetect): string {
  let movement: string;
  if (leaf.direction === 'above') {
    movement = 'goes above its normal band';
  } else if (leaf.direction === 'below') {
    movement = 'drops below its normal band';
  } else {
    movement = 'leaves its normal band';
  }
  const sensitivity = isFiniteNumber(leaf.sensitivity)
    ? leaf.sensitivity
    : ANOMALY_DEFAULTS.sensitivity;
  const share = isFiniteNumber(leaf.trigger?.share) ? leaf.trigger.share : ANOMALY_DEFAULTS.share;
  const within = textOrNull(leaf.trigger?.within) ?? ANOMALY_DEFAULTS.within;
  return `${leaf.on} ${movement} (sensitivity ${formatNumber(sensitivity)}), for at least ${formatShare(share)} of points in ${formatConditionDuration(within)}`;
}

/** One leaf of ``detect`` as a clause: "F1 is above 5%". */
export function describeLeaf(doc: ConditionMonitorDocument, leaf: ConditionLeafDetect): string {
  if (isThresholdDetect(leaf)) {
    const value = formatConditionValue(leaf.value, unitOf(doc, leaf.on));
    return `${leaf.on} is ${comparatorWords(leaf.op)} ${value}`;
  }
  switch (leaf.kind) {
    case 'anomaly':
      return anomalyPhrase(leaf);
    case 'forecast': {
      const value = formatConditionValue(leaf.value, unitOf(doc, leaf.on));
      return `a ${leaf.method} forecast of ${leaf.on}, ${formatConditionDuration(leaf.horizon)} ahead, is ${comparatorWords(leaf.op)} ${value}`;
    }
    case 'outlier':
      return `${leaf.on} for one group differs from its peers (${String(leaf.method ?? 'mad').toUpperCase()}, tolerance ${formatNumber(leaf.tolerance)})`;
    default:
      // A kind this page doesn't know yet: show it as authored.
      return JSON.stringify(leaf);
  }
}

function shortLeaf(doc: ConditionMonitorDocument, leaf: ConditionLeafDetect): string {
  if (isThresholdDetect(leaf)) {
    return `${leaf.on} ${leaf.op} ${formatConditionValue(leaf.value, unitOf(doc, leaf.on))}`;
  }
  switch (leaf.kind) {
    case 'anomaly':
      return leaf.direction === 'both'
        ? `${leaf.on} outside its band`
        : `${leaf.on} ${leaf.direction} its band`;
    case 'forecast':
      return `${leaf.on} forecast ${leaf.op} ${formatConditionValue(leaf.value, unitOf(doc, leaf.on))} ${leaf.horizon} ahead`;
    case 'outlier':
      return `${leaf.on} outlier`;
    default: {
      // A kind this page doesn't know yet: name it.
      const kind = (leaf as { kind?: unknown }).kind;
      return typeof kind === 'string' ? kind : '';
    }
  }
}

export type DetectDescription = {
  /** A few words for a table cell: "F1 > 5%", "all of 2 conditions". */
  summary: string;
  /** The rule as a sentence: "Fires for each http.route when F1 is above 5%." */
  sentence: string;
  /** For ``all``/``any``: each condition as a clause, in order. Empty otherwise. */
  leaves: string[];
};

function forEachClause(groupKeys: string[]): string {
  return groupKeys.length > 0 ? ` for each ${groupKeys.join(', ')}` : '';
}

/** When the monitor fires, in words. Group keys come from what ``detect`` compares. */
export function describeDetect(doc: ConditionMonitorDocument): DetectDescription {
  const detect: ConditionDetect = doc.detect;
  const groupKeys = conditionGroupKeys(doc);
  if (doc.mode === 'each_new_row') {
    return {
      summary: 'each new log line',
      sentence: 'Fires once for each new matching log line.',
      leaves: [],
    };
  }
  if (detect.kind === 'composite') {
    return {
      summary: detect.expression,
      sentence: `Fires when these monitors’ alert states combine to true: ${detect.expression}.`,
      leaves: [],
    };
  }
  if (isCompoundDetect(detect)) {
    const count = detect.conditions.length;
    const quantifier = detect.kind === 'all' ? 'all of these are true' : 'any of these is true';
    return {
      summary: `${detect.kind} of ${count} conditions`,
      sentence: `Fires${forEachClause(groupKeys)} when ${quantifier}:`,
      leaves: detect.conditions.map((leaf) => describeLeaf(doc, leaf)),
    };
  }
  if (isThresholdDetect(detect) && isShareOfGroups(detect)) {
    // One alert for the whole monitor; the share is taken over the compared groups.
    const share = formatShare(detect.minShareOfGroups ?? 0);
    const overKeys = comparedGroupKeys(doc);
    const groups = overKeys.length > 0 ? `${overKeys.join(', ')} values` : 'groups';
    return {
      summary: `${shortLeaf(doc, detect)} in ≥ ${share} of groups`,
      sentence: `Fires once when ${describeLeaf(doc, detect)} for at least ${share} of ${groups}.`,
      leaves: [],
    };
  }
  return {
    summary: shortLeaf(doc, detect),
    sentence: `Fires${forEachClause(groupKeys)} when ${describeLeaf(doc, detect)}.`,
    leaves: [],
  };
}

/** ``describeDetect`` as one line, with an ``all``/``any`` step's conditions listed. */
export function describeDetectText(doc: ConditionMonitorDocument): string {
  const { sentence, leaves } = describeDetect(doc);
  return leaves.length > 0 ? `${sentence} ${leaves.join('; ')}.` : sentence;
}

/** A share of groups as a firing's value, rounded for reading: ``0.333333`` → ``33.33%``. */
export function formatFiringShare(share: number): string {
  return isFiniteNumber(share) ? `${formatMeasured(share * 100)}%` : safeText(share);
}

// ---------------------------------------------------------------------------
// Schedule
// ---------------------------------------------------------------------------

const DURATION_SECONDS: Record<string, number> = { s: 1, m: 60, h: 3600, d: 86400 };

/** ``15m`` → 900; ``null`` for text that isn't a language duration. */
function durationSeconds(duration: string): number | null {
  const match = DURATION.exec(duration.trim());
  const unit = match ? own(DURATION_SECONDS, match[2]) : undefined;
  return match && unit ? Number(match[1]) * unit : null;
}

/**
 * The window each query reads: its own ``window``, else the monitor's. ``shift`` moves a
 * window back without widening it, so it doesn't count.
 */
function effectiveQueryWindows(doc: ConditionMonitorDocument): string[] {
  const fallback = textOrNull(doc.window);
  return doc.queries.map((q) => textOrNull(q.window) ?? fallback).filter((w): w is string => !!w);
}

/**
 * The longest window the condition reads, as written (``1h``). The server stores the same
 * as the monitor's evaluation window. ``null`` when no query has a window.
 */
export function conditionEffectiveWindow(doc: ConditionMonitorDocument): string | null {
  let longest: string | null = null;
  let longestSeconds = -Infinity;
  for (const window of effectiveQueryWindows(doc)) {
    const seconds = durationSeconds(window) ?? -1;
    if (seconds > longestSeconds) {
      longest = window;
      longestSeconds = seconds;
    }
  }
  return longest;
}

export function conditionCadence(doc: ConditionMonitorDocument): string {
  return textOrNull(doc.cadence) ?? DEFAULT_CONDITION_CADENCE;
}

/** ``a``, ``a and b``, ``a, b and c``. */
function listWords(items: readonly string[]): string {
  if (items.length <= 1) {
    return items.join('');
  }
  return `${items.slice(0, -1).join(', ')} and ${items[items.length - 1]}`;
}

/**
 * How far back each anomaly step looks: its ``trigger.within`` (default 15 minutes) of
 * per-minute points, whatever its query's own window.
 */
function anomalyWithins(detect: ConditionDetect): string[] {
  const leaves: readonly ConditionDetect[] = isCompoundDetect(detect)
    ? detect.conditions
    : [detect];
  const withins = leaves
    .filter((leaf): leaf is ConditionAnomalyDetect => leaf.kind === 'anomaly')
    .map((leaf) => textOrNull(leaf.trigger?.within) ?? ANOMALY_DEFAULTS.within);
  return [...new Set(withins)];
}

/** How far back each check looks and how often it runs. */
export function describeSchedule(doc: ConditionMonitorDocument): string {
  const cadence = formatConditionDuration(conditionCadence(doc));
  if (doc.mode === 'each_new_row') {
    return `Checks for new matching log lines every ${cadence}.`;
  }
  const withins = anomalyWithins(doc.detect);
  const anomalyLookback = `the last ${listWords(withins.map(formatConditionDuration))} of per-minute points`;
  if (doc.detect.kind === 'anomaly') {
    return `Looks at ${anomalyLookback}, checked every ${cadence}.`;
  }
  const windows = describeWindows(doc, cadence);
  return withins.length > 0
    ? `${windows} Its anomaly ${withins.length === 1 ? 'check looks' : 'checks look'} at ${anomalyLookback}.`
    : windows;
}

function describeWindows(doc: ConditionMonitorDocument, cadence: string): string {
  const longest = conditionEffectiveWindow(doc);
  if (!longest) {
    return `Checked every ${cadence}.`;
  }
  const windows = [...new Set(effectiveQueryWindows(doc))];
  if (windows.length === 1) {
    return `Looks at the last ${formatConditionDuration(longest)}, checked every ${cadence}.`;
  }
  return `Looks at up to the last ${formatConditionDuration(longest)} (its queries use ${listWords(windows.map(formatConditionDuration))}), checked every ${cadence}.`;
}
