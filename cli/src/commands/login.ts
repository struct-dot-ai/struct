/**
 * `struct login`: sign in and save a login for one workspace on this server.
 *
 * The link (and, for device login, the code) is printed before the CLI starts
 * waiting, like `gh auth login`. With --json that is a
 * {"status":"waiting_for_human",...} line, followed by the final result line.
 * Only the link the CLI actually waits on is printed: a browser link is
 * announced after the browser open attempt, never when login switches to a
 * device code, and the approval time starts when the link is announced.
 */

import chalk from 'chalk';
import { bindLogin, selectedCommand } from '../config/target.js';
import { activationFields, activationFromMe, activationMessage } from '../api/activation.js';
import { getMeWithToken, type MeResponse, revokeCliToken } from '../api/struct-api.js';
import { envToken } from '../auth/credentials.js';
import {
  type CallbackOutcome,
  describeError,
  discoverDeviceAuthorizationEndpoint,
  type OAuthTokenResponse,
  openBrowser,
  pollDeviceToken,
  startDeviceAuthorization,
  startLoopbackLogin,
  type WaitingForHuman,
} from '../auth/oauth-flow.js';
import {
  CliError,
  confirm,
  ExitCode,
  info,
  isJsonOutput,
  result,
  shellArg,
  usageError,
  waitingEvent,
} from '../cli/runtime.js';
import {
  currentOrigin,
  formatWorkspace,
  isReadOnlyLogin,
  isUsable,
  matchWorkspace,
  newLoginId,
  type Profile,
  ProfileStore,
  revocationToken,
} from '../config/profiles.js';
import { parseTimeoutSeconds } from '../cli/validation.js';
import { OAUTH_CONFIG, TIMEOUTS } from '../constants.js';

export interface LoginOptions {
  org?: string;
  device?: boolean;
  /** false with --no-browser */
  browser?: boolean;
  withToken?: boolean;
  timeout?: string;
  /** --admin: also ask for the admin permission: keys and the deploy webhook (workspace admins). */
  admin?: boolean;
}

function requestedScope(options: LoginOptions): string {
  return options.admin ? OAUTH_CONFIG.ADMIN_SCOPE : OAUTH_CONFIG.SCOPE;
}

/** Whether a saved login's grant carries the admin permission (keys and the deploy webhook). */
export function hasAdminPermission(profile: Pick<Profile, 'scope'>): boolean {
  return (profile.scope ?? '').split(' ').includes('admin');
}

type LoginMethod = 'browser' | 'device' | 'token';

interface Authorized {
  tokens: OAuthTokenResponse;
  method: LoginMethod;
  /** Tell the browser that is waiting on the loopback callback (if any) how login ended. */
  answer(outcome: CallbackOutcome): Promise<void>;
}

/** Why this machine probably cannot show a local browser, or null. */
export function headlessReason(
  env: NodeJS.ProcessEnv = process.env,
  platform: NodeJS.Platform = process.platform
): string | null {
  if (env.SSH_CONNECTION || env.SSH_TTY) {
    return 'SSH session';
  }
  if (platform === 'linux' && !env.DISPLAY && !env.WAYLAND_DISPLAY) {
    return 'no display';
  }
  return null;
}

function parseTimeout(value: string | undefined): number {
  const timeoutMs = parseTimeoutSeconds(value, TIMEOUTS.LOGIN_DEFAULT_SECONDS);
  if (timeoutMs === null) {
    throw usageError('--timeout must be a whole number of seconds between 1 and 3600.');
  }
  return timeoutMs;
}

/** Print what the person has to do before waiting: JSON line for agents, text for people. */
function announce(waiting: WaitingForHuman, org: string | undefined, opened = false): void {
  waitingEvent({ ...waiting, ...(org ? { workspace: org } : {}) });
  if (waiting.method === 'device' && isJsonOutput()) {
    // Like a claim code, keep the device code on the stdout line, out of stderr.
    info(chalk.dim('The link and code are on the waiting_for_human line on stdout.'));
  } else if (waiting.method === 'device') {
    info(chalk.bold('Open this link on any device and confirm the code:'));
    info(`  ${waiting.url}`);
    info(`  Code: ${chalk.bold(waiting.userCode)}`);
  } else {
    info(
      chalk.bold(
        opened ? 'Opened this link in your browser to sign in:' : 'Open this link to sign in:'
      )
    );
    info(`  ${waiting.url}`);
  }
  if (org) {
    info(`Choose the workspace "${org}" on the approval page.`);
  }
  info(chalk.dim('\nWaiting for approval...'));
}

