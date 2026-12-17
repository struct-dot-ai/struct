import { createContext } from 'react';
import { isExploreRecord, type ExploreDocument } from '../../telemetry/explore-document';
import { EXPLORE_TAB_IDS, type ExploreTabId } from '../explore-tabs';
import { queryKey, withoutRange } from './saved-documents';

/** Who is signed in to which workspace: recent runs are kept for one person in one workspace. */
export type ExploreIdentity = { workspace: string; user: string };

/** Provided by Explore's route; without it, recent runs last only while the page is open. */
export const ExploreIdentityContext = createContext<ExploreIdentity | null>(null);

/** One run as Recent lists it: its tab, the query without its range, and when it ran (epoch ms). */
export type RecentRun = { tab: ExploreTabId; document: ExploreDocument; at: number };

/** How many runs each tab keeps, newest first. */
export const RECENT_RUNS_PER_TAB = 20;
/** A larger document is not kept, so 60 runs stay well inside the browser's storage. */
export const RECENT_RUN_MAX_CHARS = 16_384;

export function recentRunsKey({ workspace, user }: ExploreIdentity): string {
  return `struct:explore-recent-runs:${workspace}:${user}`;
}

function isRecentRun(value: unknown): value is RecentRun {
  return (
    isExploreRecord(value) &&
    EXPLORE_TAB_IDS.includes(value.tab as ExploreTabId) &&
    isExploreRecord(value.document) &&
    typeof value.at === 'number' &&
    Number.isFinite(value.at)
  );
}

/** Stored runs, skipping any entry that is not one (an older shape, a hand edit). */
export function parseRecentRuns(stored: string | null): RecentRun[] {
  if (!stored) {
    return [];
  }
  try {
    const value: unknown = JSON.parse(stored);
    return Array.isArray(value) ? value.filter(isRecentRun) : [];
  } catch {
    return [];
  }
}

/** The first run of each query in each tab, and each tab's first `RECENT_RUNS_PER_TAB` of those. */
function firstOfEach(runs: readonly RecentRun[]): RecentRun[] {
  const seen = new Set<string>();
  const counts: Record<ExploreTabId, number> = { logs: 0, traces: 0, metrics: 0 };
  return runs.filter((run) => {
    const key = `${run.tab} ${queryKey(run.document)}`;
    if (seen.has(key)) {
      return false;
    }
    seen.add(key);
    return ++counts[run.tab] <= RECENT_RUNS_PER_TAB;
  });
}

/**
 * The runs with `run` first: the same query run before moves up rather than repeating, and each
 * tab keeps its newest `RECENT_RUNS_PER_TAB`. A document past `RECENT_RUN_MAX_CHARS` is not kept.
 */
export function withRun(runs: readonly RecentRun[], run: RecentRun): RecentRun[] {
  const kept = { ...run, document: withoutRange(run.document) };
  if (JSON.stringify(kept.document).length > RECENT_RUN_MAX_CHARS) {
    return [...runs];
  }
  return firstOfEach([kept, ...runs]);
}

/** What the browser holds now with the runs it would not store put back, newest first. */
export function mergeRuns(
  stored: readonly RecentRun[],
  unsaved: readonly RecentRun[]
): RecentRun[] {
  return firstOfEach([...unsaved, ...stored].sort((a, b) => b.at - a.at));
}

/** The browser's stored runs, or null when storage can't be read (private mode, blocked). */
export function readStoredRuns(key: string): RecentRun[] | null {
  try {
    return parseRecentRuns(localStorage.getItem(key));
  } catch {
    return null;
  }
}

/** Whether the browser stored the runs; not in private mode or with a full quota. */
export function writeStoredRuns(key: string, runs: readonly RecentRun[]): boolean {
  try {
    localStorage.setItem(key, JSON.stringify(runs));
    return true;
  } catch {
    return false;
  }
}
