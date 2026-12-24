/**
 * iMessage and SMS destinations for `struct notification-groups` (hosted Struct only).
 *
 * An iMessage recipient is a member who connected iMessage (by email or user id) or an iMessage
 * group chat (by chat id, from `imessage-recipients`); the server checks each one and names it.
 * SMS numbers are E.164 numbers a member verified (`struct phone-numbers`); which numbers are
 * verified stays on the server. `create --imessage … --sms …` and
 * `update --add-imessage/--remove-imessage/--sms/--no-sms …` add them to the Slack channels and
 * webhooks the shared notification group commands handle.
 */

import type { Command } from 'commander';
import {
  listImessageRecipientsImessageRecipientsGet,
  listPagerDutyServices,
} from '../generated/cloud.js';
import type { NotificationGroupDestination } from '../generated/cloud.js';
import { CliError, info, isJsonOutput, plainText, result, usageError } from '../cli/runtime.js';
import { table } from '../cli/table.js';
import { collectValues } from '../cli/validation.js';
import { selectedCommand } from '../config/target.js';
import { resolveCredential } from '../observability/edition.js';
import type { NotificationGroupExtras } from '../observability/register.js';
import { call } from './monitors.js';
import type {
  NotificationGroupsCreateOptions,
  NotificationGroupsUpdateOptions,
} from './notification-groups.js';

interface RecipientCreateOptions extends NotificationGroupsCreateOptions {
  imessage?: string[];
  imessageChat?: string[];
  investigate?: boolean;
  sms?: string[];
  pagerdutyService?: string[];
}

interface RecipientUpdateOptions extends NotificationGroupsUpdateOptions {
  addImessage?: string[];
  addImessageChat?: string[];
  removeImessage?: string[];
  investigate?: boolean;
  /** The --sms numbers, or false with --no-sms (remove every SMS destination). */
  sms?: string[] | false;
  addPagerdutyService?: string[];
  removePagerdutyService?: string[];
}

function field(entry: NotificationGroupDestination, key: string): string {
  const value = (entry.config as Record<string, unknown> | undefined)?.[key];
  return typeof value === 'string' ? value : '';
}

function numberList(numbers: unknown): string {
  return Array.isArray(numbers)
    ? numbers.map((number) => plainText(String(number))).join(', ')
    : '';
}

/** Trimmed numbers without repeats, in order. Their format and verification are checked by Struct. */
function phoneNumbers(values: string[]): string[] {
  return [...new Set(values.map((value) => value.trim()))];
}

function smsDestination(
  numbers: string[],
  repeat: number | undefined
): NotificationGroupDestination {
  return {
    type: 'sms',
    config: { numbers },
    ...(repeat !== undefined ? { repeatIntervalSeconds: repeat } : {}),
  };
}

/**
 * `--sms` without `--repeat`: a number already in the group keeps its own SMS destination's
 * interval; a new number takes the group's SMS interval when every SMS destination has the same
 * one (no SMS destination yet: no reminders). When they differ, a new number needs `--repeat`,
 * so no number's reminders change because another number was listed with it.
 */
function smsDestinationsKeepingIntervals(
  numbers: string[],
  current: NotificationGroupDestination[]
): NotificationGroupDestination[] {
  const intervalOf = new Map<string, number | null>();
  for (const entry of current) {
    const listed = (entry.config as { numbers?: unknown } | undefined)?.numbers;
    for (const number of Array.isArray(listed) ? listed : []) {
      intervalOf.set(String(number), entry.repeatIntervalSeconds ?? null);
    }
  }
  const intervals = new Set(current.map((entry) => entry.repeatIntervalSeconds ?? null));
  const byInterval = new Map<number | null, string[]>();
  for (const number of numbers) {
    let interval: number | null;
    if (intervalOf.has(number)) {
      interval = intervalOf.get(number) ?? null;
    } else if (intervals.size <= 1) {
      interval = intervals.size === 1 ? ([...intervals][0] ?? null) : null;
    } else {
      throw usageError(
        "The group's SMS numbers have different reminder intervals, so a new number needs one: add --repeat.",
        'repeat_required'
      );
    }
    byInterval.set(interval, [...(byInterval.get(interval) ?? []), number]);
  }
  return [...byInterval].map(([interval, listed]) => smsDestination(listed, interval ?? undefined));
}