async function deviceLogin(
  endpoint: string,
  timeoutMs: number,
  org: string | undefined,
  scope: string
): Promise<Authorized> {
  const authorization = await startDeviceAuthorization(endpoint, timeoutMs, scope);
  announce(authorization.waiting, org);
  const tokens = await pollDeviceToken(authorization);
  return { tokens, method: 'device', answer: async () => {} }; // no browser is waiting
}

/** Choose the flow (D11): device code when asked or headless, otherwise the loopback browser flow. */
async function authorize(options: LoginOptions, timeoutMs: number): Promise<Authorized> {
  const scope = requestedScope(options);
  if (options.device) {
    const endpoint = await discoverDeviceAuthorizationEndpoint();
    if (!endpoint) {
      throw new CliError(
        'device_login_unsupported',
        `${currentOrigin()} does not support device login yet. Run \`${selectedCommand()} login\` without --device to sign in with a browser on this machine.`
      );
    }
    return await deviceLogin(endpoint, timeoutMs, options.org, scope);
  }

  const optionalDeviceEndpoint = () => discoverDeviceAuthorizationEndpoint().catch(() => null);
  const headless = options.browser === false ? null : headlessReason();
  if (headless) {
    const endpoint = await optionalDeviceEndpoint();
    if (endpoint) {
      info(chalk.dim(`No local browser (${headless}); signing in with a device code.\n`));
      return await deviceLogin(endpoint, timeoutMs, options.org, scope);
    }
    info(
      chalk.dim(
        `No local browser (${headless}), and this server does not offer device login.\n` +
          'Open the link in a browser that can reach this machine.\n'
      )
    );
  }

  const login = await startLoopbackLogin(timeoutMs, scope);
  try {
    // Try the browser before announcing the link, so a link the CLI abandons for a
    // device code is never printed (an agent relays the waiting_for_human line).
    const tryBrowser = options.browser !== false && !headless;
    const opened = tryBrowser && (await openBrowser(login.url));
    if (tryBrowser && !opened) {
      const endpoint = await optionalDeviceEndpoint();
      // A browser that came back anyway (its opener reported failure late) keeps its
      // login: switching now would issue a second grant and leave this one unsaved.
      if (endpoint && !login.settled()) {
        login.close(); // synchronous with the check: no later callback is accepted
        info(chalk.yellow('Could not open a browser; switching to a device code.\n'));
        return await deviceLogin(endpoint, timeoutMs, options.org, scope);
      }
      if (!login.settled()) info(chalk.yellow('Could not open a browser.'));
    }
    // The approval time starts now. A browser that already came back has nothing
    // left for a person to do, so its link is not announced.
    if (!login.settled()) announce(login.begin(), options.org, opened);
    return { tokens: await login.tokens, method: 'browser', answer: login.answer };
  } finally {
    login.close();
  }
}

/** Best-effort revocation of a grant the CLI will not keep. */
export async function discardGrant(token: string | undefined): Promise<void> {
  if (!token) return;
  try {
    await revokeCliToken(token);
  } catch (error) {
    info(chalk.yellow(`Could not revoke an unused Struct login: ${describeError(error)}`));
  }
}

function requireWorkspace(me: MeResponse): { id: string; name?: string | null } {
  if (!me.workspace) {
    throw new CliError('login_failed', 'Login failed: Struct did not report a workspace.');
  }
  return me.workspace;
}

/**
 * `--org` names the workspace the new login must be for. A browser or device login was approved
 * on a page where another workspace can be chosen; a `--with-token` token has no such page, so
 * its refusal asks for a token from the right workspace instead.
 */
