/**
 * `struct phone-numbers …`: the caller's verified phone numbers, which notification groups may
 * text (SMS destinations), over `/api/me/phone-numbers`.
 * `add` has Twilio Verify text a code and `verify` checks it; only then is the number stored for
 * the caller. `list --workspace` reads every number a current member verified
 * (`/api/notification-groups/phone-numbers`), the ones a group may list. Like notification groups
 * they need observability on. Number format, verification, opt-outs and Twilio errors stay on
 * the server; its typed refusals keep their code and message.
 *
 * A workspace admin adds a number for a member with `add --for <email>`
 * (`/api/pending-phone-numbers`): nothing is texted, and it waits for that
 * member to verify it from the link printed here. `pending` lists those numbers and `cancel` ends
 * one. Who may do this is the server's decision; the CLI never checks roles.
 */

import {
  addMemberPhoneNumberPendingPhoneNumbersPost,
  cancelPendingPhoneNumberPendingPhoneNumbersPendingIdDelete,
  checkPhoneVerificationMePhoneNumbersVerificationCheckPost,
  listPendingPhoneNumbersPendingPhoneNumbersGet,
  listMyPhoneNumbersMePhoneNumbersGet,
  listWorkspacePhoneNumbersNotificationGroupsPhoneNumbersGet,
  removeMyPhoneNumberMePhoneNumbersPhoneNumberDelete,
  startPhoneVerificationMePhoneNumbersVerificationPost,
} from '../generated/cloud.js';
import { ApiError } from '../api/errors.js';
import { CliError, info, isJsonOutput, plainText, result, shellArg } from '../cli/runtime.js';
import { selectedCommand, terminalCommand } from '../config/target.js';
import { resolveCredential } from '../observability/edition.js';
import { call, table } from './monitors.js';

function dateOf(timestamp: string): string {
  return timestamp.slice(0, 10);
}

function status(optedOut: boolean | undefined): string {
  return optedOut ? 'opted out' : 'active';
}

function optedOutNote(rows: { optedOut?: boolean }[]): void {
  if (rows.some((row) => row.optedOut)) {
    info(
      'An opted-out number replied STOP: Struct does not text it until its owner verifies it again ' +
        '(and replies START from the phone).'
    );
  }
}

export interface PhoneNumbersListOptions {
  workspace?: boolean;
}

export async function phoneNumbersListCommand(
  options: PhoneNumbersListOptions = {}
): Promise<void> {
  const credential = await resolveCredential();
  if (options.workspace) {
    const response = await call(
      (request) => listWorkspacePhoneNumbersNotificationGroupsPhoneNumbersGet(request),
      credential
    );
    if (isJsonOutput()) {
      result(response);
      return;
    }
    if (response.phoneNumbers.length === 0) {
      info('No member of this workspace has verified a phone number yet.');
      return;
    }
    result(
      null,
      table([
        ['NUMBER', 'OWNERS', 'VERIFIED', 'STATUS'],
        ...response.phoneNumbers.map((entry) => [
          plainText(entry.phoneNumber),
          entry.owners.map(plainText).join(', '),
          dateOf(entry.verifiedAt),
          status(entry.optedOut),
        ]),
      ])
    );
    optedOutNote(response.phoneNumbers);
    return;
  }
  const response = await call(
    (request) => listMyPhoneNumbersMePhoneNumbersGet(request),
    credential
  );
  if (isJsonOutput()) {
    result(response);
    return;
  }
  if (response.phoneNumbers.length === 0) {
    info(
      `No verified phone numbers yet. Add one with \`${selectedCommand()} phone-numbers add +14155550100\`.`
    );
    return;
  }
  result(
    null,
    table([
      ['NUMBER', 'VERIFIED', 'STATUS'],
      ...response.phoneNumbers.map((entry) => [
        plainText(entry.phoneNumber),
        dateOf(entry.verifiedAt),
        status(entry.optedOut),
      ]),
    ])
  );
  optedOutNote(response.phoneNumbers);
}

export interface PhoneNumbersAddOptions {
  for?: string;
}

