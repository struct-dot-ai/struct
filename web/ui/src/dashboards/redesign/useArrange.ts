import { getListDashboardsQueryKey } from '../keys';
import { useLayoutEffect, useRef, useState } from 'react';
import { useQueryClient } from '@tanstack/react-query';
import { errorStatus, failedAnswer, isCanceled as isCancel } from '../source';
import { toast } from 'sonner';
import type { DashboardV1 } from '../dashboard-v1';
import { documentText, readEditable } from './editor-document';
import { arrangeProblems } from './editor-layout';
import type { DashboardActionRequest } from '../actions/dashboard-actions';
import type { DashboardInvalidDetail } from '../models';
import type { DashboardSaveResult } from '../models';
import type { DashboardSummary } from '../models';

export type ArrangeDraft = {
  /** The document as read; a save sends everything but its layout fields exactly as here. */
  base: DashboardV1;
  /** The arrangement so far. */
  document: DashboardV1;
  /** The version a save replaces. */
  version: number;
  /** The tab open while arranging. */
  tab: number;
  /** One key per arrangement, so a retried save replays rather than saving twice. */
  key: string;
};

export type ArrangeNotice = { text: string; reload?: boolean };

/** Who may arrange, add and edit panels: whoever may save the dashboard, as the server decides
 * (a person; a team dashboard, or their own private one). */
export function maySave(summary: DashboardSummary, userId: string | null | undefined): boolean {
  return (
    Boolean(userId) && (summary.visibility === 'team' || summary.owner?.actor.userId === userId)
  );
}

/** The server writes each problem as "<where>: <what>; <fix>", the fix for whoever writes the
 * document (often an agent). Arranging and adding can't act on it, so only what is wrong shows. */
function problemText(problem: string) {
  return problem.split('; ')[0].trim().replace(/\.$/, '');
}

/** Why a save was refused, in few words; the server's own reason when its checks refused it. */
export function saveFailure(error: unknown): ArrangeNotice {
  const status = errorStatus(error);
  const detail = (failedAnswer(error)?.data as { detail?: unknown } | undefined)?.detail;
  if (status === 409) {
    return { text: 'This dashboard changed since you opened it.', reload: true };
  }
  if (
    status === 422 &&
    (detail as DashboardInvalidDetail | undefined)?.code === 'dashboard_invalid'
  ) {
    const { errors, message } = detail as DashboardInvalidDetail;
    const first = errors[0];
    if (!first) {
      return { text: message };
    }
    const more = errors.length > 1 ? ` (and ${errors.length - 1} more)` : '';
    return { text: `Not saved: ${problemText(first.problem)}${more}.` };
  }
  if (status === 403) {
    return { text: 'You can no longer change this dashboard.' };
  }
  if (status === 404) {
    return { text: "This dashboard is gone, or you can't open it anymore." };
  }
  const message = (detail as { message?: unknown } | undefined)?.message;
  if (status === 413 && typeof message === 'string') {
    return { text: message };
  }
  return { text: "Couldn't save. Try again." };
}

/** Refetches the open dashboard and the lists that show it, after a save. */
export function useRefreshDashboard() {
  const queryClient = useQueryClient();
  return () =>
    Promise.all([
      queryClient.invalidateQueries({ queryKey: ['dashboard-open'] }),
      queryClient.invalidateQueries({ queryKey: [getListDashboardsQueryKey()[0]] }),
    ]);
}

/**
 * Arranging one dashboard: open the version on screen for editing (refused, with the
 * reason, when its text can't round-trip), change the arrangement, and save it as a new version
 * through the update route with the version it replaces. A stale version, a refusal by the save
 * check or a failed request keeps the arrangement and says why.
 */
export function useArrange({
  summary,
  read,
  onSaved,
}: {
  summary: DashboardSummary;
  read: DashboardActionRequest;
  /** Runs once a save lands, before arranging ends. */
  onSaved: (result: DashboardSaveResult, draft: ArrangeDraft) => unknown;
}) {
  const [draft, setDraft] = useState<ArrangeDraft | null>(null);
  const [opening, setOpening] = useState(false);
  const [saving, setSaving] = useState(false);
  const [notice, setNotice] = useState<ArrangeNotice | null>(null);
  const active = useRef<AbortController | null>(null);
  const refresh = useRefreshDashboard();
  useLayoutEffect(() => () => active.current?.abort(), []);

  function request() {
    active.current?.abort();
    const controller = new AbortController();
    active.current = controller;
    return controller;
  }

  async function start(tab: number) {
    if (opening || draft) {
      return;
    }
    const controller = request();
    setOpening(true);
    setNotice(null);
    try {
      const detail = await read(controller.signal, (options, api) =>
        api.getDashboard(
          encodeURIComponent(summary.id),
          { version: summary.latestVersion },
          options
        )
      );
      const editable = readEditable(detail.documentText);
      if (!editable.ok) {
        toast.error(`Can't arrange: ${editable.reason}.`);
        return;
      }
      setDraft({
        base: editable.document,
        document: editable.document,
        version: detail.version.version,
        tab,
        key: crypto.randomUUID(),
      });
    } catch (error) {
      if (!controller.signal.aborted && !isCancel(error)) {
        toast.error("Couldn't open this dashboard to arrange. Try again.");
      }
    } finally {
      if (!controller.signal.aborted) {
        setOpening(false);
      }
    }
  }

  function update(change: (document: DashboardV1) => DashboardV1) {
    setDraft((current) => {
      if (!current) {
        return current;
      }
      const document = change(current.document);
      return document === current.document
        ? current
        : { ...current, document, key: crypto.randomUUID() };
    });
  }

  async function save() {
    if (!draft || saving) {
      return;
    }
    const problems = arrangeProblems(draft.document);
    if (problems.length > 0) {
      setNotice({ text: problems[0] });
      return;
    }
    const text = documentText(draft.document);
    if (text === documentText(draft.base)) {
      setDraft(null);
      setNotice(null);
      return;
    }
    const controller = request();
    setSaving(true);
    setNotice(null);
    try {
      const result = await read(controller.signal, (options, api) =>
        api.updateDashboard(
          encodeURIComponent(summary.id),
          { document: text, expectedVersion: draft.version, idempotencyKey: draft.key },
          options
        )
      );
      await onSaved(result, draft);
      await refresh();
      if (!controller.signal.aborted) {
        const saved = result.dashboard?.version.version;
        // Edits made while the save ran stay, as an arrangement on top of what was saved.
        setDraft((current) =>
          !current || documentText(current.document) === text
            ? null
            : {
                ...current,
                base: draft.document,
                version: saved ?? current.version,
                key: crypto.randomUUID(),
              }
        );
        toast.success('Layout saved.');
      }
    } catch (error) {
      if (!controller.signal.aborted && !isCancel(error)) {
        setNotice(saveFailure(error));
      }
    } finally {
      if (!controller.signal.aborted) {
        setSaving(false);
      }
    }
  }

  function cancel() {
    active.current?.abort();
    setDraft(null);
    setNotice(null);
    setSaving(false);
  }

  /** After a stale save: drop the arrangement and read the latest version. */
  async function reload() {
    cancel();
    await refresh();
  }

  const dirty = draft !== null && documentText(draft.document) !== documentText(draft.base);
  return {
    draft,
    opening,
    saving,
    notice,
    dirty,
    start,
    update,
    setTab: (tab: number) => setDraft((current) => (current ? { ...current, tab } : current)),
    save,
    cancel,
    reload,
    clearNotice: () => setNotice(null),
  };
}

export type Arrange = ReturnType<typeof useArrange>;
