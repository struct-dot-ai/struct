/**
 * Monitor template catalog — the client-owned presentation half of
 * each template plus the merge with server-sourced defaults.
 *
 * The drift-prone DEFAULTS (threshold, no-data policy, natural group-by
 * axis, scope mode) come from ``GET /monitors/templates`` and are merged
 * into the presentation by ``resolveTemplates`` — so the values can't
 * drift between the create surfaces (the form, MCP, REST) the way they
 * did before. Lives outside the .tsx so the component file exports only
 * React components (react-refresh/only-export-components).
 */

import type { MonitorThreshold } from '../models';
import type { MonitorTemplateInfo } from './source';
export type ValueKind = 'provider' | 'tool' | 'model';
export type NoDataBehavior = MonitorTemplateInfo['recommendedNoDataBehavior'];

export type ParamField = {
  key: string;
  label: string;
  /** ``comma-list``: rendered as a text input holding a comma-separated
   *  list; hydrated FROM and serialized TO a ``string[]`` wire value.
   *  The field type drives rendering, hydration, and serialization —
   *  one declaration, no parallel key registry. */
  type: 'string' | 'number' | 'select' | 'comma-list';
  placeholder?: string;
  optional?: boolean;
  /** Short explanation rendered under the input. Required in practice
   *  for ``comma-list`` fields, where the expected shape
   *  (comma-separated values) isn't obvious from the label alone. */
  helpText?: string;
  /** When set, render a ``MonitorValueCombobox`` that pulls suggestions
   *  from telemetry; otherwise a plain ``<Input>``. Ignored for
   *  ``type === 'select'`` fields. */
  valueSource?: ValueKind;
  /** Required for ``type === 'select'``. Closed-set options the user
   *  picks between (e.g. ``max | p99 | p95 | …`` for an aggregation
   *  picker). */
  options?: ReadonlyArray<{ value: string; label: string }>;
  /** Initial value the form starts with when this template is selected.
   *  For ``type === 'select'`` defaults to the first option. Surfaced
   *  separately so the display order doesn't have to encode the
   *  default — e.g. aggregation lists usually read max → p99 → p95
   *  but the most useful default for latency is p95. */
  defaultValue?: string;
};

// Sentinel values used in ``templateParams[scope.paramKey]`` to encode
// the three scope modes without overloading "empty string." The form
// translates these to (group_by_keys, scope param) at request time
// via ``deriveScopeAndParams``. They never travel to the server —
// they're purely UI state.
export const SCOPE_ACROSS_ALL = '__ACROSS_ALL__';
export const SCOPE_FAN_OUT = '__FAN_OUT__';

// The scope picker's presentation copy. ``defaultMode`` is NOT here —
// it's a per-template default the server owns (see ``ScopeMeta``).
type ScopePresentationMeta = {
  paramKey: string;
  label: string;
  valueSource: ValueKind;
  acrossAllLabel: string;
  fanOutLabel: string;
  /** Placeholder shown in the combobox trigger when nothing is
   *  selected (rare — the form seeds the default sentinel on
   *  template change). */
  placeholder?: string;
};

// Presentation copy + widget config that has no server representation
// (labels, prose formatters, the param-field rendering config). This is
// the client-owned half of a template; the drift-prone DEFAULTS
// (threshold, no-data policy, group-by axis, scope mode) come from
// ``GET /monitors/templates`` and are merged in by ``resolveTemplates``.
type TemplatePresentation = {
  id: string;
  label: string;
  description: string;
  scope?: ScopePresentationMeta;
  paramFields: ParamField[];
  /** Plain-English description of the metric the template emits, used
   *  to compose the auto-suggested monitor name + description on
   *  the save step. Receives post-derive params (sentinels stripped)
   *  and the grouped flag. */
  describeMetric: (params: Record<string, string>, grouped: boolean) => string;
  /** Single noun describing one group, used to label the fan-out
   *  scope option ("Each provider", etc.). */
  groupNoun?: string;
  /** Trailing unit shown after the threshold input in the inline
   *  sentence (e.g. ``"ms"`` for latency). Empty / undefined
   *  renders no suffix. */
  unitSuffix?: string;
  /** The preset has a fixed failure/recovery comparison. */
  fixedRule?: string;
};

// The scope picker, resolved: presentation copy + the server's
// ``defaultMode`` (which sentinel is selected when the template is first
// picked — ``SCOPE_ACROSS_ALL`` or ``SCOPE_FAN_OUT``).
type ScopeMeta = ScopePresentationMeta & {
  defaultMode: 'across_all' | 'fan_out';
};

