/**
 * What a monitor form decides: the form's state, how it is read from a saved monitor, and what
 * it saves.
 *
 *   * A **new monitor** is built from a preset: the server expands the template form into a
 *     condition (`POST /monitors/presets/expand`) and the monitor stores that condition with
 *     the preset's id and version (`sourceType: 'condition'`, no threshold or schedule).
 *   * A **template monitor** being edited stays a template: every field is sent on
 *     `PUT /monitors/{id}`, and the server applies what changed.
 *   * A **condition monitor** being edited sends its settings and, only when its rule was
 *     changed on the form, its condition.
 */

import type { Monitor, MonitorThreshold } from '../models';
import type { MonitorCreate, MonitorUpdate } from './source';
import { conditionGroupKeys, type ConditionSourceConfig } from '../condition/conditionDocument';
import {
  savedDeliveryFrom,
  deliveryUpdate,
  type DispatchConfig,
  type SavedDelivery,
} from './dispatchConfigs';
import {
  formatTokenDimLabel,
  joinCommaListParam,
  parseCommaListParam,
  SCOPE_ACROSS_ALL,
  SCOPE_FAN_OUT,
  type NoDataBehavior,
  type TemplateMeta,
} from './monitorTemplateCatalog';
import type { PresetExpansionRequest, PresetExpansionState } from './presetExpansion';
import type { BacktestRequestInput } from './MonitorBacktestPanel';

export const SEVERITIES = ['info', 'warning', 'critical'] as const;

export type Severity = (typeof SEVERITIES)[number];

export const COMPARATORS = ['gt', 'lt', 'gte', 'lte', 'eq', 'neq'] as const;

export const COMPARATOR_LABEL: Record<(typeof COMPARATORS)[number], string> = {
  gt: '>',
  lt: '<',
  gte: '≥',
  lte: '≤',
  eq: '=',
  neq: '≠',
};

// Inline-sentence variant of the comparator: words read more naturally
// when the dropdown sits inside flowing prose ("...is greater than 5000")
// than the math symbols would.
export const COMPARATOR_WORD: Record<(typeof COMPARATORS)[number], string> = {
  gt: 'greater than',
  lt: 'less than',
  gte: 'at least',
  lte: 'at most',
  eq: 'equal to',
  neq: 'not equal to',
};

// Per-monitor no-data behaviour.
//
//   * `ignore`  — current state is preserved across data gaps. Stuck
//                  firings need manual resolve. Default.
//   * `resolve` — close any open firing as resolved when the data gap
//                  exceeds the threshold. Sends the all-clear; next
//                  breach fires fresh.
//   * `alert`   — open a synthetic no-data firing when the gap
//                  exceeds the threshold. Treats silence itself as an
//                  alertable condition.
export const NO_DATA_BEHAVIOR_DEFAULT: NoDataBehavior = 'ignore';

export const NO_DATA_THRESHOLD_DEFAULT_SECONDS = 600;

export type FormState = {
  name: string;
  description: string;
  severity: Severity;
  templateId: string;
  templateParams: Record<string, string>;
  threshold: MonitorThreshold;
  cadenceSeconds: number;
  evaluationWindowSeconds: number;
  forSeconds: number;
  enabled: boolean;
  pollingOnly: boolean;
  dispatchConfigs: DispatchConfig[];
  notificationGroupIds: string[];
  noDataBehavior: NoDataBehavior;
  noDataThresholdSeconds: number;
};

export function initialState(templates: TemplateMeta[]): FormState {
  const t = templates[0];
  return {
    name: '',
    description: '',
    severity: 'warning',
    templateId: t.id,
    templateParams: defaultTemplateParams(t),
    threshold: { ...t.defaultThreshold },
    cadenceSeconds: t.defaultCadenceSeconds,
    evaluationWindowSeconds: t.defaultEvaluationWindowSeconds,
    forSeconds: 0,
    enabled: true,
    pollingOnly: false,
    dispatchConfigs: [],
    notificationGroupIds: [],
    noDataBehavior: t.defaultNoDataBehavior ?? NO_DATA_BEHAVIOR_DEFAULT,
    noDataThresholdSeconds: NO_DATA_THRESHOLD_DEFAULT_SECONDS,
  };
}

