import {
  canUseBuilder,
  isExploreRecord,
  splitFilter,
  type ExploreDocument,
  type ExploreRange,
} from '../../telemetry/explore-document';
import { readMetrics } from '../../telemetry/explore-metrics';
import { documentRange, EXPLORE_TABS, withRange, type ExploreTabId } from '../explore-tabs';

/** The server's limit on a saved query's name (`MAX_SAVED_QUERY_NAME_CHARS`). */
export const SAVED_NAME_MAX = 120;

/** What describes a document that carries no range of its own. */
const NOMINAL_RANGE: ExploreRange = { last: '1h' };

/** A document as a saved query keeps it: without its range (a saved query keeps the query only). */
export function withoutRange(document: ExploreDocument): ExploreDocument {
  return Object.fromEntries(Object.entries(document).filter(([key]) => key !== 'range'));
}

/** A saved query's document over a range, as it opens: a metrics query also takes the step that fits. */
export function overRange(saved: ExploreDocument, range: ExploreRange): ExploreDocument {
  return withRange({ ...saved, range }, range);
}

function canonical(value: unknown): unknown {
  if (Array.isArray(value)) {
    return value.map(canonical);
  }
  if (isExploreRecord(value)) {
    return Object.fromEntries(
      Object.keys(value)
        .sort()
        .map((key) => [key, canonical(value[key])])
    );
  }
  return value;
}

/**
 * The query a document asks, whatever its key order and range: equal keys, the same query. A
 * metrics query is read over one range, so the step its own range picked is not part of it either
 * (it opens over the range in view with the step that fits, `overRange`). Any other step stays.
 */
export function queryKey(document: ExploreDocument): string {
  return JSON.stringify(canonical(withoutRange(overRange(document, NOMINAL_RANGE))));
}

/** Whether the draft asks the saved query: a new time range alone (and its step) is not an edit. */
export function sameQuery(saved: ExploreDocument, draft: ExploreDocument | null): boolean {
  return draft !== null && queryKey(saved) === queryKey(draft);
}

function described(document: ExploreDocument): ExploreDocument {
  return documentRange(document) ? document : { ...document, range: NOMINAL_RANGE };
}

function metricNames(document: ExploreDocument): { names: string[]; group?: string } | null {
  const metrics = readMetrics(document);
  if (!metrics) {
    return null;
  }
  const names = metrics.queries.flatMap((query) => (query.metric ? [query.metric.metric] : []));
  return names.length ? { names, group: metrics.queries[0]?.groupBy?.[0] } : null;
}

/** The name a save takes when none is typed: the service or metric it reads. */
export function autoName(tab: ExploreTabId, document: ExploreDocument | null): string {
  const label = EXPLORE_TABS.find((item) => item.id === tab)?.label ?? 'Explore';
  if (!document) {
    return `${label} query`;
  }
  const shown = described(document);
  if (canUseBuilder(shown)) {
    const filter = shown.queries[0].filter;
    const { service } = splitFilter(typeof filter === 'string' ? filter : '');
    return service ? `${service} ${tab}` : `All ${tab}`;
  }
  const metrics = metricNames(shown);
  if (metrics) {
    const [first] = metrics.names;
    return metrics.group ? `${first} by ${metrics.group}` : first;
  }
  return `${label} query`;
}

/** One line on what a query reads, under its name in the Saved and Recent lists. */
export function querySummary(document: ExploreDocument): string {
  const shown = described(document);
  if (canUseBuilder(shown)) {
    const filter = shown.queries[0].filter;
    const parts = splitFilter(typeof filter === 'string' ? filter : '');
    return [parts.service ?? 'All services', parts.filter.trim()].filter(Boolean).join(' · ');
  }
  const metrics = metricNames(shown);
  if (metrics) {
    return [metrics.names.join(' and '), metrics.group ? `by ${metrics.group}` : '']
      .filter(Boolean)
      .join(' · ');
  }
  return 'StructQL';
}

/** `name`, or `name 2`, `name 3` … when the list already holds it; within the name limit. */
export function freeName(name: string, taken: readonly string[]): string {
  const base = name.trim().slice(0, SAVED_NAME_MAX);
  let free = base;
  for (let n = 2; taken.includes(free); n += 1) {
    const suffix = ` ${n}`;
    free = `${base.slice(0, SAVED_NAME_MAX - suffix.length)}${suffix}`;
  }
  return free;
}
