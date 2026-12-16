/**
 * Authenticated access to the generated Struct API client.
 *
 * Operations come from the generated Cloud client and are
 * bundled into the CLI. Credentials are attached per request, never through
 * global axios state, and redirects are refused so a token cannot be
 * forwarded beyond the configured server.
 */

import axios, {
  type AxiosAdapter,
  type AxiosRequestConfig,
  type AxiosResponse,
  type InternalAxiosRequestConfig,
} from 'axios';
import {
  getCurrentTenantTenantMeGet,
  getMeMeGet,
  revokeOauthToken,
} from '../generated/cloud.js';
import type { MeResponse } from '../generated/cloud.js';
import { accountNotActivatedError } from './activation.js';
import { accessToken, type Credential, resolveCredential } from '../auth/credentials.js';
import { authRequiredError, CliError, ExitCode, shellArg } from '../cli/runtime.js';
import { selectedCommand } from '../config/target.js';
import { readPending } from '../config/pending-claims.js';
import { isReadOnlyLogin } from '../config/profiles.js';
import { observabilityUrl, serverUrl } from '../config/server.js';
import { OAUTH_CONFIG, TIMEOUTS, USER_AGENT } from '../constants.js';
import { isObservabilityRoute } from './observability-routes.js';

export type { MeResponse };

/** Sent on every API call, so Struct can tell CLI versions apart. */
export { USER_AGENT };

/**
 * Sends the observability operations (`isObservabilityRoute`) to the observability API's
 * address, and every other call to the configured server. Set per request, never globally.
 */
const routeObservability: AxiosAdapter = (config: InternalAxiosRequestConfig) => {
  if (isObservabilityRoute(config.method, config.url)) {
    config.baseURL = observabilityUrl('/api');
  }
  return axios.getAdapter(axios.defaults.adapter)(config);
};

/** Request options for generated operations with an explicit bearer token. */
export function requestOptions(token?: string): AxiosRequestConfig {
  return {
    baseURL: serverUrl('/api'),
    adapter: routeObservability,
    headers: {
      'User-Agent': USER_AGENT,
      ...(token ? { Authorization: `Bearer ${token}` } : {}),
    },
    timeout: TIMEOUTS.DEFAULT_REQUEST_MS,
    maxRedirects: 0,
  };
}

function rejectedMessage(credential?: Credential): string {
  if (credential?.kind === 'env') {
    return 'Struct rejected STRUCT_TOKEN. Set a valid token or unset it to use your saved login.';
  }
  return `Struct rejected the saved login. Run \`${selectedCommand()} login\` to log in again.`;
}

/**
 * A valid login without the write permission (`write_login_required`). Fixed text; the login
 * is kept, since it still works for reads. Every recovery works without a terminal: `struct
 * login --org <id>` replaces a browser login whose saved scope lacks write without asking
 * (`isReadOnlyLogin`, `loginCommand`). A login with no saved scope is never replaced without
 * asking: a `--with-token` login is replaced with `struct login --with-token` or removed with
 * `struct logout` first; a browser login (which `--with-token` never replaces) is removed with
 * `struct logout` first. Every login and logout named here carries the refused login's
 * workspace id (`--org`), so another saved or newly selected workspace (`orgs switch` in another
 * terminal) is never the one replaced.
 */
function readOnlyMessage(credential?: Credential): string {
  if (credential?.kind === 'env') {
    return (
      'STRUCT_TOKEN can only read. Set it to a token from a login that allows changes, ' +
      `or unset it to use your saved login (run \`${selectedCommand()} login\` if none is saved).`
    );
  }
  if (credential?.kind === 'profile') {
    const org = shellArg(credential.profile.workspace.id);
    const relogin = `\`${selectedCommand()} logout --org ${org}\` and then \`${selectedCommand()} login --org ${org}\``;
    if (credential.profile.source === 'token') {
      return (
        'This login can only read. Save a token that allows changes with ' +
        `\`${selectedCommand()} login --with-token --org ${org}\`, or run ${relogin}.`
      );
    }
    if (!isReadOnlyLogin(credential.profile)) {
      return `This login can only read. Run ${relogin} to allow changes.`;
    }
    return `This login can only read. Run \`${selectedCommand()} login --org ${org}\` to allow changes.`;
  }
  return `This login can only read. Run \`${selectedCommand()} login\` to allow changes.`;
}

/**
 * A temporary key outside the allowed pre-claim commands (`workspace_unclaimed`). `struct init` is advised
 * (and named in `nextCommand`) only when it would resume the refused workspace: a saved login
 * (not STRUCT_TOKEN) whose workspace this server's pending claim names. Otherwise the advice is
 * the claim-token HTTP flow. The credential in use is never switched.
 */
