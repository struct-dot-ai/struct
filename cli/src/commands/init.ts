/**
 * `struct init`: create a Struct workspace without an account, for a person to claim.
 *
 * 1. Sign up (`POST /api/agent/identity`). Struct returns a temporary key and a claim
 *    token, once. Both are kept in the profile’s `pending-claims/` (one per server, 0600) so a
 *    later `struct init` resumes; the temporary key is also saved as this workspace's login
 *    (`token` source), so key commands work before the claim. The pending read, signup
 *    and that first save run under the pending lock, so two runs cannot both sign up and
 *    overwrite each other; the lock is released before waiting for a person.
 * 2. Ask for a claim code (`POST /api/agent/identity/claim`) and print its link and code
 *    as a `waiting_for_human` line. The claim page is opened in a browser only for a
 *    person at a terminal (both stdin and stdout are TTYs, prompts allowed, not `--json`,
 *    not headless, not `--no-browser`); an agent relays the link instead.
 * 3. Poll the token endpoint with the claim grant until the person claims. A code that
 *    expires before `--timeout` is replaced by a new one (another waiting line).
 * 4. Save the login Struct issues for the claimer (`oauth` source, `read write admin`) in
 *    place of the temporary key, and forget the claim token (only if the pending file
 *    still names this claim). A login that cannot be saved is revoked.
 *
 * `--no-wait` stops after step 1. `--status` polls once: it saves the claimer's login if
 * the claim happened, and otherwise reports the waiting workspace. Without `--new`, a
 * workspace not claimed yet on this server is resumed, and a machine that already has a
 * Struct login for this server creates nothing.
 */

import { selectedCommand } from '../config/target.js';
import crypto from 'crypto';
import axios from 'axios';
import chalk from 'chalk';
import {
  createAgentWorkspaceAgentIdentityPost,
  startAgentClaimAgentIdentityClaimPost,
} from '../generated/cloud.js';
import type { AgentSignupResponse } from '../generated/cloud.js';
import { activationFields, activationFromMe, activationMessage } from '../api/activation.js';
import { retryAfterSeconds } from '../api/retry-after.js';
import { getMeWithToken, type MeResponse, requestOptions } from '../api/struct-api.js';
import { envToken } from '../auth/credentials.js';
import {
  describeError,
  OAuthError,
  type OAuthTokenResponse,
  openBrowser,
  requestToken,
} from '../auth/oauth-flow.js';
import {
  canPrompt,
  CliError,
  ExitCode,
  info,
  isJsonOutput,
  result,
  shellArg,
  usageError,
  waitingEvent,
} from '../cli/runtime.js';
import { parseTimeoutSeconds } from '../cli/validation.js';
import { removeFile, withFileLock, writeFileAtomic } from '../config/files.js';
import { type PendingClaim, pendingPath, readPending } from '../config/pending-claims.js';
import { binding, currentOrigin, formatWorkspace, type Profile, ProfileStore } from '../config/profiles.js';
import { OAUTH_CONFIG, TIMEOUTS } from '../constants.js';
import { discardGrant, headlessReason, profileFromLogin, saveAndSelect } from './login.js';

export interface InitOptions {
  name?: string;
  email?: string;
  timeout?: string;
  /** false with --no-wait */
  wait?: boolean;
  new?: boolean;
  /** false with --no-browser */
  browser?: boolean;
  status?: boolean;
}

interface ClaimCode {
  url: string;
  verificationUri: string;
  userCode: string;
  expiresAtMs: number;
  interval: number;
}

function withPendingLock<T>(fn: () => Promise<T>): Promise<T> {
  return withFileLock(pendingPath().replace(/\.json$/, '.lock'), fn);
}