export async function phoneNumbersAddCommand(
  number: string,
  options: PhoneNumbersAddOptions = {}
): Promise<void> {
  const credential = await resolveCredential();
  if (options.for !== undefined) {
    const added = await call(
      (request) =>
        addMemberPhoneNumberPendingPhoneNumbersPost(
          { member: options.for?.trim() ?? '', phoneNumber: number.trim() },
          request
        ),
      credential
    );
    const sent = plainText(added.phoneNumber);
    const member = plainText(added.member);
    if (added.status === 'already_verified' || !added.pending) {
      result(added, `${member} already verified ${sent}. Notification groups can text it.`);
      return;
    }
    result(
      added,
      `${sent} waits for ${member} to verify it. Send them this link; it works only for them, until ` +
        `${dateOf(added.pending.expiresAt)}:\n${plainText(added.pending.link)}`
    );
    return;
  }
  const started = await call(
    (request) =>
      startPhoneVerificationMePhoneNumbersVerificationPost({ phoneNumber: number.trim() }, request),
    credential
  );
  // The server's E.164 form of what was typed, such as `+14155550100` for `+1 415 555 0100`.
  const sent = plainText(started.phoneNumber);
  result(
    started,
    `Code sent to ${sent}. Run: ${selectedCommand()} phone-numbers verify ${shellArg(sent)} --code <code>`
  );
}

export interface PhoneNumbersVerifyOptions {
  code: string;
}

export async function phoneNumbersVerifyCommand(
  number: string,
  options: PhoneNumbersVerifyOptions
): Promise<void> {
  const credential = await resolveCredential();
  const verified = await call(
    (request) =>
      checkPhoneVerificationMePhoneNumbersVerificationCheckPost(
        { phoneNumber: number.trim(), code: options.code.trim() },
        request
      ),
    credential
  );
  result(
    verified,
    `Verified ${plainText(verified.phoneNumber)}. Notification groups in this workspace can text it now.`
  );
}

export async function phoneNumbersRemoveCommand(number: string): Promise<void> {
  const phoneNumber = number.trim();
  const credential = await resolveCredential();
  try {
    await call(
      // `+` and any other character go into the path encoded.
      (request) =>
        removeMyPhoneNumberMePhoneNumbersPhoneNumberDelete(
          encodeURIComponent(phoneNumber),
          request
        ),
      credential
    );
  } catch (error) {
    // The route's own 404, not the bare "Not found" of a route this server lacks.
    if (error instanceof ApiError && error.status === 404 && error.detail !== 'Not found') {
      throw new CliError(
        'phone_number_not_found',
        `${plainText(phoneNumber)} is not one of your phone numbers (see \`${terminalCommand()} phone-numbers list\`); nothing was removed.`
      );
    }
    throw error;
  }
  result(
    { deleted: true, phoneNumber },
    `Removed ${plainText(phoneNumber)}. Groups stop texting it unless another member verified it.`
  );
}

export async function phoneNumbersPendingCommand(): Promise<void> {
  const credential = await resolveCredential();
  const response = await call(
    (request) => listPendingPhoneNumbersPendingPhoneNumbersGet(request),
    credential
  );
  if (isJsonOutput()) {
    result(response);
    return;
  }
  if (response.pendingPhoneNumbers.length === 0) {
    info('No numbers wait for a member to verify them.');
    return;
  }
  result(
    null,
    table([
      ['ID', 'NUMBER', 'MEMBER', 'ADDED BY', 'EXPIRES'],
      ...response.pendingPhoneNumbers.map((entry) => [
        plainText(entry.id),
        plainText(entry.phoneNumber),
        plainText(entry.member),
        plainText(entry.addedBy),
        dateOf(entry.expiresAt),
      ]),
    ])
  );
  info(
    `Each link is in --json output, or run \`${selectedCommand()} phone-numbers add <number> --for <email>\` again.`
  );
}

export async function phoneNumbersCancelCommand(id: string): Promise<void> {
  const pendingId = id.trim();
  const credential = await resolveCredential();
  await call(
    (request) =>
      cancelPendingPhoneNumberPendingPhoneNumbersPendingIdDelete(
        encodeURIComponent(pendingId),
        request
      ),
    credential
  );
  result({ deleted: true, id: pendingId }, 'Cancelled. Its link no longer works.');
}
