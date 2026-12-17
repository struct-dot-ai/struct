import { useEffect, useRef, useState } from 'react';
import { useObservations, type ObservationChanges } from './source';
import { useMutation, useQueryClient } from '@tanstack/react-query';
import { outlinedButton } from '../redesign/classes';
import { ConfirmDialog } from '../redesign/ConfirmDialog';
import { formatUtcTime } from '../redesign/timeWords';
import {
  ACTION_LABELS,
  EXTEND_OPTIONS,
  actionDialog,
  actionDraft,
  availableActions,
  extendedEnd,
} from './observationActions';
import type { ActionSubject, ObservationActionKind } from './observationActions';

function failure(message?: string) {
  return message ? `Could not publish the change: ${message}` : 'Could not publish the change.';
}

/**
 * The publication was refused (a stale revision, an ended overlay, an invalid draft): this draft
 * can never publish, so trying again drafts anew from a fresh read. Anything else (no answer, a
 * busy or failing server) may have published: trying again publishes the same draft, whose
 * receipt the server returns if it already went through.
 */
function refused(status?: number) {
  return status !== undefined && status >= 400 && status < 500 && status !== 408 && status !== 429;
}

/** A draft made for one action and choice, kept while its publication may still go through. */
type Kept = { key: string; draftId: string; subject: ActionSubject };

type ActionProps = { subject: ActionSubject; scopeId: string };

function Actions({
  subject: current,
  scopeId,
  useChanges,
}: ActionProps & { useChanges: () => ObservationChanges | undefined }) {
  const { cacheId, onAction, failure: describe } = useObservations();
  const changes = useChanges();
  const allowed = Boolean(changes);
  const queryClient = useQueryClient();
  const [asked, setAsked] = useState<ObservationActionKind | null>(null);
  const [extendAt, setExtendAt] = useState(0);
  const kept = useRef<Kept | null>(null);
  const [held, setHeld] = useState<Kept | null>(null);
  const keep = (next: Kept | null) => {
    kept.current = next;
    setHeld(next);
  };
  // While a draft is kept the dialog shows what that draft was made from, not a later read.
  const subject = held?.subject ?? current;
  const now = Date.now();
  const refresh = (keys: string[]) =>
    Promise.all([
      ...keys.map((key) =>
        queryClient.invalidateQueries({ queryKey: [key, cacheId, scopeId, subject.observationId] })
      ),
      // Every variant of the list shows its state, end and counts.
      queryClient.invalidateQueries({
        predicate: ({ queryKey }) => queryKey[0] === '/observations' && queryKey.includes(cacheId),
      }),
    ]);
  const publish = useMutation({
    mutationFn: async ({ kind, at }: { kind: ObservationActionKind; at: number }) => {
      if (!changes) throw new Error('This observation cannot be changed.');
      changes.signal?.throwIfAborted();
      const key = `${kind}:${at}`;
      let draftId = kept.current?.key === key ? kept.current.draftId : null;
      if (!draftId) {
        draftId = await changes.createDraft(actionDraft(kind, subject, EXTEND_OPTIONS[at].ms));
        changes.signal?.throwIfAborted();
        keep({ key, draftId, subject });
      }
      try {
        await changes.publish(draftId);
      } catch (error) {
        if (refused(describe(error).status)) {
          keep(null);
        }
        throw error;
      }
      keep(null);
    },
    onSuccess: async (_data, { kind }) => {
      if (changes?.signal?.aborted) return;
      onAction?.(kind, 'published');
      setAsked(null);
      await refresh(['observation-detail', 'observation-verification', 'observation-added-by']);
    },
    // A refused publication reads the page again, so trying again drafts at the current revision;
    // one that got no answer may have gone through, so the page and the list read again too.
    onError: (error, { kind }) => {
      if (changes?.signal?.aborted) return;
      onAction?.(kind, refused(describe(error).status) ? 'refused' : 'failed');
      return refresh(['observation-detail']);
    },
  });
  const actions = availableActions(subject, { canConfigure: allowed, now });
  // A refusal reads the page again. When what it read no longer offers the action (another session
  // ended the overlay, or it expired), its confirmation goes, so nothing can try it again. A kept
  // draft (no answer yet) keeps the dialog on the state it was made from instead.
  const gone = asked !== null && !actions.includes(asked);
  useEffect(() => {
    if (gone && !publish.isPending) {
      setAsked(null);
    }
  }, [gone, publish.isPending]);
  if (actions.length === 0) {
    return null;
  }
  const dialog = asked && !gone ? actionDialog(asked, subject, now) : null;
  return (
    <>
      {actions.map((kind) => (
        <button
          key={kind}
          type="button"
          className={outlinedButton}
          onClick={() => {
            publish.reset();
            setExtendAt(0);
            setAsked(kind);
          }}
        >
          {ACTION_LABELS[kind]}
        </button>
      ))}
      {asked && dialog ? (
        <ConfirmDialog
          open
          onOpenChange={(open) => {
            // While a publication runs the dialog stays: it may still go through, and its answer
            // (or failure) belongs here.
            if (!open && !publish.isPending) {
              keep(null);
              setAsked(null);
            }
          }}
          title={dialog.title}
          subject={subject.observationId}
          facts={dialog.facts}
          confirmLabel={dialog.confirmLabel}
          destructive={asked === 'end'}
          onConfirm={() => {
            // An overlay that ended while the dialog was open (its time passed) offers nothing:
            // the confirmation goes without a request the server would refuse.
            const still = availableActions(subject, {
              canConfigure: allowed,
              now: Date.now(),
            });
            if (!still.includes(asked)) {
              setAsked(null);
              return;
            }
            publish.mutate({ kind: asked, at: extendAt });
          }}
          pending={publish.isPending}
          error={publish.isError ? failure(changes?.message(publish.error)) : undefined}
        >
          {asked === 'extend' && subject.overlay ? (
            // The choice holds while its publication runs or its draft is kept for a retry.
            <fieldset
              disabled={publish.isPending || held !== null}
              className="m-0 grid gap-1 border-0 p-0"
            >
              <legend className="text-ink-mid mb-1 text-[11px]">Keep it until</legend>
              {EXTEND_OPTIONS.map((option, index) => (
                <label
                  key={option.label}
                  className="border-edge flex cursor-pointer items-center gap-2 rounded-[6px] border px-3 py-2 text-[12px]"
                >
                  <input
                    type="radio"
                    name="extend"
                    checked={extendAt === index}
                    onChange={() => setExtendAt(index)}
                  />
                  <span className="text-ink">{option.label} more</span>
                  <span className="text-ink-mid ml-auto tabular-nums">
                    {formatUtcTime(extendedEnd(subject.overlay?.expiresAt ?? '', option.ms))}
                  </span>
                </label>
              ))}
            </fieldset>
          ) : null}
        </ConfirmDialog>
      ) : null}
    </>
  );
}

/**
 * Stop, Start again, Extend and End now on one observation's page, each asked first in a centred
 * dialog, then drafted and published like any other change.
 */
export function ObservationActions(props: ActionProps) {
  const { useChanges } = useObservations();
  return useChanges ? <Actions {...props} useChanges={useChanges} /> : null;
}