function checkRequestedWorkspace(
  workspace: { id: string; name?: string | null },
  org: string | undefined,
  source: 'approval' | 'token' = 'approval'
): void {
  if (org && matchWorkspace([workspace], org).length === 0) {
    throw new CliError(
      'workspace_mismatch',
      source === 'token'
        ? `That token is for ${formatWorkspace(workspace)}, not "${org}". Nothing was saved. ` +
            `Use a token from a login to "${org}".`
        : `You approved ${formatWorkspace(workspace)}, but --org asked for "${org}". Nothing was saved. ` +
            `Run \`${selectedCommand()} login --org ${shellArg(org)}\` again and choose "${org}" on the approval page.`
    );
  }
}

/** A read-only login is replaced only by a login for its own workspace (matched by id). */
function checkReplacedWorkspace(
  workspace: { id: string; name?: string | null },
  replacing: { id: string; name?: string | null }
): void {
  if (workspace.id !== replacing.id) {
    throw new CliError(
      'workspace_mismatch',
      `You approved ${formatWorkspace(workspace)}, but this login was replacing the read-only ` +
        `login for ${formatWorkspace(replacing)}. Nothing was saved, and the read-only login was ` +
        `kept. Run \`${selectedCommand()} login --org ${shellArg(replacing.id)}\` again and choose ` +
        `${formatWorkspace(replacing)} on the approval page, or run ` +
        `\`${selectedCommand()} login --org <workspace>\` to add another workspace.`
    );
  }
}

export function profileFromLogin(
  me: MeResponse,
  workspace: { id: string; name?: string | null },
  source: Profile['source'],
  token: string,
  tokens?: OAuthTokenResponse
): Profile {
  return {
    version: 2,
    serverOrigin: currentOrigin(),
    workspace: { id: workspace.id, name: workspace.name ?? null },
    user: { id: me.user.id, email: me.user.email ?? null, name: me.user.name ?? null },
    role: me.role,
    source,
    accessToken: token,
    ...(tokens
      ? {
          loginId: newLoginId(),
          tokenType: tokens.token_type,
          expiresAt: Date.now() + tokens.expires_in * 1000,
          scope: tokens.scope,
          refreshToken: tokens.refresh_token,
        }
      : {}),
    savedAt: Date.now(),
  };
}

interface Saved {
  /** The profile now saved for the workspace. */
  profile: Profile;
  /** Whether an older login for the workspace was replaced. */
  replaced: boolean;
}

/**
 * Save the profile (replacing any older login for the same workspace) and
 * select it, holding the profile lock until it is selected so a concurrent
 * logout cannot remove it in between (lock order: profile, then state).
 *
 * A `token` profile (--with-token) never replaces a saved CLI (`oauth`) login: that
 * would revoke the login's grant, and the token being saved may belong to it (its
 * access token, current or from before a renewal). It fails with
 * `oauth_login_exists`, and nothing is saved, selected or revoked; the person
 * logs out first (which revokes that grant knowingly) or keeps the login.
 *
 * Replacing a login (login states in profiles.ts: any -> active (new)): the new
 * login is saved first, and only then is the old login's renewal record cleared,
 * so a failed save leaves the old login (and any renewal it must resume) as it was.
 * From the save on, the new grant is never revoked here; the old one is revoked
 * with its revocation token, which works even while it is renewing.
 */
export async function saveAndSelect(store: ProfileStore, profile: Profile): Promise<Saved> {
  const id = profile.workspace.id;
  const step: { previous: Profile | null; saved: boolean } = { previous: null, saved: false };
  try {
    bindLogin();
    return await store.withLock(id, async () => {
      const previous = await store.load(id);
      step.previous = previous;
      if (profile.source === 'token' && previous?.source === 'oauth') {
        throw oauthLoginExists(profile.workspace);
      }
      await store.save(profile);
      step.saved = true;
      // Only now: until the new login is saved, the record belongs to the old login's
      // unfinished renewal. A record left behind names the old token, except a damaged one,
      // which only makes the next command send the new login's refresh token right away.
      await store.clearRenewal(id).catch((error) => {
        info(
          chalk.yellow(
            `Could not remove ${store.profilePath(id)}'s renewal record: ${describeError(error)}`
          )
        );
      });
      await store.select(id);
      return { profile, replaced: previous !== null };
    });
  } catch (error) {
    // Not saved: the older login stays saved and usable, and a new CLI grant is revoked.
    if (!step.saved && profile.source === 'oauth') {
      await discardGrant(revocationToken(profile));
    }
    throw error;
  } finally {
    // One saved login per workspace: once the new one is saved, the replaced CLI grant
    // is no longer used anywhere, even if selecting the new login failed.
    if (step.saved && step.previous?.source === 'oauth') {
      await discardGrant(revocationToken(step.previous));
    }
  }
}

