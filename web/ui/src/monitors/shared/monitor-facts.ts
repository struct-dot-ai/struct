import type { Monitor, MonitorKind, MonitorReviewReason } from '../models';
import { readConditionSource } from '../condition/conditionDocument';
import { describeDetectText } from '../condition/describeCondition';
import { DAY } from '../../redesign/timeWords';

export function isSyntheticRule(monitor: Pick<Monitor, 'kind'>): boolean {
  return monitor.kind === 'synthetic';
}

export const KIND_WORDS: Record<NonNullable<MonitorKind>, string> = {
  metrics: 'Metrics',
  logs: 'Logs',
  traces: 'Traces',
  slo: 'SLO',
  synthetic: 'Synthetic check',
};

export function kindPill(monitor: Pick<Monitor, 'kind'>): string | null {
  if (monitor.kind === 'slo') {
    return 'SLO';
  }
  return monitor.kind === 'synthetic' ? 'Synthetic check' : null;
}

export function monitorRuleText(monitor: Monitor): string | null {
  const summary = monitor.cardSummary?.trim();
  if (summary) {
    return summary;
  }
  const condition = readConditionSource(monitor);
  if (condition?.status === 'ok') {
    return describeDetectText(condition.config.condition) || null;
  }
  return monitor.description?.trim() || null;
}

function daysSince(since: string | null | undefined, now: number): number | null {
  const at = since ? Date.parse(since) : Number.NaN;
  return Number.isFinite(at) ? Math.max(1, Math.floor((now - at) / DAY)) : null;
}

export function reviewReasonText(reason: MonitorReviewReason, now: number = Date.now()): string {
  const days = daysSince(reason.since, now);
  const count = reason.count ?? 0;
  switch (reason.code) {
    case 'fired_often':
      return `Fired ${count} times in 7 days`;
    case 'cannot_run':
      return days ? `Can’t run for ${days} days` : 'Can’t run for days';
    case 'delivery_failed':
      return count > 1 ? `${count} sends failed in 7 days` : 'A send failed in 7 days';
    case 'quiet':
      return 'Has not fired in 90 days';
    case 'off':
      return days ? `Off for ${days} days` : 'Off for weeks';
  }
}

/** Every reason, as one line. Empty when the monitor needs no review. */
export function reviewText(monitor: Pick<Monitor, 'reviewReasons'>, now?: number): string {
  return (monitor.reviewReasons ?? []).map((reason) => reviewReasonText(reason, now)).join('. ');
}

/** The page for one monitor. A row, tile or card opens it. */
export function monitorHref(monitorId: string): string {
  return '/monitors/' + encodeURIComponent(monitorId);
}

/** The full link to one monitor, for Copy link. */
export function monitorLink(monitorId: string, origin: string = window.location.origin): string {
  return `${origin}${monitorHref(monitorId)}`;
}

const OWN_CHANNEL_WORDS: Record<string, string> = {
  slack: 'Slack',
  webhook: 'Webhook',
  email: 'Email',
};

export function sendsToNames(
  monitor: Pick<Monitor, 'labels' | 'notificationGroupIds' | 'deliveryConfigs'>,
  groupsById: ReadonlyMap<string, { name: string }>
): string[] {
  const names: string[] = [];
  let unread = 0;
  for (const id of monitor.notificationGroupIds ?? []) {
    const group = groupsById.get(id);
    if (!group) {
      unread += 1;
    } else if (!names.includes(group.name)) {
      names.push(group.name);
    }
  }
  // A group the page could not read (its list failed, or it is gone) still counts: never "No group".
  if (unread > 0) {
    names.push(unread === 1 ? '1 group' : `${unread} groups`);
  }
  for (const entry of monitor.deliveryConfigs ?? []) {
    const word = OWN_CHANNEL_WORDS[entry.type];
    if (word && !names.includes(word)) {
      names.push(word);
    }
  }
  return names;
}