/**
 * Pre-populate ``templateParams`` with default values so the form
 * matches what the user sees before they touch anything. Two cases:
 *
 *   * Select fields → the ``Select`` displays its first option (via
 *     ``value || fallback``) but ``templateParams`` stays empty until
 *     the user clicks. Required selects then fail ``requiredFilled``
 *     and the backtest never auto-runs.
 *   * Scope-equipped templates → seed the scope param with the
 *     template's ``defaultMode`` sentinel (``SCOPE_ACROSS_ALL`` or
 *     ``SCOPE_FAN_OUT``) so the picker shows the right initial mode
 *     and the backtest computes the matching SQL on first render.
 */
export function defaultTemplateParams(t: TemplateMeta): Record<string, string> {
  const out: Record<string, string> = {};
  for (const f of t.paramFields) {
    if (f.type === 'select' && f.options && f.options.length > 0) {
      out[f.key] = f.defaultValue ?? f.options[0].value;
    }
  }
  if (t.scope) {
    out[t.scope.paramKey] = t.scope.defaultMode === 'fan_out' ? SCOPE_FAN_OUT : SCOPE_ACROSS_ALL;
  }
  return out;
}

/**
 * The form after another template is picked. Params, threshold, cadence, window and the no-data
 * policy re-seed from the new template's server-sourced recommendation, so switching never
 * leaves a stale default from the previous one; the select defaults and the scope sentinel are
 * seeded so the backtest runs on first render with the shape the form shows.
 */
export function formWithTemplate(s: FormState, t: TemplateMeta): FormState {
  return {
    ...s,
    templateId: t.id,
    templateParams: defaultTemplateParams(t),
    threshold: { ...t.defaultThreshold },
    cadenceSeconds: t.defaultCadenceSeconds,
    evaluationWindowSeconds: t.defaultEvaluationWindowSeconds,
    noDataBehavior: t.defaultNoDataBehavior ?? NO_DATA_BEHAVIOR_DEFAULT,
  };
}

/**
 * Reverse-flatten an existing ``Monitor`` into the form's
 * ``FormState`` so Edit monitor opens with the monitor's
 * current configuration pre-filled. Two pieces require special
 * handling beyond direct field copy:
 *
 *   1. **Template lookup** — if the saved ``template_id`` doesn't
 *      match any registered template (e.g. a deprecated id from an
 *      older release), fall back to the first template so the form
 *      still loads. The user sees a sensible default and can pick
 *      again.
 *   2. **Scope sentinel reversal** — the form uses sentinels
 *      (``SCOPE_FAN_OUT``, ``SCOPE_ACROSS_ALL``) to encode the
 *      three-mode scope picker; the API stores either an empty
 *      ``group_by_keys`` + scope-param-as-string (filter mode), an
 *      empty ``group_by_keys`` + omitted scope param (across-all
 *      mode), or non-empty ``group_by_keys`` (fan-out mode). Map
 *      back to the right sentinel here.
 */
