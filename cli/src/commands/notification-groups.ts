/**
 * `struct notification-groups …`: named sets of destinations that Struct monitors send to
 * (`notificationGroupIds` on a monitor), over the typed `/api/notification-groups` routes: Slack
 * channels and webhooks, and any other destination kinds a mode adds (`GroupDestinationKinds`).
 *
 * Bodies for create and update are the API's JSON (camelCase), read with `--file` (`-` for stdin),
 * or built from flags: `create --name --channel …` and `update --add-channel/--remove-channel …`,
 * plus the flags of the kinds a mode adds. A flag edit reads the group first and sends its
 * destinations back with the change and the read's `updatedAt`, so a newer change is refused
 * instead of overwritten; webhook secrets, and the Slack bot tokens of the
 * open-source server, come back masked and the server keeps them when the masked values are sent
 * back. Slack destinations take channel ids. A build may add fields to the Slack channels its flags
 * add (`SlackChannelSettings`: self-hosted mode's bot token). The receiver limits, the URL
 * checks, the search and the checks that keep a group in use from being deleted stay on the server.
 */

import {
  createNotificationGroupNotificationGroupsPost,
  deleteNotificationGroupNotificationGroupsGroupIdDelete,
  getNotificationGroupNotificationGroupsGroupIdGet,
  listNotificationGroupsNotificationGroupsGet,
  listNotificationGroupMonitors,
  testNotificationGroup,
  updateNotificationGroupNotificationGroupsGroupIdPatch,
} from '../observability/client.js';
import type {
  NotificationGroup,
  NotificationGroupCreate,
  NotificationGroupDestination,
  NotificationGroupUpdate,
} from '../generated/cloud.js';
import { edition, resolveCredential } from '../observability/edition.js';
import {
  canPrompt,
  CliError,
  confirm,
  info,
  isJsonOutput,
  plainText,
  result,
  usageError,
} from '../cli/runtime.js';
import { table } from '../cli/table.js';
import { selectedCommand, terminalCommand } from '../config/target.js';
import { TIMEOUTS } from '../observability/timeouts.js';
import { call, readBody } from './monitors.js';

/** What the flags of a mode's extra destination kinds add on `create`. */
export interface CreateDestinations {
  /** Whether one of its flags was given: the group then comes from flags, not --file. */
  flagged: boolean;
  /** How many destinations its flags name. */
  count: number;
  /** Its own checks, after the name and destination checks. */
  check(): void;
  /** Its destinations, after the Slack channels. */
  destinations(repeat: number | undefined): NotificationGroupDestination[];
}

/** What the flags of a mode's extra destination kinds change on `update`. */
export interface UpdateDestinations {
  /** Whether its flags change the group's destinations (the group is then read first). */
  edits: boolean;
  /** Whether a flag of its own, not naming a destination, makes the change flag-based. */
  flagged: boolean;
  /** Whether it adds destinations that --repeat applies to. */
  takesRepeat: boolean;
  /** Its own checks, after the --repeat check. */
  check(): void;
  /** Its checks against the group as read, after the Slack channel check. */
  checkGroup(group: NotificationGroup): void;
  /** Whether a saved destination stays. */
  keeps(entry: NotificationGroupDestination): boolean;
  /** Its destinations, after the kept ones and the added Slack channels. */
  destinations(
    kept: NotificationGroupDestination[],
    saved: NotificationGroupDestination[],
    repeat: number | undefined
  ): NotificationGroupDestination[];
}

/**
 * Destination kinds a mode adds besides Slack channels and webhooks: how a saved one reads, and
 * what their flags on `create` and `update` do. The core asks at fixed points, in the order its
 * own checks run, so Slack channels and webhooks behave the same with or without them.
 */
export interface GroupDestinationKinds {
  /** How a saved destination of one of these kinds reads, or undefined for any other kind. */
  describe(entry: NotificationGroupDestination): string | undefined;
  create(options: NotificationGroupsCreateOptions): CreateDestinations;
  update(options: NotificationGroupsUpdateOptions): UpdateDestinations;
}

