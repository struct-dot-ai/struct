/**
 * Cloud workspace logins within a server profile.
 *
 * Each login in profiles/ has a filename derived from a hash of
 * its server origin and workspace id, with its own lock file. The selected
 * workspace per server lives in state.json. Every read checks that
 * the profile belongs to the configured server, so one server's credentials
 * are never sent to another, and a profile's workspace never changes: a login
 * for another workspace is a separate profile with its own grant.
 *
 * Login states. A saved CLI (`oauth`) login is in one of two states, derived on
 * every read from its file and its renewal record (`<profile>.renewing`: the
 * SHA-256 of the refresh token being sent). This table is the whole lifecycle;
 * [credentials](../auth/credentials.ts) and the login and logout commands only
 * move between these states.
 *
 *   state     on disk                                    auth          refresh              revoke with
 *   active    refresh token; no record naming it         access token  the refresh token    the refresh token
 *   renewing  record names the saved refresh token, or   access token  the same token       the refresh token
 *             is unreadable: a send of that token has    until expiry  again, resumed by    (`revocationToken`)
 *             no known answer yet                                      the next command
 *
 * Struct answers a repeat of a refresh token it consumed with the same renewed pair
 * until that pair is used, so
 * resending the token that was sent is always safe: it either gets that pair or
 * `invalid_grant`. The record is what makes a renewal idempotent across processes:
 * it says which token went out, and the next command resumes with it before anything else.
 *
 * Transitions (under the profile lock):
 *   active -> renewing        before sending the refresh token, the record is written; if it
 *                             cannot be, nothing is sent and the login stays active
 *   renewing -> active        the renewed pair is saved, then the record is cleared (a record
 *                             left behind names a token that is no longer saved). A resend's
 *                             stored pair comes with its remaining lifetime (0 once its access
 *                             token expired); if that is (nearly) over, its refresh token is
 *                             renewed right away, once: active -> renewing again
 *   renewing -> active        Struct answered below HTTP 500 with anything but `invalid_grant`,
 *                             or the request never left this computer: that send did not
 *                             consume the token; the record is cleared (if that fails it stays
 *                             renewing, which only resends the same token)
 *   renewing -> removed       `invalid_grant`: the grant is gone; profile and record are removed
 *   renewing -> renewing      no answer, a dropped connection, HTTP 5xx, or a renewed pair that
 *                             could not be saved: Struct may have consumed the token, so the
 *                             record stays and the next command (under the lock) sends the same
 *                             token again, even if its access token still works
 *   any -> removed            logout revokes with the revocation token, then removes the profile
 *                             and record; `revoke_failed` if Struct did not answer
 *   any -> active (new)       a new login is saved first, then the record cleared, then the old
 *                             grant revoked with its revocation token
 *
 * What commands read (`load`, `list`, `current`) never carries the refresh token of a
 * renewing login: it moves to `revocationToken`, which marks the login as renewing and is
 * used only to revoke the grant (a consumed refresh token still identifies it on the server,
 * after cleanup has removed an expired access token's row). Only `refreshProfile`, under the
 * lock, resends it (`loadLogin`). A read without the lock may see a renewal still under way in
 * another process as renewing; commands decide under the lock.
 */

import { mismatch, selection, target } from './target.js';
import crypto from 'crypto';
import fs from 'fs/promises';
import path from 'path';
import { usageError } from '../cli/runtime.js';
import { LOCAL_CONFIG } from '../constants.js';
import { configDir, readJsonFile, removeFile, withFileLock, writeFileAtomic } from './files.js';
import { serverOrigin } from './server.js';

export interface ProfileWorkspace {
  id: string;
  name?: string | null;
}

export interface ProfileUser {
  id: string;
  email?: string | null;
  name?: string | null;
}

export interface Profile {
  version: 2;
  serverOrigin: string;
  workspace: ProfileWorkspace;
  user?: ProfileUser;
  role?: string | null;
  /** `oauth`: a grant this CLI obtained (revoked on logout). `token`: provided with --with-token. */
  source: 'oauth' | 'token';
  accessToken: string;
  tokenType?: string;
  expiresAt?: number;
  scope?: string;
  refreshToken?: string;
  /**
   * Set only on a renewing login as commands read it (see the top of this file): its refresh
   * token, which only `refreshProfile` resends under the lock; anywhere else it only revokes.
   */
  revocationToken?: string;
  /**
   * Identifies one login (one grant) across renewals: created when the CLI obtains the
   * grant and kept by every refresh. Missing on logins saved by earlier versions.
   */
  loginId?: string;
  savedAt: number;
}