export function hydrateFormFromMonitor(monitor: Monitor, templates: TemplateMeta[]): FormState {
  const sourceConfig = (monitor.sourceConfig ?? {}) as Record<string, unknown>;
  const apiTemplateId =
    typeof sourceConfig.template_id === 'string' ? sourceConfig.template_id : undefined;
  const template = templates.find((t) => t.id === apiTemplateId) ?? templates[0];

  const apiParams = (sourceConfig.params ?? {}) as Record<string, unknown>;
  const templateParams: Record<string, string> = {};

  // Param-field hydration — copy known param-field values from the
  // API params, falling back to the template's per-field default
  // for select fields the API didn't send (older monitors that
  // predate a newly-added field).
  for (const f of template.paramFields) {
    const apiValue = apiParams[f.key];
    // ``comma-list`` fields are the one exception to "scalar by
    // contract" below — the server sends a ``string[]``. Gated on the
    // DECLARED type, not the value's shape: an unexpected array on a
    // scalar field falls through to unset rather than being silently
    // joined. Handled BEFORE the scalar check because ``Array.isArray``
    // fails every ``typeof`` branch there.
    if (f.type === 'comma-list' && Array.isArray(apiValue)) {
      templateParams[f.key] = joinCommaListParam(apiValue);
      continue;
    }
    // Only stringify primitive scalars — coercing an object would
    // produce ``"[object Object]"`` (lint catches this). The API
    // params for templates are scalar by contract; if a future
    // template sends a structured value the per-field hydration
    // here will need to grow.
    if (
      typeof apiValue === 'string' ||
      typeof apiValue === 'number' ||
      typeof apiValue === 'boolean'
    ) {
      templateParams[f.key] = String(apiValue);
    } else if (f.type === 'select' && f.options && f.options.length > 0) {
      templateParams[f.key] = f.defaultValue ?? f.options[0].value;
    }
  }

  // Scope-sentinel reversal. Three branches mirror
  // ``deriveScopeAndParams`` in reverse.
  if (template.scope && template.naturalGroupBy) {
    const groupByKeys = monitor.groupByKeys ?? [];
    const apiScopeValue = apiParams[template.scope.paramKey];
    if (groupByKeys.length === 1 && groupByKeys[0] === template.naturalGroupBy) {
      templateParams[template.scope.paramKey] = SCOPE_FAN_OUT;
    } else if (typeof apiScopeValue === 'string' && apiScopeValue.length > 0) {
      templateParams[template.scope.paramKey] = apiScopeValue;
    } else {
      templateParams[template.scope.paramKey] = SCOPE_ACROSS_ALL;
    }
  }

  const dispatchConfigs = savedDeliveryFrom(monitor.deliveryConfigs ?? []).rows.map(
    ({ row }) => row
  );

  return {
    name: monitor.name,
    description: monitor.description ?? '',
    severity: (monitor.severity as Severity) ?? 'warning',
    templateId: template.id,
    templateParams,
    // Template monitors always carry a threshold; the API types it optional for conditions.
    threshold: monitor.threshold ?? { ...template.defaultThreshold },
    cadenceSeconds: monitor.cadenceSeconds,
    evaluationWindowSeconds: monitor.evaluationWindowSeconds,
    forSeconds: monitor.forSeconds ?? 0,
    enabled: monitor.enabled,
    dispatchConfigs,
    pollingOnly: pollingOnlyMonitor(monitor),
    notificationGroupIds: monitor.notificationGroupIds ?? [],
    noDataBehavior:
      (monitor.noDataBehavior as NoDataBehavior | undefined) ?? NO_DATA_BEHAVIOR_DEFAULT,
    noDataThresholdSeconds: monitor.noDataThresholdSeconds ?? NO_DATA_THRESHOLD_DEFAULT_SECONDS,
  };
}

export function pollingOnlyMonitor(monitor: Monitor): boolean {
  return (
    !monitor.notificationGroupIds?.length &&
    (monitor.deliveryConfigs ?? []).every((entry) => entry.type === 'mcp_only')
  );
}

export type IdentityValues = { name: string; description: string; severity: Severity };

export type ConditionSettings = IdentityValues & {
  pollingOnly: boolean;
  dispatchConfigs: DispatchConfig[];
  notificationGroupIds: string[];
  noDataBehavior: NoDataBehavior;
  noDataThresholdSeconds: number;
};

export function conditionSettingsFrom(monitor: Monitor, saved: SavedDelivery): ConditionSettings {
  return {
    name: monitor.name,
    description: monitor.description ?? '',
    severity: (monitor.severity as Severity) ?? 'warning',
    dispatchConfigs: saved.rows.map(({ row }) => row),
    pollingOnly: pollingOnlyMonitor(monitor),
    notificationGroupIds: monitor.notificationGroupIds ?? [],
    noDataBehavior:
      (monitor.noDataBehavior as NoDataBehavior | undefined) ?? NO_DATA_BEHAVIOR_DEFAULT,
    noDataThresholdSeconds: monitor.noDataThresholdSeconds ?? NO_DATA_THRESHOLD_DEFAULT_SECONDS,
  };
}

/**
 * Format the threshold value + unit for display in the auto-suggested
 * name and description. Two modes:
 *
 *   * ``ms`` unit (latency) → keep millisecond precision when
 *     <1s, convert to seconds at >=1s. So 500 → "500ms",
 *     5000 → "5s", 3500 → "3.5s". Avoids the "5Kms" rendering the
 *     generic K/M abbreviation produced before.
 *   * No unit (token counts, conversation turns) → K/M abbreviation
 *     to keep large numbers readable: 1_500_000 → "1.5M",
 *     3_000 → "3K".
 *   * Other units (rate, etc.) → no abbreviation, just suffix.
 */
