import { formatInTimeZone } from 'date-fns-tz';

/** The fields of a dashboard the list shows, as `GET /api/dashboards` answers them. */
export type DashboardRowSource = {
  id: string;
  title: string;
  folder?: string | null;
  visibility: 'private' | 'team';
  /** None for a dashboard an API key created. */
  owner?: { name: string; actor: { userId?: string | null } } | null;
  updatedAt: string;
};

/** Who can open a dashboard, as the list's Access column says it. */
export const ACCESS_LABEL = { team: 'Team', private: 'Private' } as const;

// The list shows times in UTC, as the design does.
const UTC = 'UTC';

/** When a dashboard last changed: the time today, the day this year, the date before that. */
export function formatUpdated(iso: string, now: Date = new Date()) {
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) {
    return { label: '', title: '' };
  }
  const day = (value: Date) => formatInTimeZone(value, UTC, 'yyyy-MM-dd');
  const year = (value: Date) => formatInTimeZone(value, UTC, 'yyyy');
  let label = formatInTimeZone(date, UTC, 'MMM d, yyyy');
  if (day(date) === day(now)) {
    label = formatInTimeZone(date, UTC, 'HH:mm');
  } else if (year(date) === year(now)) {
    label = formatInTimeZone(date, UTC, 'MMM d');
  }
  return { label, title: `${formatInTimeZone(date, UTC, 'yyyy-MM-dd HH:mm')} UTC` };
}

/** Who owns a dashboard: "You" for the person looking, nothing for one an API key made. */
export function ownerName(dashboard: DashboardRowSource, userId: string) {
  const owner = dashboard.owner;
  if (!owner) {
    return '';
  }
  return owner.actor.userId === userId ? 'You' : owner.name;
}
