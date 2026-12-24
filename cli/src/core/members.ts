/**
 * Self-hosted `struct members list|invite|invites|set-role|remove|reset-password` and
 * `struct setup admin`: the people who sign in to a Struct server, with Struct Cloud's command
 * names.
 *
 * - `setup admin` makes the first admin account with the administrator key (once: the server
 *   refuses with `setup_done` when an account exists). The password comes from a hidden prompt or
 *   stdin (`--password-stdin`), never from an argument.
 * - `members list` works with the administrator key. The other commands need it too; the server
 *   checks roles and refuses changing a person's own membership (`self_change`) and leaving the
 *   server without an admin (`last_admin`).
 * - A self-hosted server sends no email. `members invite` and `members reset-password` print a
 *   one-time link to pass on; it works for 7 days. Anyone with the link can use it, so send it
 *   privately.
 * - The accounts routes are self-hosted only, so they are called here directly rather than from
 *   the generated Core client: Cloud's own `members` commands keep their routes on its API server.
 */

import axios from 'axios';
import type { Command } from 'commander';
import { Argument, Option } from 'commander';
import { readTextInput } from '../cli/input.js';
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
import { promptSecret } from '../cli/secrets.js';
import { selectedCommand, terminalCommand } from '../config/target.js';
import type { Credential, Operation } from '../observability/edition.js';
import { callWithKey, resolveKey } from './session.js';

export const MEMBER_ROLES = ['admin', 'member'] as const;
export type MemberRole = (typeof MEMBER_ROLES)[number];

interface Member {
  userId: string;
  email: string;
  name: string | null;
  role: MemberRole;
  joinedAt: string;
}

interface Invitation {
  id: string;
  email: string;
  role: MemberRole;
  status: string;
  createdAt: string;
  expiresAt: string;
  url?: string;
  token?: string;
}

const USER_ID = /^user_[A-Za-z0-9]{1,64}$/;
const INVITATION_ID = /^inv_[A-Za-z0-9]{1,64}$/;
const EMAIL = /^[^\s@]+@[^\s@]+$/;
/** Longer than any password the server takes (128 characters of up to 4 bytes). */
const MAX_PASSWORD_BYTES = 1024;

function call<T>(
  method: 'GET' | 'POST' | 'PATCH' | 'DELETE',
  url: string,
  data?: unknown
): (credential: Credential) => Promise<T> {
  const operation: Operation<T> = (options) => axios.request<T>({ ...options, method, url, data });
  return (credential) => callWithKey(operation, credential);
}

async function listMembers(credential: Credential): Promise<Member[]> {
  return (await call<{ members: Member[] }>('GET', '/members')(credential)).members;
}

/** A user id as given, or the person with this email address in `GET /api/members`. */
async function memberId(user: string, credential: Credential): Promise<string> {
  if (USER_ID.test(user)) return user;
  if (!EMAIL.test(user.trim())) {
    throw usageError(
      `Name the person by user id (user_…) or email address. Run \`${terminalCommand()} members list\` to see them.`
    );
  }
  const wanted = user.trim().toLowerCase();
  const found = (await listMembers(credential)).find((m) => m.email.toLowerCase() === wanted);
  if (!found) {
    throw new CliError('member_not_found', 'No member of this Struct has that email address.');
  }
  return found.userId;
}

const row = (member: Member) =>
  [member.role.padEnd(6), member.userId, plainText(member.email), member.name ? `(${plainText(member.name)})` : '']
    .join('  ')
    .trimEnd();

/** Print a one-time link: on stdout, alone, so it can be piped; never logged elsewhere. */
function printLink(invitation: Invitation, what: string): void {
  result(invitation, invitation.url);
  info(
    `${what} Send this link to ${plainText(invitation.email)} privately: anyone with it can use it once, until ${invitation.expiresAt.replace('T', ' ').slice(0, 16)} UTC.`
  );
}