/** Claim coordination locks share the caller's absolute deadline. */
async function withClaimLock<T>(
  pending: PendingClaim,
  kind: 'wait' | 'redeem',
  deadlineMs: number,
  fn: () => Promise<T>
): Promise<T> {
  const remaining = deadlineMs - Date.now();
  if (remaining <= 0) throw timedOut(pending);
  const claimId = crypto.createHash('sha256').update(pending.claimToken).digest('hex');
  const lockPath = pendingPath().replace(/\.json$/, `.${claimId}.${kind}.lock`);
  try {
    return await withFileLock(lockPath, fn, {
      waitMs: Math.min(remaining, TIMEOUTS.LOCK_WAIT_MS),
    });
  } catch (error) {
    if (
      error instanceof CliError &&
      error.code === 'credential_locked' &&
      Date.now() >= deadlineMs
    ) {
      throw timedOut(pending);
    }
    throw error;
  }
}

/** Remove the pending file only while it still names this claim (never a newer run's). */
function forgetPending(claimToken: string): Promise<boolean> {
  return withPendingLock(async () => {
    const current = await readPending();
    return current?.claimToken === claimToken ? removeFile(pendingPath()) : false;
  });
}

function temporaryProfile(pending: PendingClaim): Profile {
  const expiresAt = Date.parse(pending.accessTokenExpires);
  return {
    version: 2,
    serverOrigin: pending.serverOrigin,
    workspace: pending.workspace,
    role: 'admin',
    source: 'token',
    accessToken: pending.accessToken,
    ...(Number.isFinite(expiresAt) ? { expiresAt } : {}),
    savedAt: Date.now(),
  };
}

/** Repair selection after a partial save, without replacing a saved OAuth grant. */
async function recoverLogin(
  store: ProfileStore,
  pending: PendingClaim,
  restoreTemporary: boolean
): Promise<Profile | null> {
  return store.withLock(pending.workspace.id, async () => {
    let profile = await store.load(pending.workspace.id);
    if (profile?.source !== 'oauth' && !restoreTemporary) return null;
    if (!profile) {
      profile = temporaryProfile(pending);
      await store.save(profile);
    }
    await store.select(pending.workspace.id);
    return profile.source === 'oauth' ? profile : null;
  });
}

async function finishRecoveredClaim(
  store: ProfileStore,
  pending: PendingClaim,
  profile: Profile
): Promise<void> {
  await forgetPending(pending.claimToken);
  info(`Restored the saved login for ${formatWorkspace(profile.workspace)}.`);
  result({
    status: 'ok',
    claimed: true,
    loggedIn: true,
    method: 'claim',
    server: profile.serverOrigin,
    user: profile.user,
    workspace: profile.workspace,
    role: profile.role ?? null,
    scope: profile.scope,
    configPath: store.profilePath(profile.workspace.id),
  });
}

/** The `{"error", "error_description"}` body of a refused signup or claim request. */
function refusal(error: unknown): { status: number; code: string; retryAfter?: string } | null {
  if (!axios.isAxiosError(error) || !error.response) return null;
  const body = error.response.data as { error?: unknown } | undefined;
  return {
    status: error.response.status,
    code: typeof body?.error === 'string' ? body.error : '',
    retryAfter: error.response.headers?.['retry-after'] as string | undefined,
  };
}

function unavailable(): CliError {
  return new CliError(
    'agent_signup_unavailable',
    `${currentOrigin()} does not offer creating a workspace without an account. ` +
      `Run \`${selectedCommand()} login\` to sign in to an existing workspace instead.`
  );
}

function signupError(error: unknown): CliError {
  const refused = refusal(error);
  if (refused?.status === 404) return unavailable();
  if (refused?.status === 429 || refused?.status === 503) {
    const seconds = retryAfterSeconds(refused.retryAfter);
    const timed = seconds !== undefined;
    const limited = refused.status === 429;
    const message = limited
      ? 'Struct is not creating more workspaces from here right now.'
      : 'Struct workspace creation is temporarily unavailable.';
    return new CliError(
      limited ? 'rate_limited' : 'init_failed',
      timed ? `${message} Try again in ${seconds} seconds.` : message,
      ExitCode.Error,
      timed ? { retryAfterSeconds: seconds } : {}
    );
  }
  return new CliError('init_failed', `Could not create the workspace: ${describeError(error)}`);
}

