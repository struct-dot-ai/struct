import type { InfiniteData, UseInfiniteQueryResult } from '@tanstack/react-query';
import type { ReactNode } from 'react';
import { cn } from '../cn';
import { focusRing } from '../redesign/classes';
import { PageHeader } from '../redesign/PageHeader';
import { Pager } from '../redesign/Pager';
import { EmptyState, ErrorState, LoadingState } from '../redesign/states';
import { usePagedRows } from '../redesign/usePagedRows';
import { TextButton } from '../services/parts';
import { DashboardsTable } from './DashboardsTable';
import type { DashboardRowSource } from './format';

export const DASHBOARD_PAGE_SIZE = 25;

export const dashboardListOptions = {
  initialPageParam: null as string | null,
  getNextPageParam: (page: { nextCursor?: string | null }) => page.nextCursor ?? undefined,
  gcTime: 0,
  staleTime: 0,
};

type Props<T extends DashboardRowSource> = {
  list: UseInfiniteQueryResult<InfiniteData<{ dashboards: T[] }>>;
  userId: string;
  pagination: 'more' | { resetKey: string };
  controls?: ReactNode;
  searching?: boolean;
  clearFilters?: () => void;
  unavailable?: ReactNode;
  errorDetail?: string;
  linkFor?: (dashboard: T) => string;
  actionsFor?: (dashboard: T) => ReactNode;
};

export function DashboardsList<T extends DashboardRowSource>({
  list,
  userId,
  pagination,
  controls,
  searching,
  clearFilters,
  unavailable,
  errorDetail,
  linkFor,
  actionsFor,
}: Props<T>) {
  const loading = searching || list.isPending;
  const rows =
    loading || list.isRefetchError
      ? []
      : (list.data?.pages.flatMap((page) => page.dashboards ?? []) ?? []);
  const loadMore = () => void list.fetchNextPage({ cancelRefetch: false });
  const paged = usePagedRows({
    rows,
    pageSize: DASHBOARD_PAGE_SIZE,
    hasMore: list.hasNextPage,
    loadMore,
    loadingMore: list.isFetchingNextPage,
    resetKey: pagination === 'more' ? undefined : pagination.resetKey,
  });

  let body;
  if (loading) {
    body = <LoadingState rows={5} label="Loading dashboards" />;
  } else if (unavailable) {
    body = unavailable;
  } else if (list.isError && rows.length === 0) {
    body = (
      <ErrorState
        error={list.error}
        size="pane"
        title="Could not load dashboards"
        detail={errorDetail}
        onRetry={() => void list.refetch()}
        retrying={list.isFetching}
      />
    );
  } else if (rows.length === 0) {
    body = clearFilters ? (
      <EmptyState
        size="pane"
        title="No dashboards match"
        action={
          <button
            type="button"
            className={cn(
              'text-ink cursor-pointer rounded-[4px] border-0 bg-transparent p-0 text-[12px] underline',
              focusRing
            )}
            onClick={clearFilters}
          >
            Clear search and filters
          </button>
        }
      />
    ) : (
      <EmptyState size="pane" title="No dashboards" />
    );
  } else {
    body = (
      <>
        <DashboardsTable
          dashboards={pagination === 'more' ? rows : paged.rows}
          userId={userId}
          linkFor={linkFor}
          actionsFor={actionsFor}
        />
        {list.isFetchNextPageError ? (
          <ErrorState
            error
            size="panel"
            title="Could not load the next page"
            detail={errorDetail}
            onRetry={loadMore}
            retrying={list.isFetchingNextPage}
            className="border-hair border-t"
          />
        ) : null}
        {pagination !== 'more' ? (
          <Pager {...paged.pager} />
        ) : list.hasNextPage && !list.isFetchNextPageError ? (
          <div className="border-hair border-t px-4 py-3">
            <TextButton onClick={loadMore}>
              {list.isFetchingNextPage ? 'Loading…' : 'Show more'}
            </TextButton>
          </div>
        ) : null}
      </>
    );
  }

  return (
    <div className="flex w-full flex-col">
      <PageHeader title="Dashboards" controls={controls} />
      <section
        aria-busy={loading}
        className="border-edge overflow-hidden rounded-[8px] border text-[12px]"
      >
        {body}
      </section>
    </div>
  );
}
