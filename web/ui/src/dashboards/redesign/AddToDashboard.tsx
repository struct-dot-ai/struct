import { type SubmitEvent, useState } from 'react';
import { useQuery } from '@tanstack/react-query';
import { errorStatus, isCanceled as isCancel, useDashboards } from '../source';
import { Link } from 'react-router-dom';
import { focusRing, outlinedButton } from '../../redesign/classes';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '../../redesign/dialog';
import type { DashboardQueryDoc, PanelType, QueryResultKind } from '../dashboard-v1';
import { RouteBuilder } from '../routes';
import { cn } from '../../cn';
import { documentText, readEditable } from './editor-document';
import { PANEL_KIND_LABELS, PANEL_KINDS, newPanel } from './editor-explore';
import { addPanel, type SectionAt, sectionChoices } from './editor-layout';
import { maySave, saveFailure, useRefreshDashboard } from './useArrange';
import { TAB_PARAM } from './viewer-layout';

/** The panel to add: its query as a dashboard keeps it (no time range) and a name for it. */
export type AddToDashboardPanel = {
  query: DashboardQueryDoc & { result: QueryResultKind };
  title: string;
  /** What the dashboard leaves out of the query, said above the buttons. */
  note?: string;
};

export type AddToDashboardProps = {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  panel: AddToDashboardPanel;
  /** The dashboard (and section) it was opened for, chosen first. */
  target?: { dashboardId: string; at?: SectionAt };
};

const field = cn(
  'border-edge-control text-ink h-8 w-full min-w-0 rounded-[6px] border bg-transparent px-2 text-[16px] disabled:opacity-50 md:text-[12px]',
  focusRing
);
const label = 'text-ink-mid flex flex-col gap-1 text-[11px]';

type Added = { dashboardId: string; title: string; where: string; tab: string | null };

/** One save, kept as sent while its answer is unknown, so trying again sends it unchanged: the
 * server answers a repeated key with the first result, and the panel is added once. */
type Sent = {
  dashboardId: string;
  document: string;
  expectedVersion: number;
  key: string;
  added: Added;
};

/** No answer, or a server error that isn't a refusal: the save may have happened. */
const unanswered = (failure: unknown) => (errorStatus(failure) ?? 500) >= 500;

const UNCONFIRMED = "Couldn't confirm it was added. Add sends it again; it is added once.";

/**
 * "Add to dashboard": picks a dashboard the person may save, a tab and section, a name
 * and a kind, then adds the panel and its query as a new row at the end of that section, saved as
 * a new version through the update route. Self-contained, so any chart can open it with the
 * panel to add.
 */
export function AddToDashboardDialog(props: AddToDashboardProps) {
  return (
    <Dialog open={props.open} onOpenChange={props.onOpenChange}>
      <DialogContent className="sm:max-w-[400px]">
        {props.open ? <AddToDashboardForm {...props} /> : null}
      </DialogContent>
    </Dialog>
  );
}

