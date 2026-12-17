import type { Monitor, MonitorThreshold } from '../models';

export type ConditionPresetRef = { id: string; version: number };

export type ConditionSignal = 'traces' | 'logs' | 'metrics';
export type ConditionComparator = '>' | '>=' | '<' | '<=' | '==' | '!=';

export type ConditionMetricAggregation = {
  metric: string;
  /** Reduces each series over the window; omitted for histograms. */
  time?: string | null;
  /** Combines the per-series values within each group. */
  space: string;
};

export type ConditionPerEntity = {
  by: string[];
  aggregation: string;
};

export type ConditionQuery = {
  name: string;
  signal: ConditionSignal;
  filter?: string | null;
  aggregation?: string | null;
  metric?: ConditionMetricAggregation | null;
  perEntity?: ConditionPerEntity | null;
  groupBy?: string[];
  having?: string | null;
  window?: string | null;
  shift?: string | null;
};

export type ConditionTraceOperator = {
  name: string;
  expression: string;
  aggregation?: string;
  groupBy?: string[];
};

export type ConditionFormula = {
  name: string;
  expression: string;
  unit: string;
};

export type ConditionThresholdDetect = {
  kind: 'threshold';
  on: string;
  op: ConditionComparator;
  value: number;
  minShareOfGroups?: number | null;
};

export type ConditionAnomalyDetect = {
  kind: 'anomaly';
  on: string;
  direction: 'above' | 'below' | 'both';
  sensitivity: number;
  /** Optional: fire only when this share of points within ``within`` is outside the band. */
  trigger?: { share: number; within: string } | null;
};

export type ConditionForecastDetect = {
  kind: 'forecast';
  on: string;
  method: 'linear' | 'seasonal';
  horizon: string;
  op: ConditionComparator;
  value: number;
};

export type ConditionOutlierDetect = {
  kind: 'outlier';
  on: string;
  method?: 'mad' | 'dbscan';
  tolerance: number;
};

export type ConditionCompositeDetect = {
  kind: 'composite';
  expression: string;
};

export type ConditionLeafDetect =
  | ConditionThresholdDetect
  | ConditionAnomalyDetect
  | ConditionForecastDetect
  | ConditionOutlierDetect;

export type ConditionCompoundDetect = {
  kind: 'all' | 'any';
  conditions: ConditionLeafDetect[];
};

export type ConditionDetect =
  | ConditionLeafDetect
  | ConditionCompositeDetect
  | ConditionCompoundDetect;

export type ConditionPresentationLink = {
  label: string;
  url: string;
};

export type ConditionPresentation = {
  headline?: string | null;
  headlines?: Record<string, string> | null;
  resolvedHeadline?: string | null;
  detail?: string | null;
  note?: string | null;
  links?: ConditionPresentationLink[] | null;
  groupNoun?: string | null;
  subject?: string | null;
};

export type ConditionMonitorDocument = {
  /** ``struct-condition/1`` in production; ``struct-condition/0`` is accepted. */
  version: string;
  kind: 'monitor';
  queries: ConditionQuery[];
  traceOperators?: ConditionTraceOperator[];
  formulas?: ConditionFormula[];
  /** Omitted when every query sets its own ``window``. */
  window?: string | null;
  /** The language's default is ``5m``. */
  cadence?: string;
  mode?: 'aggregate' | 'each_new_row';
  detect: ConditionDetect;
  policy?: unknown;
  presentation?: ConditionPresentation | null;
};

function escapeHeadlineBraces(text: string, limit: number): string {
  let out = '';
  for (const ch of text) {
    const piece = ch === '{' || ch === '}' ? ch + ch : ch;
    if (out.length + piece.length > limit) {
      break;
    }
    out += piece;
  }
  return out;
}

/** True when ``doc`` already satisfies the create-time ``presentation`` requirement. */
export function hasRequiredPresentation(doc: ConditionMonitorDocument): boolean {
  const p = doc.presentation;
  if (!p) {
    return false;
  }
  if (typeof p.headline === 'string' && p.headline.trim().length > 0) {
    return true;
  }
  if (doc.detect.kind === 'all' || doc.detect.kind === 'any') {
    const headlines = p.headlines ?? {};
    return (
      doc.detect.conditions.length > 0 &&
      doc.detect.conditions.every(
        (leaf) => typeof headlines[leaf.on] === 'string' && headlines[leaf.on].trim().length > 0
      )
    );
  }
  return false;
}