interface State {
  version: 1;
  current: Record<string, string>;
}

/**
 * The configured server's normalized origin (scheme, host and port). Saved
 * logins are per server, so an invalid STRUCT_API_URL is a usage error.
 */
export function currentOrigin(): string {
  return serverOrigin();
}

// Named sessions carry the binding inside the file as well as in its path.
export function checkBinding(record: unknown) {
  const binding = (record as { binding?: ReturnType<typeof target> } | null)?.binding;
  if (!binding && selection.name === 'default') return;
  const expected = target();
  if (
    !binding ||
    binding.name !== expected.name ||
    binding.mode !== 'cloud' ||
    binding.origin !== expected.origin ||
    binding.observability !== expected.observability
  )
    mismatch();
}

export function binding() {
  return selection.name === 'default' ? {} : { binding: target() };
}

function isProfile(value: unknown): value is Profile {
  const profile = value as Partial<Profile> | null;
  return (
    !!profile &&
    profile.version === 2 &&
    typeof profile.serverOrigin === 'string' &&
    typeof profile.workspace?.id === 'string' &&
    typeof profile.accessToken === 'string' &&
    (profile.source === 'oauth' || profile.source === 'token')
  );
}

/** Profiles that keep working: renewable (renewing ones too), or an access token that does not expire. */
export function isUsable(profile: Profile): boolean {
  return (
    Boolean(profile.refreshToken ?? profile.revocationToken) ||
    !profile.expiresAt ||
    profile.expiresAt > Date.now()
  );
}

/**
 * Whether a saved browser login's grant is known to lack the write permission (it can only
 * read). A `--with-token` login, or a browser login without a saved scope, records no scope:
 * unknown is not read-only, so it is never replaced without asking.
 */
export function isReadOnlyLogin(profile: Pick<Profile, 'source' | 'scope'>): boolean {
  return (
    profile.source === 'oauth' &&
    typeof profile.scope === 'string' &&
    !profile.scope.split(' ').includes('write')
  );
}

/** Whether a login as commands read it is renewing (see the top of this file). */
export function isRenewing(profile: Profile): boolean {
  return !profile.refreshToken && Boolean(profile.revocationToken);
}

/** The token that revokes a saved login's grant: its refresh token (renewing or not), else its access token. */
export function revocationToken(profile: Profile): string {
  return profile.refreshToken ?? profile.revocationToken ?? profile.accessToken;
}

/**
 * Identifies the credential a saved login holds, unchanged by ordinary renewals: the
 * login id for CLI logins that have one, otherwise (a hash of) the access token.
 */
export function loginIdentity(profile: Profile): string {
  return profile.source === 'oauth' && profile.loginId
    ? `login:${profile.loginId}`
    : `token:${sha256(profile.accessToken)}`;
}

/** The renewal record as read: missing, unreadable, or naming a token. */
export type RenewalRecord = null | 'unreadable' | { refreshTokenSha256: string };

/** A saved login's state (see the top of this file). */
export type LoginState = { kind: 'active' } | { kind: 'renewing'; refreshToken: string };

/** Derive a saved login's state from its file and renewal record. */
export function loginState(profile: Profile, record: RenewalRecord): LoginState {
  const token = profile.refreshToken;
  if (!token || record === null) {
    return { kind: 'active' };
  }
  if (record !== 'unreadable' && record.refreshTokenSha256 !== sha256(token)) {
    return { kind: 'active' }; // left behind by an earlier renewal; names another token
  }
  // An unreadable record still means a send may have gone out; the saved token is the one.
  return { kind: 'renewing', refreshToken: token };
}

/** The profile with its refresh token kept as `revocationToken` (renewing). */
export function revocationOnly(profile: Profile): Profile {
  const view: Profile = { ...profile, revocationToken: revocationToken(profile) };
  delete view.refreshToken;
  return view;
}

/** What commands may use of a login in `state`: never the refresh token of a renewing login. */
function usableView(profile: Profile, state: LoginState): Profile {
  return state.kind === 'active' ? profile : revocationOnly(profile);
}

/** A saved login: what commands may use (`profile`), the file as saved, and its state. */
export interface SavedLogin {
  profile: Profile;
  saved: Profile;
  state: LoginState;
}

/** Expired, or expiring within five minutes. */
export function isExpiringSoon(profile: Profile): boolean {
  return Boolean(profile.expiresAt) && profile.expiresAt! < Date.now() + 5 * 60 * 1000;
}