// A template resolved for the form: the client presentation merged
// with the server-owned defaults. The rest of this file consumes this
// shape unchanged — only the SOURCE of the four default fields moved
// from a hardcoded client array to the server metadata endpoint.
export type TemplateMeta = Omit<TemplatePresentation, 'scope'> & {
  /** Recommended threshold seed (server-sourced). */
  defaultThreshold: MonitorThreshold;
  /** Recommended evaluation cadence + lookback window (seconds,
   *  server-sourced). Uniform 60 / 300 across templates today, but the
   *  server owns them so a slow-moving template can recommend a coarser
   *  cadence without a UI change. */
  defaultCadenceSeconds: number;
  defaultEvaluationWindowSeconds: number;
  /** Recommended no-data policy (server-sourced). Continuous-metric
   *  templates recommend ``ignore``; event/presence templates
   *  (deprecated_model_usage) recommend ``resolve`` because "no data" =
   *  the event stopped. */
  defaultNoDataBehavior?: NoDataBehavior;
  /** OTel attribute the template's SQL groups by in fan-out mode
   *  (server-sourced). ``undefined`` means the form offers no grouping
   *  for this template. */
  naturalGroupBy?: string;
  scope?: ScopeMeta;
};

// Lowercased so the labels read as natural English noun-phrases
// when slotted into the sentence form ("for each provider", "for
// all models") rather than as proper-cased UI labels.
const SCOPE_ALL_PROVIDERS = {
  acrossAllLabel: 'all providers',
  fanOutLabel: 'each provider',
};
const SCOPE_ALL_TOOLS = {
  acrossAllLabel: 'all tools',
  fanOutLabel: 'each tool',
};
const SCOPE_ALL_MODELS = {
  acrossAllLabel: 'all models',
  fanOutLabel: 'each model',
};

