import { useId, useState } from 'react';
import { isCanceled as isCancel, useDashboards } from '../source';
import { Link, useNavigate } from 'react-router-dom';
import { toast } from 'sonner';
import { outlinedButton } from '../../redesign/classes';
import type { ExploreDocument } from '../../telemetry/explore-document';
import { RouteBuilder } from '../routes';
import { AddToDashboardDialog } from './AddToDashboard';
import { documentText, readEditable } from './editor-document';
import {
  type DashboardTarget,
  replacePanelQuery,
  suggestedTitle,
  toDashboardQuery,
} from './editor-explore';
import { saveFailure, useRefreshDashboard } from './useArrange';

const quietLink =
  'text-ink-mid hover:text-ink inline-flex h-8 items-center px-2 text-[11px] underline-offset-2 hover:underline';

/** "Back to the dashboard": the dashboard Explore was opened from. */
function BackToDashboard({ target }: { target: DashboardTarget }) {
  return (
    <Link to={RouteBuilder.DASHBOARD_DETAIL(target.dashboardId)} className={quietLink}>
      Back to the dashboard
    </Link>
  );
}

/** What Update panel did: saved a new version, found nothing to change, or failed. */
export type UpdatePanelOutcome = 'saved' | 'unchanged' | 'failed';

/**
 * "Update panel": saves what ran as the query of the panel Explore was opened from. What the
 * dashboard leaves out of the query (Top) is said beside the button, before it is pressed.
 */
export function UpdatePanel({
  ran,
  target,
  panel,
  onOutcome,
}: {
  ran: ExploreDocument | null;
  target: DashboardTarget;
  panel: NonNullable<DashboardTarget['panel']>;
  onOutcome?: (outcome: UpdatePanelOutcome) => void;
}) {
  const noteId = useId();
  const navigate = useNavigate();
  const { read } = useDashboards();
  const refresh = useRefreshDashboard();
  const [busy, setBusy] = useState(false);
  const query = toDashboardQuery(ran);
  const back = RouteBuilder.DASHBOARD_DETAIL(target.dashboardId);

  async function update() {
    if (!query.ok || busy) {
      return;
    }
    const controller = new AbortController();
    setBusy(true);
    try {
      const fresh = await read(controller.signal, (options, api) =>
        api.getDashboard(encodeURIComponent(target.dashboardId), undefined, options)
      );
      const editable = readEditable(fresh.documentText);
      if (!editable.ok) {
        onOutcome?.('failed');
        toast.error(`Can't update the panel: ${editable.reason}.`);
        return;
      }
      const replaced = replacePanelQuery(editable.document, panel.id, panel.query, query.query);
      if (!replaced.ok) {
        onOutcome?.('failed');
        toast.error(replaced.reason);
        return;
      }
      const changed = documentText(replaced.document) !== documentText(editable.document);
      if (changed) {
        await read(controller.signal, (options, api) =>
          api.updateDashboard(
            encodeURIComponent(fresh.dashboard.id),
            {
              document: documentText(replaced.document),
              expectedVersion: fresh.version.version,
              idempotencyKey: crypto.randomUUID(),
            },
            options
          )
        );
        await refresh();
        toast.success('Panel updated.');
      }
      onOutcome?.(changed ? 'saved' : 'unchanged');
      void navigate(back);
    } catch (failure) {
      if (!isCancel(failure)) {
        onOutcome?.('failed');
        const { text, reload } = saveFailure(failure);
        toast.error(reload ? 'The dashboard just changed. Try again.' : text);
      }
    } finally {
      setBusy(false);
    }
  }

  const note = query.ok ? query.note : undefined;
  return (
    <>
      {note ? (
        <span id={noteId} className="text-ink-mid min-w-0 text-[11px]">
          {note}
        </span>
      ) : null}
      <button
        type="button"
        className={outlinedButton}
        disabled={!query.ok || busy}
        title={query.ok ? undefined : query.reason}
        aria-describedby={note ? noteId : undefined}
        onClick={() => void update()}
      >
        {busy ? 'Updating…' : 'Update panel'}
      </button>
    </>
  );
}

/**
 * Explore's dashboard actions, on the query that last ran: "Add to dashboard", or,
 * when Explore was opened from a panel's "Edit in Explore", "Update panel". With `chart`, the
 * open tab carries them on its chart (Metrics' chart menu), and only "Back to the
 * dashboard" stays in the header.
 */
export function ExploreDashboardActions({
  ran,
  target,
  chart = false,
}: {
  ran: ExploreDocument | null;
  target: DashboardTarget | null;
  chart?: boolean;
}) {
  const [open, setOpen] = useState(false);
  const back = target ? <BackToDashboard target={target} /> : null;
  if (chart) {
    return back;
  }
  if (target?.panel) {
    return (
      <>
        {back}
        <UpdatePanel ran={ran} target={target} panel={target.panel} />
      </>
    );
  }
  const query = toDashboardQuery(ran);
  return (
    <>
      {back}
      <button
        type="button"
        className={outlinedButton}
        disabled={!query.ok}
        title={query.ok ? undefined : query.reason}
        onClick={() => setOpen(true)}
      >
        Add to dashboard
      </button>
      {query.ok ? (
        <AddToDashboardDialog
          open={open}
          onOpenChange={setOpen}
          panel={{
            query: { ...query.query, result: query.result },
            title: suggestedTitle(query.query),
            // Top is left out of a grouped Logs or Traces series as of a metrics one: say so.
            ...(query.note ? { note: query.note } : {}),
          }}
          target={target ?? undefined}
        />
      ) : null}
    </>
  );
}
