/**
 * `struct members list|invite|invites|set-role|remove`: who is in the workspace, and inviting
 * people, changing roles and removing people.
 *
 * - `list` reads the typed `GET /api/members`; any current member may run it.
 * - The other commands require a
 *   workspace admin whose login has the admin permission (`struct login --admin`); see
 *   [admin](../api/admin.ts). Struct (not the CLI) checks roles, refuses changing your own
 *   membership (`self_change`) and leaving the workspace without an admin (`last_admin`), and
 *   sends the invitation email through its sign-in provider.
 * - A member is named by their user id (`user_…`, from `struct members list --json`) or their
 *   email address, which the CLI looks up in `struct members list`.
 * - Changes are sent once, with one login, and wait for the server's whole budget
 *   (`TIMEOUTS.MEMBER_CHANGE_MS`). When Struct does not answer (or answers an untyped 5xx), the
 *   change may already be made: the CLI says the outcome is unknown and how to check, and never
 *   sends it again.
 */

import type { AxiosRequestConfig, AxiosResponse } from 'axios';
import {
  inviteMemberMembersInvitationsPost,
  listInvitationsMembersInvitationsGet,
  listMembersMembersGet,
  removeMemberMembersUserIdDelete,
  revokeInvitationMembersInvitationsInvitationIdDelete,
  setMemberRoleMembersUserIdPatch,
} from '../generated/cloud.js';
import type { WorkspaceMember } from '../generated/cloud.js';
import { callAdmin } from '../api/admin.js';
import { callSetup } from '../api/setup.js';
import { type Credential, resolveCredential } from '../auth/credentials.js';
import { TIMEOUTS } from '../constants.js';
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
import { terminalCommand } from '../config/target.js';

export const MEMBER_ROLES = ['admin', 'member'] as const;
export type MemberRole = (typeof MEMBER_ROLES)[number];

/** Clerk ids go into request paths: refuse anything else before sending it. */
const USER_ID = /^user_[A-Za-z0-9]{1,64}$/;
const INVITATION_ID = /^orginv_[A-Za-z0-9]{1,64}$/;
const EMAIL = /^[^\s@]+@[^\s@]+\.[^\s@]+$/;

export interface MembersInviteOptions {
  role: MemberRole;
}

export interface MembersRemoveOptions {
  yes?: boolean;
}

const admin = <T>(
  operation: (options: AxiosRequestConfig) => Promise<AxiosResponse<T>>,
  credential: Credential
) => callAdmin(operation, credential, 'member management');

/**
 * A member change: sent once, with the server's whole budget as its timeout. No answer, or an
 * untyped 5xx (a proxy or a crash), leaves the outcome unknown, so the error says how to check
 * before trying again. Typed refusals from Struct keep their codes.
 */
async function change<T>(
  operation: (options: AxiosRequestConfig) => Promise<AxiosResponse<T>>,
  credential: Credential,
  check: 'members list' | 'members invites list'
): Promise<T> {
  try {
    return await admin(
      (request) => operation({ ...request, timeout: TIMEOUTS.MEMBER_CHANGE_MS }),
      credential
    );
  } catch (error) {
    if (
      error instanceof CliError &&
      (error.code === 'network_error' || error.code === 'server_error')
    ) {
      throw new CliError(
        'outcome_unknown',
        `Struct did not confirm this change, so it may or may not have been made. Check with \`${terminalCommand()} ${check}\` before trying again.`
      );
    }
    throw error;
  }
}

const row = (member: WorkspaceMember) =>
  [member.role.padEnd(6), plainText(member.email), member.name ? `(${plainText(member.name)})` : '']
    .join('  ')
    .trimEnd();

export async function membersListCommand(): Promise<void> {
  const credential = await resolveCredential();
  const { members } = await callSetup(listMembersMembersGet, credential);
  if (isJsonOutput()) {
    result({ members });
    return;
  }
  if (members.length === 0) {
    info('No members found.');
    return;
  }
  result(null, members.map(row).join('\n'));
}