/** A person (an email or a Struct user id) or a group chat (its chat id). */
function imessageDestination(
  kind: 'person' | 'chat',
  value: string,
  investigate: boolean,
  repeat: number | undefined
): NotificationGroupDestination {
  const target = value.trim();
  const who =
    kind === 'chat'
      ? { chat_id: target }
      : target.includes('@')
        ? { email: target.toLowerCase() }
        : { user_id: target };
  return {
    type: 'imessage',
    config: { ...who, investigate },
    ...(repeat !== undefined ? { repeatIntervalSeconds: repeat } : {}),
  };
}

/**
 * Each recipient once, in order: `--imessage alice@acme.dev --imessage ALICE@acme.dev` names one
 * person, and the server refuses a list that names anyone twice. An email and a user id for the
 * same person are left for the server to match.
 */
function uniqueRecipients(entries: NotificationGroupDestination[]): NotificationGroupDestination[] {
  const seen = new Set<string>();
  return entries.filter((entry) => {
    const email = field(entry, 'email');
    const key = email
      ? `email:${email.toLowerCase()}`
      : field(entry, 'user_id')
        ? `user:${field(entry, 'user_id')}`
        : `chat:${field(entry, 'chat_id')}`;
    if (seen.has(key)) return false;
    seen.add(key);
    return true;
  });
}

/** Whether a saved iMessage destination is the recipient `value` names (email, user id or chat id). */
function namesRecipient(entry: NotificationGroupDestination, value: string): boolean {
  if (entry.type !== 'imessage') return false;
  const wanted = value.trim().toLowerCase();
  return [field(entry, 'email'), field(entry, 'user_id'), field(entry, 'chat_id')].some(
    (known) => known !== '' && known.toLowerCase() === wanted
  );
}

/** Who iMessage destinations can name: members (and whether they connected iMessage), and the
 * group chats Struct is in that you are in. */
export async function notificationGroupsIMessageRecipientsCommand(): Promise<void> {
  const credential = await resolveCredential();
  const recipients = await call(
    (request) => listImessageRecipientsImessageRecipientsGet(request),
    credential
  );
  if (isJsonOutput()) {
    result(recipients);
    return;
  }
  if (!recipients.enabled) {
    info("iMessage isn't on for this workspace, so a notification group can't text anyone yet.");
  }
  const members = recipients.people ?? [];
  const groupChats = recipients.chats ?? [];
  const people = table([
    ['USER ID', 'NAME', 'EMAIL', 'IMESSAGE'],
    ...members.map((person) => [
      person.userId,
      plainText(person.name ?? ''),
      plainText(person.email),
      person.connected ? 'connected' : 'not connected',
    ]),
  ]);
  const chats =
    groupChats.length === 0
      ? 'No iMessage group chats with Struct that you are in.'
      : table([
          ['CHAT ID', 'NAME', 'MEMBERS', 'STATE'],
          ...groupChats.map((chat) => [
            chat.chatId,
            plainText(chat.name),
            plainText((chat.members ?? []).join(', ')),
            chat.active ? 'active' : 'paused',
          ]),
        ]);
  result(null, `${people}\n\n${chats}`);
}

/** PagerDuty service destination for a connected PagerDuty OAuth account. */
function pagerDutyServiceDestination(
  serviceId: string,
  repeat: number | undefined
): NotificationGroupDestination {
  return {
    type: 'pagerduty',
    config: { serviceId: serviceId.trim() },
    ...(repeat !== undefined ? { repeatIntervalSeconds: repeat } : {}),
  };
}

function pagerDutyServiceId(entry: NotificationGroupDestination): string {
  if (entry.type !== 'pagerduty') return '';
  return field(entry, 'service_id') || field(entry, 'serviceId');
}

function namesPagerDutyService(entry: NotificationGroupDestination, value: string): boolean {
  const id = pagerDutyServiceId(entry);
  return id !== '' && id.toLowerCase() === value.trim().toLowerCase();
}

function uniquePagerDutyServices(values: string[]): string[] {
  const seen = new Set<string>();
  const out: string[] = [];
  for (const raw of values) {
    const trimmed = raw.trim();
    if (!trimmed) continue;
    const key = trimmed.toLowerCase();
    if (seen.has(key)) continue;
    seen.add(key);
    out.push(trimmed);
  }
  return out;
}

