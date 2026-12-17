import type { MonitorFiringDetail, MonitorFiringSend } from '../models';
import { DELIVERY_RECEIVER_TEXT } from '../shared/deliveryProblems';
import { DAY, HOUR, MINUTE, type TimeWindow } from '../../redesign/timeWords';
import { durationWords, utcClock } from '../shared/time';

/** What every firing read carries: the stored state, its times and what the checks recorded. */
export type FiringLike = {
  id: string;
  state: string;
  startedAt: string;
  endedAt?: string | null;
  missingSince?: string | null;
  /** Set while an open firing waits out the monitor's recovery hold; its state stays `firing`. */
  recoveringSince?: string | null;
  evaluationDetails?: Record<string, unknown> | null;
};

/** The values the checks kept on a firing (`evaluation_details.facts`, version 1). */
export type FiringFacts = { current: number | null; peak: number | null };

function finite(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null;
}

function text(value: unknown): string | null {
  return typeof value === 'string' && value.trim() ? value.trim() : null;
}

/** The last value and the peak so far, from the facts the checks keep while a firing is open. */
export function readFiringFacts(firing: FiringLike): FiringFacts {
  const facts = firing.evaluationDetails?.facts;
  if (typeof facts !== 'object' || facts === null) {
    return { current: null, peak: null };
  }
  const record = facts as Record<string, unknown>;
  return { current: finite(record.current), peak: finite(record.peak) };
}

export function allClearReceivers<
  T extends Pick<MonitorFiringSend, 'kind' | 'status' | 'configured'>,
>(sends: readonly T[]): T[] {
  return sends.filter(
    (send) => send.status === 'sent' && (send.configured || send.kind === 'sms_fallback')
  );
}

export function isOpenFiring(firing: Pick<FiringLike, 'endedAt'>): boolean {
  return !firing.endedAt;
}

/** How long it lasted, or has lasted so far. */
export function firingLasted(firing: FiringLike, now: number): string {
  const started = Date.parse(firing.startedAt);
  const ended = firing.endedAt ? Date.parse(firing.endedAt) : now;
  return durationWords(ended - started);
}

/** Who closed a firing by hand, as the resolve stamped it, if anyone did. */
function resolver(details: Record<string, unknown>): string | null {
  return text(details.resolved_by_name) ?? text(details.resolved_by_email);
}

/**
 * How a closed firing ended, in words, from the reason the server stored (`resolved_reason`) or
 * its state. Null while it is open.
 */
export function howItEnded(firing: FiringLike): string | null {
  if (isOpenFiring(firing)) {
    return null;
  }
  const details = firing.evaluationDetails ?? {};
  if (firing.state === 'expired') {
    return 'Stopped reporting';
  }
  switch (details.resolved_reason) {
    case 'manual': {
      const who = resolver(details);
      return who ? `Resolved by ${who}` : 'Resolved by hand';
    }
    case 'monitor_disabled':
      return 'Closed when the monitor was turned off';
    case 'monitor_deleted':
      return 'Closed when the monitor was deleted';
    case 'no_data_timeout':
      return 'Closed after data stopped';
    case 'data_resumed':
      return 'Data came back';
    case 'checks_succeeded':
      return 'Checks ran again';
    case 'monitor_mode_changed':
    case 'monitor_grouping_changed':
    case 'each_new_row_mode_changed':
      return 'Closed when the rule changed';
    case 'each_new_row_silenced':
      return 'Closed while silenced';
    case 'each_new_row_delivered':
      return 'Closed after its one message';
    case 'each_new_row_undelivered':
      return 'Closed without delivering its message';
    default:
      return firing.state === 'evaluation_error' ? 'Checked again' : 'Cleared';
  }
}

/** The reason a person gave when they resolved it. */
export function resolveReason(firing: FiringLike): string | null {
  return text(firing.evaluationDetails?.manual_resolve_reason);
}

export type FiringNote = { strong: string; text: string; groupId?: string };

