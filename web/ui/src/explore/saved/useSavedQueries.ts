import { useCallback, useContext, useEffect, useRef, useState } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import {
  failedResponse,
  useExplore,
  type ExploreRequest,
  type SavedQueryCreate,
  type SavedQueryUpdate,
} from '../source';
import {
  ExploreIdentityContext,
  mergeRuns,
  readStoredRuns,
  recentRunsKey,
  withRun,
  writeStoredRuns,
  type RecentRun,
} from './recent-runs';
import type { ExploreTabId } from '../explore-tabs';
import type { ExploreDraft } from '../useExploreDraft';

export function savedQueriesKey(instanceId: string, tab: ExploreTabId) {
  return ['explore-saved-queries', instanceId, tab] as const;
}

/**
 * One tab's saved queries (yours and the team's): read when the menu first opens, on each later
 * opening and after each write (`reread`). It reads through the page's one read, like every read on
 * Explore's page: it waits while a refusal holds the page and then reads by itself, and a refusal of
 * it holds the page for its delay. It reads only while its tab shows: one that comes
 * due while another tab shows reads when its tab shows again. A failed read reads again only when
 * asked: its Try again, the menu's next opening or a write, once the list can read.
 *
 * `owed` says a reread was asked for that no read sent since has answered (it waits for the hold,
 * the tab, or a read already on its way): until then the list may lack what the asker changed.
 */
export function useSavedQueryList(draft: ExploreDraft, opened: boolean) {
  const client = useQueryClient();
  const saved = useExplore().savedQueries;
  const queryKey = savedQueriesKey(draft.instanceId, draft.tab);
  // Kept apart from the query's state, so a failed read is read again when asked, never by itself.
  const [owed, setOwed] = useState(false);
  const canRead = saved !== undefined && opened && draft.active && draft.retryIn === 0;
  const list = useQuery({
    queryKey,
    queryFn: ({ signal }) => {
      // Sent after every reread asked so far: this read answers them.
      setOwed(false);
      if (!saved) {
        throw new Error('This server has no saved queries.');
      }
      return draft.readWorkspace(signal, (options) =>
        saved.listSavedQueries({ signal: draft.tab }, options)
      );
    },
    // The first read, once the list can read; every later one is asked for (`reread`).
    enabled: (query) => canRead && query.state.status !== 'error',
    select: (response) => response.queries,
    retry: false,
    // Read on purpose only (above): not again because a hold ended or the window took focus.
    staleTime: Infinity,
    refetchOnWindowFocus: false,
  });
  const { refetch, isFetching } = list;
  // What is owed reads once the list can read, after any read already on its way (it may have been
  // sent before the ask), whether the last read succeeded or failed.
  useEffect(() => {
    if (owed && canRead && !isFetching) {
      void refetch();
    }
  }, [owed, canRead, isFetching, refetch]);
  /** Reads the list again: now, or once it can read and no read is on its way (`owed`). */
  const reread = () => {
    if (canRead && client.getQueryState(queryKey)?.fetchStatus !== 'fetching') {
      void refetch();
    } else {
      setOwed(true);
    }
  };
  // A read that is due while the page is held waits for the hold, and says how long.
  const due = list.isPending || (owed && !list.isError);
  const waiting = opened && draft.retryIn > 0 && !isFetching && due;
  return { list, reread, waiting, owed };
}

/** What a failed write says: the server's own words for a refusal it explains, or `fallback`. */
export function writeProblem(error: unknown, fallback: string): string {
  const response = failedResponse(error);
  if (response) {
    const data = response.data as { detail?: unknown } | null | undefined;
    const detail: unknown = data?.detail;
    if (
      typeof detail === 'object' &&
      detail !== null &&
      'message' in detail &&
      typeof detail.message === 'string'
    ) {
      return detail.message;
    }
  }
  return fallback;
}

/** A 404 on delete: someone already deleted it, which is what was asked. */
export function isGone(error: unknown): boolean {
  return failedResponse(error)?.status === 404;
}

/**
 * Save, Save changes and Delete, sent at once even while a refusal holds the page: they go out
 * through the app's own call, not the page's one read, which sends nothing while a refusal's delay
 * holds the page. Each write settles, then the tab's list reads again (`refresh`, once no refusal
 * holds the page) whether it succeeded or failed, so the list shows what the server holds.
 */
export function useSavedQueryWrites(refresh: () => void) {
  const { read, savedQueries } = useExplore();
  // Writes are never cancelled by Explore; the app's own checks still apply to each.
  const write = <T>(
    load: (api: NonNullable<typeof savedQueries>, request: ExploreRequest) => Promise<{ data: T }>
  ) => {
    if (!savedQueries) {
      throw new Error('This server has no saved queries.');
    }
    return read(new AbortController().signal, (request) => load(savedQueries, request));
  };
  const create = useMutation({
    mutationFn: (body: SavedQueryCreate) =>
      write((api, options) => api.createSavedQuery(body, options)),
    onSettled: refresh,
  });
  const update = useMutation({
    mutationFn: ({ id, body }: { id: string; body: SavedQueryUpdate }) =>
      write((api, options) => api.updateSavedQuery(id, body, options)),
    onSettled: refresh,
  });
  const remove = useMutation({
    mutationFn: async (id: string) => {
      try {
        await write((api, options) => api.deleteSavedQuery(id, options));
      } catch (error) {
        if (!isGone(error)) {
          throw error;
        }
      }
      return id;
    },
    onSettled: refresh,
  });
  return { create, update, remove };
}

/** This page's runs for one person in one workspace, and those the browser would not store. */
type PageRuns = { key: string | null; runs: RecentRun[]; unsaved: RecentRun[] };

/**
 * The signed-in person's recent runs in this workspace, kept in the browser. `read` reads them
 * fresh (another Explore tab may have added some); `record` adds a run. A run the browser would not
 * store (a full quota) still shows until the page reloads, over what the browser holds; with no
 * storage to read at all, the page's own runs show.
 */
export function useRecentRuns() {
  const identity = useContext(ExploreIdentityContext);
  const key = identity ? recentRunsKey(identity) : null;
  const page = useRef<PageRuns | null>(null);
  // Another person or workspace starts with none of these.
  const pageRuns = useCallback((): PageRuns => {
    if (page.current?.key === key) {
      return page.current;
    }
    const fresh: PageRuns = { key, runs: [], unsaved: [] };
    page.current = fresh;
    return fresh;
  }, [key]);
  const read = useCallback(() => {
    const stored = key ? readStoredRuns(key) : null;
    return stored ? mergeRuns(stored, pageRuns().unsaved) : pageRuns().runs;
  }, [key, pageRuns]);
  const record = useCallback(
    (run: RecentRun) => {
      const kept = pageRuns();
      kept.runs = withRun(read(), run);
      if (key) {
        kept.unsaved = writeStoredRuns(key, kept.runs) ? [] : withRun(kept.unsaved, run);
      }
    },
    [key, pageRuns, read]
  );
  return { read, record };
}
