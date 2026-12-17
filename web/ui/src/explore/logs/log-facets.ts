import {
  addFilterClause,
  canUseBuilder,
  combineFilter,
  facetClause,
  MAX_FACET_FIELDS,
  splitFilter,
  type BuilderDocument,
  type ExploreDocument,
  type ExploreWindow,
} from '../../telemetry/explore-document';
import { sameComparison, topLevelClauses, withoutClauses } from './filter-clauses';

/**
 * The Logs facets' fields, as the design starts them; the reader can add more. The pod is a
 * resource attribute, so Struct QL names it `resource.k8s.pod.name`.
 */
export const LOG_FACET_FIELDS = [
  'severity_text',
  'service.name',
  'resource.k8s.pod.name',
  'http.route',
  'deployment.version',
] as const;
/** Values read and shown per log facet field: the design cuts facets at eight. */
export const LOG_FACET_VALUES = 8;

const percent = new Intl.NumberFormat('en-US', { style: 'percent', maximumFractionDigits: 0 });
/** A share of the logs as a whole percent; under one percent reads "<1%". */
export function shareText(share: number): string {
  return share > 0 && share < 0.01 ? '<1%' : percent.format(share);
}

/**
 * The run whose logs the facets count: a raw logs query the Logs builder can edit, as Log volume
 * reads it. Any other run (a time series, a document only StructQL can show) has no facets.
 */
export function facetedRun(document: ExploreDocument | undefined): BuilderDocument | null {
  return document &&
    canUseBuilder(document) &&
    document.result === 'raw' &&
    document.queries[0].signal === 'logs'
    ? document
    : null;
}

/**
 * One `fields` read of the facet fields with the run's filter over its window, the top eight values
 * of each with their counts and shares of the logs it matched. A run that keeps a log pattern
 * declares its field here too.
 */
export function logFacetsDocument(
  run: BuilderDocument,
  window: ExploreWindow,
  fields: readonly string[]
): ExploreDocument {
  const { filter } = run.queries[0];
  return {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'fields',
    range: { start: window.start, end: window.end },
    ...(run.derived ? { derived: run.derived } : {}),
    queries: [
      {
        name: 'logs',
        signal: 'logs',
        ...(typeof filter === 'string' && filter ? { filter } : {}),
        select: [...fields],
        limit: LOG_FACET_VALUES,
      },
    ],
  };
}

/**
 * Whether the filter narrows to `field = 'value'`: one of its top-level `AND` clauses, or the
 * service picker's own clause for that service.
 */
export function isPicked(filter: string, field: string, value: string): boolean {
  const clause = facetClause(field, value);
  if (!clause) {
    return false;
  }
  const parts = splitFilter(filter);
  return (
    (field === 'service.name' && parts.service === value) ||
    (topLevelClauses(parts.filter) ?? []).some((written) => sameComparison(written, clause))
  );
}

/**
 * The filter after a click on a facet value. A picked value (`isPicked`) comes out again; any
 * other value adds `<field> = '<value>'`, or `!=` with `exclude` (Alt-click, or Leave out), which
 * replaces the value's own pick. A pick is any top-level clause that compares the same field with
 * the same value, however the reader spelled it (`severity_text="ERROR"`, `==`), a number and
 * quoted text being different values but on a numeric standard field (`sameComparison`). Clauses
 * join the reader's text with `AND` (`addFilterClause`) and
 * the service picker keeps its clause, unless the click takes its service out. Null when the
 * filter language can't name the value (`facetClause`).
 */
export function facetFilter(
  filter: string,
  field: string,
  value: string,
  exclude: boolean
): string | null {
  const pick = facetClause(field, value);
  const clause = facetClause(field, value, exclude);
  if (!pick || !clause) {
    return null;
  }
  const parts = splitFilter(filter);
  const byPicker = field === 'service.name' && parts.service === value;
  const service = byPicker ? null : parts.service;
  const unpicked = byPicker
    ? parts.filter
    : withoutClauses(parts.filter, (written) => sameComparison(written, pick));
  if (unpicked !== null && !exclude) {
    return combineFilter(service, unpicked);
  }
  return combineFilter(service, addFilterClause(unpicked ?? parts.filter, clause));
}

/** The draft with a facet click applied to its filter, or null when the value has no clause. */
export function withFacetPick(
  draft: BuilderDocument,
  field: string,
  value: string,
  exclude: boolean
): BuilderDocument | null {
  const [query] = draft.queries;
  const next = facetFilter(
    typeof query.filter === 'string' ? query.filter : '',
    field,
    value,
    exclude
  );
  return next === null ? null : { ...draft, queries: [{ ...query, filter: next || undefined }] };
}

/** Whether **Add a field** is full: the facets read selects at most `MAX_FACET_FIELDS` fields. */
export function facetFieldsFull(shown: readonly string[]): boolean {
  return shown.length >= MAX_FACET_FIELDS;
}