/**
 * What a mode adds to the Slack channels its `--channel` and `--add-channel` flags add: fields of
 * each one's config besides the channel id (the open-source server's `botToken`, which it posts
 * with). The core asks only when the flags add a channel, and reads the fields once per command.
 */
export interface SlackChannelSettings {
  /** Whether one of its flags was given: the group then comes from flags, not --file. */
  flagged(options: SlackChannelOptions): boolean;
  /** Its own checks, given how many channels the flags name to add. */
  check(options: SlackChannelOptions, adding: number): void;
  /** The config fields every added channel carries. Never printed. */
  config(options: SlackChannelOptions): Promise<Record<string, string>>;
  /** A refusal of a group built from flags as it should read, or undefined to keep it. */
  explain(error: unknown, options: SlackChannelOptions): CliError | undefined;
}

/** The options of `create` or `update`, with the mode's own Slack channel flags among them. */
export type SlackChannelOptions = object;

const NO_CREATE: CreateDestinations = {
  flagged: false,
  count: 0,
  check: () => undefined,
  destinations: () => [],
};

const NO_UPDATE: UpdateDestinations = {
  edits: false,
  flagged: false,
  takesRepeat: false,
  check: () => undefined,
  checkGroup: () => undefined,
  keeps: () => true,
  destinations: () => [],
};

/** Ids go into the request path as is; real ids come from `struct notification-groups list`. */
function checkId(id: string): void {
  if (!/^[A-Za-z0-9][A-Za-z0-9-]{0,63}$/.test(id)) {
    throw usageError(
      `Give a group id (from \`${terminalCommand()} notification-groups list\`).`,
      'invalid_id'
    );
  }
}

function destination(entry: NotificationGroupDestination, kinds?: GroupDestinationKinds): string {
  // Webhook URLs arrive masked from the server (host plus `********#<tag>`).
  if (entry.type === 'webhook') return `webhook ${plainText(String(entry.config?.url ?? ''))}`;
  if (entry.type === 'pagerduty') {
    const cfg = (entry.config ?? {}) as Record<string, unknown>;
    const name =
      (typeof cfg.service_name === 'string' && cfg.service_name) ||
      (typeof cfg.serviceName === 'string' && cfg.serviceName) ||
      (typeof cfg.label === 'string' && cfg.label) ||
      (typeof cfg.service_id === 'string' && cfg.service_id) ||
      (typeof cfg.serviceId === 'string' && cfg.serviceId) ||
      '';
    const region =
      typeof cfg.region === 'string' && cfg.region.toLowerCase() === 'eu' ? 'EU' : 'US';
    return name ? `PagerDuty ${plainText(name)}` : `PagerDuty (${region})`;
  }
  const described = kinds?.describe(entry);
  if (described !== undefined) return described;
  return `Slack ${plainText(String(entry.config?.channel ?? ''))}`;
}

function destinations(group: NotificationGroup, kinds?: GroupDestinationKinds): string {
  return (group.destinations ?? []).map((entry) => destination(entry, kinds)).join('; ') || 'none';
}

/** `30m`, `1h`, `4h`: how often to remind while an alert is still firing (at most 3 times). The server enforces the minimum. */
function repeatSeconds(value: string | undefined): number | undefined {
  if (value === undefined) return undefined;
  // The flag's own syntax: a whole number of minutes or hours, at least 1m. Struct's own
  // minimum (60 seconds) is still enforced by the server.
  const match = /^(\d+)\s*([mh])$/i.exec(value.trim());
  const seconds = match ? Number(match[1]) * (match[2].toLowerCase() === 'h' ? 3600 : 60) : 0;
  if (seconds < 60) {
    throw usageError(
      '--repeat takes a whole number of minutes or hours, at least 1m, such as 30m, 1h or 4h.',
      'invalid_repeat'
    );
  }
  return seconds;
}