export function formatThresholdValue(v: number, unit?: string): string {
  if (unit === 'ms') {
    if (Math.abs(v) >= 1000) {
      // ``parseFloat`` strips trailing-zero decimals so "3.0s"
      // becomes "3s" and "3.50s" becomes "3.5s".
      const sec = parseFloat((v / 1000).toFixed(1));
      return `${sec}s`;
    }
    return `${v}ms`;
  }
  const suffix = unit ?? '';
  if (Math.abs(v) >= 1_000_000) {
    return `${(v / 1_000_000).toLocaleString(undefined, { maximumFractionDigits: 1 })}M${suffix}`;
  }
  if (Math.abs(v) >= 1_000) {
    return `${(v / 1_000).toLocaleString(undefined, { maximumFractionDigits: 1 })}K${suffix}`;
  }
  return `${v.toLocaleString()}${suffix}`;
}

function comparatorToWord(c: MonitorThreshold['comparator']): string {
  return COMPARATOR_WORD[c];
}

/**
 * Auto-generated monitor name from the current rule. Concise enough
 * to fit in the list view (<60 chars typical), descriptive enough to
 * disambiguate similar rules. The user can override on the save
 * step; this is just a pre-fill so they don't have to invent one.
 *
 * Examples:
 *   * llm_latency, p95, anthropic, > 5000   → "Anthropic p95 latency > 5000ms"
 *   * llm_latency, p95, fan-out, > 5000     → "p95 LLM latency per provider > 5000ms"
 *   * llm_latency, p95, all, > 5000         → "p95 LLM latency > 5000ms"
 *   * conversation_turns, max, > 30         → "Runaway conversations (>30 turns)"
 *   * token_usage, sum output, all, > 1M    → "Total output tokens > 1M"
 */
export function suggestSavedName(template: TemplateMeta, form: FormState): string {
  if (template.fixedRule) {
    return `Observation health: ${form.templateParams.service_name} (${form.templateParams.environment})`;
  }
  const grouped = isGrouped(template, form);
  const cmp = COMPARATOR_LABEL[form.threshold.comparator];
  // Unit-aware formatter handles the ms→s conversion (5000ms → 5s
  // instead of "5Kms") and appends the unit when applicable.
  const threshold = `${cmp} ${formatThresholdValue(form.threshold.value, template.unitSuffix)}`;
  const { params } = deriveScopeAndParams(template, form);
  const stringParams: Record<string, string> = {};
  for (const [k, v] of Object.entries(params)) {
    if (typeof v === 'string') {
      stringParams[k] = v;
    } else if (typeof v === 'number') {
      stringParams[k] = String(v);
    }
  }
  switch (template.id) {
    case 'conversation_turns': {
      const agg = stringParams.aggregation || 'max';
      if (agg === 'max') {
        // Conversation turns has no unit suffix; format the raw count
        // bare so it reads as "Runaway conversations (> 30 turns)".
        return `Runaway conversations (${cmp} ${formatThresholdValue(form.threshold.value)} turns)`;
      }
      return `${capitalize(agg)} conversation length ${threshold}`;
    }
    case 'token_usage': {
      const agg = stringParams.aggregation || 'sum';
      const dim = stringParams.dimension || 'output';
      const dimWord = formatTokenDimLabel(dim);
      const aggWord = agg === 'sum' ? 'Total' : capitalize(agg);
      const model = stringParams.model;
      if (model) {
        return `${model}: ${aggWord.toLowerCase()} ${dimWord} ${threshold}`;
      }
      if (grouped) {
        return `${aggWord} ${dimWord} per model ${threshold}`;
      }
      return `${aggWord} ${dimWord} ${threshold}`;
    }
    case 'llm_latency': {
      const agg = stringParams.aggregation || 'p95';
      const provider = stringParams.provider;
      if (provider) {
        return `${capitalize(provider)} ${agg} latency ${threshold}`;
      }
      if (grouped) {
        return `${agg} LLM latency per provider ${threshold}`;
      }
      return `${agg} LLM latency ${threshold}`;
    }
    case 'llm_error_rate': {
      const provider = stringParams.provider;
      if (provider) {
        return `${capitalize(provider)} error rate ${threshold}`;
      }
      if (grouped) {
        return `LLM error rate per provider ${threshold}`;
      }
      return `LLM error rate ${threshold}`;
    }
    case 'tool_error_rate': {
      const tool = stringParams.tool_name;
      if (tool) {
        return `${tool} error rate ${threshold}`;
      }
      if (grouped) {
        return `Tool error rate per tool ${threshold}`;
      }
      return `Tool error rate ${threshold}`;
    }
    default:
      return `${template.label} ${threshold}`;
  }
}