export async function membersInviteCommand(
  email: string,
  options: MembersInviteOptions
): Promise<void> {
  const address = email.trim();
  if (!EMAIL.test(address)) {
    throw usageError('Give the email address to invite, such as alex@example.com.');
  }
  const credential = await resolveCredential();
  const invitation = await change(
    (request) =>
      inviteMemberMembersInvitationsPost({ email: address, role: options.role }, request),
    credential,
    'members invites list'
  );
  result(
    invitation,
    `Invited ${plainText(invitation.email)} as ${invitation.role}. Invitation: ${invitation.id}`
  );
  info(
    'Struct emailed them a link to join this workspace. Any earlier invitation to this address no longer works.'
  );
}

export async function membersInvitesListCommand(): Promise<void> {
  const credential = await resolveCredential();
  const page = await admin(listInvitationsMembersInvitationsGet, credential);
  const lines = page.invitations.map((invitation) =>
    [
      invitation.id,
      invitation.role.padEnd(6),
      plainText(invitation.email),
      `sent ${invitation.createdAt.replace('T', ' ').slice(0, 16)} UTC`,
    ].join('  ')
  );
  result(page, lines.length ? lines.join('\n') : undefined);
  if (!isJsonOutput() && !lines.length) info('No pending invitations.');
}

export async function membersInvitesRevokeCommand(id: string): Promise<void> {
  if (!INVITATION_ID.test(id)) {
    throw usageError(
      `That is not an invitation id. Run \`${terminalCommand()} members invites list\` to find one.`
    );
  }
  const credential = await resolveCredential();
  const invitation = await change(
    (request) => revokeInvitationMembersInvitationsInvitationIdDelete(id, request),
    credential,
    'members invites list'
  );
  result(invitation, `Revoked the invitation for ${plainText(invitation.email)}.`);
}

/** A user id as given, or the member with this email address in `GET /api/members`. */
async function memberId(user: string, credential: Credential): Promise<string> {
  if (USER_ID.test(user)) return user;
  if (!EMAIL.test(user.trim())) {
    throw usageError(
      `Name the member by user id (user_…) or email address. Run \`${terminalCommand()} members list\` to see them.`
    );
  }
  const { members } = await callSetup(listMembersMembersGet, credential);
  const wanted = user.trim().toLowerCase();
  const found = members.find((member) => member.email.toLowerCase() === wanted);
  if (!found) {
    // The address is not repeated: it is the caller's own input.
    throw new CliError('member_not_found', 'No member of this workspace has that email address.');
  }
  return found.userId;
}

export async function membersSetRoleCommand(user: string, role: MemberRole): Promise<void> {
  const credential = await resolveCredential();
  const userId = await memberId(user, credential);
  const member = await change(
    (request) => setMemberRoleMembersUserIdPatch(userId, { role }, request),
    credential,
    'members list'
  );
  result(
    member,
    `${plainText(member.email)} is now ${member.role === 'admin' ? 'an admin' : 'a member'}.`
  );
}

export async function membersRemoveCommand(
  user: string,
  options: MembersRemoveOptions
): Promise<void> {
  // One credential for the lookup, the question and the removal.
  const credential = await resolveCredential();
  const userId = await memberId(user, credential);
  if (!options.yes) {
    if (isJsonOutput() || !canPrompt()) {
      throw usageError(
        'Removing a member stops their access to this workspace. Pass --yes to confirm.',
        'confirmation_required'
      );
    }
    if (!(await confirm(`Remove ${userId} from this workspace?`, 'Pass --yes to confirm.'))) {
      throw usageError('Cancelled. The member is unchanged.', 'cancelled');
    }
  }
  const removed = await change(
    (request) => removeMemberMembersUserIdDelete(userId, request),
    credential,
    'members list'
  );
  result(removed, `Removed ${removed.userId} from this workspace.`);
}