function slackDestination(
  channel: string,
  repeat: number | undefined,
  config: Record<string, string> = {}
): NotificationGroupDestination {
  return {
    type: 'slack',
    config: { channel: channel.trim(), ...config },
    ...(repeat !== undefined ? { repeatIntervalSeconds: repeat } : {}),
  };
}

/** Run a call that sends a group built from flags, with its refusal read as the mode's settings say. */
async function sendFlagged<T>(
  send: () => Promise<T>,
  options: SlackChannelOptions,
  slack: SlackChannelSettings | undefined
): Promise<T> {
  try {
    return await send();
  } catch (error) {
    throw slack?.explain(error, options) ?? error;
  }
}

export interface NotificationGroupsListOptions {
  query?: string;
}

export async function notificationGroupsListCommand(
  options: NotificationGroupsListOptions = {},
  kinds?: GroupDestinationKinds
): Promise<void> {
  const query = options.query?.trim() || undefined;
  const credential = await resolveCredential();
  const { groups } = await call(
    (request) =>
      listNotificationGroupsNotificationGroupsGet(query ? { query } : undefined, request),
    credential
  );
  if (isJsonOutput()) {
    result({ groups });
    return;
  }
  if (groups.length === 0) {
    info(
      query
        ? `No notification groups match "${plainText(query)}".`
        : `No notification groups yet. Create one with \`${selectedCommand()} notification-groups create --name <name> --channel <channel-id>\`.`
    );
    return;
  }
  result(
    null,
    table([
      ['ID', 'NAME', 'MONITORS', 'DESTINATIONS'],
      ...groups.map((group) => [
        group.id,
        plainText(group.name),
        String(group.monitorCount ?? 0),
        destinations(group, kinds),
      ]),
    ])
  );
}

export async function notificationGroupsUsageCommand(id: string): Promise<void> {
  checkId(id);
  const usage = await call(
    (request) => listNotificationGroupMonitors(id, request),
    await resolveCredential()
  );
  result(
    usage,
    usage.monitors.length
      ? table([
          ['ID', 'NAME'],
          ...usage.monitors.map((monitor) => [monitor.id, plainText(monitor.name)]),
        ])
      : 'No live alert rules use this group.'
  );
}

export async function notificationGroupsGetCommand(
  id: string,
  kinds?: GroupDestinationKinds
): Promise<void> {
  checkId(id);
  const credential = await resolveCredential();
  const group = await call(
    (request) => getNotificationGroupNotificationGroupsGroupIdGet(id, request),
    credential
  );
  result(
    group,
    [
      `${plainText(group.name)} (${group.id})`,
      ...(group.description ? [plainText(group.description)] : []),
      `Monitors:     ${group.monitorCount ?? 0}`,
      ...(group.destinations ?? []).map(
        (entry) =>
          `Destination:  ${destination(entry, kinds)}` +
          (entry.repeatIntervalSeconds
            ? `, reminds every ${entry.repeatIntervalSeconds}s (at most 3 times)`
            : ', no reminders')
      ),
    ].join('\n')
  );
}

export interface NotificationGroupsCreateOptions {
  file?: string;
  name?: string;
  description?: string;
  channel?: string[];
  repeat?: string;
}