/**
 * One note, the most pressing first: a send that did not arrive, a firing Struct closed without
 * knowing it cleared, a pending firing nobody has heard of yet, a single failed check.
 */
export function firingNote(detail: MonitorFiringDetail, now: number): FiringNote | null {
  const { firing } = detail;
  const sends = detail.sends ?? [];
  const failed = sends.filter((send) => send.status === 'failed');
  if (failed.length > 0) {
    const first = failed[0];
    const where = sendWhere(first);
    const total = sends.length;
    return {
      strong: `${failed.length} of ${total} ${total === 1 ? 'destination' : 'destinations'} did not hear about this.`,
      text: first.groupName
        ? `${where} is in the ${first.groupName} group.`
        : `${where} did not take it.`,
      groupId: first.groupId ?? undefined,
    };
  }
  if (firing.state === 'expired') {
    return {
      strong: 'Closed without knowing it cleared.',
      text: 'Its group stopped sending data, so Struct closed this firing.',
    };
  }
  if (firing.state === 'pending' && isOpenFiring(firing)) {
    return {
      strong: 'Not firing yet.',
      text: `Over its limit for ${firingLasted(firing, now)}. Nobody is told until it holds.`,
    };
  }
  if (firing.state === 'evaluation_error') {
    const error = text(firing.evaluationDetails?.error);
    return {
      strong: 'One check failed.',
      text: error ? `${error}. A failed check tells nobody.` : 'A failed check tells nobody.',
    };
  }
  return null;
}

/** Where a send went, as people know it: `#ledger`, `hooks.example.com`, `+1 415 555 0100`. */
export function sendWhere(send: Pick<MonitorFiringSend, 'kind' | 'target' | 'receiver'>): string {
  if (send.kind === 'managed_monitors') {
    return 'Struct Agent';
  }
  return send.target || send.receiver;
}

/** A send's kind in words. */
export function sendKind(kind: string): string {
  switch (kind) {
    case 'sms':
      return 'SMS';
    case 'sms_fallback':
      return 'SMS fallback';
    case 'imessage':
      return 'iMessage';
    default:
      return DELIVERY_RECEIVER_TEXT[kind] ?? kind;
  }
}

/** One line of "What was sent": when, how often it reminded, the all-clear, or why not. */
export function sendWhen(send: MonitorFiringSend, now: number): string {
  if (send.status === 'failed') {
    return 'Not delivered';
  }
  if (!send.sentAt) {
    return send.configured ? 'Not sent' : 'Not sent; no longer configured';
  }
  const parts = [utcClock(Date.parse(send.sentAt), now)];
  const reminders = send.reminders ?? 0;
  if (reminders > 0) {
    parts.push(`reminded ${reminders === 1 ? 'once' : `${reminders} times`}`);
  }
  if (send.allClearAt) {
    parts.push(`all-clear ${utcClock(Date.parse(send.allClearAt), now)}`);
  }
  return parts.join(', ');
}

export function firingTitle(firing: FiringLike, now: number): string {
  const at = utcClock(Date.parse(firing.startedAt), now);
  if (firing.state === 'pending') {
    return isOpenFiring(firing) ? `Pending since ${at}` : `Pending from ${at}`;
  }
  if (firing.state === 'evaluation_error') {
    return `Check failed ${at}`;
  }
  return `Fired ${at}`;
}

/** The window the panel's chart reads: some time before the firing to its end (or now). */
export function firingWindow(
  firing: { startedAt: string; endedAt?: string | null },
  now: number
): TimeWindow {
  const started = Date.parse(firing.startedAt);
  const ended = Math.min(now, firing.endedAt ? Date.parse(firing.endedAt) : now);
  const lead = Math.min(6 * HOUR, Math.max(15 * MINUTE, (ended - started) / 4));
  const to = Math.min(now, ended + lead / 2);
  const from = Math.max(to - 30 * DAY, Math.min(started - lead, to - 5 * MINUTE));
  return { from, to };
}