export class ProfileStore {
  private profilesDir(): string {
    return path.join(configDir(), LOCAL_CONFIG.PROFILES_DIR);
  }

  private statePath(): string {
    return path.join(configDir(), LOCAL_CONFIG.STATE_FILE);
  }

  /** Change state.json under one lock shared by every server's selection. */
  private updateState(change: (current: Record<string, string>) => void): Promise<void> {
    return withFileLock(this.statePath().replace(/\.json$/, '.lock'), async () => {
      const state = await this.readState();
      change(state.current);
      await writeFileAtomic(this.statePath(), JSON.stringify(state, null, 2) + '\n');
    });
  }

  /** The profile file for a workspace on the configured server. */
  profilePath(workspaceId: string, origin = currentOrigin()): string {
    const key = crypto.createHash('sha256').update(`${origin}\n${workspaceId}`).digest('hex');
    return path.join(this.profilesDir(), `${key.slice(0, 32)}.json`);
  }

  private lockPath(workspaceId: string): string {
    return this.profilePath(workspaceId).replace(/\.json$/, '.lock');
  }

  /** The renewal record for a workspace's login (see the top of this file). */
  private renewalPath(workspaceId: string): string {
    return this.profilePath(workspaceId).replace(/\.json$/, '.renewing');
  }

  /**
   * Record that `refreshToken` is about to be sent for renewal (active -> renewing).
   * Call under the profile lock, and send the token only once this succeeded.
   */
  async recordRenewal(workspaceId: string, refreshToken: string): Promise<void> {
    await writeFileAtomic(
      this.renewalPath(workspaceId),
      JSON.stringify({ version: 3, refreshTokenSha256: sha256(refreshToken) }) + '\n'
    );
  }

  /** Remove the renewal record, once its token is known to be unspent or no longer saved. */
  async clearRenewal(workspaceId: string): Promise<void> {
    await removeFile(this.renewalPath(workspaceId));
  }

  private async readRenewal(workspaceId: string): Promise<RenewalRecord> {
    let record: { refreshTokenSha256?: unknown } | null;
    try {
      record = JSON.parse(await fs.readFile(this.renewalPath(workspaceId), 'utf-8'));
    } catch (error) {
      return (error as NodeJS.ErrnoException).code === 'ENOENT' ? null : 'unreadable';
    }
    if (typeof record?.refreshTokenSha256 !== 'string') {
      return 'unreadable';
    }
    return { refreshTokenSha256: record.refreshTokenSha256 };
  }

  private async withState(saved: Profile): Promise<SavedLogin> {
    const record = saved.refreshToken ? await this.readRenewal(saved.workspace.id) : null;
    const state = loginState(saved, record);
    return { profile: usableView(saved, state), saved, state };
  }

  /**
   * The saved login for a workspace with its state, or null. Only `refreshProfile`
   * (under the lock) may use a renewing state's refresh token.
   */
  async loadLogin(workspaceId: string): Promise<SavedLogin | null> {
    let profile: unknown;
    try {
      profile = await readJsonFile(this.profilePath(workspaceId));
    } catch {
      return null; // unreadable files are treated as missing, never guessed at
    }
    if (
      !isProfile(profile) ||
      profile.serverOrigin !== currentOrigin() ||
      profile.workspace.id !== workspaceId
    ) {
      return null;
    }
    checkBinding(profile);
    return this.withState(profile);
  }

  /** The saved profile for a workspace on the configured server, as commands may use it, or null. */
  async load(workspaceId: string): Promise<Profile | null> {
    return (await this.loadLogin(workspaceId))?.profile ?? null;
  }

