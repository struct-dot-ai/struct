/**
 * `struct logout`: revoke the selected saved login on the server, then remove it.
 *
 * Only the CLI's own grant is revoked (POST /api/oauth/revoke). MCP clients
 * that signed in to Struct themselves stay connected, and other workspaces'
 * saved logins are untouched. Removing the local file is never reported as a
 * remote logout: a failed revocation exits 1 and says the grant is still active.
 */

import { join } from 'node:path';
import { configDir, readJsonFile, removeFile, withFileLock } from '../config/files.js';
import { selectedCommand, target } from '../config/target.js';
import chalk from 'chalk';
import { revokeCliToken } from '../api/struct-api.js';
import { envToken } from '../auth/credentials.js';
import { describeError } from '../auth/oauth-flow.js';
import { CliError, info, result, usageError } from '../cli/runtime.js';
import {
  currentOrigin,
  formatWorkspace,
  type Profile,
  ProfileStore,
  revocationToken,
} from '../config/profiles.js';

export interface LogoutOptions {
  org?: string;
  all?: boolean;
}

type Revocation = 'revoked' | 'failed' | 'not_applicable';

interface Outcome {
  workspace: Profile['workspace'];
  revocation: Revocation;
  error?: string;
}

async function selectTargets(store: ProfileStore, options: LogoutOptions): Promise<Profile[]> {
  if (options.all) {
    return store.list();
  }
  if (options.org) {
    const profile = await store.find(options.org);
    if (!profile) {
      // A name that matches no saved login is a usage error, like one that matches several.
      throw usageError(
        `No saved login for "${options.org}" on ${currentOrigin()}. Run \`${selectedCommand()} orgs list\` to see saved workspaces.`,
        'workspace_not_found'
      );
    }
    return [profile];
  }
  const current = await store.current();
  return current ? [current] : [];
}

/** Revoke (CLI grants only) and remove one profile, under its lock so a refresh cannot race it. */
async function logoutProfile(store: ProfileStore, target: Profile): Promise<Outcome> {
  return store.withLock(target.workspace.id, async () => {
    // Reload: another process may have rotated the tokens while this one waited.
    const profile = (await store.load(target.workspace.id)) ?? target;
    let outcome: Outcome = { workspace: profile.workspace, revocation: 'not_applicable' };
    if (profile.source === 'oauth') {
      try {
        // The refresh token, even one a lost renewal consumed (`revocationToken`), identifies the
        // grant after the access token expires and cleanup removes it; Struct answers an
        // unknown token with success without revoking anything.
        await revokeCliToken(revocationToken(profile));
        outcome = { workspace: profile.workspace, revocation: 'revoked' };
      } catch (error) {
        outcome = {
          workspace: profile.workspace,
          revocation: 'failed',
          error: describeError(error),
        };
      }
    }
    await store.remove(profile.workspace.id);
    return outcome;
  });
}

// Single-login versions predate profiles. Only a matching default Cloud target
// owns these grants. There is no reliable workspace id for --org to select.
async function logoutLegacy(options: LogoutOptions) {
  const removed: string[] = [];
  const failed: string[] = [];
  const { name, mode, origin } = target();
  if (name !== 'default' || mode !== 'cloud' || options.org) return { removed, failed };

  for (const filename of ['config.json', 'mcp-config.json']) {
    const file = join(configDir(), filename);
    const read = () => readJsonFile<Record<string, unknown>>(file);
    const login = await read().catch(() => null);
    if (
      !login ||
      login.serverOrigin !== origin ||
      login.binding !== undefined ||
      (login.mode !== undefined && login.mode !== 'cloud') ||
      (login.profile !== undefined && login.profile !== 'default') ||
      (login.source !== undefined && login.source !== 'oauth')
    ) continue;
    const token = login.refreshToken ?? login.accessToken;
    if (typeof token !== 'string' || !token.trim()) continue;
    await withFileLock(file + '.lock', async () => {
      // Another logout may have finished, or an older CLI may have replaced this file.
      const unchanged = async () => JSON.stringify(await read()) === JSON.stringify(login);
      if (!(await unchanged())) return;
      try {
        await revokeCliToken(token);
      } catch (error) {
        failed.push(filename);
        info(chalk.red(`Could not revoke the old login in ${filename}: ${describeError(error)}`));
      }
      if ((await unchanged()) && (await removeFile(file))) removed.push(file);
    });
  }
  return { removed, failed };
}

function revokeFailed(profiles: Outcome[], legacy: string[]): CliError {
  const names = [
    ...profiles.map((o) => formatWorkspace(o.workspace)),
    ...legacy.map((file) => `the earlier login in ${file}`),
  ];
  const reason = profiles[0]?.error ?? 'legacy login revocation failed';
  return new CliError(
    'revoke_failed',
    `Struct could not revoke the login for ${names.join(', ')} (${reason}). ` +
      'It was removed from this computer but stays active on the server ' +
      'until it expires or you disconnect the Struct CLI in Struct settings.'
  );
}

export async function logoutCommand(options: LogoutOptions = {}): Promise<void> {
  const store = new ProfileStore();
  info(chalk.bold('\nStruct CLI Logout\n'));
  if (envToken()) {
    info(chalk.yellow('STRUCT_TOKEN is set in your environment. Logout does not change it.\n'));
  }

  const targets = await selectTargets(store, options);
  const legacy = await logoutLegacy(options);
  if (targets.length === 0 && legacy.removed.length === 0 && legacy.failed.length === 0) {
    info(`You are not logged in to ${currentOrigin()}.`);
    result({ loggedOut: false, server: currentOrigin(), workspaces: [], removed: [] });
    return;
  }

  const outcomes: Outcome[] = [];
  for (const target of targets) {
    outcomes.push(await logoutProfile(store, target));
  }
  for (const outcome of outcomes) {
    if (outcome.revocation === 'revoked') {
      info(
        chalk.green(
          `Logged out of ${formatWorkspace(outcome.workspace)}: Struct revoked the login.`
        )
      );
    } else if (outcome.revocation === 'not_applicable') {
      info(
        `Removed the saved token login for ${formatWorkspace(outcome.workspace)} from this computer. ` +
          'The token was not revoked here; revoke it where it was created. ' +
          `If this workspace has a pending \`${selectedCommand()} init\` claim, its temporary key remains saved for recovery.`
      );
    } else {
      info(
        chalk.red(
          `Removed the saved login for ${formatWorkspace(outcome.workspace)} from this computer, ` +
            `but Struct could not revoke it (${outcome.error}).`
        )
      );
    }
  }
  const remaining = await store.list();
  if (remaining.length > 0 && !(await store.current())) {
    info(
      chalk.dim(
        `\nOther saved workspaces: ${remaining.map((p) => formatWorkspace(p.workspace)).join(', ')}. ` +
          `Run \`${selectedCommand()} orgs switch <workspace>\` to use one.`
      )
    );
  }

  const failed = outcomes.filter((outcome) => outcome.revocation === 'failed');
  if (failed.length || legacy.failed.length) {
    throw revokeFailed(failed, legacy.failed);
  }
  result({
    loggedOut: true,
    server: currentOrigin(),
    workspaces: outcomes.map(({ workspace, revocation }) => ({ ...workspace, revocation })),
    removed: [...outcomes.map((o) => store.profilePath(o.workspace.id)), ...legacy.removed],
  });
}