/** Create the workspace and keep its secrets. Runs under the pending lock. */
async function signUp(store: ProfileStore, name: string | undefined): Promise<PendingClaim> {
  let data: AgentSignupResponse;
  try {
    ({ data } = await createAgentWorkspaceAgentIdentityPost(
      { type: 'anonymous', ...(name ? { name } : {}) },
      requestOptions()
    ));
  } catch (error) {
    throw signupError(error);
  }
  if (!data?.registration_id || !data.access_token || !data.claim_token) {
    throw new CliError('init_failed', 'Struct returned an unexpected signup response.');
  }
  const pending: PendingClaim = {
    version: 1,
    serverOrigin: currentOrigin(),
    workspace: { id: data.registration_id, name: data.workspace_name },
    claimToken: data.claim_token,
    accessToken: data.access_token,
    accessTokenExpires: data.access_token_expires,
    activeUntil: data.active_until,
    deleteAfter: data.delete_after,
    createdAt: Date.now(),
  };
  // Both secrets first: Struct returns them once, and losing the claim token would leave a
  // workspace nobody can claim. Then the temporary login (lock order: pending, profile).
  await writeFileAtomic(pendingPath(), JSON.stringify({ ...pending, ...binding() }, null, 2) + '\n');
  await saveAndSelect(store, temporaryProfile(pending));
  return pending;
}

/** A claim code, or null when the deadline passed before an answer could be used. */
async function startClaim(
  pending: PendingClaim,
  email: string | undefined,
  deadlineMs: number
): Promise<ClaimCode | null> {
  const remaining = deadlineMs - Date.now();
  if (remaining <= 0) return null;
  const { data } = await startAgentClaimAgentIdentityClaimPost(
    { claim_token: pending.claimToken, ...(email ? { email } : {}) },
    { ...requestOptions(), timeout: Math.min(remaining, TIMEOUTS.DEFAULT_REQUEST_MS) }
  );
  if (Date.now() >= deadlineMs) return null; // a late answer is not announced
  if (typeof data?.user_code !== 'string' || typeof data.verification_uri !== 'string') {
    throw new Error('Struct returned an unexpected claim response');
  }
  const expiresIn = typeof data.expires_in === 'number' ? data.expires_in : 600;
  return {
    url: data.verification_uri_complete || data.verification_uri,
    verificationUri: data.verification_uri,
    userCode: data.user_code,
    expiresAtMs: Date.now() + expiresIn * 1000,
    interval: typeof data.interval === 'number' && data.interval > 0 ? data.interval : 5,
  };
}

function loginAdvice(pending: PendingClaim): string {
  // --admin: the temporary login records no scope, so this always signs in again, even
  // without a terminal.
  return `\`${selectedCommand()} login --admin --org ${shellArg(pending.workspace.id)}\``;
}

/** The claim token is spent or past its deadline: forget it, so a later init starts fresh. */
async function claimGone(pending: PendingClaim): Promise<CliError> {
  await forgetPending(pending.claimToken);
  return new CliError(
    'claim_expired',
    `The unclaimed workspace ${formatWorkspace(pending.workspace)} can no longer be claimed ` +
      `(its claim was already used, or its deadline passed). Run \`${selectedCommand()} init --new\` to create ` +
      `another workspace, or ${loginAdvice(pending)} if a person claimed it.`
  );
}