function AddToDashboardForm({ onOpenChange, panel, target }: AddToDashboardProps) {
  const { userId, read, scope } = useDashboards();
  const refresh = useRefreshDashboard();
  const kinds = PANEL_KINDS[panel.query.result];
  const [kind, setKind] = useState<PanelType>(kinds[0]);
  const [name, setName] = useState(panel.title);
  const [picked, setPicked] = useState<string | null>(target?.dashboardId ?? null);
  const [at, setAt] = useState<SectionAt | null>(target?.at ?? null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [added, setAdded] = useState<Added | null>(null);
  const [unconfirmed, setUnconfirmed] = useState<Sent | null>(null);
  const list = useQuery({
    queryKey: ['add-to-dashboard', scope, userId, 'list'],
    queryFn: ({ signal }) =>
      read(signal, (options, api) => api.listDashboards({ limit: 100 }, options)),
    retry: false,
  });
  const choices = (list.data?.dashboards ?? []).filter((item) => maySave(item, userId));
  const dashboardId =
    choices.find((item) => item.id === picked)?.id ?? choices[0]?.id ?? picked ?? null;
  const chosen = useQuery({
    queryKey: ['add-to-dashboard', scope, userId, 'one', dashboardId],
    queryFn: ({ signal }) =>
      read(signal, (options, api) =>
        api.getDashboard(encodeURIComponent(dashboardId ?? ''), undefined, options)
      ),
    enabled: dashboardId !== null,
    retry: false,
  });
  const editable = chosen.data ? readEditable(chosen.data.documentText) : null;
  const sections = editable?.ok ? sectionChoices(editable.document) : [];
  const section =
    sections.find((item) => item.tab === at?.tab && item.section === at.section) ?? sections[0];
  const refused = editable && !editable.ok ? `Can't add to it: ${editable.reason}.` : null;

  async function add(event: SubmitEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!dashboardId || !section || saving) {
      return;
    }
    const controller = new AbortController();
    setSaving(true);
    setError(null);
    let sent = unconfirmed;
    try {
      if (!sent) {
        // The latest version, so the save replaces it.
        const fresh = await read(controller.signal, (options, api) =>
          api.getDashboard(encodeURIComponent(dashboardId), undefined, options)
        );
        const latest = readEditable(fresh.documentText);
        if (!latest.ok) {
          setError(`Can't add to it: ${latest.reason}.`);
          return;
        }
        const made = newPanel(latest.document, panel.query, kind, name);
        sent = {
          dashboardId: fresh.dashboard.id,
          document: documentText(addPanel(latest.document, made, section)),
          expectedVersion: fresh.version.version,
          key: crypto.randomUUID(),
          added: {
            dashboardId: fresh.dashboard.id,
            title: made.panel.title ?? made.panelId,
            where: fresh.dashboard.title,
            tab: section.tabTitle,
          },
        };
      }
      const request = sent;
      await read(controller.signal, (options, api) =>
        api.updateDashboard(
          encodeURIComponent(request.dashboardId),
          {
            document: request.document,
            expectedVersion: request.expectedVersion,
            idempotencyKey: request.key,
          },
          options
        )
      );
      setUnconfirmed(null);
      void refresh();
      setAdded(request.added);
    } catch (failure) {
      if (!isCancel(failure)) {
        const kept = sent !== null && unanswered(failure) ? sent : null;
        setUnconfirmed(kept);
        const { text, reload } = saveFailure(failure);
        const said = reload ? 'This dashboard just changed. Try again.' : text;
        setError(kept ? UNCONFIRMED : said);
      }
    } finally {
      setSaving(false);
    }
  }

  if (added) {
    const href = `${RouteBuilder.DASHBOARD_DETAIL(added.dashboardId)}${
      added.tab ? `?${new URLSearchParams({ [TAB_PARAM]: added.tab }).toString()}` : ''
    }`;
    return (
      <>
        <DialogHeader>
          <DialogTitle>Added to {added.where}</DialogTitle>
          <DialogDescription className="text-ink-mid text-[12px]">
            “{added.title}”
          </DialogDescription>
        </DialogHeader>
        <div className="flex justify-end gap-2">
          <button
            type="button"
            className={cn(outlinedButton, 'border-transparent')}
            onClick={() => onOpenChange(false)}
          >
            Close
          </button>
          <Link to={href} className={outlinedButton}>
            Open dashboard
          </Link>
        </div>
      </>
    );
  }

  // While a save's answer is unknown, Add sends that same save again: its choices stay as sent.
  const locked = unconfirmed !== null;
  return (
    <>
      <DialogHeader>
        <DialogTitle>Add to dashboard</DialogTitle>
      </DialogHeader>
      <form onSubmit={(event) => void add(event)} className="flex flex-col gap-3">
        <label className={label}>
          Name
          <input
            className={field}
            value={name}
            maxLength={160}
            disabled={locked}
            onChange={(event) => setName(event.target.value)}
          />
        </label>
        <label className={label}>
          Dashboard
          <select
            className={field}
            value={dashboardId ?? ''}
            disabled={choices.length === 0 || locked}
            onChange={(event) => {
              setPicked(event.target.value);
              setAt(null);
            }}
          >
            {choices.map((item) => (
              <option key={item.id} value={item.id}>
                {item.title}
              </option>
            ))}
          </select>
        </label>
        {sections.length > 1 ? (
          <label className={label}>
            Section
            <select
              className={field}
              value={section ? `${section.tab}/${section.section}` : ''}
              disabled={locked}
              onChange={(event) => {
                const [tab, part] = event.target.value.split('/').map(Number);
                setAt({ tab, section: part });
              }}
            >
              {sections.map((item) => (
                <option key={`${item.tab}/${item.section}`} value={`${item.tab}/${item.section}`}>
                  {item.label}
                </option>
              ))}
            </select>
          </label>
        ) : null}
        {kinds.length > 1 ? (
          <div role="group" aria-label="Kind" className="flex items-center gap-1">
            {kinds.map((option) => (
              <button
                key={option}
                type="button"
                aria-pressed={option === kind}
                disabled={locked}
                onClick={() => setKind(option)}
                className={cn(
                  'inline-flex h-7 cursor-pointer items-center rounded-[6px] border-0 px-2.5 text-[12px] disabled:cursor-default disabled:opacity-50',
                  option === kind
                    ? 'bg-fill-selected text-ink font-medium'
                    : 'text-ink-mid hover:bg-fill-hover bg-transparent',
                  focusRing
                )}
              >
                {PANEL_KIND_LABELS[option]}
              </button>
            ))}
          </div>
        ) : null}
        {list.isError || chosen.isError ? (
          <p role="alert" className="text-status m-0 text-[11px]">
            Couldn&rsquo;t read the dashboards. Close and try again.
          </p>
        ) : null}
        {!list.isPending && choices.length === 0 && !list.isError ? (
          <p className="text-ink-mid m-0 text-[11px]">No dashboard you can change.</p>
        ) : null}
        {panel.note ? <p className="text-ink-mid m-0 text-[11px]">{panel.note}</p> : null}
        {(refused ?? error) ? (
          <p role="alert" className="text-status m-0 text-[11px]">
            {refused ?? error}
          </p>
        ) : null}
        <div className="flex justify-end gap-2 pt-1">
          <button
            type="button"
            className={cn(outlinedButton, 'border-transparent')}
            onClick={() => onOpenChange(false)}
          >
            Cancel
          </button>
          <button
            type="submit"
            className={outlinedButton}
            disabled={!section || saving || !name.trim()}
          >
            {saving ? 'Adding…' : 'Add'}
          </button>
        </div>
      </form>
    </>
  );
}