/** PagerDuty services available from the workspace's connected PagerDuty account. */
export async function notificationGroupsPagerDutyServicesCommand(
  options: { query?: string } = {}
): Promise<void> {
  const credential = await resolveCredential();
  const response = await call(
    (request) =>
      listPagerDutyServices(options.query ? { query: options.query } : undefined, request),
    credential
  );
  if (isJsonOutput()) {
    result(response);
    return;
  }
  if (!response.connected) {
    info(
      `PagerDuty is not connected in this workspace. Run \`${selectedCommand()} connect pagerduty\`, or configure a manual Events API v2 routingKey via \`--file\`.`
    );
    result(null, 'PagerDuty not connected.');
    return;
  }
  const services = response.services ?? [];
  if (services.length === 0) {
    result(null, 'No PagerDuty services found.');
    return;
  }
  result(
    null,
    table([
      ['SERVICE ID', 'NAME', 'URL'],
      ...services.map((svc) => [svc.id, plainText(svc.name), plainText(svc.htmlUrl ?? '')]),
    ])
  );
}

/** SMS flags shared by `notification-groups create` and `update`. */
function groupSmsFlags(command: Command, update: boolean): Command {
  command.option(
    '--sms <number>',
    update
      ? 'text this verified number (E.164); repeat for more; replaces the SMS numbers'
      : 'text this verified number (E.164); repeat for more',
    collectValues
  );
  if (update) command.option('--no-sms', 'stop texting: remove the SMS numbers');
  return command;
}

