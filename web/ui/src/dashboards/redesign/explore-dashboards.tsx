import type { ExploreDashboards } from '../../explore/source';
import { AddToDashboardDialog } from './AddToDashboard';
import { type DashboardTarget, suggestedTitle, toDashboardQuery } from './editor-explore';
import { UpdatePanel } from './ExploreDashboardActions';

/**
 * Explore's dashboard actions on a chart: Add to dashboard, into the dashboard (section or panel)
 * Explore was opened from when there is one, and Update panel when it was opened from a panel.
 */
export function exploreDashboards(target: DashboardTarget | null): ExploreDashboards {
  const panel = target?.panel;
  return {
    check: (ran) => {
      const query = toDashboardQuery(ran);
      return query.ok ? { ok: true } : { ok: false, reason: query.reason };
    },
    AddToDashboard: function AddToDashboard({ ran, title, open, onOpenChange }) {
      const query = toDashboardQuery(ran);
      if (!query.ok) {
        return null;
      }
      return (
        <AddToDashboardDialog
          open={open}
          onOpenChange={onOpenChange}
          panel={{
            query: { ...query.query, result: query.result },
            title: title ?? suggestedTitle(query.query),
            ...(query.note ? { note: query.note } : {}),
          }}
          target={target ?? undefined}
        />
      );
    },
    ...(target && panel
      ? {
          UpdatePanel: function UpdateExplorePanel({ ran, onOutcome }) {
            return <UpdatePanel ran={ran} target={target} panel={panel} onOutcome={onOutcome} />;
          },
        }
      : {}),
  };
}