function oauthLoginExists(workspace: { id: string; name?: string | null }): CliError {
  const org = shellArg(workspace.id); // names can collide; the id cannot
  return new CliError(
    'oauth_login_exists',
    `${formatWorkspace(workspace)} already has a browser login saved on this computer, and --with-token ` +
      'does not replace it. Nothing was saved or revoked. Keep using that login for its own tokens, or run ' +
      `\`${selectedCommand()} logout --org ${org}\` first to revoke it, then retry \`${selectedCommand()} login --with-token --org ${org}\` ` +
      'with an independently issued token.'
  );
}

function finish(
  store: ProfileStore,
  profile: Profile,
  me: MeResponse,
  method: LoginMethod,
  replaced: boolean,
  tokens?: OAuthTokenResponse
): void {
  const workspace = profile.workspace;
  const who = me.user.email ?? me.user.name ?? me.user.id;
  info(chalk.green.bold(`Logged in to ${formatWorkspace(workspace)} as ${who}.`));
  info(chalk.dim(`Server: ${profile.serverOrigin}`));
  info(chalk.dim(`Saved to: ${store.profilePath(workspace.id)}\n`));
  if (envToken()) {
    info(chalk.yellow('STRUCT_TOKEN is set, so commands keep using it until you unset it.\n'));
  }
  const activation = activationFromMe(me.activation);
  const message = activation && activationMessage(activation);
  if (message && !isJsonOutput()) {
    info(chalk.yellow(`${message}\n`));
  }
  result({
    status: 'ok',
    loggedIn: true,
    reauthenticated: replaced,
    method,
    server: profile.serverOrigin,
    user: profile.user,
    workspace,
    role: profile.role ?? null,
    configPath: store.profilePath(workspace.id),
    ...(tokens
      ? { tokenType: tokens.token_type, expiresIn: tokens.expires_in, scope: tokens.scope }
      : {}),
    ...activationFields(activation),
  });
}

async function readStdin(): Promise<string> {
  let data = '';
  for await (const chunk of process.stdin) {
    data += chunk;
    if (data.length > 16384) break;
  }
  return data;
}

/** Check a token passed to --with-token with Struct, and the workspace it belongs to. */
async function checkToken(
  token: string,
  options: LoginOptions
): Promise<{ me: MeResponse; workspace: { id: string; name?: string | null } }> {
  let me: MeResponse;
  try {
    me = await getMeWithToken(token);
  } catch (error) {
    if (error instanceof CliError && error.exitCode === ExitCode.AuthRequired) {
      throw new CliError(
        'auth_required',
        'Struct rejected the token. Nothing was saved.',
        ExitCode.AuthRequired
      );
    }
    if (error instanceof CliError) throw error;
    throw new CliError('login_failed', `Login failed: ${describeError(error)}`);
  }
  const workspace = requireWorkspace(me);
  checkRequestedWorkspace(workspace, options.org, 'token');
  return { me, workspace };
}

/**
 * `struct login --with-token`: save a token read from stdin, after checking it with Struct.
 * A workspace with a saved browser login is refused (see `saveAndSelect`).
 */
