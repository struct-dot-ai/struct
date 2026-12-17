import type {
  NotificationGroup,
  NotificationGroupDestination,
  NotificationGroupTestDestinationResult,
} from './models';

/** The link parameter naming the group open in the Notifications tab's panel (an id, or `new`). */
export const GROUP_PARAM = 'group';

/** The Notifications tab, with one group's panel open when its id is given. */
export function groupsHref(groupId?: string | null): string {
  const params = new URLSearchParams({ tab: 'notifications' });
  if (groupId) params.set(GROUP_PARAM, groupId);
  return `/monitors?${params}`;
}

export const DESTINATION_KINDS = ['slack', 'webhook', 'sms', 'imessage', 'pagerduty'] as const;
export type DestinationKind = (typeof DESTINATION_KINDS)[number];
export type PagerDutyMode = 'service' | 'routing_key';
export type PagerDutyRegion = 'us' | 'eu';

export const DESTINATION_KIND_WORDS: Record<DestinationKind, string> = {
  slack: 'Slack',
  webhook: 'Webhook',
  sms: 'SMS',
  imessage: 'iMessage',
  pagerduty: 'PagerDuty',
};

/** A group reaches at most 20 receivers (the server's limit). */
export const MAX_GROUP_RECEIVERS = 20;

/** Remind choices: once, every hour, every four hours. */
export const REMIND_CHOICES = [
  { seconds: 0, label: 'Once' },
  { seconds: 3600, label: 'Every 1 hour' },
  { seconds: 14_400, label: 'Every 4 hours' },
] as const;

/** How often a destination is reminded, in words; a stored 8 or 24 hours reads as itself. */
export function remindWords(seconds: number | null | undefined): string {
  if (!seconds) {
    return 'Once';
  }
  if (seconds % 3600 === 0) {
    const hours = seconds / 3600;
    return `Every ${hours} ${hours === 1 ? 'hour' : 'hours'}`;
  }
  const minutes = Math.round(seconds / 60);
  return `Every ${minutes} min`;
}

function text(value: unknown): string {
  return typeof value === 'string' ? value.trim() : '';
}

function configOf(destination: NotificationGroupDestination): Record<string, unknown> {
  return (destination.config ?? {}) as Record<string, unknown>;
}

/** An SMS destination's numbers. */
export function smsNumbers(destination: NotificationGroupDestination): string[] {
  const listed = configOf(destination).numbers;
  return Array.isArray(listed)
    ? listed.filter((number): number is string => typeof number === 'string')
    : [];
}

function webhookHost(url: string): string {
  try {
    return new URL(url).host || url;
  } catch {
    return url;
  }
}

/** One destination as the panel lists it: an SMS destination is a row per number. */
export type DestinationRow = {
  key: string;
  kind: DestinationKind;
  /** Where it goes, for people: a Slack channel id (named by the caller), a host, a number, a name. */
  where: string;
  /** What identifies the receiver: a channel id, the webhook's address, a number, a person or chat. */
  receiver: string;
  /** The destination it belongs to, by place in the group's list. */
  index: number;
  /** For an SMS row, its number. */
  number?: string;
  /** For an iMessage row: what the teammate does when told. */
  note?: string;
  remindSeconds: number | null;
};

/** What the teammate does with an alert it texts. */
export const INVESTIGATE_WORDS = {
  tell: 'Tell them',
  investigate: 'Tell them and look into it',
} as const;