/** One redemption and credential persistence, serialized across init/status processes. */
async function pollOnce(
  store: ProfileStore,
  pending: PendingClaim,
  deadlineMs: number,
  expirePending = false
): Promise<boolean> {
  return withClaimLock(pending, 'redeem', deadlineMs, async () => {
    // Another poll may have saved the one-use grant while this process waited.
    // Profile locks are released before pending cleanup (signup orders pending → profile).
    try {
      const recovered = await recoverLogin(store, pending, false);
      if (recovered) {
        await finishRecoveredClaim(store, pending, recovered);
        return true;
      }
    } catch (error) {
      throw persistenceError(pending, error);
    }
    const remaining = deadlineMs - Date.now();
    if (remaining <= 0) throw timedOut(pending);
    let tokens: OAuthTokenResponse;
    try {
      tokens = await requestToken(
        {
          grant_type: OAUTH_CONFIG.CLAIM_GRANT,
          client_id: OAUTH_CONFIG.CLIENT_ID,
          claim_token: pending.claimToken,
        },
        remaining
      );
    } catch (error) {
      if (error instanceof OAuthError) {
        if (error.error === 'authorization_pending') {
          if (expirePending) throw await claimGone(pending);
          return false;
        }
        if (error.error === 'invalid_grant') throw await claimGone(pending);
        if (error.error === 'unsupported_grant_type') throw unavailable();
      }
      throw error;
    }
    try {
      await saveClaimerLogin(store, pending, tokens);
    } catch (error) {
      throw persistenceError(pending, error);
    }
    return true;
  });
}

function persistenceError(pending: PendingClaim, error: unknown): CliError {
  if (error instanceof CliError && error.code === 'local_storage_unavailable') {
    // The claim may already be spent, so repairing storage alone can't always recover the login.
    return new CliError(
      error.code,
      `${error.message} Then run \`${selectedCommand()} init\` to recover a saved login, or ` +
        `${loginAdvice(pending)} if the login could not be saved.`,
      error.exitCode,
      error.details
    );
  }
  if (error instanceof CliError) return error;
  return new CliError(
    'login_failed',
    `Could not finish saving the login for ${formatWorkspace(pending.workspace)}: ${describeError(error)}. ` +
      `Fix the local file problem, then run \`${selectedCommand()} init\` to recover a saved login, or ` +
      `${loginAdvice(pending)} if the login could not be saved.`
  );
}

/** Poll until the login is persisted (true) or `untilMs` passes (false). */
async function pollUntil(
  store: ProfileStore,
  pending: PendingClaim,
  intervalSeconds: number,
  untilMs: number
): Promise<boolean> {
  const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));
  const intervalMs = Number(process.env.STRUCT_POLL_INTERVAL_MS) || intervalSeconds * 1000;
  for (;;) {
    const remaining = untilMs - Date.now();
    if (remaining <= intervalMs) {
      await sleep(Math.max(0, remaining));
      return false;
    }
    await sleep(intervalMs);
    try {
      const completed = await pollOnce(store, pending, untilMs);
      if (completed) return true;
    } catch (error) {
      if (error instanceof CliError) {
        if (error.code === 'claim_timeout' && Date.now() >= untilMs) return false;
        throw error;
      }
      // Network or server trouble: keep waiting until the deadline.
    }
  }
}

/** Open the claim page only for a person at this terminal; an agent relays the link. */
function opensBrowser(options: InitOptions): boolean {
  return options.browser !== false && !isJsonOutput() && canPrompt() && !headlessReason();
}

async function announce(
  code: ClaimCode,
  pending: PendingClaim,
  expiresAtMs: number,
  options: InitOptions
): Promise<void> {
  waitingEvent({
    method: 'claim',
    url: code.url,
    verificationUri: code.verificationUri,
    userCode: code.userCode,
    expiresAt: new Date(expiresAtMs).toISOString(),
    workspace: pending.workspace.id,
  });
  if (isJsonOutput()) {
    // The link and code admit a claim: keep them on the stdout line an agent captures,
    // out of stderr, which often ends up in a transcript.
    info(chalk.dim('The claim link and code are on the waiting_for_human line on stdout.'));
    info(chalk.dim('Waiting for the claim...'));
    return;
  }
  const opened = opensBrowser(options) && (await openBrowser(code.url));
  info(
    chalk.bold(
      opened
        ? `Opened this link in your browser to claim ${formatWorkspace(pending.workspace)}:`
        : `Ask a person to open this link, sign in, and claim ${formatWorkspace(pending.workspace)}:`
    )
  );
  info(`  ${code.url}`);
  info(`  Code: ${chalk.bold(code.userCode)}`);
  info(chalk.dim('They become its admin, and this CLI keeps working as them.'));
  info(chalk.dim('\nWaiting for the claim...'));
}

