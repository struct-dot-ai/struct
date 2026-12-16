/**
 * Which credential a command uses, and safe refresh of saved logins.
 *
 * STRUCT_TOKEN (from the caller's environment) wins and is used in memory
 * only. Otherwise the selected profile for the configured server is used.
 *
 * Refresh holds the profile's cross-process lock and reloads the file after
 * taking it, so concurrent CLI processes never send the same refresh token
 * twice at once. It follows the login states at the top of
 * [profiles](../config/profiles.ts): a refresh token is sent only after a
 * renewal record naming it is written. Struct consumes the token as it answers
 * and answers a repeat with the same renewed pair until that pair is used, so
 * after an outcome that does not show the token unspent (no answer, a dropped
 * connection, HTTP 5xx, a pair that could not be saved) the record stays and
 * only that same token is sent again: once more right away, then by the next
 * command, until a definite answer. Only `invalid_grant` means the login is gone.
 * A repeat answers the stored pair with its remaining lifetime, which is 0 once its
 * access token has expired; such a pair is saved and its refresh token is then
 * renewed the same way, recorded first, before the command uses it.
 */

import { authRequiredError, CliError, info, shellArg } from '../cli/runtime.js';
import {
  formatWorkspace,
  isExpiringSoon,
  isRenewing,
  newLoginId,
  type Profile,
  ProfileStore,
  revocationOnly,
} from '../config/profiles.js';
import axios from 'axios';
import { environmentToken, selectedCommand } from '../config/target.js';
import { describeError, OAuthError, refreshTokens } from './oauth-flow.js';

export type Credential =
  | { kind: 'env'; token: string }
  | { kind: 'profile'; profile: Profile; store: ProfileStore };

export { environmentToken as envToken };

/** The credential for this command, or an auth-required error naming what to run. */
export async function resolveCredential(store = new ProfileStore()): Promise<Credential> {
  const token = environmentToken();
  if (token) {
    return { kind: 'env', token };
  }
  const profile = await store.current();
  if (profile) {
    return { kind: 'profile', profile, store };
  }
  const saved = await store.list();
  if (saved.length > 0) {
    throw authRequiredError(
      `No workspace is selected. Run \`${selectedCommand()} orgs switch <workspace>\` (saved: ${saved
        .map((p) => p.workspace.name ?? p.workspace.id)
        .join(', ')}) or \`${selectedCommand()} login\`.`
    );
  }
  throw authRequiredError(`You are not logged in. Run \`${selectedCommand()} login\` first.`);
}

/** A usable access token for the credential, refreshing a saved login when needed. */
export async function accessToken(credential: Credential): Promise<string> {
  if (credential.kind === 'env') {
    return credential.token;
  }
  let profile = credential.profile;
  // A renewing login (an earlier renewal's answer was lost) is resumed right away, with the
  // same refresh token. Read without the lock it may also be a renewal still under way in
  // another process; the reload under the lock decides.
  if (isExpiringSoon(profile) || isRenewing(profile)) {
    profile = await refreshProfile(credential.store, profile.workspace.id);
    credential.profile = profile;
  }
  return profile.accessToken;
}

function loginAgain(profile: Profile, reason: string): CliError {
  // The id in the command (names can collide); the name only for display.
  return authRequiredError(
    `${reason} Run \`${selectedCommand()} login --org ${shellArg(profile.workspace.id)}\` to log in again to ` +
      `${formatWorkspace(profile.workspace)}.`
  );
}

/** What a failed refresh request shows about the refresh token (see the login states). */
type RefreshFailure = 'rejected' | 'unspent' | 'unknown';

/** Network errors raised before a request leaves this computer: nothing was sent. */
const NOT_SENT = new Set(['ECONNREFUSED', 'ENOTFOUND', 'EAI_AGAIN', 'ERR_INVALID_URL']);

function refreshFailure(error: unknown): RefreshFailure {
  if (error instanceof OAuthError) {
    // Struct answers every refresh it consumed with a pair or `invalid_grant` (a revoked grant).
    return error.error === 'invalid_grant' ? 'rejected' : 'unspent';
  }
  if (axios.isAxiosError(error)) {
    const status = error.response?.status;
    if (status !== undefined) {
      return status < 500 ? 'unspent' : 'unknown'; // a 5xx may follow the consumption
    }
    return error.code && NOT_SENT.has(error.code) ? 'unspent' : 'unknown';
  }
  return 'unknown'; // for example an unreadable answer to a consumed token
}

/**
 * Refresh a saved login under its lock. Returns the current profile, which may
 * already have been refreshed by another process while this one waited.
 */
export async function refreshProfile(store: ProfileStore, workspaceId: string): Promise<Profile> {
  return store.withLock(workspaceId, async () => {
    const login = await store.loadLogin(workspaceId);
    if (!login) {
      throw authRequiredError(`You are not logged in. Run \`${selectedCommand()} login\` first.`);
    }
    const { profile, saved, state } = login;
    if (state.kind === 'renewing') {
      // An earlier send of this token has no known answer. Resume it with the same token
      // (even if not expiring): Struct answers it with the same pair, or `invalid_grant`.
      return renew(store, profile, saved, state.refreshToken);
    }
    if (!isExpiringSoon(profile)) {
      return profile; // another process refreshed it while this one waited
    }
    if (!profile.refreshToken) {
      if (profile.expiresAt && profile.expiresAt > Date.now()) {
        return profile;
      }
      throw loginAgain(profile, 'Your saved login has expired.');
    }
    return startRenewal(store, profile, saved, profile.refreshToken);
  });
}

