import { durationSeconds } from '../charts/telemetry-chart-time';
import type { PageTab } from '../redesign/PageTabs';
import {
  builderSignal,
  canUseBuilder,
  isExploreRange,
  isExploreRecord,
  starterFor,
  type ExploreDocument,
  type ExploreRange,
} from '../telemetry/explore-document';
import { readMetrics, setRange, starterMetrics, writeMetrics } from '../telemetry/explore-metrics';
import type { ExploreResult } from '../telemetry/explore-results';

/** Explore's tabs. StructQL is a switch in each tab's query field, not a tab. */
export type ExploreTabId = 'logs' | 'traces' | 'metrics';

export const EXPLORE_TABS: ReadonlyArray<PageTab<ExploreTabId>> = [
  { id: 'logs', label: 'Logs' },
  { id: 'traces', label: 'Traces' },
  { id: 'metrics', label: 'Metrics' },
];

export const EXPLORE_TAB_IDS: readonly ExploreTabId[] = EXPLORE_TABS.map((tab) => tab.id);

/** What a tab's query is called in its notices ("Start a new logs query"). */
export const TAB_NOUN: Record<ExploreTabId, string> = {
  logs: 'logs',
  traces: 'traces',
  metrics: 'metrics',
};

/**
 * The tab whose body shows `document`'s result, from its builder signal, its metrics or its first
 * query's signal; null when it names none of them.
 */
export function documentTab(document: ExploreDocument | null): ExploreTabId | null {
  if (!document) {
    return null;
  }
  if (canUseBuilder(document)) {
    return builderSignal(document);
  }
  if (readMetrics(document)) {
    return 'metrics';
  }
  const queries: unknown = document.queries;
  const first = Array.isArray(queries) ? (queries as unknown[]).find(isExploreRecord) : undefined;
  const signal = first?.signal;
  return signal === 'logs' || signal === 'traces' || signal === 'metrics' ? signal : null;
}

/** The tab a link's document opens on: its own (`documentTab`), or Logs. */
export function tabFor(document: ExploreDocument | null): ExploreTabId {
  return documentTab(document) ?? 'logs';
}

/** Whether a tab's builder shows the whole document without changing it. */
export function builderShows(tab: ExploreTabId, document: ExploreDocument | null): boolean {
  if (!document) {
    return false;
  }
  if (tab === 'metrics') {
    return readMetrics(document) !== null;
  }
  return canUseBuilder(document) && builderSignal(document) === tab;
}

/** A tab's new query: the last hour, or the range the reader was looking at. */
export function starterForTab(tab: ExploreTabId, range?: ExploreRange): ExploreDocument {
  return tab === 'metrics' ? starterMetrics(range) : starterFor(tab, range);
}

/**
 * Why a document's range can't be read: a start or end that is not a time, a range that ends
 * before it starts, or a `last` that is not a duration. Null when the range reads, or is in a form
 * the time bar doesn't show (the server checks those).
 */
export function rangeProblem(document: ExploreDocument | null): string | null {
  const range = document?.range;
  if (!isExploreRange(range)) {
    return null;
  }
  if ('last' in range) {
    const seconds = durationSeconds(range.last);
    return Number.isFinite(seconds) && seconds > 0
      ? null
      : `The range’s last must be a duration, such as 1h, not “${range.last}”.`;
  }
  const start = Date.parse(range.start);
  const end = Date.parse(range.end);
  if (!Number.isFinite(start) || !Number.isFinite(end)) {
    return 'The range’s start and end must be times, such as 2026-12-09T10:00:00Z.';
  }
  return end > start ? null : 'The range must end after it starts.';
}

/** The document's range when it has one Explore can show on the time bar. */
export function documentRange(document: ExploreDocument | null): ExploreRange | null {
  return document && isExploreRange(document.range) && !rangeProblem(document)
    ? document.range
    : null;
}

/**
 * The results each tab's body draws. The frame hands a tab any other result as unsupported, with
 * these words, so a run never shows nothing. A lane that teaches a tab another result adds it here.
 */
export const TAB_RESULTS: Record<ExploreTabId, ReadonlyArray<ExploreResult['kind']>> = {
  logs: ['raw', 'time_series', 'unsupported'],
  traces: ['raw', 'trace_summary', 'time_series', 'unsupported'],
  metrics: ['time_series', 'distribution', 'unsupported'],
};

const RESULT_WORDS: Record<ExploreResult['kind'], string> = {
  raw: 'rows',
  trace_summary: 'traces',
  time_series: 'a time series',
  distribution: 'a distribution',
  unsupported: 'this result',
};

/** A result as the tab shows it: unsupported, with why, when its body can't draw it. */
export function resultForTab(
  tab: ExploreTabId,
  result: ExploreResult | undefined
): ExploreResult | undefined {
  if (!result || TAB_RESULTS[tab].includes(result.kind)) {
    return result;
  }
  const label = EXPLORE_TABS.find((entry) => entry.id === tab)?.label ?? tab;
  return {
    kind: 'unsupported',
    message: `The ${label} tab can’t show ${RESULT_WORDS[result.kind]}. Change the query’s result in StructQL.`,
  };
}

/** The document over another range; a metrics query also takes the step that fits it. */
export function withRange(document: ExploreDocument, range: ExploreRange): ExploreDocument {
  const metrics = readMetrics(document);
  return metrics ? writeMetrics(setRange(metrics, range)) : { ...document, range };
}
