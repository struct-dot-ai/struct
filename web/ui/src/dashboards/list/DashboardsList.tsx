import { getGetDashboardHomeQueryKey, getListDashboardsQueryKey } from '../keys';
import { useRef, useState } from 'react';
import { useInfiniteQuery, useQuery, useQueryClient } from '@tanstack/react-query';
import { type DashboardScope, errorStatus, isCanceled as isCancel, useDashboards } from '../source';
import { useNavigate, useSearchParams } from 'react-router-dom';
import { toast } from 'sonner';
import { DashboardsTable } from '../DashboardsTable';
import { focusRing } from '../../redesign/classes';
import { PageHeader } from '../../redesign/PageHeader';
import { Pager } from '../../redesign/Pager';
import { EmptyState, ErrorState, LoadingState } from '../../redesign/states';
import { usePagedRows } from '../../redesign/usePagedRows';
import {
  AlertDialog,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from '../../redesign/alert-dialog';
import { Button } from '../../redesign/button';
import { useDebounce } from '../../redesign/useDebounce';
import { RouteBuilder } from '../routes';
import { cn } from '../../cn';
import { changeDashboardVisibility, removeDashboard } from '../actions/dashboard-actions';
import { DashboardFilterMenu, type FilterOption } from './DashboardFilterMenu';
import { DashboardRowMenu } from './DashboardRowMenu';
import {
  DASHBOARD_PAGE_SIZE,
  type DashboardListFilters,
  dashboardFoldersQueryKey,
  dashboardHomeQueryKey,
  dashboardListQueryKey,
  listDashboardsPage,
} from './dashboards-api';
import type { DashboardSummary } from '../models';

const ALL = 'all';
const NO_FOLDER = 'none';
const FOLDER_PREFIX = 'folder:';
const ACCESS_OPTIONS: FilterOption[] = [
  { value: ALL, label: 'All' },
  { value: 'team', label: 'Team' },
  { value: 'private', label: 'Private' },
];
const MAX_SEARCH_LENGTH = 200;

type Props = { scope: DashboardScope; userId: string };

function HomeMark() {
  return (
    <svg
      viewBox="0 0 16 16"
      role="img"
      aria-label="Workspace home"
      className="text-ink-muted block size-3 flex-none"
    >
      <title>Workspace home</title>
      <path
        d="M2.5 7.5 L8 2.5 L13.5 7.5 M4 6.5 V13 H12 V6.5"
        fill="none"
        stroke="currentColor"
        strokeWidth="1.4"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

/** The Dashboards list: search, Folder and Access, paged rows with a menu each. */
export function DashboardsList({ scope, userId }: Props) {
  const { read, isWorkspaceAdmin: isAdmin } = useDashboards();
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const [searchParams, setSearchParams] = useSearchParams();
  const search = searchParams.get('q') ?? '';
  const debouncedSearch = useDebounce(search);
  const searching = debouncedSearch !== search;
  const folderParam = searchParams.get('folder') || undefined;
  const folder = searchParams.get('noFolder') === '1' ? null : folderParam;
  const accessParam = searchParams.get('access');
  const access = accessParam === 'team' || accessParam === 'private' ? accessParam : undefined;
  const filters: DashboardListFilters = { q: debouncedSearch, folder, access };
  const filtered = search !== '' || folder !== undefined || access !== undefined;
  const [busyId, setBusyId] = useState<string>();
  const [deleteTarget, setDeleteTarget] = useState<DashboardSummary | null>(null);
  const [deleteError, setDeleteError] = useState<string>();
  const deleting = useRef(false);

  const list = useInfiniteQuery({
    queryKey: dashboardListQueryKey(filters, scope.orgId, userId),
    queryFn: ({ pageParam, signal }) =>
      read(signal, (options, api) => listDashboardsPage(filters, pageParam, options, api)),
    initialPageParam: null as string | null,
    getNextPageParam: (page) => page.nextCursor ?? undefined,
    enabled: !searching,
    gcTime: 0,
    staleTime: 0,
    retry: false,
  });
  const home = useQuery({
    queryKey: dashboardHomeQueryKey(scope),
    queryFn: ({ signal }) => read(signal, (options, api) => api.getDashboardHome(options)),
    retry: false,
  });
  const folders = useQuery({
    queryKey: dashboardFoldersQueryKey(scope, userId),
    queryFn: ({ signal }) => read(signal, (options, api) => api.listDashboardFolders(options)),
    retry: false,
  });

  const loading = searching || list.isPending;
  const rows = loading ? [] : (list.data?.pages.flatMap((page) => page.dashboards) ?? []);
  const paged = usePagedRows({
    rows,
    pageSize: DASHBOARD_PAGE_SIZE,
    hasMore: list.hasNextPage,
    loadMore: () => void list.fetchNextPage({ cancelRefetch: false }),
    loadingMore: list.isFetchingNextPage,
    resetKey: JSON.stringify([filters.q, filters.folder ?? '', filters.folder === null, access]),
  });
  const homeId = home.data?.dashboard?.id;

  function setFilters(changes: Record<string, string | undefined>, replace = false) {
    setSearchParams(
      (previous) => {
        const next = new URLSearchParams(previous);
        for (const [key, value] of Object.entries(changes)) {
          if (value) {
            next.set(key, value);
          } else {
            next.delete(key);
          }
        }
        return next;
      },
      { replace }
    );
  }

  function refreshAfterChange() {
    void queryClient.invalidateQueries({ queryKey: getListDashboardsQueryKey() });
    void queryClient.invalidateQueries({ queryKey: getGetDashboardHomeQueryKey() });
    void queryClient.invalidateQueries({ queryKey: dashboardFoldersQueryKey(scope, userId) });
  }

  async function run<T>(dashboard: DashboardSummary, send: () => Promise<T>) {
    if (busyId) {
      return undefined;
    }
    setBusyId(dashboard.id);
    try {
      return await send();
    } finally {
      setBusyId(undefined);
    }
  }

  async function setHome(dashboard: DashboardSummary) {
    try {
      const result = await run(dashboard, async () => {
        return read(new AbortController().signal, (options, api) =>
          api.setDashboardHome({ dashboardId: dashboard.id }, options)
        );
      });
      if (result) {
        queryClient.setQueryData(dashboardHomeQueryKey(scope), result);
        toast.success(`${dashboard.title} is the workspace home.`);
        refreshAfterChange();
      }
    } catch (error) {
      if (isCancel(error)) {
        return;
      }
      const status = errorStatus(error);
      let message = 'Could not set the workspace home. Try again.';
      if (status === 403) {
        message = 'Only workspace admins can set the workspace home.';
      } else if (status === 404 || status === 422) {
        message = 'This dashboard cannot be the workspace home. Reload the list.';
      }
      toast.error(message);
      refreshAfterChange();
    }
  }

  async function share(dashboard: DashboardSummary, visibility: DashboardSummary['visibility']) {
    try {
      const result = await run(dashboard, () =>
        changeDashboardVisibility(read, new AbortController().signal, dashboard, visibility)
      );
      if (result) {
        toast.success(
          result.dashboard.visibility === 'team'
            ? 'Dashboard shared with the team.'
            : 'Dashboard is private.'
        );
        refreshAfterChange();
      }
    } catch (error) {
      if (isCancel(error)) {
        return;
      }
      toast.error(
        errorStatus(error) === 409
          ? 'This dashboard changed. Try again.'
          : 'Could not change access to this dashboard. Try again.'
      );
      refreshAfterChange();
    }
  }

  async function copyLink(dashboard: DashboardSummary) {
    try {
      await navigator.clipboard.writeText(dashboard.link);
      toast.success('Link copied.');
    } catch {
      toast.error('Could not copy the link.');
    }
  }

  async function confirmDelete() {
    const target = deleteTarget;
    if (!target || deleting.current) {
      return;
    }
    deleting.current = true;
    setDeleteError(undefined);
    try {
      const result = await run(target, () =>
        removeDashboard(read, new AbortController().signal, target)
      );
      if (result) {
        setDeleteTarget(null);
        toast.success('Dashboard deleted.');
        refreshAfterChange();
      }
    } catch (error) {
      if (!isCancel(error)) {
        setDeleteError(
          errorStatus(error) === 409
            ? 'This dashboard changed. Cancel and reload the list before deleting it.'
            : 'Could not delete this dashboard. Try again.'
        );
      }
    } finally {
      deleting.current = false;
    }
  }

  const openDashboard = (dashboard: DashboardSummary) =>
    void navigate(RouteBuilder.DASHBOARD_DETAIL(dashboard.id));

  const folderNames = folders.data?.folders.map((entry) => entry.name) ?? [];
  if (folderParam && !folderNames.includes(folderParam)) {
    folderNames.push(folderParam);
  }
  const folderOptions: FilterOption[] = [
    { value: ALL, label: 'All' },
    ...folderNames.map((name) => ({ value: `${FOLDER_PREFIX}${name}`, label: name })),
    { value: NO_FOLDER, label: 'No folder' },
  ];
  let folderValue = ALL;
  if (folder === null) {
    folderValue = NO_FOLDER;
  } else if (folder !== undefined) {
    folderValue = `${FOLDER_PREFIX}${folder}`;
  }

  const controls = (
    <>
      <input
        type="search"
        aria-label="Search dashboards"
        value={search}
        onChange={({ target: { value } }) =>
          setFilters({ q: Array.from(value).slice(0, MAX_SEARCH_LENGTH).join('') }, true)
        }
        className={cn(
          'border-edge text-ink h-8 w-[220px] max-w-full rounded-[6px] border bg-transparent px-2.5 text-[16px] md:text-[11px] [&::-webkit-search-cancel-button]:hidden',
          focusRing
        )}
      />
      <DashboardFilterMenu
        label="Folder"
        value={folderValue}
        options={folderOptions}
        onChange={(value) => {
          if (value === NO_FOLDER) {
            setFilters({ folder: undefined, noFolder: '1' });
          } else {
            setFilters({
              folder: value.startsWith(FOLDER_PREFIX) ? value.slice(FOLDER_PREFIX.length) : '',
              noFolder: undefined,
            });
          }
        }}
      />
      <DashboardFilterMenu
        label="Access"
        value={access ?? ALL}
        options={ACCESS_OPTIONS}
        onChange={(value) => setFilters({ access: value === ALL ? undefined : value })}
      />
    </>
  );

  let body;
  if (loading) {
    body = <LoadingState rows={5} label="Loading dashboards" />;
  } else if (list.isError && rows.length === 0) {
    body = (
      <ErrorState
        error={list.error}
        size="pane"
        title="Could not load dashboards"
        onRetry={() => void list.refetch()}
        retrying={list.isFetching}
      />
    );
  } else if (rows.length === 0) {
    body = filtered ? (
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
            onClick={() =>
              setFilters({
                q: undefined,
                folder: undefined,
                noFolder: undefined,
                access: undefined,
              })
            }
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
          dashboards={paged.rows}
          userId={userId}
          linkFor={(dashboard) => RouteBuilder.DASHBOARD_DETAIL(dashboard.id)}
          actionsFor={(dashboard) => {
            const isHome = home.isSuccess ? dashboard.id === homeId : undefined;
            return (
              <>
                {isHome ? <HomeMark /> : null}
                <DashboardRowMenu
                  dashboard={dashboard}
                  userId={userId}
                  isAdmin={isAdmin}
                  isHome={isHome}
                  busy={busyId !== undefined}
                  onOpen={openDashboard}
                  onCopyLink={(target) => void copyLink(target)}
                  onShare={(target, visibility) => void share(target, visibility)}
                  onSetHome={(target) => void setHome(target)}
                  onDelete={(target) => {
                    setDeleteError(undefined);
                    setDeleteTarget(target);
                  }}
                />
              </>
            );
          }}
        />
        {list.isFetchNextPageError ? (
          <ErrorState
            error
            size="panel"
            title="Could not load the next page"
            onRetry={() => void list.fetchNextPage({ cancelRefetch: false })}
            retrying={list.isFetchingNextPage}
            className="border-hair border-t"
          />
        ) : null}
        <Pager {...paged.pager} />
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
      <AlertDialog
        open={deleteTarget !== null}
        onOpenChange={(open) => {
          if (!open && !deleting.current) {
            setDeleteTarget(null);
          }
        }}
      >
        <AlertDialogContent className="sm:max-w-md">
          <AlertDialogHeader>
            <AlertDialogTitle>Delete {deleteTarget?.title}?</AlertDialogTitle>
            <AlertDialogDescription>
              You can restore it for 30 days with the CLI.
            </AlertDialogDescription>
          </AlertDialogHeader>
          {deleteError !== undefined && (
            <p role="alert" className="text-destructive text-sm">
              {deleteError}
            </p>
          )}
          <AlertDialogFooter>
            <AlertDialogCancel disabled={busyId !== undefined}>Cancel</AlertDialogCancel>
            <Button
              variant="destructive"
              disabled={busyId !== undefined}
              onClick={() => void confirmDelete()}
            >
              {busyId !== undefined && deleteTarget?.id === busyId ? 'Deleting…' : 'Delete'}
            </Button>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </div>
  );
}