/** iMessage recipients, SMS numbers, and connected PagerDuty services on notification groups. */
export const GROUP_RECIPIENTS: NotificationGroupExtras = {
  kinds: {
    describe(entry) {
      if (entry.type === 'imessage') {
        const chat = field(entry, 'chat_id');
        const who =
          field(entry, 'label') || field(entry, 'email') || field(entry, 'user_id') || chat || '';
        const looks = entry.config?.investigate === true ? ', looks into it' : '';
        return `iMessage ${plainText(who)} (${chat ? 'group chat' : 'person'}${looks})`;
      }
      if (entry.type === 'sms') return `SMS ${numberList(entry.config?.numbers)}`;
      return undefined;
    },
    create(options: RecipientCreateOptions) {
      const people = options.imessage ?? [];
      const chats = options.imessageChat ?? [];
      const numbers = options.sms ?? [];
      const pdServices = uniquePagerDutyServices(options.pagerdutyService ?? []);
      return {
        flagged:
          options.imessage !== undefined ||
          options.imessageChat !== undefined ||
          options.investigate !== undefined ||
          options.sms !== undefined ||
          options.pagerdutyService !== undefined,
        count: people.length + chats.length + numbers.length + pdServices.length,
        check: () => {
          if (options.investigate && people.length + chats.length === 0) {
            throw usageError(
              '--investigate applies to --imessage and --imessage-chat recipients; add one.'
            );
          }
        },
        destinations: (repeat) => {
          const investigate = options.investigate === true;
          return [
            ...uniqueRecipients([
              ...people.map((person) => imessageDestination('person', person, investigate, repeat)),
              ...chats.map((chat) => imessageDestination('chat', chat, investigate, repeat)),
            ]),
            ...(numbers.length ? [smsDestination(phoneNumbers(numbers), repeat)] : []),
            ...pdServices.map((serviceId) => pagerDutyServiceDestination(serviceId, repeat)),
          ];
        },
      };
    },
    update(options: RecipientUpdateOptions) {
      const addingPeople = options.addImessage ?? [];
      const addingChats = options.addImessageChat ?? [];
      const removingRecipients = (options.removeImessage ?? []).map((value) => value.trim());
      const addingRecipients = addingPeople.length + addingChats.length;
      const addingPdServices = uniquePagerDutyServices(options.addPagerdutyService ?? []);
      const removingPdServices = uniquePagerDutyServices(options.removePagerdutyService ?? []);
      const sms = options.sms ? phoneNumbers(options.sms) : undefined;
      const removesSms = options.sms === false;
      return {
        edits:
          addingRecipients > 0 ||
          removingRecipients.length > 0 ||
          addingPdServices.length > 0 ||
          removingPdServices.length > 0 ||
          sms !== undefined ||
          removesSms,
        flagged: options.investigate !== undefined,
        takesRepeat: addingRecipients > 0 || addingPdServices.length > 0 || sms !== undefined,
        check: () => {
          if (options.investigate && addingRecipients === 0) {
            throw usageError(
              '--investigate applies to the --add-imessage and --add-imessage-chat recipients; add one.'
            );
          }
        },
        checkGroup: (current) => {
          const saved = current.destinations ?? [];
          const unknown = removingRecipients.filter(
            (value) => !saved.some((entry) => namesRecipient(entry, value))
          );
          if (unknown.length > 0) {
            throw new CliError(
              'recipient_not_in_group',
              `${unknown.map(plainText).join(', ')} ${unknown.length === 1 ? 'is' : 'are'} not an iMessage recipient of "${plainText(current.name)}"; nothing was changed.`
            );
          }
          const unknownPd = removingPdServices.filter(
            (value) => !saved.some((entry) => namesPagerDutyService(entry, value))
          );
          if (unknownPd.length > 0) {
            throw new CliError(
              'pagerduty_service_not_in_group',
              `${unknownPd.map(plainText).join(', ')} ${unknownPd.length === 1 ? 'is' : 'are'} not a PagerDuty service of "${plainText(current.name)}"; nothing was changed.`
            );
          }
        },
        keeps: (entry) =>
          !removingRecipients.some((value) => namesRecipient(entry, value)) &&
          !removingPdServices.some((value) => namesPagerDutyService(entry, value)) &&
          // --sms replaces the group's SMS numbers with the ones it lists; --no-sms drops them.
          !((sms !== undefined || removesSms) && entry.type === 'sms'),
        destinations: (kept, saved, repeat) => {
          const currentSms = saved.filter((entry) => entry.type === 'sms');
          const investigate = options.investigate === true;
          const recipients = uniqueRecipients([
            ...addingPeople.map((person) =>
              imessageDestination('person', person, investigate, repeat)
            ),
            ...addingChats.map((chat) => imessageDestination('chat', chat, investigate, repeat)),
          ]).filter((entry) => {
            const named =
              field(entry, 'email') || field(entry, 'user_id') || field(entry, 'chat_id');
            return !kept.some((existing) => namesRecipient(existing, named));
          });
          const addedPd = addingPdServices
            .filter(
              (serviceId) => !kept.some((existing) => namesPagerDutyService(existing, serviceId))
            )
            .map((serviceId) => pagerDutyServiceDestination(serviceId, repeat));
          return [
            ...recipients,
            ...addedPd,
            // With --repeat every listed number gets it; without, each keeps its own interval.
            ...(sms === undefined
              ? []
              : repeat !== undefined
                ? [smsDestination(sms, repeat)]
                : smsDestinationsKeepingIntervals(sms, currentSms)),
          ];
        },
      };
    },
  },
  createFlags(command) {
    groupSmsFlags(command, false)
      .option(
        '--pagerduty-service <service-id>',
        'a PagerDuty service id from the connected PagerDuty account; repeat for more',
        collectValues
      )
      .option(
        '--imessage <email>',
        'a member who connected iMessage (email or user id) to text; repeat for more',
        collectValues
      )
      .option(
        '--imessage-chat <chat-id>',
        'an iMessage group chat with Struct that you are in; repeat for more',
        collectValues
      )
      .option('--investigate', 'have the iMessage recipients’ teammate look into each alert');
  },
  updateFlags(command) {
    groupSmsFlags(command, true)
      .option(
        '--add-pagerduty-service <service-id>',
        'add a PagerDuty service id from the connected PagerDuty account; repeat for more',
        collectValues
      )
      .option(
        '--remove-pagerduty-service <service-id>',
        'remove a PagerDuty service id; repeat for more',
        collectValues
      )
      .option(
        '--add-imessage <email>',
        'add a member who connected iMessage (email or user id); repeat for more',
        collectValues
      )
      .option(
        '--add-imessage-chat <chat-id>',
        'add an iMessage group chat with Struct that you are in; repeat for more',
        collectValues
      )
      .option(
        '--remove-imessage <email-or-chat-id>',
        'remove an iMessage recipient by email, user id or chat id; repeat for more',
        collectValues
      )
      .option('--investigate', 'have the added iMessage recipients’ teammate look into each alert');
  },
  commands(group) {
    group
      .command('imessage-recipients')
      .description(
        'List who iMessage destinations can name: members (connected or not) and your group chats with Struct'
      )
      .action(async () => {
        await notificationGroupsIMessageRecipientsCommand();
      });
    group
      .command('pagerduty-services')
      .description('List PagerDuty services from the workspace PagerDuty connection')
      .option('--query <text>', 'filter services by name')
      .action(async (options: { query?: string }) => {
        await notificationGroupsPagerDutyServicesCommand(options);
      });
  },
};