/**
 * Auto-generated description — a one-sentence "what this rule
 * does" derived from the same form data the live preview used to
 * render. Used as the placeholder / pre-fill for the description
 * field on the save step.
 */
export function suggestSavedDescription(template: TemplateMeta, form: FormState): string {
  if (template.fixedRule) {
    return `Alerts when ${template.fixedRule}, separately for each worker lifetime and condition. Checks the last ${formatDurationSeconds(form.evaluationWindowSeconds)} every ${formatDurationSeconds(form.cadenceSeconds)}, with a ${form.forSeconds}-second hold. Missing reports never mean recovery.`;
  }
  const grouped = isGrouped(template, form);
  const { params: derivedParams } = deriveScopeAndParams(template, form);
  const metricParams: Record<string, string> = {};
  for (const [k, v] of Object.entries(derivedParams)) {
    if (typeof v === 'string') {
      metricParams[k] = v;
    } else if (typeof v === 'number') {
      metricParams[k] = String(v);
    }
  }
  const metric = template.describeMetric(metricParams, grouped);
  const cadence = formatDurationSeconds(form.cadenceSeconds);
  const window = formatDurationSeconds(form.evaluationWindowSeconds);
  const cmpWord = comparatorToWord(form.threshold.comparator);
  // Unit-aware formatter: "5000" with unit "ms" → "5s", not "5Kms".
  const formattedThreshold = formatThresholdValue(form.threshold.value, template.unitSuffix);
  const sustain =
    form.forSeconds > 0
      ? `, sustained for at least ${formatDurationSeconds(form.forSeconds)} or longer`
      : '';
  const groupClause =
    grouped && template.groupNoun ? `Alerts independently per ${template.groupNoun}` : 'Alerts';
  return `Checks ${metric} over the last ${window}, every ${cadence}. ${groupClause} when the value is ${cmpWord} ${formattedThreshold}${sustain}.`;
}

function capitalize(s: string): string {
  if (!s) {
    return s;
  }
  return s.charAt(0).toUpperCase() + s.slice(1);
}

export function formatDurationSeconds(seconds: number): string {
  if (seconds >= 86400) {
    return `${Math.round(seconds / 86400)}d`;
  }
  if (seconds >= 3600) {
    return `${seconds / 3600}h`;
  }
  if (seconds >= 60) {
    return `${seconds / 60}m`;
  }
  return `${seconds}s`;
}

export function parseTemplateParams(
  template: TemplateMeta,
  raw: Record<string, string>
): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const f of template.paramFields) {
    const v = raw[f.key];
    if (v === undefined || v === '') {
      continue;
    }
    // Comma-list params (e.g. ``excluded_error_types``) hold a
    // comma-separated string in form state but the server expects a
    // trimmed ``string[]`` with empties dropped — and no key at all
    // (never ``[]``) when nothing's left after trimming. See
    // ``parseCommaListParam``.
    if (f.type === 'comma-list') {
      const list = parseCommaListParam(v);
      if (list) {
        out[f.key] = list;
      }
      continue;
    }
    out[f.key] = f.type === 'number' ? Number(v) : v;
  }
  return out;
}

/**
 * Whether the rule will fire per-group at evaluation time. With the
 * scope picker as the only grouping mechanism, this just checks for
 * the fan-out sentinel on scope-equipped templates. Other templates
 * never fire per-group from this UI.
 */
export function isGrouped(template: TemplateMeta, form: FormState): boolean {
  if (!template.naturalGroupBy || !template.scope) {
    return false;
  }
  return form.templateParams[template.scope.paramKey] === SCOPE_FAN_OUT;
}

/**
 * Derive the request's ``group_by_keys`` and the params payload from
 * the form, honouring the scope picker's three modes:
 *
 *   * ``SCOPE_FAN_OUT`` sentinel → ``group_by_keys=[naturalGroupBy]``,
 *     scope param NOT sent (server's grouped path doesn't need it).
 *   * ``SCOPE_ACROSS_ALL`` sentinel → ``group_by_keys=[]``, scope
 *     param NOT sent (server's non-grouped query runs without a
 *     filter clause for this dimension).
 *   * Specific value → ``group_by_keys=[]``, scope param sent.
 *   * No scope on the template → ``group_by_keys=[]``, params as-is.
 */
