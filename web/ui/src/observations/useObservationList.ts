import { useEffect, useMemo } from 'react';
import type { ObservationSource } from './source';
import { useInfiniteQuery } from '@tanstack/react-query';

/** The most rows the list returns in one request. */
export const LIST_PAGE_SIZE = 200;
/** The list reads at most this many observations (ten requests); past it an info mark says so. */
export const LIST_LIMIT = 2000;
/** Previews change as they count matches and end, so their list reads again this often. */
const PREVIEW_REFRESH_MS = 15_000;

/**
 * Every observation in the catalog (or every preview), read through the list a page
 * of 200 after another until the list ends or reaches `LIST_LIMIT`. Search, the Services pane,
 * the code point tree and the state dots each count what the others leave, so the page filters
 * and counts the whole list here rather than asking the server per filter. Rows show as soon as
 * the first page arrives.
 */
export function useObservationList(
  { cacheId, api }: Pick<ObservationSource, 'cacheId' | 'api'>,
  { previews }: { previews: boolean }
) {
  const params = { previews: previews ? 'only' : 'exclude', limit: LIST_PAGE_SIZE } as const;
  const query = useInfiniteQuery({
    queryKey: [...api.listKey(params), 'every page', cacheId],
    queryFn: ({ pageParam, signal }) => api.list({ ...params, cursor: pageParam }, signal),
    initialPageParam: null as string | null,
    getNextPageParam: (last, pages) =>
      pages.reduce((total, page) => total + page.rows.length, 0) < LIST_LIMIT
        ? (last.nextCursor ?? undefined)
        : undefined,
    enabled: Boolean(cacheId),
    retry: false,
    refetchInterval: ({ state }) =>
      previews && state.data?.pages.some((page) => page.rows.length > 0)
        ? PREVIEW_REFRESH_MS
        : false,
    refetchOnWindowFocus: previews ? 'always' : false,
  });
  const { data, hasNextPage, isFetching, isFetchNextPageError, fetchNextPage, refetch } = query;

  // Each page that arrives asks for the next. The page count is a dependency because a page that
  // arrives before a render shows the fetch leaves every other dependency as it was.
  const pageCount = data?.pages.length ?? 0;
  useEffect(() => {
    if (hasNextPage && !isFetching && !isFetchNextPageError) {
      void fetchNextPage({ cancelRefetch: false });
    }
  }, [hasNextPage, isFetching, isFetchNextPageError, fetchNextPage, pageCount]);

  const rows = useMemo(() => data?.pages.flatMap((page) => page.rows) ?? [], [data]);
  const lastCursor = data?.pages[data.pages.length - 1]?.nextCursor;
  return {
    rows,
    /** No page has arrived yet. */
    loading: query.isPending,
    error: query.isError ? query.error : null,
    /** Every page is in: the counts are final. */
    complete: query.isSuccess && !hasNextPage,
    /** The list stopped at `LIST_LIMIT` with more left on the server. */
    capped: query.isSuccess && !hasNextPage && Boolean(lastCursor),
    retrying: isFetching,
    retry: () => {
      void (isFetchNextPageError ? fetchNextPage() : refetch());
    },
  };
}