async function readPassword(fromStdin: boolean | undefined): Promise<string> {
  let password: string;
  if (fromStdin) {
    if (process.stdin.isTTY) {
      throw usageError('Pipe the password on stdin, or leave out --password-stdin to type it unseen.');
    }
    password = await readTextInput('-', {
      maxBytes: MAX_PASSWORD_BYTES,
      tooLarge: () => usageError('The password is longer than 128 characters.', 'invalid_password'),
    });
    password = password.replace(/\r?\n$/, '');
  } else if (canPrompt()) {
    password = await promptSecret('Password for the new admin (12 to 128 characters)');
    const again = await promptSecret('The same password again');
    if (again !== password) throw usageError('The two passwords differ.', 'invalid_password');
  } else {
    throw usageError(
      'Cannot ask for the password without an interactive terminal. Pipe it in with --password-stdin.',
      'prompt_required'
    );
  }
  const length = [...password].length;
  if (length < 12 || length > 128) {
    throw usageError('A password has 12 to 128 characters.', 'invalid_password');
  }
  return password;
}

export interface SetupAdminOptions {
  email: string;
  name?: string;
  passwordStdin?: boolean;
}

export async function setupAdminCommand(options: SetupAdminOptions): Promise<void> {
  const email = options.email.trim();
  if (!EMAIL.test(email)) throw usageError('Give the admin’s email address, such as alex@example.com.');
  const credential = await resolveKey();
  const password = await readPassword(options.passwordStdin);
  const session = await call<{ user: Member }>('POST', '/auth/setup', {
    email,
    name: options.name ?? null,
    password,
  })(credential);
  result(
    { user: session.user },
    `Made ${plainText(session.user.email)} the first admin. Sign in to the web app with this email and password.`
  );
  info(
    `The administrator key still works for the API and this CLI. Keep it in a secret store; with it you can reset any password (\`${selectedCommand()} members reset-password\`).`
  );
}

export async function membersListCommand(): Promise<void> {
  const members = await listMembers(await resolveKey());
  if (isJsonOutput()) {
    result({ members });
    return;
  }
  if (!members.length) {
    info(
      `No accounts yet. Make the first admin with \`${selectedCommand()} setup admin --email <address>\`.`
    );
    return;
  }
  result(null, members.map(row).join('\n'));
}

export async function membersInviteCommand(email: string, options: { role: MemberRole }) {
  const address = email.trim();
  if (!EMAIL.test(address))
    throw usageError('Give the email address to invite, such as alex@example.com.');
  const invitation = await call<Invitation>('POST', '/members/invitations', {
    email: address,
    role: options.role,
  })(await resolveKey());
  printLink(
    invitation,
    `Invited ${plainText(invitation.email)} as ${invitation.role} (${invitation.id}).`
  );
}