/** The body of `create`, and whether flags built it. */
async function createBody(
  options: NotificationGroupsCreateOptions,
  kinds?: GroupDestinationKinds,
  slack?: SlackChannelSettings
): Promise<{ body: NotificationGroupCreate; flagged: boolean }> {
  const extra = kinds?.create(options) ?? NO_CREATE;
  const flagged =
    options.name !== undefined ||
    options.description !== undefined ||
    options.channel !== undefined ||
    extra.flagged ||
    (slack?.flagged(options) ?? false) ||
    options.repeat !== undefined;
  if (options.file !== undefined && flagged) {
    throw usageError(edition().text.groupCreateFileOrFlags);
  }
  if (!flagged) {
    return {
      body: await readBody<NotificationGroupCreate>(
        options.file,
        `${terminalCommand()} notification-groups create`,
        'group'
      ),
      flagged,
    };
  }
  const channels = options.channel ?? [];
  if (!options.name?.trim() || channels.length + extra.count === 0) {
    throw usageError(edition().text.groupCreateNeeds);
  }
  slack?.check(options, channels.length);
  extra.check();
  const repeat = repeatSeconds(options.repeat);
  const config = channels.length > 0 && slack ? await slack.config(options) : {};
  return {
    body: {
      name: options.name.trim(),
      description: options.description?.trim() || null,
      destinations: [
        ...channels.map((channel) => slackDestination(channel, repeat, config)),
        ...extra.destinations(repeat),
      ],
    },
    flagged,
  };
}

export async function notificationGroupsCreateCommand(
  options: NotificationGroupsCreateOptions,
  kinds?: GroupDestinationKinds,
  slack?: SlackChannelSettings
): Promise<void> {
  const { body, flagged } = await createBody(options, kinds, slack);
  const credential = await resolveCredential();
  const send = () =>
    call((request) => createNotificationGroupNotificationGroupsPost(body, request), credential);
  const group = flagged ? await sendFlagged(send, options, slack) : await send();
  result(group, `Created notification group "${plainText(group.name)}" (${group.id}).`);
}

export interface NotificationGroupsUpdateOptions {
  file?: string;
  name?: string;
  description?: string;
  addChannel?: string[];
  removeChannel?: string[];
  repeat?: string;
}

export async function notificationGroupsUpdateCommand(
  id: string,
  options: NotificationGroupsUpdateOptions,
  kinds?: GroupDestinationKinds,
  slack?: SlackChannelSettings
): Promise<void> {
  checkId(id);
  const adding = options.addChannel ?? [];
  const removing = (options.removeChannel ?? []).map((channel) => channel.trim());
  const extra = kinds?.update(options) ?? NO_UPDATE;
  const editsDestinations = adding.length > 0 || removing.length > 0 || extra.edits;
  const flagged =
    options.name !== undefined ||
    options.description !== undefined ||
    editsDestinations ||
    extra.flagged ||
    (slack?.flagged(options) ?? false) ||
    options.repeat !== undefined;
  if (options.file !== undefined && flagged) {
    throw usageError('Give the change as --file or as flags (--name, --add-channel, …), not both.');
  }
  if (options.repeat !== undefined && adding.length === 0 && !extra.takesRepeat) {
    throw usageError(edition().text.groupUpdateRepeatNeeds);
  }
  slack?.check(options, adding.length);
  extra.check();
  const repeat = repeatSeconds(options.repeat);
  // Read before any request, so a bad token input changes and reads nothing; only the channels
  // the group does not have yet get it.
  const config = adding.length > 0 && slack ? await slack.config(options) : {};
  const body: NotificationGroupUpdate = flagged
    ? {}
    : await readBody<NotificationGroupUpdate>(
        options.file,
        `${terminalCommand()} notification-groups update`,
        'group'
      );
  const credential = await resolveCredential();
  if (flagged) {
    if (options.name !== undefined) body.name = options.name.trim();
    if (options.description !== undefined) body.description = options.description.trim() || null;
    if (editsDestinations) {
      // The group as it is now, webhook values masked: the server keeps the saved ones.
      const current = await call(
        (request) => getNotificationGroupNotificationGroupsGroupIdGet(id, request),
        credential
      );
      const channels = new Set(
        (current.destinations ?? [])
          .filter((entry) => entry.type === 'slack')
          .map((entry) => String(entry.config?.channel ?? ''))
      );
      const missing = removing.filter((channel) => !channels.has(channel));
      if (missing.length > 0) {
        throw new CliError(
          'channel_not_in_group',
          `${missing.map(plainText).join(', ')} ${missing.length === 1 ? 'is' : 'are'} not in "${plainText(current.name)}"; nothing was changed.`
        );
      }
      const saved = current.destinations ?? [];
      extra.checkGroup(current);
      const kept = saved.filter(
        (entry) =>
          !(entry.type === 'slack' && removing.includes(String(entry.config?.channel ?? ''))) &&
          extra.keeps(entry)
      );
      const newChannels = [...new Set(adding.map((channel) => channel.trim()))].filter(
        (channel) => !channels.has(channel)
      );
      // A kept Slack channel goes back with its token masked, and the server keeps the stored one.
      const added = newChannels.map((channel) => slackDestination(channel, repeat, config));
      body.destinations = [...kept, ...added, ...extra.destinations(kept, saved, repeat)];
      // Applies only if nobody changed the group since this read, so another editor's
      // change is never silently overwritten.
      body.expectedUpdatedAt = current.updatedAt;
    }
  }
  let group: NotificationGroup;
  try {
    const send = () =>
      call(
        (request) => updateNotificationGroupNotificationGroupsGroupIdPatch(id, body, request),
        credential
      );
    group = flagged ? await sendFlagged(send, options, slack) : await send();
  } catch (error) {
    if (error instanceof CliError && error.code === 'group_changed' && body.expectedUpdatedAt) {
      throw new CliError(
        'group_changed',
        'The group changed since this command read it; nothing was saved. Run the command again.'
      );
    }
    throw error;
  }
  result(group, `Updated notification group "${plainText(group.name)}" (${group.id}).`);
}