/**
 * Record a renewal of the saved (active) refresh token, then send it. Called under the
 * profile lock. `followUp` marks the renewal of a recovered pair that was already expiring.
 */
async function startRenewal(
  store: ProfileStore,
  profile: Profile,
  saved: Profile,
  refreshToken: string,
  followUp = false
): Promise<Profile> {
  const workspaceId = profile.workspace.id;
  try {
    await store.recordRenewal(workspaceId, refreshToken);
  } catch (error) {
    // Fail closed: without a record, a pair that cannot be saved could not be resumed either.
    if (profile.expiresAt && profile.expiresAt > Date.now()) {
      info(`Could not renew the saved login yet (${describeError(error)}).`);
      return profile;
    }
    throw new CliError(
      'refresh_failed',
      `Could not renew the saved login: the renewal could not be recorded first (${describeError(error)}). ` +
        `Nothing was sent and your login was kept; check that ${store.profilePath(workspaceId)} can be written, then try again.`
    );
  }
  return renew(store, profile, saved, refreshToken, followUp);
}

/**
 * Send `refreshToken` (renewing state) and settle the outcome. After a lost answer
 * this process sends the same token once more right away; if that answer is lost
 * too, the record stays and the next command resumes. Called under the profile lock.
 */
async function renew(
  store: ProfileStore,
  profile: Profile,
  saved: Profile,
  refreshToken: string,
  followUp = false
): Promise<Profile> {
  const workspaceId = profile.workspace.id;
  let tokens;
  for (let send = 0; ; send += 1) {
    try {
      tokens = await refreshTokens(refreshToken);
      break;
    } catch (error) {
      const failure = refreshFailure(error);
      if (failure === 'rejected') {
        // The grant was revoked or expired on the server; the saved tokens are dead.
        await store.remove(workspaceId);
        throw loginAgain(profile, 'Struct no longer accepts the saved login.');
      }
      if (failure === 'unknown' && send === 0) {
        continue; // Struct answers a repeat of the same token with the same pair
      }
      return keepAfterFailure(store, profile, failure, error);
    }
  }
  const renewed: Profile = {
    ...saved,
    accessToken: tokens.access_token,
    tokenType: tokens.token_type,
    expiresAt: Date.now() + tokens.expires_in * 1000,
    scope: tokens.scope,
    refreshToken: tokens.refresh_token ?? refreshToken,
    loginId: saved.loginId ?? newLoginId(), // still the same login (under its lock)
    savedAt: Date.now(),
  };
  delete renewed.revocationToken;
  await saveRenewed(store, profile, renewed);
  const successor = tokens.refresh_token;
  if (!followUp && successor && successor !== refreshToken && isExpiringSoon(renewed)) {
    // A resend recovered a pair whose access token has (nearly) expired: Struct answers a
    // repeat with the stored pair's remaining lifetime. Renew its refresh token now (once),
    // recorded first, so a lost answer to this exchange is resumed like any other.
    return startRenewal(store, renewed, renewed, successor, true);
  }
  return renewed;
}

/** After a refresh without a renewed pair: keep the login, using its access token while it works. */
async function keepAfterFailure(
  store: ProfileStore,
  profile: Profile,
  failure: Exclude<RefreshFailure, 'rejected'>,
  error: unknown
): Promise<Profile> {
  if (failure === 'unspent') {
    // This send was answered without consuming the token: renewing -> active. If the record
    // cannot be cleared, it stays renewing, which only resends the same token.
    await store.clearRenewal(profile.workspace.id).catch(() => {});
  } else {
    profile = revocationOnly(profile); // renewing: the next command resumes with the same token
  }
  if (profile.expiresAt && profile.expiresAt > Date.now()) {
    info(`Could not renew the saved login yet (${describeError(error)}).`);
    return profile;
  }
  throw new CliError(
    'refresh_failed',
    `Could not renew the saved login: ${describeError(error)}. Your login was kept; try again.`
  );
}

/**
 * Save a renewed token pair (renewing -> active), retrying once, then clear the
 * record. If it cannot be saved the record stays, and the next command resends the
 * same token, which Struct answers with this same pair. Called under the profile lock.
 */
async function saveRenewed(
  store: ProfileStore,
  previous: Profile,
  renewed: Profile
): Promise<void> {
  let failure: unknown;
  for (let attempt = 0; attempt < 2; attempt += 1) {
    try {
      await store.save(renewed);
    } catch (error) {
      failure = error;
      continue;
    }
    // The record names a token that is no longer saved, unless Struct kept the same one
    // (no rotation): then a record left behind only makes the next command resend it.
    await store.clearRenewal(previous.workspace.id).catch(() => {});
    return;
  }
  throw new CliError(
    'refresh_failed',
    `Struct renewed the saved login, but it could not be saved (${describeError(failure)}). ` +
      `Your login was kept: free space or fix permissions for ${store.profilePath(previous.workspace.id)}, ` +
      'then run the command again soon; it picks up the same renewed login.'
  );
}