const TEMPLATE_PRESENTATION: TemplatePresentation[] = [
  {
    id: 'conversation_turns',
    label: 'Conversation turns',
    description: 'Number of chat turns within a single conversation.',
    // No group-by toggle in the UI: the natural axis
    // (gen_ai.conversation.id) is high-cardinality (one new id per
    // conversation), so per-group alerting would spawn one state
    // machine + one notification per conversation — thousands per day
    // for a busy app. The aggregation across conversations is what's
    // wanted; ``max`` is the runaway-detection use case, ``avg`` /
    // ``p50`` answer "what's typical?". Server still accepts the
    // axis for power-user MCP calls; the form doesn't surface the
    // trap.
    paramFields: [
      {
        key: 'aggregation',
        label: 'Aggregation',
        type: 'select',
        options: [
          { value: 'max', label: 'max' },
          { value: 'p99', label: 'p99' },
          { value: 'p95', label: 'p95' },
          { value: 'p90', label: 'p90' },
          { value: 'p50', label: 'p50' },
          { value: 'avg', label: 'avg' },
        ],
        optional: true,
      },
    ],
    describeMetric: (params) => {
      const agg = params.aggregation?.trim() || 'max';
      if (agg === 'max') {
        return 'the highest chat-turn count across all conversations';
      }
      if (agg === 'avg') {
        return 'the average chat-turn count per conversation';
      }
      return `the ${agg} chat-turn count per conversation`;
    },
  },
  {
    id: 'token_usage',
    label: 'Token usage',
    description: 'Token counts on LLM chat spans (input, output, cache reads, cache writes).',
    groupNoun: 'model',
    scope: {
      paramKey: 'model',
      label: 'Model',
      valueSource: 'model',
      ...SCOPE_ALL_MODELS,
      placeholder: 'claude-3-opus-20240229',
    },
    paramFields: [
      {
        key: 'dimension',
        label: 'Token dimension',
        type: 'select',
        options: [
          { value: 'output', label: 'Output tokens' },
          { value: 'input', label: 'Input tokens' },
          { value: 'cache_read', label: 'Cache reads' },
          { value: 'cache_creation', label: 'Cache writes' },
        ],
      },
      {
        key: 'aggregation',
        label: 'Aggregation',
        type: 'select',
        options: [
          { value: 'sum', label: 'sum' },
          { value: 'max', label: 'max' },
          { value: 'avg', label: 'avg' },
          { value: 'p99', label: 'p99' },
          { value: 'p95', label: 'p95' },
          { value: 'p90', label: 'p90' },
          { value: 'p50', label: 'p50' },
        ],
        optional: true,
      },
    ],
    describeMetric: (params, grouped) => {
      const dim = params.dimension?.trim() || 'output';
      const dimLabel = formatTokenDimLabel(dim);
      const agg = params.aggregation?.trim() || 'sum';
      const aggLabel = agg === 'sum' ? 'total' : `${agg} per trace`;
      const scope = grouped ? 'per model' : 'across all models';
      return `${aggLabel} ${dimLabel} ${scope}`;
    },
  },
  {
    id: 'llm_latency',
    label: 'LLM latency',
    description: 'End-to-end duration of LLM chat spans.',
    groupNoun: 'provider',
    unitSuffix: 'ms',
    scope: {
      paramKey: 'provider',
      label: 'Provider',
      valueSource: 'provider',
      ...SCOPE_ALL_PROVIDERS,
      placeholder: 'anthropic',
    },
    paramFields: [
      {
        key: 'aggregation',
        label: 'Aggregation',
        type: 'select',
        options: [
          { value: 'max', label: 'max' },
          { value: 'p99', label: 'p99' },
          { value: 'p95', label: 'p95' },
          { value: 'p90', label: 'p90' },
          { value: 'p50', label: 'p50' },
          { value: 'avg', label: 'avg' },
        ],
        defaultValue: 'p95',
        optional: true,
      },
    ],
    describeMetric: (params, grouped) => {
      const agg = params.aggregation?.trim() || 'p95';
      const aggLabel = formatAggLabel(agg);
      if (grouped) {
        return `${aggLabel} chat latency per provider`;
      }
      const provider = params.provider?.trim();
      return provider
        ? `${aggLabel} chat latency for ${provider}`
        : `${aggLabel} chat latency across all providers`;
    },
  },
  {
    id: 'llm_error_rate',
    label: 'LLM error rate',
    description: 'Fraction of LLM chat spans that raised an exception.',
    groupNoun: 'provider',
    scope: {
      paramKey: 'provider',
      label: 'Provider',
      valueSource: 'provider',
      ...SCOPE_ALL_PROVIDERS,
      placeholder: 'anthropic',
    },
    paramFields: [],
    describeMetric: (params, grouped) => {
      if (grouped) {
        return 'LLM error rate per provider';
      }
      const provider = params.provider?.trim();
      return provider ? `LLM error rate for ${provider}` : 'LLM error rate across all providers';
    },
  },
  {
    id: 'tool_error_rate',
    label: 'Tool error rate',
    description:
      'Fraction of tool calls that failed unexpectedly — excludes errors the tool reported to the model (is_error results) and any error types you list as expected.',
    groupNoun: 'tool',
    scope: {
      paramKey: 'tool_name',
      label: 'Tool',
      valueSource: 'tool',
      ...SCOPE_ALL_TOOLS,
      placeholder: 'web_search',
    },
    paramFields: [
      {
        key: 'excluded_error_types',
        label: 'Excluded error types',
        type: 'comma-list',
        optional: true,
        placeholder: 'EntityNotFoundError, ValidationError',
        helpText:
          'Comma-separated error.type values treated as expected outcomes, ' +
          'not tool failures — in addition to tool_error.',
      },
    ],
    describeMetric: (params, grouped) => {
      if (grouped) {
        return 'tool error rate per tool';
      }
      const tool = params.tool_name?.trim();
      return tool ? `error rate for tool ${tool}` : 'tool error rate across all tools';
    },
  },
  {
    id: 'deprecated_model_usage',
    label: 'Deprecated model usage',
    description:
      'Calls to an LLM a provider has marked for deprecation. Struct maintains the deprecated-model list (with retirement dates); the alert names the model, its retirement date, and the recommended replacement.',
    groupNoun: 'model',
    // The deprecated-model set is maintained server-side and is global,
    // so this template takes no params and offers no per-model *filter* —
    // only the aggregate-vs-per-model choice. Rendered as a plain two-way
    // toggle (not the telemetry combobox) because a specific-model filter
    // would be silently ignored by the server template (which always
    // matches the whole catalog). The server recommends fan_out (one alert
    // per deprecated model, carrying per-model EOL / replacement
    // enrichment) and no_data_behavior=resolve (no data = migrated away).
    scope: {
      paramKey: 'model',
      label: 'Scope',
      valueSource: 'model',
      acrossAllLabel: 'across all deprecated models',
      fanOutLabel: 'for each deprecated model',
    },
    paramFields: [],
    describeMetric: (_params, grouped) =>
      grouped
        ? 'deprecated-model usage per model'
        : 'deprecated-model usage across all deprecated models',
  },
  {
    id: 'observation_health',
    label: 'Observation health',
    description:
      'Alert when a configured Observation cannot install or run, including a target that has not loaded yet. Each worker and condition is tracked separately.',
    paramFields: [
      { key: 'service_name', label: 'Service', type: 'string', placeholder: 'checkout-api' },
      { key: 'environment', label: 'Environment', type: 'string', placeholder: 'production' },
    ],
    describeMetric: (params) =>
      `Observation health for ${params.service_name} in ${params.environment}`,
    fixedRule: 'a configured Observation cannot install or run',
    groupNoun: 'Observation condition',
  },
];