export interface NotificationGroupsDeleteOptions {
  yes?: boolean;
}

export async function notificationGroupsDeleteCommand(
  id: string,
  options: NotificationGroupsDeleteOptions
): Promise<void> {
  checkId(id);
  const credential = await resolveCredential();
  if (!options.yes) {
    const question = canPrompt()
      ? `Delete notification group "${plainText(
          (
            await call(
              (request) => getNotificationGroupNotificationGroupsGroupIdGet(id, request),
              credential
            )
          ).name
        )}"?`
      : `Delete notification group ${id}?`;
    const ok = await confirm(question, 'Pass --yes to delete without asking.');
    if (!ok) throw new CliError('cancelled', 'Nothing was deleted.');
  }
  await call(
    (request) => deleteNotificationGroupNotificationGroupsGroupIdDelete(id, request),
    credential
  );
  result({ deleted: true, id }, `Deleted notification group ${id}.`);
}

export async function notificationGroupsTestCommand(id: string): Promise<void> {
  checkId(id);
  const credential = await resolveCredential();
  let outcome;
  try {
    outcome = await call(
      (request) =>
        testNotificationGroup(id, { ...request, timeout: TIMEOUTS.NOTIFICATION_GROUP_TEST_MS }),
      credential
    );
  } catch (error) {
    if (error instanceof CliError && error.code === 'network_error') {
      throw new CliError(
        error.code,
        `${error.message} Some destinations in notification group ${id} may already have received the test notification; check your channels before retrying (each run sends a fresh test).`,
        error.exitCode,
        error.details
      );
    }
    throw error;
  }
  if (isJsonOutput()) {
    result(outcome);
    return;
  }
  const items = outcome.results ?? [];
  const passed = items.filter((item) => item.ok).length;
  const header = outcome.ok
    ? `Notification group "${plainText(outcome.groupName)}" (${outcome.groupId}): all ${items.length} destination(s) delivered.`
    : `Notification group "${plainText(outcome.groupName)}" (${outcome.groupId}): ${passed}/${items.length} destination(s) delivered.`;
  const rows = table([
    ['TYPE', 'TARGET', 'RESULT', 'ERROR'],
    ...items.map((item) => [
      plainText(item.type),
      plainText(item.target),
      item.ok ? 'ok' : 'failed',
      item.error ? plainText(item.error) : '-',
    ]),
  ]);
  result(null, `${header}\n\n${rows}`);
}
