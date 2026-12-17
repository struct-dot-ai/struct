import { useLayoutEffect, useRef, useState } from 'react';
import { errorStatus, isCanceled as isCancel } from '../source';
import { toast } from 'sonner';
import type { DashboardV1 } from '../dashboard-v1';
import {
  type DashboardActionRequest,
  changeDashboardVisibility,
  dashboardShareUrl,
  removeDashboard,
} from './dashboard-actions';
import type { DashboardDetail } from '../models';
import type { DashboardSummary } from '../models';

export type DashboardActionsProps = {
  dashboard: DashboardSummary;
  document: Pick<DashboardV1, 'time' | 'variables'>;
  search: URLSearchParams;
  userId: string | null | undefined;
  isWorkspaceAdmin: boolean;
  request: DashboardActionRequest;
  onVisibilityChange: (detail: DashboardDetail) => void;
  onDelete: (dashboard: DashboardSummary) => void;
  readOnly?: boolean;
  /** More of the view Copy link carries (the open tab). */
  linkParams?: Record<string, string>;
};

const changed = 'This dashboard changed. Reload it before trying again.';

function sameRead(first: DashboardSummary, second: DashboardSummary) {
  return (
    first.id === second.id &&
    first.latestVersion === second.latestVersion &&
    first.updatedAt === second.updatedAt
  );
}

/**
 * Share, Copy link, access and Delete: their eligibility, their writes and what a refused or stale
 * write leaves behind. The dashboard's three-dots menu (`redesign/ViewerMenu.tsx`) draws them.
 */
export function useDashboardActions({
  dashboard,
  document,
  search,
  userId,
  isWorkspaceAdmin,
  request,
  onVisibilityChange,
  onDelete,
  linkParams,
}: Omit<DashboardActionsProps, 'readOnly'>) {
  const active = useRef<AbortController | null>(null);
  const [busy, setBusy] = useState(false);
  const [blockedRead, setBlockedRead] = useState<{ snapshot: DashboardSummary; message: string }>();
  const [deleted, setDeleted] = useState(false);
  const [shareOpen, setShareOpen] = useState(false);
  const [deleteTarget, setDeleteTarget] = useState<DashboardSummary | null>(null);
  const [deleteError, setDeleteError] = useState<string>();
  const owner = Boolean(userId) && dashboard.owner?.actor.userId === userId;
  const canDelete =
    owner || (Boolean(userId) && isWorkspaceAdmin && dashboard.visibility === 'team');
  const blocked =
    blockedRead && sameRead(blockedRead.snapshot, dashboard) ? blockedRead.message : undefined;
  const deleteOpen = canDelete && deleteTarget !== null;
  const deleteChanged = deleteTarget !== null && !sameRead(deleteTarget, dashboard);
  const confirmationError = deleteChanged
    ? 'This dashboard changed. Cancel and open the dialog again to review the latest dashboard.'
    : (blocked ?? deleteError);
  const writesDisabled = busy || blocked !== undefined || deleted;

  useLayoutEffect(() => () => active.current?.abort(), []);

  async function mutate<T>(
    action: 'change access to' | 'delete',
    snapshot: DashboardSummary,
    send: (signal: AbortSignal) => Promise<T>
  ) {
    if (writesDisabled || active.current) {
      return;
    }
    const controller = new AbortController();
    active.current = controller;
    setBusy(true);
    try {
      const result = await send(controller.signal);
      if (!controller.signal.aborted) {
        return result;
      }
    } catch (error) {
      if (controller.signal.aborted || isCancel(error)) {
        return;
      }
      const status = errorStatus(error);
      const unconfirmed = status === undefined || status >= 500;
      const unavailable = status === 401 || status === 403 || status === 404;
      let message = `Could not ${action} this dashboard. Try again.`;
      if (status === 409) {
        message = changed;
      } else if (unconfirmed) {
        const outcome = action === 'delete' ? 'deletion' : 'access change';
        message = `Could not confirm the ${outcome}. Reload this dashboard before trying again.`;
      } else if (unavailable) {
        message = `Could not ${action} this dashboard. Reload it to check your access.`;
      }
      if (status === 409 || unconfirmed || unavailable) {
        setBlockedRead({ snapshot, message });
      } else if (action === 'delete') {
        setDeleteError(message);
      }
      if (action !== 'delete') {
        toast.error(message);
      }
    } finally {
      active.current = null;
      if (!controller.signal.aborted) {
        setBusy(false);
      }
    }
  }

  async function copyLink() {
    try {
      await navigator.clipboard.writeText(
        dashboardShareUrl(dashboard.link, document, search, linkParams)
      );
      setShareOpen(false);
      toast.success('Link copied.');
    } catch {
      toast.error('Could not copy the link.');
    }
  }

  async function changeVisibility(value: string) {
    if (!owner || (value !== 'team' && value !== 'private') || value === dashboard.visibility) {
      return;
    }
    const detail = await mutate('change access to', dashboard, (signal) =>
      changeDashboardVisibility(request, signal, dashboard, value)
    );
    if (detail) {
      onVisibilityChange(detail);
      toast.success(
        detail.dashboard.visibility === 'team'
          ? 'Dashboard shared with the team.'
          : 'Dashboard is private.'
      );
    }
  }

  async function confirmDelete() {
    if (!canDelete || !deleteTarget || deleteChanged || writesDisabled || active.current) {
      return;
    }
    setDeleteError(undefined);
    const result = await mutate('delete', deleteTarget, (signal) =>
      removeDashboard(request, signal, deleteTarget)
    );
    if (result) {
      setDeleted(true);
      setDeleteTarget(null);
      toast.success('Dashboard deleted.');
      onDelete(result);
    }
  }

  return {
    active,
    busy,
    deleted,
    shareOpen,
    setShareOpen,
    owner,
    canDelete,
    blocked,
    deleteOpen,
    deleteChanged,
    confirmationError,
    writesDisabled,
    setDeleteTarget,
    setDeleteError,
    copyLink,
    changeVisibility,
    confirmDelete,
  };
}