  /** Every saved profile for the configured server, sorted by workspace name. */
  async list(): Promise<Profile[]> {
    let names: string[];
    try {
      names = await fs.readdir(this.profilesDir());
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === 'ENOENT') {
        return [];
      }
      throw error;
    }
    const origin = currentOrigin();
    const profiles: Profile[] = [];
    for (const name of names.filter((entry) => entry.endsWith('.json'))) {
      let profile: unknown;
      try {
        profile = await readJsonFile(path.join(this.profilesDir(), name));
      } catch {
        continue;
      }
      if (
        isProfile(profile) &&
        profile.serverOrigin === origin &&
        this.profilePath(profile.workspace.id) === path.join(this.profilesDir(), name)
      ) {
        checkBinding(profile);
        profiles.push((await this.withState(profile)).profile);
      }
    }
    return profiles.sort((a, b) =>
      (a.workspace.name ?? a.workspace.id).localeCompare(b.workspace.name ?? b.workspace.id)
    );
  }

  /** Save a profile atomically (0600). Profiles can only be saved for the configured server. */
  async save(profile: Profile): Promise<void> {
    if (profile.serverOrigin !== currentOrigin()) {
      throw new Error('Refusing to save a login for a different server');
    }
    const file = this.profilePath(profile.workspace.id);
    if (selection.name !== 'default') {
      const existing = await readJsonFile(file);
      if (existing) checkBinding(existing);
    }
    await writeFileAtomic(file, JSON.stringify({ ...profile, ...binding() }, null, 2) + '\n');
  }

  /**
   * Delete a saved login, then clear its selection. Clearing is best effort once
   * the credential is gone: a selection naming a missing profile is ignored.
   */
  async remove(workspaceId: string): Promise<boolean> {
    const removed = await removeFile(this.profilePath(workspaceId));
    await this.clearRenewal(workspaceId).catch(() => {}); // names no saved token any more
    const origin = currentOrigin();
    await this.updateState((current) => {
      if (current[origin] === workspaceId) {
        delete current[origin];
      }
    }).catch(() => {});
    return removed;
  }

  /**
   * The saved profile for `query` (workspace id, or name ignoring case), or
   * null. A name shared by several saved workspaces is a usage error.
   */
  async find(query: string): Promise<Profile | null> {
    const matches = matchWorkspace(
      (await this.list()).map((profile) => ({ ...profile.workspace, profile })),
      query
    );
    if (matches.length > 1) {
      throw usageError(
        `"${query}" matches several saved workspaces (${matches.map((m) => m.id).join(', ')}). Use the workspace id.`
      );
    }
    return matches[0]?.profile ?? null;
  }

  /**
   * Update a saved workspace's display name. Reloads under the profile lock so
   * tokens rotated meanwhile by another process are kept.
   */
  async rename(workspaceId: string, name: string): Promise<void> {
    await this.withLock(workspaceId, async () => {
      // The file as saved, so a renewing login keeps its refresh token for the resend.
      const profile = (await this.loadLogin(workspaceId))?.saved;
      if (profile && profile.workspace.name !== name) {
        await this.save({ ...profile, workspace: { ...profile.workspace, name } });
      }
    });
  }

  /** Serialize work on one profile across CLI processes (refresh, replace, logout). */
  async withLock<T>(workspaceId: string, fn: () => Promise<T>): Promise<T> {
    return withFileLock(this.lockPath(workspaceId), fn);
  }

  private async readState(): Promise<State> {
    try {
      const state = await readJsonFile<State>(this.statePath());
      if (state && state.version === 1 && state.current && typeof state.current === 'object') {
        return state;
      }
    } catch {
      // A damaged selection file only loses the selection.
    }
    return { version: 1, current: {} };
  }

  async selectedWorkspaceId(): Promise<string | null> {
    const value = (await this.readState()).current[currentOrigin()];
    return typeof value === 'string' ? value : null;
  }

  async select(workspaceId: string | null): Promise<void> {
    const origin = currentOrigin();
    await this.updateState((current) => {
      if (workspaceId === null) {
        delete current[origin];
      } else {
        current[origin] = workspaceId;
      }
    });
  }

  /** The selected profile for this server, or the only saved one when none (or a removed one) is selected. */
  async current(): Promise<Profile | null> {
    const selected = await this.selectedWorkspaceId();
    const profile = selected ? await this.load(selected) : null;
    if (profile) {
      return profile;
    }
    const profiles = await this.list();
    return profiles.length === 1 ? profiles[0] : null;
  }
}

/** A new login id (see `Profile.loginId`). */
export function newLoginId(): string {
  return crypto.randomUUID();
}

function sha256(value: string): string {
  return crypto.createHash('sha256').update(value).digest('hex');
}

/** How a workspace is shown to people: `Name (id)`, or the id when it has no name. */
export function formatWorkspace(workspace: ProfileWorkspace): string {
  return workspace.name ? `${workspace.name} (${workspace.id})` : workspace.id;
}

/** Match a workspace by exact id, or by name ignoring case. */
export function matchWorkspace<T extends { id: string; name?: string | null }>(
  workspaces: T[],
  query: string
): T[] {
  const byId = workspaces.filter((workspace) => workspace.id === query);
  if (byId.length > 0) {
    return byId;
  }
  const wanted = query.trim().toLowerCase();
  return workspaces.filter((workspace) => workspace.name?.trim().toLowerCase() === wanted);
}
