/**
 * `struct orgs list|switch`: workspaces with a saved login on this server.
 *
 * A CLI login is bound to one workspace, and `GET /api/me` for an OAuth token
 * lists only that workspace, so the list is the saved logins (checked against
 * `/api/me`), plus any other memberships the server returns. Switching to a
 * workspace without a saved login starts `struct login --org <workspace>`.
 */

import { selectedCommand } from '../config/target.js';
import chalk from 'chalk';
import { getMe, type MeResponse } from '../api/struct-api.js';
import { type Credential, envToken } from '../auth/credentials.js';
import {
  CliError,
  ExitCode,
  info,
  requireBrowserApproval,
  result,
  shellArg,
} from '../cli/runtime.js';
import {
  currentOrigin,
  formatWorkspace,
  isUsable,
  loginIdentity,
  ProfileStore,
} from '../config/profiles.js';
import { loginCommand, type LoginOptions } from './login.js';

interface WorkspaceRow {
  id: string;
  name: string | null;
  role: string | null;
  user: string | null;
  current: boolean;
  saved: boolean;
  /** ok: the saved login works. login_required: log in again. unavailable: could not check. */
  status: 'ok' | 'login_required' | 'unavailable' | 'not_logged_in';
}

function overrideNotice(): void {
  if (envToken()) {
    info(
      chalk.yellow('STRUCT_TOKEN is set, so commands use it instead of the selected workspace.')
    );
  }
}

export async function orgsListCommand(): Promise<void> {
  const store = new ProfileStore();
  const profiles = await store.list();
  // `identity`: the login that was checked (kept by ordinary renewals), so a login that
  // replaced it meanwhile is never reported with the checked one's answer.
  const checks: {
    id: string;
    identity: string;
    me: MeResponse | null;
    status: WorkspaceRow['status'];
  }[] = [];
  for (const profile of profiles) {
    let me: MeResponse | null = null;
    let status: WorkspaceRow['status'] = 'ok';
    const credential: Credential & { kind: 'profile' } = { kind: 'profile', profile, store };
    try {
      me = await getMe(credential);
    } catch (error) {
      status =
        error instanceof CliError && error.exitCode === ExitCode.AuthRequired
          ? 'login_required'
          : 'unavailable';
    }
    const name = me?.workspace?.id === profile.workspace.id ? me.workspace.name : undefined;
    if (name && name !== profile.workspace.name) {
      // Renamed on the server: save the current name so `orgs switch <name>` and `logout --org` find it.
      await store.rename(profile.workspace.id, name).catch(() => {});
    }
    // After the check: a renewal during it gives a login saved without an id one.
    checks.push({
      id: profile.workspace.id,
      identity: loginIdentity(credential.profile),
      me,
      status,
    });
  }

  // Checking can remove a rejected login and its selection, or rename one: report what is saved now.
  const saved = await store.list();
  const selected = (await store.current())?.workspace.id ?? null;
  const rows: WorkspaceRow[] = [];
  for (const profile of saved) {
    const check = checks.find(
      (c) => c.id === profile.workspace.id && c.identity === loginIdentity(profile)
    );
    const me = check?.me ?? null;
    rows.push({
      id: profile.workspace.id,
      name: me?.workspace?.name ?? profile.workspace.name ?? null,
      role: me?.role ?? profile.role ?? null,
      user: me?.user.email ?? profile.user?.email ?? null,
      current: profile.workspace.id === selected,
      saved: true,
      status: check?.status ?? 'unavailable', // saved or replaced by another process meanwhile
    });
  }
  for (const profile of profiles) {
    const rejected = checks.find((c) => c.id === profile.workspace.id)?.status === 'login_required';
    if (rejected && !saved.some((s) => s.workspace.id === profile.workspace.id)) {
      // The id in the command (names can collide); the name only for display.
      info(
        chalk.yellow(
          `Struct no longer accepts the saved login for ${formatWorkspace(profile.workspace)}, so it was removed. ` +
            `Run \`${selectedCommand()} login --org ${shellArg(profile.workspace.id)}\` to log in again.`
        )
      );
    }
  }
  for (const { me } of checks) {
    for (const membership of me?.memberships ?? []) {
      const id = membership.workspaceId;
      if (id && !rows.some((r) => r.id === id)) {
        rows.push({
          id,
          name: membership.name ?? null,
          role: membership.role ?? null,
          user: null,
          current: false,
          saved: false,
          status: 'not_logged_in',
        });
      }
    }
  }

  const notes: Record<WorkspaceRow['status'], string> = {
    ok: '',
    login_required: '  (log in again)',
    unavailable: '  (could not check)',
    not_logged_in: '  (not logged in)',
  };
  const width = (values: string[]) => Math.max(...values.map((value) => value.length));
  const nameWidth = width(rows.map((row) => row.name ?? row.id));
  const idWidth = width(rows.map((row) => row.id));
  const roleWidth = width(rows.map((row) => row.role ?? '-'));
  const text =
    rows.length === 0
      ? undefined
      : rows
          .map((row) =>
            [
              row.current ? '*' : ' ',
              (row.name ?? row.id).padEnd(nameWidth),
              row.id.padEnd(idWidth),
              (row.role ?? '-').padEnd(roleWidth),
              `${row.user ?? ''}${notes[row.status]}`,
            ]
              .join('  ')
              .trimEnd()
          )
          .join('\n');
  if (rows.length === 0) {
    info(`No saved workspaces for ${currentOrigin()}. Run \`${selectedCommand()} login\`.`);
  }
  overrideNotice();
  result({ server: currentOrigin(), workspaces: rows }, text);
}

export async function orgsSwitchCommand(
  org: string,
  loginOptions: Omit<LoginOptions, 'org' | 'withToken'>
): Promise<void> {
  const store = new ProfileStore();
  const found = await store.find(org);
  // Select the reloaded profile under its lock, so a concurrent logout cannot remove
  // it between the check and the selection (lock order: profile, then state).
  const profile =
    found &&
    (await store.withLock(found.workspace.id, async () => {
      const current = await store.load(found.workspace.id);
      if (!current || !isUsable(current)) return null;
      await store.select(current.workspace.id);
      return current;
    }));
  if (profile) {
    const label = formatWorkspace(profile.workspace);
    info(chalk.green(`Switched to ${label} on ${currentOrigin()}.`));
    overrideNotice();
    result(
      {
        switched: true,
        server: currentOrigin(),
        workspace: profile.workspace,
        user: profile.user ?? null,
        role: profile.role ?? null,
      },
      label
    );
    return;
  }
  // No usable saved login for it: sign in to that workspace (a new, separate grant).
  requireBrowserApproval(`${selectedCommand()} login --org ${shellArg(org)}`);
  info(`No saved login for "${org}" on ${currentOrigin()}. Starting login for it.`);
  await loginCommand({ ...loginOptions, org });
}