export async function membersInvitesListCommand(): Promise<void> {
  const page = await call<{ invitations: Invitation[] }>(
    'GET',
    '/members/invitations'
  )(await resolveKey());
  const lines = page.invitations.map((invitation) =>
    [
      invitation.id,
      invitation.role.padEnd(6),
      plainText(invitation.email),
      `expires ${invitation.expiresAt.replace('T', ' ').slice(0, 16)} UTC`,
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
  const invitation = await call<Invitation>(
    'DELETE',
    `/members/invitations/${encodeURIComponent(id)}`
  )(await resolveKey());
  result(
    invitation,
    `Revoked the invitation for ${plainText(invitation.email)}. Its link no longer works.`
  );
}

export async function membersSetRoleCommand(user: string, role: MemberRole): Promise<void> {
  const credential = await resolveKey();
  const userId = await memberId(user, credential);
  const member = await call<Member>('PATCH', `/members/${encodeURIComponent(userId)}`, { role })(
    credential
  );
  result(
    member,
    `${plainText(member.email)} is now ${member.role === 'admin' ? 'an admin' : 'a member'}.`
  );
}

export async function membersRemoveCommand(user: string, options: { yes?: boolean }) {
  const credential = await resolveKey();
  const userId = await memberId(user, credential);
  if (!options.yes) {
    if (isJsonOutput() || !canPrompt()) {
      throw usageError(
        'Removing a person ends their sessions and their access. Pass --yes to confirm.',
        'confirmation_required'
      );
    }
    if (!(await confirm(`Remove ${userId}?`, 'Pass --yes to confirm.'))) {
      throw usageError('Cancelled. Nobody was removed.', 'cancelled');
    }
  }
  const removed = await call<{ userId: string; removed: boolean }>(
    'DELETE',
    `/members/${encodeURIComponent(userId)}`
  )(credential);
  result(removed, `Removed ${removed.userId}. Their sessions ended.`);
}

export async function membersResetPasswordCommand(user: string): Promise<void> {
  const credential = await resolveKey();
  const userId = await memberId(user, credential);
  const link = await call<Invitation>(
    'POST',
    `/members/${encodeURIComponent(userId)}/password-reset`
  )(credential);
  printLink(link, `Made a password reset link for ${plainText(link.email)}.`);
}

/** `struct setup admin` and `struct members …` for a self-hosted server. */
export function registerMemberCommands(program: Command): void {
  program
    .command('setup')
    .description('First-time setup of a Struct server')
    .command('admin')
    .description('Make the first admin account with the administrator key (once)')
    .requiredOption('--email <address>', 'the admin’s email address, which they sign in with')
    .option('--name <name>', 'their name')
    .option('--password-stdin', 'read the password from stdin instead of asking for it')
    .addHelpText(
      'after',
      `
Run it logged in with the administrator key. It works only while the server has no account.
  printf '%s' "$PASSWORD" | struct setup admin --email alex@example.com --password-stdin`
    )
    .action(async (options: SetupAdminOptions) => {
      await setupAdminCommand(options);
    });

  const members = program
    .command('members')
    .description(
      'List the people who sign in to this Struct; invite them, change roles, remove them'
    )
    .addHelpText(
      'after',
      `
These commands use the administrator key. A self-hosted server sends no email: invite and
reset-password print a one-time link to pass on privately.
Name a person by user id (user_…, from \`struct members list --json\`) or email address.`
    );
  members
    .command('list')
    .description('List people and their roles (admin or member), admins first')
    .action(async () => {
      await membersListCommand();
    });
  members
    .command('invite')
    .description('Invite someone by email; prints the link they join with')
    .argument('<email>', 'their email address')
    .addOption(
      new Option('--role <role>', 'the role they get on joining')
        .choices(MEMBER_ROLES)
        .makeOptionMandatory()
    )
    .action(async (email: string, options: { role: MemberRole }) => {
      await membersInviteCommand(email, options);
    });
  const invites = members.command('invites').description('Pending invitations');
  invites
    .command('list')
    .description('List pending invitations, newest first')
    .action(async () => {
      await membersInvitesListCommand();
    });
  invites
    .command('revoke')
    .description('Revoke a pending invitation; its link stops working')
    .argument('<invitation-id>', 'inv_… from `struct members invites list`')
    .action(async (id: string) => {
      await membersInvitesRevokeCommand(id);
    });
  members
    .command('set-role')
    .description("Change a person's role (never the last admin's)")
    .argument('<user>', 'user id (user_…) or email address')
    .addArgument(new Argument('<role>', 'admin or member').choices(MEMBER_ROLES))
    .action(async (user: string, role: MemberRole) => {
      await membersSetRoleCommand(user, role);
    });
  members
    .command('remove')
    .description('Remove a person (never the last admin); their sessions end at once')
    .argument('<user>', 'user id (user_…) or email address')
    .option('--yes', 'remove without asking (required without a terminal)')
    .action(async (user: string, options: { yes?: boolean }) => {
      await membersRemoveCommand(user, options);
    });
  members
    .command('reset-password')
    .description(
      'Make a one-time link that sets a new password; their sessions end when it is used'
    )
    .argument('<user>', 'user id (user_…) or email address')
    .action(async (user: string) => {
      await membersResetPasswordCommand(user);
    });
}
