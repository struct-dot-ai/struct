import { useMemo } from 'react';
import { useQuery } from '@tanstack/react-query';
import { codePointOfObservation } from './codePoint';
import type { CodePoint } from './codePoint';
import type { ObservationApi, ObservationListRow, ObservationSource } from './source';

/** One read returns at most this many observations with their definitions (the server's limit). */
export const DEFINITIONS_PAGE_SIZE = 50;
/**
 * At most this many reads in all, shared by every scope: at most 1,000 observations, each with its
 * versions' definitions.
 */
export const DEFINITION_READS = 20;
/** Scopes read at the same time. */
const READ_AT_ONCE = 3;

/** The listed observations of one scope whose code point the list wants. */
export type WantedScope = { scopeId: string; ids: string[] };
export type CodePointRead = {
  codePoints: Map<string, CodePoint | null>;
  /** Wanted observations whose definition was not found: reads ran out, or the scope's list ended without them. */
  unread: number;
  /** A scope's read failed part way; what it found before is kept. */
  failed: boolean;
};

const NO_CODE_POINTS = new Map<string, CodePoint | null>();

/** A code point's key: the scope and the observation ID. */
export function codePointKey(scopeId: string, observationId: string) {
  return `${scopeId}\n${observationId}`;
}

/** The listed observations by scope, the scope with the most first (a service and environment pair). */
export function wantedByScope(
  rows: ReadonlyArray<Pick<ObservationListRow, 'scopeId' | 'observationId'>>
): WantedScope[] {
  const byScope = new Map<string, Set<string>>();
  for (const { scopeId, observationId } of rows) {
    byScope.set(scopeId, (byScope.get(scopeId) ?? new Set<string>()).add(observationId));
  }
  return [...byScope]
    .map(([scopeId, ids]) => ({ scopeId, ids: [...ids].sort() }))
    .sort((a, b) => b.ids.length - a.ids.length || a.scopeId.localeCompare(b.scopeId));
}

/**
 * A short fingerprint of what is wanted, for the query key: it changes when an observation
 * appears or leaves, and not when only a row's counts or state change.
 */
export function wantedFingerprint(wanted: readonly WantedScope[]) {
  let a = 0x9e3779b9;
  let b = 0x85ebca6b;
  let count = 0;
  const mix = (text: string) => {
    for (let at = 0; at <= text.length; at++) {
      const code = at < text.length ? text.charCodeAt(at) : 0;
      a = Math.imul(a ^ code, 2654435761);
      b = Math.imul(b ^ code, 1597334677);
    }
  };
  for (const { scopeId, ids } of wanted) {
    mix(`\u0001${scopeId}`);
    ids.forEach((id) => mix(id));
    count += ids.length;
  }
  return `${count}:${(a >>> 0).toString(36)}${(b >>> 0).toString(36)}`;
}

/**
 * Each scope's own list with its definitions, page after page, until every wanted observation of
 * that scope is found or its list ends, the largest scopes first and three at a time, within
 * `DEFINITION_READS` reads in all. A scope's list is not the catalog: it holds observations the
 * catalog leaves out and leaves out previews that ended in the last five minutes, which the
 * catalog keeps, so how many pages a scope takes is not known in advance. The list
 * carries no definitions.
 */
export async function readCodePoints(
  observations: ObservationApi['observations'],
  wanted: readonly WantedScope[],
  signal?: AbortSignal
): Promise<CodePointRead> {
  const codePoints = new Map<string, CodePoint | null>();
  const queue = [...wanted];
  let readsLeft = DEFINITION_READS;
  let failed = false;
  const readScope = async ({ scopeId, ids }: WantedScope) => {
    const missing = new Set(ids);
    let cursor: string | undefined;
    while (missing.size && readsLeft > 0) {
      readsLeft -= 1;
      const data = await observations(
        scopeId,
        { includeDefinitions: true, limit: DEFINITIONS_PAGE_SIZE, cursor },
        signal
      );
      for (const observation of data.observations) {
        if (missing.delete(observation.observationId)) {
          codePoints.set(
            codePointKey(scopeId, observation.observationId),
            codePointOfObservation(observation)
          );
        }
      }
      cursor = data.nextCursor ?? undefined;
      if (!cursor) {
        return;
      }
    }
  };
  const worker = async () => {
    for (let scope = queue.shift(); scope; scope = queue.shift()) {
      try {
        await readScope(scope);
      } catch (error) {
        if (signal?.aborted) {
          throw error;
        }
        failed = true;
      }
    }
  };
  await Promise.all(Array.from({ length: Math.min(READ_AT_ONCE, queue.length) }, worker));
  const unread = wanted.reduce(
    (total, { scopeId, ids }) =>
      total + ids.filter((id) => !codePoints.has(codePointKey(scopeId, id))).length,
    0
  );
  return { codePoints, unread, failed };
}

/**
 * The code point of each listed observation. It waits until the list stops reading (every page in,
 * or a later page failed), then reads again only when an observation appears or leaves (previews
 * refresh every 15 seconds), keeping the code points it has while it does. A key that is missing
 * has not been read; null means the definition names no module and function.
 */
export function useObservationDefinitions(
  { cacheId, api }: Pick<ObservationSource, 'cacheId' | 'api'>,
  rows: readonly ObservationListRow[],
  listReady: boolean
) {
  const wanted = useMemo(() => (listReady ? wantedByScope(rows) : []), [rows, listReady]);
  const fingerprint = useMemo(() => wantedFingerprint(wanted), [wanted]);
  const query = useQuery({
    // The fingerprint stands for `wanted`, which would make the key as long as the list.
    queryKey: ['/observations/scopes/observations', 'code points', fingerprint, cacheId],
    queryFn: ({ signal }) => readCodePoints(api.observations, wanted, signal),
    enabled: Boolean(cacheId) && wanted.length > 0,
    // While an observation that appeared is read, the code points already read stay; never
    // results from a different cache.
    placeholderData: (previous, previousQuery) =>
      previousQuery?.queryKey[3] === cacheId ? previous : undefined,
    // A read that failed part way is read again the next time the list opens.
    staleTime: ({ state }) => (state.data?.failed ? 0 : 60_000),
    retry: false,
  });
  const fresh = query.isError || (query.isSuccess && !query.isPlaceholderData);
  return {
    codePoints: query.data?.codePoints ?? NO_CODE_POINTS,
    /** Every wanted definition has been read, or the read has stopped. */
    settled: listReady && (wanted.length === 0 || fresh),
    unread: fresh ? (query.data?.unread ?? 0) : 0,
    failed: query.isError || (fresh && Boolean(query.data?.failed)),
    retrying: query.isFetching,
    retry: () => {
      void query.refetch();
    },
  };
}