export function destinationRows(
  destinations: readonly NotificationGroupDestination[]
): DestinationRow[] {
  return destinations.flatMap((destination, index): DestinationRow[] => {
    const config = configOf(destination);
    const remindSeconds = destination.repeatIntervalSeconds ?? null;
    switch (destination.type) {
      case 'slack': {
        const channel = text(config.channel);
        return [
          {
            key: `slack:${index}`,
            kind: 'slack',
            where: channel,
            receiver: channel,
            index,
            remindSeconds,
          },
        ];
      }
      case 'webhook': {
        const url = text(config.url);
        return [
          {
            key: `webhook:${index}`,
            kind: 'webhook',
            where: webhookHost(url),
            receiver: url,
            index,
            remindSeconds,
          },
        ];
      }
      case 'sms':
        return smsNumbers(destination).map((number) => ({
          key: `sms:${index}:${number}`,
          kind: 'sms',
          where: number,
          receiver: number,
          index,
          number,
          remindSeconds,
        }));
      case 'imessage': {
        const id = text(config.chat_id) || text(config.user_id) || text(config.email);
        return [
          {
            key: `imessage:${index}`,
            kind: 'imessage',
            where: text(config.label) || id,
            receiver: id,
            index,
            note:
              config.investigate === true ? INVESTIGATE_WORDS.investigate : INVESTIGATE_WORDS.tell,
            remindSeconds,
          },
        ];
      }
      case 'pagerduty': {
        const serviceId = text(config.service_id) || text(config.serviceId);
        const serviceName = text(config.service_name) || text(config.serviceName);
        const label = text(config.label);
        const routingKey = text(config.routing_key) || text(config.routingKey);
        const regionLabel = text(config.region).toLowerCase() === 'eu' ? 'EU' : 'US';
        const where = serviceName || label || serviceId || `PagerDuty (${regionLabel})`;
        const note = serviceId
          ? `${regionLabel} · Connected service`
          : `${regionLabel} · Routing key (hidden)`;
        return [
          {
            key: `pagerduty:${index}`,
            kind: 'pagerduty',
            where,
            receiver: serviceId || routingKey,
            index,
            note,
            remindSeconds,
          },
        ];
      }
      default:
        return [];
    }
  });
}

/** The group's destinations without one row (an SMS number leaves its destination's list). */
export function withoutRow(
  destinations: readonly NotificationGroupDestination[],
  row: DestinationRow
): NotificationGroupDestination[] {
  return destinations.flatMap((destination, index) => {
    if (index !== row.index) {
      return [destination];
    }
    if (row.kind !== 'sms') {
      return [];
    }
    const numbers = smsNumbers(destination).filter((number) => number !== row.number);
    return numbers.length
      ? [{ ...destination, config: { ...configOf(destination), numbers } }]
      : [];
  });
}

/** A destination being added: its kind, which one, and how often it reminds. */
export type DestinationDraft = {
  kind: DestinationKind;
  /** A Slack channel id, a webhook's address, a number, a person/chat id, or a PagerDuty service id / routing key. */
  value: string;
  botToken?: string;
  /** For iMessage: whether `value` is a chat, and whether the teammate looks into the alert. */
  chat?: boolean;
  investigate?: boolean;
  /** For PagerDuty: connected service picker vs manual Events API v2 routing key. */
  pagerdutyMode?: PagerDutyMode;
  region?: PagerDutyRegion;
  /** What to call it until the server names it (or manual PagerDuty display label). */
  label?: string;
  remindSeconds: number;
};

/** The draft as the API's destination. */
export function draftDestination(draft: DestinationDraft): NotificationGroupDestination {
  const value = draft.value.trim();
  const repeatIntervalSeconds = draft.remindSeconds > 0 ? draft.remindSeconds : null;
  switch (draft.kind) {
    case 'slack':
      return {
        type: 'slack',
        config: { channel: value, ...(draft.botToken ? { botToken: draft.botToken.trim() } : {}) },
        repeatIntervalSeconds,
      };
    case 'webhook':
      return { type: 'webhook', config: { url: value }, repeatIntervalSeconds };
    case 'sms':
      return { type: 'sms', config: { numbers: [value] }, repeatIntervalSeconds };
    case 'imessage':
      return {
        type: 'imessage',
        config: draft.chat
          ? { chat_id: value, investigate: Boolean(draft.investigate) }
          : { user_id: value, investigate: Boolean(draft.investigate) },
        repeatIntervalSeconds,
      };
    case 'pagerduty': {
      if (draft.pagerdutyMode === 'routing_key') {
        const label = draft.label?.trim();
        return {
          type: 'pagerduty',
          config: {
            routingKey: value,
            region: draft.region ?? 'us',
            ...(label ? { label } : {}),
          },
          repeatIntervalSeconds,
        };
      }
      return {
        type: 'pagerduty',
        config: { serviceId: value },
        repeatIntervalSeconds,
      };
    }
  }
}

/** Whether a PagerDuty routing key is a 32-character hexadecimal Events API v2 key. */
export function isPagerDutyRoutingKey(value: string): boolean {
  return /^[0-9a-fA-F]{32}$/.test(value.trim());
}

