import { useState } from 'react';
import type { PagerProps } from './Pager';

export type UsePagedRowsOptions<T> = {
  /** Every row loaded so far, in order. */
  rows: readonly T[];
  pageSize: number;
  /** More rows can be loaded (a cursor list's `hasNextPage`). */
  hasMore?: boolean;
  /** Loads the next batch (a cursor list's `fetchNextPage`). */
  loadMore?: () => void;
  /** A batch is loading (a cursor list's `isFetchingNextPage`). */
  loadingMore?: boolean;
  /** When this changes (a new search or filter), paging starts again at the first page. */
  resetKey?: string;
};

export type PagedRows<T> = {
  /** The rows of the page shown. */
  rows: T[];
  /** Spread onto `<Pager />`. */
  pager: PagerProps;
};

/**
 * Pages over a list that loads in batches, for the lists that use "Load more" today. Next loads
 * the following batch when the next page is not loaded yet, and the page moves once it arrives. On a
 * page that is not yet full, Next loads the batch and fills that page in place; another Next moves.
 */
export function usePagedRows<T>({
  rows,
  pageSize,
  hasMore = false,
  loadMore,
  loadingMore = false,
  resetKey = '',
}: UsePagedRowsOptions<T>): PagedRows<T> {
  const [requested, setRequested] = useState({ key: resetKey, page: 0 });
  // A new key starts at page 1, and stays reset: going back to an earlier key does not bring back
  // the page it was on.
  if (requested.key !== resetKey) {
    setRequested({ key: resetKey, page: 0 });
  }
  const requestedPage = requested.key === resetKey ? requested.page : 0;
  const loadedPages = Math.ceil(rows.length / pageSize);
  // Show the page asked for once its first row is here; until then, the last page loaded.
  const page = Math.max(0, Math.min(requestedPage, loadedPages - 1));
  const start = page * pageSize;
  const pageRows = rows.slice(start, start + pageSize);
  const nextIsLoaded = rows.length > start + pageSize;

  const goTo = (next: number) => setRequested({ key: resetKey, page: next });

  return {
    rows: pageRows,
    pager: {
      from: start + 1,
      to: start + pageRows.length,
      total: hasMore ? undefined : rows.length,
      hasPrevious: page > 0,
      hasNext: nextIsLoaded || hasMore,
      loading: loadingMore && !nextIsLoaded,
      onPrevious: () => goTo(Math.max(0, page - 1)),
      onNext: () => {
        if (!nextIsLoaded && hasMore && !loadingMore) {
          loadMore?.();
        }
        // A page not yet full fills in place as the next batch arrives, so no rows are skipped.
        goTo(pageRows.length < pageSize && hasMore ? page : page + 1);
      },
    },
  };
}