async function unclaimedError(credential?: Credential): Promise<CliError> {
  const limits =
    'can manage deployment keys, query telemetry, publish Observations and configure native monitors. ' +
    'Before claim, ingest keys can only be created without --grant and read configuration for the entire workspace.';
  const pending = credential?.kind === 'profile' ? await readPending() : null;
  if (credential?.kind === 'profile' && pending?.workspace.id === credential.profile.workspace.id) {
    return new CliError(
      'workspace_unclaimed',
      `Nobody has claimed this workspace yet, so this login ${limits} Run \`${selectedCommand()} init\` to ` +
        'get a claim link for a person; once they claim it, the CLI works as them.',
      ExitCode.Error,
      { nextCommand: `${selectedCommand()} init` }
    );
  }
  const viaHttp =
    'Ask for a claim link with the claim token from its signup: `POST /api/agent/identity/claim` ' +
    `(see ${serverUrl('/auth.md')}).`;
  if (credential?.kind === 'env') {
    return new CliError(
      'workspace_unclaimed',
      `Nobody has claimed this workspace yet, so STRUCT_TOKEN ${limits} ${viaHttp} After the ` +
        'claim, STRUCT_TOKEN still overrides any saved login: unset it, or set it to the new ' +
        "login's token."
    );
  }
  return new CliError(
    'workspace_unclaimed',
    `Nobody has claimed this workspace yet, so this login ${limits} No claim for it is ` +
      `waiting on this machine, so \`${selectedCommand()} init\` would not resume it. ${viaHttp}`
  );
}

/** Map auth, activation and unclaimed-workspace failures; other errors pass through unchanged. */
async function mapApiError(error: unknown, credential?: Credential): Promise<unknown> {
  if (axios.isAxiosError(error) && error.response?.status === 401) {
    return authRequiredError(rejectedMessage(credential));
  }
  const body = axios.isAxiosError(error)
    ? (error.response?.data as
        | { code?: unknown; bookingUrl?: unknown; detail?: { code?: unknown } }
        | undefined)
    : undefined;
  if (
    axios.isAxiosError(error) &&
    error.response?.status === 403 &&
    body?.detail?.code === 'write_login_required'
  ) {
    return new CliError('write_login_required', readOnlyMessage(credential), ExitCode.AuthRequired);
  }
  if (
    axios.isAxiosError(error) &&
    error.response?.status === 403 &&
    body?.detail?.code === 'workspace_unclaimed'
  ) {
    return unclaimedError(credential);
  }
  if (
    axios.isAxiosError(error) &&
    error.response?.status === 403 &&
    body?.code === 'account_not_activated'
  ) {
    return accountNotActivatedError(body.bookingUrl);
  }
  return error;
}

/**
 * Run a generated operation with the command's credential (STRUCT_TOKEN or the
 * selected saved login, refreshed if needed). A 401 means the server no longer
 * accepts it, so it becomes an auth-required error (exit 4). A 403
 * `write_login_required` (a valid read-only login on a change) becomes
 * `write_login_required` (exit 4), and the saved login is kept. A 403
 * `account_not_activated` becomes a CLI error with the setup-call message, and a 403
 * `workspace_unclaimed` (a temporary key before the claim) one with the claim's next step.
 */
export async function callApi<T>(
  operation: (options: AxiosRequestConfig) => Promise<AxiosResponse<T>>,
  credential?: Credential
): Promise<T> {
  const resolved = credential ?? (await resolveCredential());
  const options = requestOptions(await accessToken(resolved));
  try {
    return (await operation(options)).data;
  } catch (error) {
    throw await mapApiError(error, resolved);
  }
}

/**
 * For an operation with `responseType: 'arraybuffer'` (a file download): axios then hands
 * error bodies over as bytes too. Decode a JSON error body back into an object, so the
 * shared mapping still sees `code` (such as `account_not_activated` and its booking URL)
 * and commands still see `detail`. Successful responses keep their bytes.
 */
export async function withJsonErrorBody<T>(call: () => Promise<T>): Promise<T> {
  try {
    return await call();
  } catch (error) {
    const response = axios.isAxiosError(error) ? error.response : undefined;
    const data: unknown = response?.data;
    if (response && (data instanceof ArrayBuffer || ArrayBuffer.isView(data))) {
      const bytes =
        data instanceof ArrayBuffer
          ? Buffer.from(data)
          : Buffer.from(data.buffer, data.byteOffset, data.byteLength);
      try {
        response.data = JSON.parse(bytes.toString('utf8'));
      } catch {
        // Not JSON: leave the body as it came.
      }
    }
    throw error;
  }
}

/** Run a generated operation with a token that is not saved yet (during login). */
export async function callApiWithToken<T>(
  operation: (options: AxiosRequestConfig) => Promise<AxiosResponse<T>>,
  token: string
): Promise<T> {
  try {
    return (await operation(requestOptions(token))).data;
  } catch (error) {
    throw await mapApiError(error);
  }
}

/** Who the credential belongs to: user, workspace, role and activation. */
export function getMe(credential?: Credential): Promise<MeResponse> {
  return callApi(getMeMeGet, credential);
}

export function getMeWithToken(token: string): Promise<MeResponse> {
  return callApiWithToken(getMeMeGet, token);
}

/**
 * Revoke the CLI grant that `token` belongs to (RFC 7009). The server answers
 * 200 for any token, so success means the grant is no longer active. Throws on
 * network failures and non-2xx responses.
 */
export async function revokeCliToken(token: string): Promise<void> {
  await revokeOauthToken({ token, client_id: OAUTH_CONFIG.CLIENT_ID }, requestOptions());
}

/** The tenant that the credential belongs to. */
export async function getCurrentTenant(credential?: Credential): Promise<{ id: string }> {
  const data = await callApi(
    (options) => getCurrentTenantTenantMeGet(undefined, options),
    credential
  );
  const id = (data as { id?: unknown } | null)?.id;
  if (typeof id !== 'string') {
    throw new Error('Server returned an unexpected tenant response');
  }
  return { id };
}