/** Whether a webhook's address can be sent: an `https://` address with a host. */
export function isWebhookAddress(value: string): boolean {
  try {
    const url = new URL(value.trim());
    return url.protocol === 'https:' && url.host.length > 0;
  } catch {
    return false;
  }
}

/** Whether the group already reaches this receiver. */
export function hasReceiver(rows: readonly DestinationRow[], draft: DestinationDraft): boolean {
  const value = draft.value.trim();
  return rows.some((row) => row.kind === draft.kind && row.receiver === value);
}

/** Whether the draft names a receiver the group does not reach yet. */
export function canAddDraft(rows: readonly DestinationRow[], draft: DestinationDraft): boolean {
  const value = draft.value.trim();
  if (!value || hasReceiver(rows, draft) || rows.length >= MAX_GROUP_RECEIVERS) {
    return false;
  }
  if (draft.kind === 'webhook') {
    return isWebhookAddress(value);
  }
  if (draft.kind === 'pagerduty' && draft.pagerdutyMode === 'routing_key') {
    return isPagerDutyRoutingKey(value);
  }
  return true;
}

function plural(count: number, word: string): string {
  return `${count} ${word}${count === 1 ? '' : 's'}`;
}

/** The table's Destinations cell: "2 Slack channels, 1 webhook, 3 SMS numbers". */
export function destinationsText(group: Pick<NotificationGroup, 'destinations'>): string {
  const rows = destinationRows(group.destinations ?? []);
  const count = (kind: DestinationKind) => rows.filter((row) => row.kind === kind).length;
  const parts = [
    count('slack') ? plural(count('slack'), 'Slack channel') : '',
    count('webhook') ? plural(count('webhook'), 'webhook') : '',
    count('sms') ? plural(count('sms'), 'SMS number') : '',
    count('imessage') ? `${count('imessage')} iMessage` : '',
    count('pagerduty') ? plural(count('pagerduty'), 'PagerDuty service') : '',
  ].filter(Boolean);
  return parts.join(', ') || 'No destinations';
}

/** "Used by": how many monitors send to it; empty while unknown. */
export function usedByText(count: number | null | undefined): string {
  if (count === null || count === undefined) {
    return '';
  }
  return count === 0 ? 'No monitors' : plural(count, 'monitor');
}

/** A group matches the search by name, description or where it sends. */
export function groupMatches(group: NotificationGroup, q: string): boolean {
  const term = q.trim().toLowerCase();
  if (!term) {
    return true;
  }
  const where = destinationRows(group.destinations ?? []).map(
    (row) => `${row.where} ${row.receiver}`
  );
  return [group.name, group.description ?? '', ...where].join(' ').toLowerCase().includes(term);
}

/** Whether another group already has this name (the server refuses it; names compare as typed). */
export function nameTaken(
  groups: ReadonlyArray<Pick<NotificationGroup, 'id' | 'name'>>,
  name: string
): boolean {
  const wanted = name.trim();
  return wanted !== '' && groups.some((group) => group.name.trim() === wanted);
}

/**
 * The groups as last read, with one group as a write answered it: in its place, or where the
 * list's name order puts it when the list does not have it yet (a group just made). A write's
 * answer is the newest read of its group, so the panel and the next write use it even when reading
 * the list again fails.
 */
export function withSavedGroup(
  groups: readonly NotificationGroup[],
  saved: NotificationGroup
): NotificationGroup[] {
  if (groups.some((group) => group.id === saved.id)) {
    return groups.map((group) => (group.id === saved.id ? saved : group));
  }
  const at = groups.findIndex((group) => group.name.localeCompare(saved.name) > 0);
  return at < 0 ? [...groups, saved] : [...groups.slice(0, at), saved, ...groups.slice(at)];
}

/** The groups as last read, without one that was deleted. */
export function withoutGroup(
  groups: readonly NotificationGroup[],
  groupId: string
): NotificationGroup[] {
  return groups.filter((group) => group.id !== groupId);
}

/**
 * A description being typed, against the version of the group it was started from (`base`).
 * `refused` is the text the server refused because someone saved the group since; while it is set
 * the panel says so, and leaving the field saves nothing until the person acts on it.
 */