/** Fill a default ``presentation`` block when creating a condition monitor that doesn't carry one. */
export function ensurePresentationForCreate(
  doc: ConditionMonitorDocument,
  name: string
): ConditionMonitorDocument {
  if (hasRequiredPresentation(doc)) {
    return doc;
  }
  const trimmed = name.trim();
  const suffix = ' reached {value}';
  const headline = trimmed
    ? `${escapeHeadlineBraces(trimmed, 160 - suffix.length)}${suffix}`
    : 'Monitored value reached {value}';
  return {
    ...doc,
    presentation: {
      ...(doc.presentation ?? {}),
      headline,
      ...(trimmed && !doc.presentation?.subject ? { subject: trimmed.slice(0, 80) } : {}),
    },
  };
}

/** The generated ``ConditionSourceConfig``, with its document read into the types above. */
export type ConditionSourceConfig = {
  condition: ConditionMonitorDocument;
  preset: ConditionPresetRef | null;
};

/** What the web could make of a condition monitor's ``sourceConfig``. */
export type ConditionSourceRead =
  | { status: 'ok'; config: ConditionSourceConfig }
  | { status: 'malformed'; reason: string; raw: unknown };

type SourceFields = Pick<Monitor, 'sourceType' | 'sourceConfig'>;

/** True for a condition monitor. */
export function isConditionSource(monitor: SourceFields): boolean {
  return monitor.sourceType === 'condition';
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

function isNamed(value: unknown): value is Record<string, unknown> & { name: string } {
  return isRecord(value) && typeof value.name === 'string' && value.name.length > 0;
}

function isTextOrAbsent(value: unknown): boolean {
  return value === undefined || value === null || typeof value === 'string';
}

function isNumber(value: unknown): value is number {
  return typeof value === 'number' && Number.isFinite(value);
}

function isNumberOrAbsent(value: unknown): boolean {
  return value === undefined || value === null || isNumber(value);
}

function isNameListOrAbsent(value: unknown): boolean {
  return (
    value === undefined ||
    value === null ||
    (Array.isArray(value) && value.every((item) => typeof item === 'string'))
  );
}

// Every field the pages render is checked here, so describing a document that passes can't
// throw; anything else is shown as malformed, with its JSON.

function queryProblem(query: unknown): string | null {
  if (!isNamed(query)) {
    return 'a query has no name';
  }
  const where = `query ${query.name}`;
  if (typeof query.signal !== 'string') {
    return `${where} has no signal`;
  }
  for (const key of ['filter', 'aggregation', 'having', 'window', 'shift']) {
    if (!isTextOrAbsent(query[key])) {
      return `${where} has a ${key} that isn’t text`;
    }
  }
  if (!isNameListOrAbsent(query.groupBy)) {
    return `${where} has group keys that aren’t a list of names`;
  }
  const { perEntity, metric } = query;
  if (
    perEntity !== undefined &&
    perEntity !== null &&
    !(
      isRecord(perEntity) &&
      Array.isArray(perEntity.by) &&
      isNameListOrAbsent(perEntity.by) &&
      typeof perEntity.aggregation === 'string'
    )
  ) {
    return `${where} has a per-entity step without its keys and aggregation`;
  }
  if (
    metric !== undefined &&
    metric !== null &&
    !(
      isRecord(metric) &&
      typeof metric.metric === 'string' &&
      typeof metric.space === 'string' &&
      isTextOrAbsent(metric.time)
    )
  ) {
    return `${where} has a metric without its name and reductions`;
  }
  return null;
}

function formulaProblem(formula: unknown): string | null {
  if (!isNamed(formula)) {
    return 'a formula has no name';
  }
  if (typeof formula.expression !== 'string' || typeof formula.unit !== 'string') {
    return `formula ${formula.name} has no expression and unit`;
  }
  return null;
}

function traceOperatorProblem(operator: unknown): string | null {
  if (!isNamed(operator)) {
    return 'a trace operator has no name';
  }
  if (
    typeof operator.expression !== 'string' ||
    !isNameListOrAbsent(operator.groupBy) ||
    !isTextOrAbsent(operator.aggregation)
  ) {
    return `trace operator ${operator.name} has no expression`;
  }
  return null;
}

function leafProblem(leaf: unknown, where: string): string | null {
  if (!isRecord(leaf)) {
    return `${where} isn’t a condition`;
  }
  if (typeof leaf.on !== 'string') {
    return `${where} names nothing to compare`;
  }
  // The validator requires ``kind`` on every step, so a stored one always has it.
  const kind = leaf.kind;
  if (typeof kind !== 'string') {
    return `${where} has no kind`;
  }
  switch (kind) {
    case 'threshold':
      if (typeof leaf.op !== 'string' || !isNumber(leaf.value)) {
        return `${where} has no comparison and value`;
      }
      return isNumberOrAbsent(leaf.minShareOfGroups)
        ? null
        : `${where} has a share of groups that isn’t a number`;
    case 'anomaly': {
      const { trigger } = leaf;
      if (typeof leaf.direction !== 'string' || !isNumberOrAbsent(leaf.sensitivity)) {
        return `${where} has no direction and sensitivity`;
      }
      const triggerOk =
        trigger === undefined ||
        trigger === null ||
        (isRecord(trigger) && isNumberOrAbsent(trigger.share) && isTextOrAbsent(trigger.within));
      return triggerOk ? null : `${where} has a trigger without its share and window`;
    }
    case 'forecast':
      return typeof leaf.method === 'string' &&
        typeof leaf.horizon === 'string' &&
        typeof leaf.op === 'string' &&
        isNumber(leaf.value)
        ? null
        : `${where} is missing its method, horizon, comparison or value`;
    case 'outlier':
      return isTextOrAbsent(leaf.method) && isNumber(leaf.tolerance)
        ? null
        : `${where} has no tolerance`;
    default:
      return `${where} is of a kind this page doesn’t know (${kind})`;
  }
}

/** The preset a condition was expanded from; ``null`` for none, or a reference without a version. */
function readPreset(raw: unknown): ConditionPresetRef | null {
  if (!isRecord(raw) || typeof raw.id !== 'string' || raw.id.length === 0) {
    return null;
  }
  const { version } = raw;
  return typeof version === 'number' && Number.isInteger(version) && version >= 1
    ? { id: raw.id, version }
    : null;
}

function detectProblem(detect: unknown): string | null {
  if (!isRecord(detect)) {
    return 'the condition has no detect step';
  }
  if (detect.kind === 'all' || detect.kind === 'any') {
    const { kind, conditions } = detect;
    if (!Array.isArray(conditions) || conditions.length === 0) {
      return `the ${kind} detect step has no list of conditions`;
    }
    for (const [index, leaf] of conditions.entries()) {
      const problem = leafProblem(leaf, `condition ${index + 1} of the ${kind} step`);
      if (problem) {
        return problem;
      }
    }
    return null;
  }
  if (detect.kind === 'composite') {
    return typeof detect.expression === 'string' ? null : 'the composite detect has no expression';
  }
  return leafProblem(detect, 'the detect step');
}

function firstProblem(items: unknown[], check: (item: unknown) => string | null): string | null {
  for (const item of items) {
    const problem = check(item);
    if (problem) {
      return problem;
    }
  }
  return null;
}

/**
 * Read a monitor's condition source. Returns ``null`` for template and raw-SQL monitors, a
 * ``malformed`` result (with the raw config, for display) when the stored shape can't be
 * rendered, and the typed config otherwise. Only the shape the page renders is checked;
 * the server validates meaning when the monitor is saved.
 */
export function readConditionSource(monitor: SourceFields): ConditionSourceRead | null {
  return isConditionSource(monitor) ? readConditionConfig(monitor.sourceConfig) : null;
}

/** Read a condition ``sourceConfig`` on its own, e.g. a preset's expansion from the server. */
export function readConditionConfig(raw: unknown): ConditionSourceRead {
  const malformed = (reason: string): ConditionSourceRead => ({ status: 'malformed', reason, raw });
  if (!isRecord(raw) || !isRecord(raw.condition)) {
    return malformed('the monitor has no condition document');
  }
  const doc = raw.condition;
  if (doc.kind !== 'monitor') {
    return malformed('the condition document is not a monitor');
  }
  if (!Array.isArray(doc.queries) || !doc.queries.every(isNamed)) {
    return malformed('the condition has no list of named queries');
  }
  for (const key of ['version', 'window', 'cadence', 'mode']) {
    if (!isTextOrAbsent(doc[key])) {
      return malformed(`the condition’s ${key} isn’t text`);
    }
  }
  const { formulas, traceOperators } = doc;
  if (formulas !== undefined && formulas !== null && !Array.isArray(formulas)) {
    return malformed('the condition’s formulas are not a list');
  }
  if (traceOperators !== undefined && traceOperators !== null && !Array.isArray(traceOperators)) {
    return malformed('the condition’s trace operators are not a list');
  }
  const problem =
    firstProblem(doc.queries, queryProblem) ??
    firstProblem(Array.isArray(formulas) ? formulas : [], formulaProblem) ??
    firstProblem(Array.isArray(traceOperators) ? traceOperators : [], traceOperatorProblem) ??
    detectProblem(doc.detect);
  if (problem) {
    return malformed(problem);
  }
  return {
    status: 'ok',
    config: {
      condition: doc as unknown as ConditionMonitorDocument,
      preset: readPreset(raw.preset),
    },
  };
}

/** True for an ``all``/``any`` step over two to four leaves. */
export function isCompoundDetect(detect: ConditionDetect): detect is ConditionCompoundDetect {
  return detect.kind === 'all' || detect.kind === 'any';
}

/** True for a plain threshold step. */
export function isThresholdDetect(detect: ConditionDetect): detect is ConditionThresholdDetect {
  return detect.kind === 'threshold';
}

/**
 * True for a threshold that fires once on the share of groups that compare true. Not a type
 * guard: in its false branch a step may still be a plain threshold.
 */
export function isShareOfGroups(detect: ConditionDetect): boolean {
  return isThresholdDetect(detect) && detect.minShareOfGroups != null;
}

const COMPARATOR_TO_THRESHOLD: Record<ConditionComparator, MonitorThreshold['comparator']> = {
  '>': 'gt',
  '>=': 'gte',
  '<': 'lt',
  '<=': 'lte',
  '==': 'eq',
  '!=': 'neq',
};

/**
 * The monitor-style threshold for a condition that fires on one number crossing one value,
 * so the live chart can draw its threshold line. ``null`` for compound, anomaly, forecast,
 * outlier and composite steps, and for a share-of-groups threshold, which has no single line.
 */
export function chartThresholdFor(doc: ConditionMonitorDocument): MonitorThreshold | null {
  const detect = doc.detect;
  if (!isThresholdDetect(detect) || isShareOfGroups(detect)) {
    return null;
  }
  const comparator = Object.prototype.hasOwnProperty.call(COMPARATOR_TO_THRESHOLD, detect.op)
    ? COMPARATOR_TO_THRESHOLD[detect.op]
    : undefined;
  if (!comparator || typeof detect.value !== 'number') {
    return null;
  }
  return { comparator, value: detect.value };
}

// A whole identifier that isn't part of a number (``1e5``) or a dotted name, and isn't
// called as a function (``now()``, ``abs(…)``): only references to other names remain.
const IDENTIFIER = /(?<![A-Za-z0-9_.])[A-Za-z][A-Za-z0-9_]*(?![A-Za-z0-9_])(?!\s*\()/g;

/** The names a formula expression refers to that are queries, trace operators or formulas. */
export function formulaOperands(expression: string, names: ReadonlySet<string>): string[] {
  const operands: string[] = [];
  for (const match of expression.matchAll(IDENTIFIER)) {
    const name = match[0];
    if (names.has(name) && !operands.includes(name)) {
      operands.push(name);
    }
  }
  return operands;
}

/** The names ``detect`` compares: one per leaf; none for a composite of other monitors. */
export function detectTargets(detect: ConditionDetect): string[] {
  if (detect.kind === 'composite') {
    return [];
  }
  if (isCompoundDetect(detect)) {
    return detect.conditions.map((leaf) => leaf.on);
  }
  return [detect.on];
}

/**
 * The keys each alert is split by, as the server stores them (``groupByKeys``): the keys of
 * what ``detect`` compares, and none for a share of groups, which fires once for the whole
 * monitor (SEMANTICS §5). Empty when the monitor alerts once.
 */
export function conditionGroupKeys(doc: ConditionMonitorDocument): string[] {
  return isShareOfGroups(doc.detect) ? [] : comparedGroupKeys(doc);
}

/**
 * The ``groupBy`` of what ``detect`` compares, in first-seen order: for a share of groups,
 * the groups the share is taken over. A formula takes the shared ``groupBy`` of its grouped
 * operands (ungrouped operands apply to every group), and an ``all``/``any`` step covers the
 * union of its leaves' groups.
 */
export function comparedGroupKeys(doc: ConditionMonitorDocument): string[] {
  const grouped = new Map<string, string[]>();
  for (const operand of [...doc.queries, ...(doc.traceOperators ?? [])]) {
    grouped.set(operand.name, Array.isArray(operand.groupBy) ? operand.groupBy.map(String) : []);
  }
  const formulas = new Map(
    (doc.formulas ?? []).map((f) => [f.name, typeof f.expression === 'string' ? f.expression : ''])
  );
  const names = new Set([...grouped.keys(), ...formulas.keys()]);

  const keysOf = (name: string, seen: Set<string>): string[] => {
    const direct = grouped.get(name);
    if (direct) {
      return direct;
    }
    const expression = formulas.get(name);
    if (expression === undefined || seen.has(name)) {
      return [];
    }
    seen.add(name);
    for (const operand of formulaOperands(expression, names)) {
      const keys = keysOf(operand, seen);
      if (keys.length > 0) {
        return keys;
      }
    }
    return [];
  };

  const keys: string[] = [];
  for (const target of detectTargets(doc.detect)) {
    for (const key of keysOf(target, new Set())) {
      if (!keys.includes(key)) {
        keys.push(key);
      }
    }
  }
  return keys;
}