export function deriveScopeAndParams(
  template: TemplateMeta,
  form: FormState
): { groupByKeys: string[]; params: Record<string, unknown> } {
  const params = parseTemplateParams(template, form.templateParams);
  if (!template.scope || !template.naturalGroupBy) {
    return { groupByKeys: [], params };
  }
  const scope = template.scope;
  const scopeValue = (form.templateParams[scope.paramKey] ?? '').trim();
  // Sentinels never travel to the server — strip them out of the
  // params payload for both fan-out and across-all modes. Don't
  // mutate the original object (``no-dynamic-delete`` lint rule),
  // build a fresh one without the scope key.
  const stripScope = (): Record<string, unknown> => {
    const out: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(params)) {
      if (k !== scope.paramKey) {
        out[k] = v;
      }
    }
    return out;
  };
  if (scopeValue === SCOPE_FAN_OUT) {
    return { groupByKeys: [template.naturalGroupBy], params: stripScope() };
  }
  if (scopeValue === SCOPE_ACROSS_ALL || scopeValue === '') {
    return { groupByKeys: [], params: stripScope() };
  }
  // Filter mode: thread the scope value (e.g. ``tool_name="search"``,
  // ``provider="anthropic"``) into the params payload so the server
  // template applies the WHERE-clause filter. The scope key lives
  // OUTSIDE ``template.paramFields`` (it's configured under
  // ``template.scope`` for the picker UI), and ``parseTemplateParams``
  // only iterates ``paramFields`` — so without this explicit add the
  // value silently dropped before being sent to ``/monitors/preview``
  // and the backtest ran across-all-tools instead of the picked one.
  // Affects ``tool_error_rate`` / ``llm_error_rate`` / ``llm_latency``.
  return {
    groupByKeys: [],
    params: { ...params, [scope.paramKey]: scopeValue },
  };
}

/**
 * A preset's backtest: the condition the server built from the form, which the monitor will
 * save. Its window and cadence come from the document, so they're left out (the server refuses
 * a sent value that differs from the document's). The group keys are the document's, the keys
 * of what ``detect`` compares, so the panel shows each group. The threshold is the chart's
 * line, and equals the document's comparison, which was built from it.
 */
export function presetBacktestRequest(
  preset: PresetExpansionState,
  form: BacktestRequestInput | null
): BacktestRequestInput | null {
  if (!preset.expansion || !form) {
    return null;
  }
  return {
    sourceType: 'condition',
    sourceConfig: preset.expansion,
    groupByKeys: conditionGroupKeys(preset.expansion.condition),
    threshold: form.threshold,
    forSeconds: form.forSeconds,
    backtestWindowDays: form.backtestWindowDays,
  };
}

/** What a preset's backtest says until its condition is built. */
export function presetBacktestWaiting(preset: PresetExpansionState): string {
  if (preset.error) {
    return 'The backtest runs this preset’s condition, which couldn’t be built.';
  }
  return preset.isLoading
    ? 'Building the condition…'
    : 'Pick a preset and threshold to see how the rule would have fired in the last 7 days.';
}

export function extractCreateErrorMessage(exc: unknown): string {
  const detail = (exc as { response?: { data?: { detail?: unknown } } })?.response?.data?.detail;
  if (typeof detail === 'string') {
    return detail;
  }
  // Typed refusals such as ``webhook_secret_required`` carry ``{code, message}``.
  const message = (detail as { message?: unknown } | undefined)?.message;
  if (typeof message === 'string') {
    return message;
  }
  if (exc instanceof Error) {
    return exc.message;
  }
  return 'Failed to create monitor';
}

/**
 * The template form as a backtest request (`POST /monitors/preview`), or `null` while a
 * required template field is empty.
 */
export function templateBacktestRequest(
  template: TemplateMeta,
  form: FormState
): BacktestRequestInput | null {
  const requiredFilled = template.paramFields
    .filter((f) => !f.optional)
    .every((f) => (form.templateParams[f.key] ?? '').trim() !== '');
  if (!requiredFilled) {
    return null;
  }
  const { groupByKeys, params } = deriveScopeAndParams(template, form);
  return {
    sourceType: 'template',
    sourceConfig: {
      template_id: template.id,
      params,
    },
    threshold: form.threshold,
    cadenceSeconds: form.cadenceSeconds,
    evaluationWindowSeconds: form.evaluationWindowSeconds,
    forSeconds: form.forSeconds,
    backtestWindowDays: 7,
    groupByKeys,
  };
}

