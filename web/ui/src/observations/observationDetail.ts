import { DAY, HOUR, MINUTE, formatUtcTime } from '../redesign/timeWords';
import type { ObservationState } from './observationState';
import type {
  Observation,
  ObservationApi,
  ObservationHealthIssue,
  ObservationOverlay,
} from './source';

/** The observation ID in `/observations/:scopeId/:observationId`, kept exact (`.` and `..` too). */
export function observationIdFromPath(pathname: string) {
  const segment = pathname.split('/')[3] ?? '';
  try {
    return segment === ':.' || segment === ':..' ? segment.slice(1) : decodeURIComponent(segment);
  } catch {
    return '';
  }
}

/** Whether an observation has versions of its own in the overlay (not only its baseline's). */
export function contributes(row: Observation, overlayId: string) {
  if (!row.memberships) {
    return row.versions.length > 0;
  }
  return row.memberships.some(
    (membership) => 'overlayId' in membership.owner && membership.owner.overlayId === overlayId
  );
}

/**
 * One observation: its scope, then the scope's observations page by page, and
 * failing that an ended preview of the same ID. `missing` when neither has it. For a temporary
 * observation the read goes on to the last page, so `siblings` names every other observation its
 * overlay holds: they share its end, and ending the overlay would end them too. `contributing` is
 * those of them with versions of their own in the overlay: the server refuses to leave an active
 * overlay with none (`empty_overlay`), so End now removes one observation only while another
 * contributes.
 */
export async function readObservation(
  api: ObservationApi,
  scopeId: string,
  observationId: string,
  signal: AbortSignal
) {
  const scope = await api.scope(scopeId, signal);
  const exactId = (row: { observationId: string }) => row.observationId === observationId;
  const held = new Map<string, Array<{ id: string; contributes: boolean }>>();
  let found: {
    observation: Observation;
    overlay: ObservationOverlay | undefined;
    revision: number;
  } | null = null;
  let cursor: string | null = null;
  do {
    const data = await api.observations(scopeId, { limit: 500, cursor }, signal);
    for (const row of data.observations) {
      if (row.overlayId) {
        const members = held.get(row.overlayId) ?? [];
        members.push({ id: row.observationId, contributes: contributes(row, row.overlayId) });
        held.set(row.overlayId, members);
      }
    }
    const observation = data.observations.find(exactId);
    if (observation) {
      const overlay = data.overlays?.find((item) => item.overlayId === observation.overlayId);
      found = { observation, overlay, revision: data.revision };
    }
    cursor = found && !found.observation.overlayId ? null : (data.nextCursor ?? null);
  } while (cursor !== null);
  if (found) {
    const { observation } = found;
    const others = observation.overlayId
      ? (held.get(observation.overlayId) ?? []).filter((member) => member.id !== observationId)
      : [];
    return {
      scope,
      ...found,
      siblings: others.map((member) => member.id),
      contributing: others.filter((member) => member.contributes).map((member) => member.id),
      endedPreview: null,
    };
  }

  const filters = {
    q: observationId,
    service: [scope.serviceName],
    environment: [scope.environment],
  };
  do {
    const data = await api.list({ ...filters, previews: 'only', cursor }, signal);
    const endedPreview = data.rows.find((row) => row.scopeId === scopeId && exactId(row));
    if (endedPreview?.preview && endedPreview.preview.state !== 'active') {
      return {
        scope,
        observation: null,
        overlay: null,
        revision: null,
        siblings: [],
        contributing: [],
        endedPreview,
      };
    }
    cursor = data.nextCursor ?? null;
  } while (cursor !== null);
  return { scope, missing: true } as const;
}

export type ObservationRead = Awaited<ReturnType<typeof readObservation>>;
export type ObservationDetail = Exclude<ObservationRead, { missing: true }>;

export const isPreview = (detail?: ObservationRead) =>
  Boolean(
    detail && !detail.missing && (detail.overlay?.previewId != null || detail.endedPreview != null)
  );

/** A time from the server in UTC (`Dec 8 14:05`), or an en dash when there is none. */
export function utcText(value?: string | null) {
  const at = value ? Date.parse(value) : Number.NaN;
  return Number.isNaN(at) ? '–' : formatUtcTime(at);
}

/** A record's time in UTC with seconds (`Dec 8 14:05:30`), or an en dash. */
export function recordTime(value: string) {
  const at = Date.parse(value);
  return Number.isNaN(at) ? '–' : formatUtcTime(at, true);
}

