import type { ConfirmFact } from '../redesign/ConfirmDialog';
import { DAY, HOUR, formatUtcTime } from '../redesign/timeWords';
import { leftText } from './observationDetail';
import type { CreateObservationDraftRequest } from './source';

/** What a person can do to one observation from its page. */
export type ObservationActionKind = 'stop' | 'start' | 'extend' | 'end';

export const ACTION_LABELS: Record<ObservationActionKind, string> = {
  stop: 'Stop',
  start: 'Start again',
  extend: 'Extend',
  end: 'End now',
};

/** How much longer Extend keeps a temporary observation, counted from its current end. */
export const EXTEND_OPTIONS = [
  { label: '1 hour', ms: HOUR },
  { label: '4 hours', ms: 4 * HOUR },
  { label: '1 day', ms: DAY },
] as const;

export type ActionSubject = {
  serviceName: string;
  environment: string;
  observationId: string;
  /** Stopped: `enabled` is false. */
  enabled: boolean;
  /**
   * It belongs to the baseline (the observation's `baselineRevision` is above 0). With an overlay
   * too, the overlay only overrides its versions for a while: its state still lives in the baseline.
   */
  baseline: boolean;
  /** The overlay of a temporary observation, with its revision and end. */
  overlay?: {
    overlayId: string;
    revision: number;
    expiresAt: string;
    previewId: string | null;
  } | null;
  /** The other observations the same overlay holds: they share its end. */
  siblings: readonly string[];
  /**
   * Those siblings with versions of their own in the overlay. The server keeps an active overlay
   * only while something in it has versions, so End now removes this observation alone only when
   * one of them does; otherwise it ends the overlay, with the siblings that have none.
   */
  contributing: readonly string[];
  /** The scope's `baselineRevision`, which a baseline draft must name. */
  revision: number | null;
};

/**
 * The actions an observation offers: none without Configure access or for a preview (its own
 * service ends it); Start again when stopped; Extend and End now for a temporary one; Stop for a
 * permanent one.
 */
export function availableActions(
  subject: ActionSubject,
  { canConfigure, now }: { canConfigure: boolean; now: number }
): ObservationActionKind[] {
  const { overlay } = subject;
  if (!canConfigure || overlay?.previewId) {
    return [];
  }
  if (overlay && Date.parse(overlay.expiresAt) <= now) {
    return [];
  }
  if (!subject.enabled) {
    return ['start'];
  }
  if (overlay) {
    return ['extend', 'end'];
  }
  return ['stop'];
}

/** The new end Extend gives: the chosen time after the current end. */
export function extendedEnd(expiresAt: string, ms: number) {
  return Date.parse(expiresAt) + ms;
}

/** Up to three IDs, then how many more: `a, b, c and 4 more`. */
function names(ids: readonly string[]) {
  const shown = ids.slice(0, 3).join(', ');
  return ids.length > 3 ? `${shown} and ${ids.length - 3} more` : shown;
}

/** The confirm dialog's words for an action. */
export function actionDialog(kind: ObservationActionKind, subject: ActionSubject, now: number) {
  const where = `${subject.serviceName} ${subject.environment}`;
  const ends = subject.overlay ? formatUtcTime(Date.parse(subject.overlay.expiresAt)) : '';
  const left = subject.overlay ? Date.parse(subject.overlay.expiresAt) - now : 0;
  // An override of a baseline observation ends back on its permanent versions; an observation the
  // overlay added ends altogether. Only this observation changes, unless nothing else in the
  // overlay has versions: then the overlay ends, and the dialog names what else it held.
  const emptied = subject.contributing.length === 0 ? subject.siblings : [];
  const alsoRemoves: ConfirmFact[] =
    emptied.length > 0
      ? [
          {
            label: 'Also removes',
            value: `${names(emptied)} from the same overlay, where ${emptied.length === 1 ? 'it has' : 'they have'} no versions`,
          },
        ]
      : [];
  const end: ConfirmFact[] = subject.baseline
    ? [
        { label: 'Ends', value: `Its temporary versions in ${where} now, not at ${ends}` },
        { label: 'Keeps', value: 'What it already sent' },
        { label: 'After', value: 'It captures with its permanent versions again' },
        ...alsoRemoves,
      ]
    : [
        { label: 'Ends', value: `Capturing in ${where} now, not at ${ends}` },
        { label: 'Keeps', value: 'What it already sent' },
        { label: 'After', value: 'It leaves the list and cannot be started again' },
        ...alsoRemoves,
      ];
  const facts: Record<ObservationActionKind, ConfirmFact[]> = {
    stop: [
      { label: 'Stops', value: `Capturing in ${where}, the next time the SDK polls` },
      { label: 'Keeps', value: 'What it already sent, and its definition' },
      { label: 'After', value: 'It can be started again' },
    ],
    start: [
      { label: 'Starts', value: `Capturing in ${where}, the next time the SDK polls` },
      { label: 'With', value: 'The same definition as before' },
    ],
    end,
    extend: [
      {
        label: 'Ends now at',
        value: `${ends}, ${leftText(left)}`,
      },
      // The end belongs to the overlay, so Extend moves it for everything the overlay holds.
      ...(subject.siblings.length > 0
        ? [
            {
              label: 'Also extends',
              value: `${names(subject.siblings)}, which ${subject.siblings.length === 1 ? 'shares' : 'share'} its end`,
            },
          ]
        : []),
    ],
  };
  const titles: Record<ObservationActionKind, string> = {
    stop: 'Stop this observation',
    start: 'Start this observation again',
    end: 'End this temporary observation',
    extend: 'Extend this temporary observation',
  };
  return { title: titles[kind], confirmLabel: ACTION_LABELS[kind], facts: facts[kind] };
}

/**
 * The draft that makes an action, at its owner's current revision. Stop and Start again change the
 * observation's state where it lives: the baseline for a baseline observation (even while an
 * overlay overrides its versions), else its overlay. End now removes only this observation from
 * its overlay while another observation there has versions, else ends the overlay. Extend moves
 * the overlay's end.
 */
export function actionDraft(
  kind: ObservationActionKind,
  subject: ActionSubject,
  extendBy: number = HOUR
): CreateObservationDraftRequest {
  const { overlay, observationId } = subject;
  const onOverlay = overlay
    ? { target: { kind: 'overlay' as const, id: overlay.overlayId }, revision: overlay.revision }
    : null;
  const onBaseline = { target: { kind: 'baseline' as const }, revision: subject.revision ?? 0 };
  let owner = onOverlay ?? onBaseline;
  let operations: CreateObservationDraftRequest['operations'];
  switch (kind) {
    case 'stop':
    case 'start':
      owner = subject.baseline ? onBaseline : owner;
      operations = [
        { kind: kind === 'stop' ? 'stopObservation' : 'restoreObservation', observationId },
      ];
      break;
    case 'end':
      operations =
        subject.contributing.length > 0
          ? [{ kind: 'removeObservation', observationId }]
          : [{ kind: 'endOverlay' }];
      break;
    case 'extend':
      operations = [
        {
          kind: 'setOverlayExpiry',
          completion: {
            expiresAt: new Date(extendedEnd(overlay?.expiresAt ?? '', extendBy)).toISOString(),
          },
        },
      ];
      break;
  }
  return {
    serviceName: subject.serviceName,
    environment: subject.environment,
    target: owner.target,
    expectedTargetRevision: owner.revision,
    operations,
  };
}
