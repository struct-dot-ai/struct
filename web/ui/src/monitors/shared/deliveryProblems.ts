import type { MonitorFiring } from '../models';

export type DeliveryProblemCategory = 'permanent' | 'delayed' | 'exhausted';

export type DeliveryProblem = {
  firingId: string;
  category: DeliveryProblemCategory;
  receiverType: string;
  reason: string;
  /** The latest occurrence. */
  at: string;
  /** How many times it happened in the window. */
  count: number;
};

export const DELIVERY_CATEGORY_TEXT: Record<DeliveryProblemCategory, string> = {
  permanent: 'Failed for good',
  delayed: 'Not delivered after 15 minutes',
  exhausted: 'Not delivered in 24 hours',
};

export const DELIVERY_RECEIVER_TEXT: Record<string, string> = {
  slack: 'Slack',
  webhook: 'Webhook',
  email: 'Email',
  pagerduty: 'PagerDuty',
  managed_monitors: 'Struct triage',
  any: 'One or more channels',
};

/** How far back the banner looks. */
const WINDOW_MS = 7 * 24 * 60 * 60 * 1000;

function isCategory(value: unknown): value is DeliveryProblemCategory {
  return value === 'permanent' || value === 'delayed' || value === 'exhausted';
}

/** The delivery problems of these firings in the last 7 days, grouped, newest first. */
export function deliveryProblems(
  firings: readonly MonitorFiring[],
  now = Date.now()
): DeliveryProblem[] {
  const grouped = new Map<string, DeliveryProblem>();
  for (const firing of firings) {
    const entries = firing.evaluationDetails?.notification_errors;
    if (!Array.isArray(entries)) {
      continue;
    }
    for (const entry of entries as unknown[]) {
      if (typeof entry !== 'object' || entry === null) {
        continue;
      }
      // The server stores these keys in snake_case inside the free-form details.
      const record = entry as Record<string, unknown>;
      const category = record.category;
      const at = record.at;
      if (!isCategory(category) || typeof at !== 'string') {
        continue;
      }
      const time = Date.parse(at);
      if (Number.isNaN(time) || now - time > WINDOW_MS) {
        continue;
      }
      const receiverType = typeof record.receiver_type === 'string' ? record.receiver_type : 'any';
      const reason = typeof record.reason === 'string' ? record.reason : '';
      const key = `${category}|${receiverType}|${reason}`;
      const seen = grouped.get(key);
      if (seen === undefined) {
        grouped.set(key, { firingId: firing.id, category, receiverType, reason, at, count: 1 });
      } else {
        seen.count += 1;
        if (time > Date.parse(seen.at)) {
          seen.at = at;
          seen.firingId = firing.id;
        }
      }
    }
  }
  return [...grouped.values()].sort((a, b) => Date.parse(b.at) - Date.parse(a.at));
}