export type DescriptionDraft = {
  text: string;
  base: string;
  dirty: boolean;
  refused: string | null;
};

/** The group's saved description, untouched. */
export function savedDescription(
  group: Pick<NotificationGroup, 'description' | 'updatedAt'>
): DescriptionDraft {
  return { text: group.description ?? '', base: group.updatedAt, dirty: false, refused: null };
}

/**
 * The draft once the group was read again: an untouched one follows the read; a typed one keeps
 * its text and the version it was started from, so saving it cannot overwrite what changed.
 */
export function followRead(
  draft: DescriptionDraft,
  group: Pick<NotificationGroup, 'description' | 'updatedAt'>
): DescriptionDraft {
  return draft.dirty ? draft : savedDescription(group);
}

/**
 * What a save of the draft does: keep it as it is, show the group's own text again (the draft says
 * what the group already says), or send it. Leaving the field or Enter (`leave`) sends it against
 * the version it was started from. Once the server refused it because someone saved since, leaving
 * the field sends nothing: only Save mine (`mine`), or a change to the text made after being told,
 * sends it, against the group as now read; Keep theirs drops it.
 */
export type DescriptionStep =
  | { kind: 'keep' }
  | { kind: 'reset' }
  | { kind: 'send'; description: string | null; expectedUpdatedAt: string };

export function descriptionSave(
  draft: DescriptionDraft,
  group: Pick<NotificationGroup, 'description' | 'updatedAt'>,
  how: 'leave' | 'mine' = 'leave'
): DescriptionStep {
  if (!draft.dirty) {
    return { kind: 'keep' };
  }
  const description = draft.text.trim();
  if (description === (group.description ?? '').trim()) {
    return { kind: 'reset' };
  }
  if (draft.refused === null) {
    return { kind: 'send', description: description || null, expectedUpdatedAt: draft.base };
  }
  if (how === 'leave' && draft.text === draft.refused) {
    return { kind: 'keep' };
  }
  return { kind: 'send', description: description || null, expectedUpdatedAt: group.updatedAt };
}

/** Said beside an iMessage recipient whose unconfirmed alerts can't fall back to SMS. */
export const NO_FALLBACK_WORDS = 'no phone to fall back to';

/**
 * What a test send found for each row: "Accepted", or why the send failed. The server sends once
 * to each receiver, in the order the rows first name it, and names each result only as people read
 * it (a webhook's host, a person's name), which two receivers can share. So each receiver takes the
 * first result left of its kind that names it, a receiver listed again shares that result, and a
 * receiver no result names (a hidden address) takes the first result left of its kind.
 */
export function testOutcomes(
  rows: readonly DestinationRow[],
  results: readonly NotificationGroupTestDestinationResult[]
): Map<string, { ok: boolean; text: string }> {
  const receiver = (row: DestinationRow) => `${row.kind}:${row.receiver}`;
  const names = (row: DestinationRow, result: NotificationGroupTestDestinationResult) =>
    result.type === row.kind && (result.target === row.receiver || result.target === row.where);
  const sameKind = (row: DestinationRow, result: NotificationGroupTestDestinationResult) =>
    result.type === row.kind;
  const firsts = rows.filter(
    (row, at) => rows.findIndex((other) => receiver(other) === receiver(row)) === at
  );
  const taken = new Set<number>();
  const found = new Map<string, NotificationGroupTestDestinationResult>();
  for (const fits of [names, sameKind]) {
    for (const row of firsts) {
      if (found.has(receiver(row))) {
        continue;
      }
      const at = results.findIndex((result, index) => !taken.has(index) && fits(row, result));
      if (at >= 0) {
        taken.add(at);
        found.set(receiver(row), results[at]);
      }
    }
  }
  const outcomes = new Map<string, { ok: boolean; text: string }>();
  for (const row of rows) {
    const result = found.get(receiver(row));
    if (result) {
      // `ok` means the provider or the teammate's queue took it, not that a phone showed it.
      outcomes.set(row.key, {
        ok: result.ok,
        text: result.ok
          ? 'Accepted'
          : `Send failed: ${result.error ?? result.errorCode ?? 'the send failed'}`,
      });
    }
  }
  return outcomes;
}