/** Time left before an end, as the state line and the Extend dialog both say it: "in 1 d 7 h". */
export function leftText(left: number) {
  if (left >= DAY) {
    const days = Math.floor(left / DAY);
    const hours = Math.floor((left % DAY) / HOUR);
    return hours ? `in ${days} d ${hours} h` : `in ${days} d`;
  }
  // Whole minutes first, so exactly an hour reads "in 1 h", never "1 h 60 min".
  const total = Math.max(1, Math.ceil(left / MINUTE));
  const hours = Math.floor(total / 60);
  const minutes = total % 60;
  if (!hours) {
    return `in ${total} min`;
  }
  return minutes ? `in ${hours} h ${minutes} min` : `in ${hours} h`;
}

/**
 * How long an observation lasts, as its state line says it: "Permanent", "ends Dec 8 14:05, in
 * 2 h 10 min" for a temporary one, or "Temporary" once its time has passed.
 */
export function lifetimeText(expiresAt: string | null | undefined, now: number) {
  const at = expiresAt ? Date.parse(expiresAt) : Number.NaN;
  if (Number.isNaN(at)) {
    return { text: 'Permanent', temporary: false };
  }
  if (at <= now) {
    return { text: 'Temporary', temporary: true };
  }
  return { text: `ends ${formatUtcTime(at)}, ${leftText(at - now)}`, temporary: true };
}

/** What a report code from the SDK means for the person reading the page, and what to do. */
const CODE_TODO: Record<string, (service: string, target: string) => string> = {
  install_failed: (service) =>
    `The SDK tries again by itself once the cause clears. Restarting ${service} makes it try now.`,
  started_before_fork: (service) =>
    `Start the Struct SDK again in each worker after ${service} forks. Capture that a worker inherits does not resume by itself.`,
  pending_import: (service, target) =>
    `${target} is not available to the SDK in ${service} yet. Check that its module has loaded and that the name matches the running code; a lazy import can resolve this without a deploy.`,
  metrics_unavailable: (service) =>
    `The SDK in ${service} cannot aggregate metrics as it is set up, so the metric is not sent. Its other outputs are.`,
};

export type ObservationReasonText = { reason: string; todo: string };

/**
 * The reason block of one observation's page: why it shows what it shows, and what to do. Only the
 * states that need words have one; a delivering observation has none.
 */
export function reasonText({
  state,
  issues,
  lastSeenAt,
  service,
  target,
  revision,
}: {
  state: ObservationState;
  issues: readonly ObservationHealthIssue[];
  lastSeenAt?: string | null;
  service: string;
  /** The function it hooks, once its definition is read. */
  target: string | null;
  revision?: number | string | null;
}): ObservationReasonText | null {
  const rev = revision == null ? 'the latest revision' : `revision ${revision}`;
  const startTarget = target ?? 'The function';
  const midTarget = target ?? 'the function';
  switch (state) {
    case 'unhealthy': {
      const first = issues[0];
      const why = first?.reason ? `Unhealthy: ${first.reason.replace(/\.$/, '')}.` : 'Unhealthy.';
      const last = lastSeenAt
        ? `It last captured something at ${utcText(lastSeenAt)}.`
        : 'It has captured nothing.';
      const todo = first?.code ? (CODE_TODO[first.code]?.(service, startTarget) ?? '') : '';
      return { reason: `${why} ${last}`, todo };
    }
    case 'no_data_yet':
      return {
        reason: 'No data yet. It has captured nothing since it was published.',
        todo: `Nothing to do if ${midTarget} has not run since. If it has, check that ${service} has picked up ${rev}.`,
      };
    case 'artifact_pending':
      return {
        reason:
          'Artifact pending. The build for this revision is not ready, so it is not running yet.',
        todo: `Nothing to do. It starts once the build for ${rev} is ready.`,
      };
    case 'stopped':
      return { reason: 'Stopped. It captures nothing while it is stopped.', todo: '' };
    case 'delivering':
    case 'unknown':
      return null;
  }
}

export type LoadOutcome = 'records' | 'empty' | 'none_to_read' | 'failed';

/**
 * How one visit's reads ended, for `observations.detail_load_outcome`, or `null` while a read
 * that decides it is still running. Nothing to read is decided only once Verify has answered:
 * definitions that arrive first leave no plan only because the counts are not in yet.
 */
export function loadOutcome(reads: {
  verifyFailed: boolean;
  verified: boolean;
  /** Verify has this observation's row. */
  listed: boolean;
  captured: boolean;
  definitionsFailed: boolean;
  definitionsRead: boolean;
  planned: boolean;
  latestFailed: boolean;
  /** The latest records' count, `null` until that read answers. */
  latestRows: number | null;
}): LoadOutcome | null {
  if (reads.verifyFailed || reads.latestFailed || (reads.captured && reads.definitionsFailed)) {
    return 'failed';
  }
  if (
    reads.verified &&
    ((reads.listed && !reads.captured) || (reads.definitionsRead && !reads.planned))
  ) {
    return 'none_to_read';
  }
  if (reads.latestRows !== null) {
    return reads.latestRows > 0 ? 'records' : 'empty';
  }
  return null;
}