function timedOut(pending: PendingClaim): CliError {
  return new CliError(
    'claim_timeout',
    `Nobody claimed ${formatWorkspace(pending.workspace)} in time. It is kept: run ` +
      `\`${selectedCommand()} init\` again for a new link.`
  );
}

/** Get claim codes and wait until a person claims, or the deadline passes. */
async function waitForClaim(
  store: ProfileStore,
  pending: PendingClaim,
  options: InitOptions,
  deadlineMs: number
): Promise<void> {
  const email = options.email;
  // A resumed workspace may already be claimed: then there is no code to show.
  let completed = await pollOnce(store, pending, deadlineMs).catch((error) => {
    if (error instanceof CliError) throw error;
    return null;
  });
  while (!completed) {
    let code: ClaimCode | null = null;
    try {
      code = await startClaim(pending, email, deadlineMs);
      if (!code) throw timedOut(pending);
    } catch (error) {
      if (error instanceof CliError) throw error;
      if (Date.now() >= deadlineMs && axios.isAxiosError(error) && !error.response) {
        throw timedOut(pending);
      }
      const refused = refusal(error);
      if (refused?.code === 'invalid_claim_token') {
        // Claimed between the poll and this request, or no longer claimable.
        const late = await pollOnce(store, pending, deadlineMs, true);
        if (late) return;
        throw timedOut(pending);
      }
      if (refused?.code === 'claim_in_progress') {
        info(chalk.dim('A person is finishing the claim right now; waiting for them.'));
      } else if (refused?.status === 404) {
        throw unavailable();
      } else if (refused?.status === 429) {
        throw new CliError(
          'rate_limited',
          `Struct refused another claim code for this workspace for now. Run \`${selectedCommand()} init\` again later.`
        );
      } else {
        throw new CliError('init_failed', `Could not get a claim code: ${describeError(error)}`);
      }
    }
    const untilMs = code ? Math.min(code.expiresAtMs, deadlineMs) : deadlineMs;
    if (code) await announce(code, pending, untilMs, options);
    completed = await pollUntil(store, pending, code?.interval ?? 5, untilMs);
    if (!completed && Date.now() >= deadlineMs) throw timedOut(pending);
    if (!completed && code) info(chalk.yellow('\nThe claim code expired; here is a new one.\n'));
  }
}

function parseTimeout(value: string | undefined): number {
  const timeoutMs = parseTimeoutSeconds(value, TIMEOUTS.LOGIN_DEFAULT_SECONDS);
  if (timeoutMs === null) {
    throw usageError('--timeout must be a whole number of seconds between 1 and 3600.');
  }
  return timeoutMs;
}

function checkOptions(options: InitOptions): void {
  if (options.name !== undefined && !/^\S(.{0,62}\S)?$/u.test(options.name)) {
    throw usageError('--name must be 1 to 64 characters, without leading or trailing spaces.');
  }
  if (options.email !== undefined && !/^[^@\s]+@[^@\s]+$/.test(options.email)) {
    throw usageError('--email must be an email address.');
  }
  if (options.email !== undefined && (options.wait === false || options.status)) {
    throw usageError('--email applies to the claim link; use it without --no-wait or --status.');
  }
  if (options.status && (options.new || options.name !== undefined)) {
    throw usageError('--status only checks the waiting workspace; drop --new and --name.');
  }
}