/** The form as a preset to expand: the condition a new monitor stores. Same fields as the backtest. */
export function presetExpansionRequest(
  template: TemplateMeta,
  form: FormState
): PresetExpansionRequest {
  const { groupByKeys, params } = deriveScopeAndParams(template, form);
  return {
    presetId: template.id,
    params,
    threshold: form.threshold,
    evaluationWindowSeconds: form.evaluationWindowSeconds,
    cadenceSeconds: form.cadenceSeconds,
    groupByKeys,
  };
}

/**
 * What a template form saves: every field, so a `PUT` never races a partial write. The name and
 * description fall back to the form's suggestions when left empty.
 */
export function templateMonitorPayload(
  template: TemplateMeta,
  form: FormState,
  sourceConfig: BacktestRequestInput['sourceConfig'],
  saved?: SavedDelivery
) {
  const name = form.name.trim() || suggestSavedName(template, form);
  const description = form.description.trim() || suggestSavedDescription(template, form);
  const deliveryConfigs =
    saved && !form.pollingOnly ? deliveryUpdate(form.dispatchConfigs, saved) : [];
  return {
    name,
    description: description || null,
    severity: form.severity,
    sourceType: 'template' as const,
    sourceConfig,
    threshold: form.threshold,
    cadenceSeconds: form.cadenceSeconds,
    evaluationWindowSeconds: form.evaluationWindowSeconds,
    forSeconds: form.forSeconds,
    enabled: form.enabled,
    labels: {},
    groupByKeys: deriveScopeAndParams(template, form).groupByKeys,
    ...(deliveryConfigs ? { deliveryConfigs } : {}),
    notificationGroupIds: form.pollingOnly ? [] : form.notificationGroupIds,
    noDataBehavior: form.noDataBehavior,
    noDataThresholdSeconds: form.noDataThresholdSeconds,
  };
}

export type TemplateMonitorPayload = ReturnType<typeof templateMonitorPayload>;

/**
 * What a new monitor built from a preset saves: the server's expansion of the form, whose
 * condition carries the threshold, schedule and group keys, so none of them are sent.
 */
export function presetMonitorPayload(
  payload: TemplateMonitorPayload,
  presetSource: ConditionSourceConfig
): MonitorCreate {
  return {
    name: payload.name,
    description: payload.description,
    severity: payload.severity,
    sourceType: 'condition',
    sourceConfig: presetSource,
    forSeconds: payload.forSeconds,
    enabled: payload.enabled,
    labels: payload.labels,
    deliveryConfigs: [],
    notificationGroupIds: payload.notificationGroupIds,
    noDataBehavior: payload.noDataBehavior,
    noDataThresholdSeconds: payload.noDataThresholdSeconds,
  };
}

/**
 * What saving a condition monitor's settings sends. Never its source: the stored condition stays
 * as it is. Channels are sent only when they changed, groups only when they changed.
 */
export function conditionSettingsPayload(
  monitor: Monitor,
  settings: ConditionSettings,
  saved: SavedDelivery
) {
  const name = settings.name.trim() || monitor.name;
  const deliveryConfigs = settings.pollingOnly
    ? []
    : deliveryUpdate(settings.dispatchConfigs, saved);
  const savedGroupIds = monitor.notificationGroupIds ?? [];
  const groupsChanged =
    settings.notificationGroupIds.length !== savedGroupIds.length ||
    settings.notificationGroupIds.some((id, index) => id !== savedGroupIds[index]);
  return {
    name,
    // An empty string clears the description; the server skips a null one.
    description: settings.description.trim(),
    severity: settings.severity,
    ...(deliveryConfigs ? { deliveryConfigs } : {}),
    ...(settings.pollingOnly || groupsChanged
      ? { notificationGroupIds: settings.pollingOnly ? [] : settings.notificationGroupIds }
      : {}),
    noDataBehavior: settings.noDataBehavior,
    noDataThresholdSeconds: settings.noDataThresholdSeconds,
  } satisfies MonitorUpdate;
}
