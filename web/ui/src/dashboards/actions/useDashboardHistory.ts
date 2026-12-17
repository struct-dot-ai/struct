import { useLayoutEffect, useRef, useState } from 'react';
import { skipToken, useInfiniteQuery, useQuery } from '@tanstack/react-query';
import { CanceledError, errorStatus, isCanceled as isCancel } from '../source';
import { toast } from 'sonner';
import type { DashboardScope } from '../source';
import { parseDashboard } from '../dashboard-view-state';
import type { DashboardActionRequest } from './dashboard-actions';
import type { DashboardSummary } from '../models';

type Props = {
  scope: DashboardScope;
  openId: string;
  summary: DashboardSummary | undefined;
  request: DashboardActionRequest;
  refreshLatest: () => Promise<boolean>;
  onRestore: () => void;
  canRestore: boolean;
};

export function useDashboardHistory({
  scope,
  openId,
  summary,
  request,
  refreshLatest,
  onRestore,
  canRestore,
}: Props) {
  const [open, setOpen] = useState(false);
  const [selection, setSelection] = useState<{ version: number; search: URLSearchParams }>();
  const [pending, setPending] = useState(false);
  const [returning, setReturning] = useState(false);
  const [blocked, setBlocked] = useState(false);
  const [error, setError] = useState<string>();
  const active = useRef<AbortController | null>(null);
  const id = summary?.id;
  const target = id === undefined ? undefined : encodeURIComponent(id);
  const key = ['dashboard-history', scope, id, openId, open] as const;

  const history = useInfiniteQuery({
    queryKey: key,
    queryFn:
      open && target !== undefined
        ? ({ pageParam, signal }) =>
            request(signal, (options, api) =>
              api.listDashboardVersions(target, { before: pageParam, limit: 25 }, options)
            )
        : skipToken,
    initialPageParam: undefined as number | undefined,
    getNextPageParam: (page) => page.nextBefore ?? undefined,
    gcTime: 0,
    retry: false,
    refetchOnWindowFocus: 'always',
    refetchOnReconnect: false,
  });
  const version = selection?.version;
  const preview = useQuery({
    queryKey: [...key, 'preview', version],
    queryFn:
      open && target !== undefined && version !== undefined
        ? async ({ signal }) => {
            const result = await request(signal, (options, api) =>
              api.getDashboard(target, { version }, options)
            );
            if (result.dashboard.id !== id || result.version.version !== version) {
              throw new Error('Unexpected dashboard version');
            }
            return parseDashboard(result.documentText);
          }
        : skipToken,
    gcTime: 0,
    retry: false,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
  });

  useLayoutEffect(() => () => active.current?.abort(), []);

  function changeSearch(update: (params: URLSearchParams) => URLSearchParams) {
    setSelection((current) => current && { ...current, search: update(current.search) });
  }

  function view(version: number) {
    if (!active.current && version !== selection?.version) {
      setSelection({ version, search: new URLSearchParams() });
    }
  }

  async function changeOpen(next: boolean) {
    if (active.current || returning) {
      return;
    }
    setOpen(next);
    if (!next && selection) {
      setReturning(true);
      setSelection(undefined);
      await refreshLatest();
      setReturning(false);
    }
  }

  async function restore(version: number) {
    if (!summary || target === undefined || !canRestore || blocked || active.current) {
      return;
    }
    const reviewed = summary.latestVersion;
    if (version >= reviewed) {
      return;
    }
    const controller = new AbortController();
    const pathname = window.location.pathname;
    const isCurrent = () => !controller.signal.aborted && window.location.pathname === pathname;
    active.current = controller;
    setPending(true);
    setError(undefined);
    try {
      const result = await request(controller.signal, (options, api) => {
        if (!isCurrent()) {
          throw new CanceledError();
        }
        return api.restoreDashboardVersion(target, version, { expectedVersion: reviewed }, options);
      });
      if (!isCurrent()) {
        return;
      }
      const saved = result.dashboard;
      if (!saved || saved.dashboard.id !== id || result.dryRun) {
        setBlocked(true);
        setError('Could not confirm the restore. Reload this dashboard before trying again.');
        return;
      }
      if (result.changed) {
        toast.success(`Restored as v${saved.version.version}.`);
        onRestore();
      } else {
        toast.info('The latest version already matches this version.');
      }
      await Promise.all([refreshLatest(), result.changed && history.refetch()]);
      if (isCurrent()) {
        setSelection(undefined);
        setOpen(false);
      }
    } catch (cause) {
      if (!isCurrent() || isCancel(cause)) {
        return;
      }
      const status = errorStatus(cause);
      if (status === 422) {
        setError('This version no longer passes the save checks. Nothing was restored.');
      } else {
        setBlocked(true);
        let message = 'Could not confirm the restore. Reload this dashboard before trying again.';
        if (status === 409) {
          message = 'This dashboard changed. Reload it before restoring a version.';
          void history.refetch();
        } else if (status === 401 || status === 403 || status === 404) {
          message = 'Could not restore this version. Reload this dashboard to check your access.';
        }
        setError(message);
      }
    } finally {
      active.current = null;
      if (!controller.signal.aborted) {
        setPending(false);
      }
    }
  }

  async function reload() {
    const [fresh, versions] = await Promise.all([refreshLatest(), history.refetch()]);
    if (fresh && versions.isSuccess) {
      setBlocked(false);
      setError(undefined);
    }
  }

  return {
    open,
    changeOpen,
    selection,
    changeSearch,
    view,
    history,
    preview,
    pending,
    returning,
    blocked,
    error,
    restore,
    reload,
    canRestore,
  };
}

/**
 * The latest version History knows, whether it is newer than the one the page read, why Restore is
 * disabled, and what the button for older versions says, for the History pane
 * (`redesign/ViewerHistory.tsx`).
 */
export function historyNotes(
  { history, pending, blocked }: ReturnType<typeof useDashboardHistory>,
  latestVersion: number
) {
  const latest = Math.max(latestVersion, history.data?.pages[0]?.versions[0]?.version ?? 0);
  const newer = latest > latestVersion;
  let restoreReason: string | undefined;
  if (pending) {
    restoreReason = 'Restoring a version…';
  } else if (blocked) {
    restoreReason = 'Reload this dashboard before restoring a version.';
  } else if (newer) {
    restoreReason = `v${latest} was saved after this page loaded. Reload this dashboard before restoring a version.`;
  }
  let moreLabel = 'Load older versions';
  if (history.isFetchingNextPage) {
    moreLabel = 'Loading versions…';
  } else if (history.isFetchNextPageError) {
    moreLabel = 'Retry older versions';
  }
  return { latest, newer, restoreReason, moreLabel };
}