/**
 * The claim poll doesn't report activation, early pauses, quotas or server features.
 * Describe the temporary key's conditional scope, never promise an operation will
 * succeed. Avoid suggesting key commands for a different login or a past deadline.
 */
async function temporaryAccess(store: ProfileStore, pending: PendingClaim) {
  if (!isJsonOutput()) return;
  if (envToken()) return { login: 'overridden_by_struct_token' };
  const current = await store.current().catch(() => null);
  if (
    current?.source !== 'token' ||
    current.workspace.id !== pending.workspace.id ||
    current.accessToken !== pending.accessToken
  ) {
    return { login: 'not_selected' };
  }
  const now = Date.now();
  const expires = Math.min(Date.parse(pending.accessTokenExpires), Date.parse(pending.deleteAfter));
  const activeUntil = Date.parse(pending.activeUntil);
  if (!Number.isFinite(expires) || !Number.isFinite(activeUntil)) {
    return { login: 'selected', window: 'unknown' };
  }
  if (now >= expires) return { login: 'selected', window: 'expired' };
  if (now >= activeUntil) return { login: 'selected', window: 'past_active_until' };
  return {
    login: 'selected',
    window: 'before_active_until',
    whenActiveAndActivated: {
      telemetry: 'query',
      nativeMonitors: 'configure',
      sdkKey: {
        command: `${selectedCommand()} keys ingest create --name sdk`,
        observationReads: 'every_pair',
      },
      deploymentKey: { command: `${selectedCommand()} keys deploy create --name ci` },
      observations: 'server_dependent',
    },
    requiresClaim: [
      'selected_pair_grants',
      'outbound_notifications',
      'connections',
      'member_management',
    ],
  };
}

export async function initCommand(options: InitOptions = {}): Promise<void> {
  checkOptions(options);
  const timeoutMs = parseTimeout(options.timeout);
  if (envToken()) {
    info(chalk.yellow('STRUCT_TOKEN is set, so commands keep using it until you unset it.\n'));
  }
  const store = new ProfileStore();
  if (options.status) {
    await initStatus(store);
    return;
  }

  const { pending, created } = await withPendingLock(async () => {
    let found = await readPending();
    if (!found && !options.new) {
      const existing = (await store.current()) ?? (await store.list())[0];
      if (existing) {
        throw new CliError(
          'already_logged_in',
          `This machine already has a Struct login, for ${formatWorkspace(existing.workspace)}. ` +
            `Run \`${selectedCommand()} init --new\` to create another workspace anyway, or keep using that login.`
        );
      }
    }
    if (found && options.new) {
      info(
        chalk.yellow(
          `Leaving ${formatWorkspace(found.workspace)} unclaimed; its temporary key expires after ` +
            `${found.deleteAfter || 'its deadline'}.\n`
        )
      );
      found = null;
    }
    if (found) return { pending: found, created: false };
    return { pending: await signUp(store, options.name), created: true };
  });
  if (created) info(chalk.green.bold(`Created ${formatWorkspace(pending.workspace)}.`));
  if (created && !envToken()) {
    info(
      chalk.dim(
        'Once activated, this CLI can query telemetry, publish Observations and set up native monitors. It can create ' +
          `SDK keys (\`${selectedCommand()} keys ingest create --name sdk\`, all services and environments) ` +
          `or deployment keys (\`${selectedCommand()} keys deploy create --name ci\`). ` +
          'Continue testing now. Selected pairs, other scopes and alert delivery require a person to claim the workspace.\n'
      )
    );
  } else if (!created) {
    const recovered = await recoverLogin(store, pending, true);
    if (recovered) {
      await finishRecoveredClaim(store, pending, recovered);
      return;
    }
    info(
      chalk.dim(`Resuming ${formatWorkspace(pending.workspace)}, which nobody has claimed yet.`)
    );
    if (options.name) {
      info(chalk.dim('--name applies to a new workspace; add --new to create one.'));
    }
  }

  if (options.wait === false) {
    info(`Run ${chalk.bold(`${selectedCommand()} init`)} when a person is ready to claim it.`);
    result({
      status: 'ok',
      claimed: false,
      server: pending.serverOrigin,
      workspace: pending.workspace,
      activeUntil: pending.activeUntil,
      deleteAfter: pending.deleteAfter,
      temporaryAccess: await temporaryAccess(store, pending),
      configPath: store.profilePath(pending.workspace.id),
    });
    return;
  }

  const deadlineMs = Date.now() + timeoutMs;
  // One process owns code issuance/renewal while waiting. A concurrent regular init
  // cannot replace its live link or email restriction. Status polls remain independent;
  // no pending/profile lock is held during human approval.
  await withClaimLock(pending, 'wait', deadlineMs, () =>
    waitForClaim(store, pending, options, deadlineMs)
  );
}