async function loginWithToken(store: ProfileStore, options: LoginOptions): Promise<void> {
  if (process.stdin.isTTY) {
    throw usageError(`Pipe the token on stdin, for example: ${selectedCommand()} login --with-token < token.txt`);
  }
  const token = (await readStdin()).trim();
  if (!token || /\s/.test(token) || token.length > 4096) {
    throw usageError('Expected exactly one token on stdin.');
  }
  const { me, workspace } = await checkToken(token, options);
  const saved = await saveAndSelect(store, profileFromLogin(me, workspace, 'token', token));
  finish(store, saved.profile, me, 'token', saved.replaced);
}

export async function loginCommand(options: LoginOptions = {}): Promise<void> {
  const store = new ProfileStore();
  info(chalk.bold('\nStruct CLI Login\n'));

  if (options.withToken) {
    await loginWithToken(store, options);
    return;
  }
  const timeoutMs = parseTimeout(options.timeout);

  // Already logged in to the requested (or selected) workspace?
  const existing = options.org ? await store.find(options.org) : await store.current();
  // --admin on a login without the admin permission logs in again (a new grant replaces it).
  // A --with-token login records no scope, so it gets fresh consent too.
  const needsAdmin = options.admin && existing !== null && !hasAdminPermission(existing);
  // A login that can only read is replaced without asking, so `struct login` recovers from
  // write_login_required even without a terminal. The new login is saved before the old grant
  // is revoked (saveAndSelect).
  const readOnly = existing !== null && isReadOnlyLogin(existing);
  if (existing && readOnly) {
    info(chalk.yellow(`Your login to ${formatWorkspace(existing.workspace)} can only read.`));
    info('Logging in again to allow changes.\n');
  }
  if (existing && isUsable(existing) && !needsAdmin && !readOnly) {
    info(chalk.yellow(`You are already logged in to ${formatWorkspace(existing.workspace)}.`));
    info(chalk.dim(`Config: ${store.profilePath(existing.workspace.id)}\n`));
    const again = await confirm(
      'Do you want to log in again?',
      `Run \`${selectedCommand()} logout\` first to log in again, or \`${selectedCommand()} login --org <workspace>\` for another workspace.`
    );
    if (!again) {
      result({
        status: 'ok',
        loggedIn: true,
        reauthenticated: false,
        server: existing.serverOrigin,
        user: existing.user,
        workspace: existing.workspace,
        role: existing.role ?? null,
        configPath: store.profilePath(existing.workspace.id),
      });
      return;
    }
  }

  // The automatic replacement is bound to the read-only login's workspace id, with or without
  // `--org` (a name can be shared by two workspaces): approving another workspace saves nothing.
  // Adding a workspace with no saved login is unaffected, since `existing` is null then.
  const replacing = existing && readOnly ? existing.workspace : null;
  let authorized: Authorized;
  try {
    authorized = await authorize(
      replacing ? { ...options, org: replacing.name ?? replacing.id } : options,
      timeoutMs
    );
  } catch (error) {
    if (error instanceof CliError) throw error;
    throw new CliError('login_failed', `Login failed: ${describeError(error)}`);
  }
  const { tokens, method, answer } = authorized;

  // Learn which workspace was approved; a grant the CLI cannot file is revoked.
  // The browser hears the outcome first, so it never shows a sign-in that failed.
  let me: MeResponse;
  let workspace: { id: string; name?: string | null };
  try {
    me = await getMeWithToken(tokens.access_token);
    workspace = requireWorkspace(me);
    checkRequestedWorkspace(workspace, options.org);
    if (replacing) checkReplacedWorkspace(workspace, replacing);
  } catch (error) {
    const failure =
      error instanceof CliError
        ? error
        : new CliError('login_failed', `Login failed: ${describeError(error)}`);
    await answer({ ok: false, message: failure.message });
    await discardGrant(tokens.refresh_token ?? tokens.access_token);
    throw failure;
  }

  let saved: Saved;
  try {
    saved = await saveAndSelect(
      store,
      profileFromLogin(me, workspace, 'oauth', tokens.access_token, tokens)
    );
  } catch (error) {
    await answer({ ok: false, message: `Login failed: ${describeError(error)}` });
    throw error;
  }
  await answer({ ok: true });
  finish(store, saved.profile, me, method, saved.replaced, tokens);
}