/**
 * Merge the server-owned defaults (``GET /monitors/templates``) into the
 * client presentation registry, producing the resolved templates the
 * form renders. Order follows ``TEMPLATE_PRESENTATION`` (the curated
 * UI order). A presentation template the server doesn't return is dropped
 * (no defaults to render); a server template with no presentation entry
 * is simply never offered.
 */
export function resolveTemplates(infos: MonitorTemplateInfo[]): TemplateMeta[] {
  const byId = new Map(infos.map((i) => [i.id, i]));
  const resolved: TemplateMeta[] = [];
  for (const p of TEMPLATE_PRESENTATION) {
    const info = byId.get(p.id);
    if (!info) {
      continue;
    }
    resolved.push({
      ...p,
      defaultThreshold: info.recommendedThreshold,
      defaultCadenceSeconds: info.recommendedCadenceSeconds,
      defaultEvaluationWindowSeconds: info.recommendedEvaluationWindowSeconds,
      defaultNoDataBehavior: info.recommendedNoDataBehavior,
      naturalGroupBy: info.naturalGroupBy ?? undefined,
      scope: p.scope ? { ...p.scope, defaultMode: info.recommendedScopeMode } : undefined,
    });
  }
  return resolved;
}

/**
 * The form's label for a template id ("LLM error rate"), or ``undefined`` for an id it
 * doesn't present. A condition preset that replaces a template keeps the template's id,
 * so the Alerts pages name a condition monitor's preset with this.
 */
export function templateLabelFor(id: string): string | undefined {
  return TEMPLATE_PRESENTATION.find((p) => p.id === id)?.label;
}

// ---------------------------------------------------------------------------
// Plain-English helpers used by ``describeMetric`` callbacks and the
// auto-suggested name / description on the save step.
// ---------------------------------------------------------------------------

export function formatAggLabel(agg: string): string {
  // 'max' / 'avg' read OK lowercase. 'p99' / 'p95' / 'p50' are
  // already in the conventional shape engineers expect.
  return agg;
}

export function formatTokenDimLabel(dim: string): string {
  switch (dim) {
    case 'input':
      return 'input tokens';
    case 'output':
      return 'output tokens';
    case 'cache_read':
      return 'cache-read tokens';
    case 'cache_creation':
      return 'cache-creation tokens';
    default:
      return `${dim} tokens`;
  }
}

// ---------------------------------------------------------------------------
// Comma-list param helpers
//
// ``comma-list`` params are ``list[str]`` on the wire (e.g.
// ``tool_error_rate``'s ``excluded_error_types``) but render as an
// ordinary text field holding a comma-separated string. The FIELD TYPE
// (``ParamField.type === 'comma-list'``) is the single declaration that
// drives rendering, hydration, and the outgoing/incoming boundary
// conversions below — no parallel key registry to forget to update.
// ---------------------------------------------------------------------------

/**
 * OUTGOING: split a comma-separated form value into a trimmed,
 * non-empty list. Returns ``undefined`` (rather than ``[]``) when
 * every entry is blank — the server schema treats ``excluded_error_types``
 * as an optional field and expects it omitted, not sent as an empty
 * array, so the caller can drop the key entirely on ``undefined``.
 */
export function parseCommaListParam(raw: string): string[] | undefined {
  const items = raw
    .split(',')
    .map((s) => s.trim())
    .filter((s) => s.length > 0);
  return items.length > 0 ? items : undefined;
}

/**
 * INCOMING: join an API-sourced array value back into the form's
 * comma-separated string representation, for pre-filling the Edit
 * form from an existing monitor's ``source_config.params``. Non-string
 * entries are dropped defensively — the server contract is
 * ``list[str]``, but this runs on ``unknown[]`` from a loosely-typed
 * API payload.
 */
export function joinCommaListParam(values: unknown[]): string {
  return values.filter((v): v is string => typeof v === 'string').join(', ');
}