/** `--status`: one poll. Saves the claimer's login if the claim happened. */
async function initStatus(store: ProfileStore): Promise<void> {
  const pending = await readPending();
  if (!pending) {
    info('No workspace on this server is waiting to be claimed.');
    result({ status: 'ok', pending: false, server: currentOrigin() });
    return;
  }
  const recovered = await recoverLogin(store, pending, false);
  if (recovered) {
    await finishRecoveredClaim(store, pending, recovered);
    return;
  }
  if (await pollOnce(store, pending, Date.now() + TIMEOUTS.DEFAULT_REQUEST_MS)) return;
  info(
    `${formatWorkspace(pending.workspace)} is waiting to be claimed. Run \`${selectedCommand()} init\` for a claim link.`
  );
  result({
    status: 'ok',
    pending: true,
    claimed: false,
    server: pending.serverOrigin,
    workspace: pending.workspace,
    activeUntil: pending.activeUntil,
    deleteAfter: pending.deleteAfter,
    temporaryAccess: await temporaryAccess(store, pending),
  });
}

async function saveClaimerLogin(
  store: ProfileStore,
  pending: PendingClaim,
  tokens: OAuthTokenResponse
): Promise<void> {
  let me: MeResponse;
  try {
    me = await getMeWithToken(tokens.access_token);
  } catch (error) {
    // Nothing saved this login, so nothing could revoke it later: revoke it now. The claim
    // is spent; the person can still sign this CLI in.
    await discardGrant(tokens.refresh_token ?? tokens.access_token);
    throw new CliError(
      'login_failed',
      `The workspace was claimed, but saving the login failed: ${describeError(error)}. ` +
        `Run ${loginAdvice(pending)} to sign in.`
    );
  }
  const workspace = me.workspace ?? pending.workspace;
  const saved = await saveAndSelect(
    store,
    profileFromLogin(me, workspace, 'oauth', tokens.access_token, tokens)
  );
  await forgetPending(pending.claimToken);

  const who = me.user.email ?? me.user.name ?? me.user.id;
  info(chalk.green.bold(`\n${who} claimed ${formatWorkspace(workspace)}; logged in as them.`));
  info(chalk.dim(`Saved to: ${store.profilePath(workspace.id)}\n`));
  const activation = activationFromMe(me.activation);
  const message = activation && activationMessage(activation);
  if (message && !isJsonOutput()) info(chalk.yellow(`${message}\n`));
  result({
    status: 'ok',
    claimed: true,
    loggedIn: true,
    method: 'claim',
    server: saved.profile.serverOrigin,
    user: saved.profile.user,
    workspace: saved.profile.workspace,
    role: saved.profile.role ?? null,
    configPath: store.profilePath(workspace.id),
    tokenType: tokens.token_type,
    expiresIn: tokens.expires_in,
    scope: tokens.scope,
    ...activationFields(activation),
  });
}
