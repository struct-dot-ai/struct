/**
 * OAuth 2.0 for the Struct CLI: authorization code + PKCE with a loopback
 * callback on an ephemeral 127.0.0.1 port, device authorization (RFC 8628),
 * token refresh and discovery.
 *
 * STRUCT_API_URL is the transport for every request. Discovery metadata may
 * name a different public host (for example a tunnel); the CLI only takes
 * endpoint paths and identifiers from it and never sends credentials there.
 */

import http from 'http';
import os from 'os';
import axios from 'axios';
import type open from 'open';
import { generateCodeChallenge, generateCodeVerifier } from './pkce.js';
import { CliError, PLAIN_ARGUMENT } from '../cli/runtime.js';
import { serverBaseUrl, serverOrigin, serverUrl } from '../config/server.js';
import { API_CONFIG, OAUTH_CONFIG, TIMEOUTS, USER_AGENT } from '../constants.js';

export interface OAuthTokenResponse {
  access_token: string;
  token_type: string;
  expires_in: number;
  scope: string;
  refresh_token?: string;
}

/** An RFC 6749 error response from the token or device endpoint (e.g. `invalid_grant`). */
export class OAuthError extends Error {
  constructor(
    readonly error: string,
    readonly status: number
  ) {
    super(`Struct returned ${error}`);
    this.name = 'OAuthError';
  }
}

/** What the person has to do, printed before the CLI starts waiting. */
export interface WaitingForHuman {
  method: 'browser' | 'device';
  url: string;
  verificationUri?: string;
  userCode?: string;
  expiresAt: string;
}

const formOptions = {
  headers: { 'Content-Type': 'application/x-www-form-urlencoded', 'User-Agent': USER_AGENT },
  timeout: TIMEOUTS.DEFAULT_REQUEST_MS,
  maxRedirects: 0,
};

/**
 * POST a form to the token endpoint. RFC 6749 errors become OAuthError; network
 * failures and server errors are rethrown unchanged so callers can tell a
 * revoked grant (`invalid_grant`) from a transient problem. A timeout that is not
 * positive sends nothing and throws.
 */
export async function requestToken(
  params: Record<string, string>,
  timeoutMs: number = TIMEOUTS.DEFAULT_REQUEST_MS
): Promise<OAuthTokenResponse> {
  if (!(timeoutMs > 0)) {
    // Never stretched to a minimum: a request whose deadline (for example the device code's
    // expiry) has passed is not sent at all.
    throw new Error('the request deadline passed before it was sent');
  }
  let data: unknown;
  try {
    ({ data } = await axios.post(serverUrl(API_CONFIG.TOKEN_PATH), new URLSearchParams(params), {
      ...formOptions,
      timeout: Math.min(timeoutMs, TIMEOUTS.DEFAULT_REQUEST_MS),
    }));
  } catch (error) {
    const body = axios.isAxiosError(error) ? error.response?.data : undefined;
    const status = axios.isAxiosError(error) ? (error.response?.status ?? 0) : 0;
    if (status >= 400 && status < 500 && typeof (body as { error?: unknown })?.error === 'string') {
      throw new OAuthError((body as { error: string }).error, status);
    }
    throw error;
  }
  const tokens = data as Partial<OAuthTokenResponse> | null;
  if (typeof tokens?.access_token !== 'string' || !tokens.access_token) {
    throw new Error('Struct returned an unexpected token response');
  }
  return {
    access_token: tokens.access_token,
    token_type: typeof tokens.token_type === 'string' ? tokens.token_type : 'Bearer',
    expires_in: typeof tokens.expires_in === 'number' ? tokens.expires_in : 3600,
    scope: typeof tokens.scope === 'string' ? tokens.scope : OAUTH_CONFIG.SCOPE,
    ...(typeof tokens.refresh_token === 'string' ? { refresh_token: tokens.refresh_token } : {}),
  };
}

export function refreshTokens(
  refreshToken: string,
  timeoutMs: number = TIMEOUTS.REFRESH_REQUEST_MS
): Promise<OAuthTokenResponse> {
  return requestToken(
    {
      grant_type: 'refresh_token',
      client_id: OAUTH_CONFIG.CLIENT_ID,
      refresh_token: refreshToken,
    },
    timeoutMs
  );
}

/** Human-readable reason for a failed request, without echoing request bodies. */
export function describeError(error: unknown): string {
  if (error instanceof OAuthError || error instanceof CliError) {
    return error.message;
  }
  if (axios.isAxiosError(error)) {
    return error.response
      ? `Struct responded with HTTP ${error.response.status}`
      : `could not reach ${serverOrigin()} (${error.code ?? error.message})`;
  }
  return error instanceof Error ? error.message : String(error);
}

// ---------------------------------------------------------------------------
// Discovery

const LOOPBACK_HOSTS = new Set(['localhost', '127.0.0.1', '[::1]']);

/** `http(s)://<host>[:port]/mcp` with a plain host name, IPv4 address or bracketed IPv6 address. */
const MCP_RESOURCE_SHAPE = /^https?:\/\/(?:[a-z0-9.-]+|\[[0-9a-f:.]+\])(?::[0-9]{1,5})?\/mcp$/i;

/**
 * Whether `value` is an MCP resource URL the CLI may write into client
 * configuration or pass to a client's command line: `https://<host>[:port]/mcp`,
 * or `http://` on a loopback host, with no credentials, query or fragment. The
 * host is a DNS name or IPv4 address (letters, digits, dots and hyphens; any
 * case) or, for https, a bracketed IPv6 address, so the value is a plain
 * argument with nothing a shell or cmd.exe would interpret. The URL parser
 * checks it (lowercase host, default port dropped, valid port and address),
 * but the value is used as advertised: it is the audience MCP clients ask for.
 *
 * It may name another host than STRUCT_API_URL (the server's public address,
 * for example a tunnel to a local server); the CLI never sends credentials to it.
 */
export function isValidMcpResource(value: string): boolean {
  if (!MCP_RESOURCE_SHAPE.test(value) || !PLAIN_ARGUMENT.test(value)) {
    return false;
  }
  let resource: URL;
  try {
    resource = new URL(value);
  } catch {
    return false;
  }
  const loopback = LOOPBACK_HOSTS.has(resource.hostname);
  return (
    (resource.protocol === 'https:' || (resource.protocol === 'http:' && loopback)) &&
    resource.pathname === '/mcp'
  );
}

/** The MCP resource URL advertised by the configured server, exactly as advertised. */
export async function discoverMcpResource(): Promise<string> {
  const { data } = await axios.get<{ resource?: unknown }>(
    serverUrl(API_CONFIG.MCP_RESOURCE_METADATA_PATH),
    { headers: { 'User-Agent': USER_AGENT }, timeout: TIMEOUTS.DEFAULT_REQUEST_MS, maxRedirects: 0 }
  );
  if (typeof data?.resource !== 'string' || !isValidMcpResource(data.resource)) {
    throw new Error('Server did not advertise a valid MCP resource');
  }
  return data.resource;
}

/**
 * The device authorization endpoint on the configured server, or null when the
 * server does not advertise one. Only the advertised path is used.
 */
export async function discoverDeviceAuthorizationEndpoint(): Promise<string | null> {
  let data: { device_authorization_endpoint?: unknown } | undefined;
  try {
    ({ data } = await axios.get(serverUrl(API_CONFIG.AUTHORIZATION_SERVER_METADATA_PATH), {
      headers: { 'User-Agent': USER_AGENT },
      timeout: TIMEOUTS.DEFAULT_REQUEST_MS,
      maxRedirects: 0,
    }));
  } catch (error) {
    if (axios.isAxiosError(error) && error.response?.status === 404) {
      return null; // a server without metadata has no device login either
    }
    throw error;
  }
  const advertised = data?.device_authorization_endpoint;
  if (typeof advertised !== 'string' || !advertised) {
    return null;
  }
  let pathname: string;
  try {
    pathname = new URL(advertised, serverBaseUrl()).pathname;
  } catch {
    return null;
  }
  return serverUrl(pathname);
}

// ---------------------------------------------------------------------------
// Browser login (authorization code + PKCE, loopback callback)

export interface LoopbackLogin {
  /** The authorization link. */
  url: string;
  /**
   * Start the approval budget (`timeoutMs` from now) and return what to announce.
   * Called when the link is announced, so slow preparation (like opening a
   * browser) never shortens the time the person has, and an announced link
   * always has a listening callback.
   */
  begin(): WaitingForHuman;
  /**
   * Whether the listener has stopped waiting: the browser came back (with a code,
   * whose exchange has then started, or an error), or it was closed.
   */
  settled(): boolean;
  /**
   * Resolves with the tokens once the browser returns to the callback. The browser
   * waits for its page until `answer` is called; a failed exchange answers it.
   */
  tokens: Promise<OAuthTokenResponse>;
  /** Show the waiting browser the outcome. Only the first answer is shown. */
  answer(outcome: CallbackOutcome): Promise<void>;
  /** Stop listening. A callback that has not arrived yet is refused; an exchange already started still completes. */
  close(): void;
}

/**
 * Start a loopback login: bind the callback, build the link, and wait for the code.
 * `scope` is what the approval page shows and the grant stores (default `read write`).
 */
export async function startLoopbackLogin(
  timeoutMs: number,
  scope: string = OAUTH_CONFIG.SCOPE
): Promise<LoopbackLogin> {
  const codeVerifier = generateCodeVerifier();
  const state = generateCodeVerifier();
  const callback = await startCallbackServer(state);

  const authUrl = new URL(serverUrl(API_CONFIG.AUTHORIZE_PATH));
  authUrl.searchParams.set('client_id', OAUTH_CONFIG.CLIENT_ID);
  authUrl.searchParams.set('redirect_uri', callback.redirectUri);
  authUrl.searchParams.set('response_type', 'code');
  authUrl.searchParams.set('code_challenge', generateCodeChallenge(codeVerifier));
  authUrl.searchParams.set('code_challenge_method', 'S256');
  authUrl.searchParams.set('state', state);
  authUrl.searchParams.set('scope', scope);
  // API login uses the server's struct-cli default audience, which can differ
  // from STRUCT_API_URL (for example, localhost behind a public tunnel).

  const tokens = callback.code.then((code) =>
    requestToken({
      grant_type: 'authorization_code',
      client_id: OAUTH_CONFIG.CLIENT_ID,
      redirect_uri: callback.redirectUri,
      code,
      code_verifier: codeVerifier,
    }).catch(async (error: unknown) => {
      await callback.answer({
        ok: false,
        message: `Struct could not finish signing in (${describeError(error)}).`,
      });
      throw error;
    })
  );
  // Rejections are observed by the caller; avoid unhandled-rejection noise if it switches flows.
  tokens.catch(() => {});
  const url = authUrl.toString();
  return {
    url,
    begin: () => {
      callback.startTimeout(timeoutMs);
      return { method: 'browser', url, expiresAt: new Date(Date.now() + timeoutMs).toISOString() };
    },
    settled: callback.settled,
    tokens,
    answer: callback.answer,
    close: callback.close,
  };
}

/**
 * Open the link in the default browser. Resolves false when no browser could
 * be launched (missing opener, or it exits with an error soon after starting).
 */
export async function openBrowser(url: string): Promise<boolean> {
  let child: Awaited<ReturnType<typeof open>>;
  try {
    // Loaded only here: the opener needs Node 18.4 or later (it imports `constants` from
    // `node:fs/promises`), and a static import would stop every command on Node 18.0 to 18.3.
    const { default: openUrl } = await import('open');
    child = await openUrl(url, { wait: false });
  } catch {
    return false;
  }
  if (!child || typeof child.once !== 'function') {
    return true;
  }
  return new Promise((resolve) => {
    const timer = setTimeout(() => resolve(true), 2000);
    const done = (opened: boolean) => {
      clearTimeout(timer);
      resolve(opened);
    };
    child.once('error', () => done(false));
    child.once('exit', (code) => done(code === 0 || code === null));
  });
}

/** What the browser that came back to the callback is told. */
export type CallbackOutcome = { ok: true } | { ok: false; message: string };

interface CallbackServer {
  redirectUri: string;
  code: Promise<string>;
  /** Fail with login_timeout unless the callback arrives within `timeoutMs`. */
  startTimeout(timeoutMs: number): void;
  settled(): boolean;
  /** Answer the browser held open by the callback; later answers do nothing. */
  answer(outcome: CallbackOutcome): Promise<void>;
  close(): void;
}

function page(title: string, message: string): string {
  return `<!doctype html><html><head><meta charset="utf-8" /><title>Struct CLI</title></head><body><h1>${escapeHtml(title)}</h1><p>${escapeHtml(message)}</p></body></html>`;
}

/**
 * Listen on an ephemeral 127.0.0.1 port for the single OAuth redirect.
 *
 * The browser that brings the code waits for its page until the login has an
 * outcome (`answer`), so it never reports a sign-in the CLI then rejects. If no
 * answer comes within CALLBACK_ANSWER_MS, it is sent to the terminal instead.
 */
function startCallbackServer(expectedState: string): Promise<CallbackServer> {
  return new Promise((resolveServer, rejectServer) => {
    let settled = false;
    let timeout: NodeJS.Timeout | undefined;
    let held: http.ServerResponse | null = null;
    let answerTimeout: NodeJS.Timeout | undefined;

    const respond = (status: number, html: string) =>
      new Promise<void>((resolve) => {
        const res = held;
        held = null;
        clearTimeout(answerTimeout);
        if (!res || res.writableEnded || res.destroyed) {
          resolve();
          return;
        }
        res.once('close', () => resolve());
        res.writeHead(status, { 'Content-Type': 'text/html; charset=utf-8' });
        res.end(html, () => resolve());
      });
    const answer = (outcome: CallbackOutcome) =>
      outcome.ok
        ? respond(
            200,
            page(
              'You are signed in to the Struct CLI',
              'You can close this tab and return to your terminal.'
            )
          )
        : respond(400, page('Sign-in failed', `${outcome.message} You can close this tab.`));
    let resolveCode!: (code: string) => void;
    let rejectCode!: (error: Error) => void;
    const code = new Promise<string>((resolve, reject) => {
      resolveCode = resolve;
      rejectCode = reject;
    });
    code.catch(() => {});

    const finish = (error: Error | null, value?: string) => {
      if (settled) return;
      settled = true;
      clearTimeout(timeout);
      server.close();
      if (error) rejectCode(error);
      else resolveCode(value!);
    };

    const server = http.createServer((req, res) => {
      let requestUrl: URL;
      try {
        requestUrl = new URL(req.url ?? '/', 'http://127.0.0.1');
      } catch {
        // For example `GET //`: not the callback, and the login keeps waiting.
        res.writeHead(400, { 'Content-Type': 'text/plain; charset=utf-8' });
        res.end('Bad request');
        return;
      }
      if (requestUrl.pathname !== OAUTH_CONFIG.CALLBACK_PATH || settled) {
        res.writeHead(404, { 'Content-Type': 'text/plain; charset=utf-8' });
        res.end('Not found');
        return;
      }
      const params = requestUrl.searchParams;
      const fail = (message: string, error: Error) => {
        res.writeHead(400, { 'Content-Type': 'text/html; charset=utf-8' });
        res.end(page('Sign-in failed', `${message} You can close this tab.`));
        finish(error);
      };
      const error = params.get('error');
      if (error) {
        fail(
          `Error: ${error}.`,
          error === 'access_denied'
            ? new CliError('access_denied', 'Access was denied in the browser.')
            : new Error(`OAuth error: ${error}`)
        );
        return;
      }
      if (params.get('state') !== expectedState) {
        fail('Invalid state parameter.', new Error('Invalid state parameter'));
        return;
      }
      const authorizationCode = params.get('code');
      if (!authorizationCode) {
        fail('Missing authorization code.', new Error('Missing authorization code'));
        return;
      }
      // Hold the page until the login has an outcome (see `answer`).
      held = res;
      res.once('close', () => {
        if (held === res) {
          held = null;
          clearTimeout(answerTimeout);
        }
      });
      answerTimeout = setTimeout(
        () =>
          void respond(
            200,
            page(
              'Return to your terminal',
              'Return to your terminal to finish signing in. You can close this tab.'
            )
          ),
        TIMEOUTS.CALLBACK_ANSWER_MS
      );
      finish(null, authorizationCode);
    });

    server.on('error', (error) => {
      if (!settled) {
        settled = true;
        clearTimeout(timeout);
        rejectServer(error);
      }
    });
    server.listen(0, OAUTH_CONFIG.CALLBACK_HOST, () => {
      const address = server.address();
      const port = typeof address === 'object' && address ? address.port : 0;
      resolveServer({
        redirectUri: `http://${OAUTH_CONFIG.CALLBACK_HOST}:${port}${OAUTH_CONFIG.CALLBACK_PATH}`,
        code,
        startTimeout: (timeoutMs) => {
          if (settled) return;
          clearTimeout(timeout);
          timeout = setTimeout(
            () =>
              finish(
                new CliError('login_timeout', 'Timed out waiting for approval in the browser.')
              ),
            timeoutMs
          );
        },
        settled: () => settled,
        answer,
        close: () => finish(new CliError('login_cancelled', 'Browser login was stopped.')),
      });
    });
  });
}

// ---------------------------------------------------------------------------
// Device login (RFC 8628)

export interface DeviceAuthorization {
  waiting: WaitingForHuman;
  deviceCode: string;
  interval: number;
  expiresAtMs: number;
}

function httpUrl(value: unknown): string | null {
  if (typeof value !== 'string') return null;
  try {
    const parsed = new URL(value);
    return ['http:', 'https:'].includes(parsed.protocol) ? parsed.toString() : null;
  } catch {
    return null;
  }
}

/** Ask the server for a device code and the link and code to show the person. */
export async function startDeviceAuthorization(
  endpoint: string,
  timeoutMs: number,
  scope: string = OAUTH_CONFIG.SCOPE
): Promise<DeviceAuthorization> {
  const { data } = await axios.post(
    endpoint,
    new URLSearchParams({
      client_id: OAUTH_CONFIG.CLIENT_ID,
      scope,
      device_name: `Struct CLI on ${os.hostname()}`,
    }),
    formOptions
  );
  const verificationUri = httpUrl(data?.verification_uri);
  if (
    typeof data?.device_code !== 'string' ||
    typeof data?.user_code !== 'string' ||
    !verificationUri
  ) {
    throw new Error('Struct returned an unexpected device authorization response');
  }
  const expiresIn = typeof data.expires_in === 'number' ? data.expires_in * 1000 : timeoutMs;
  const expiresAtMs = Date.now() + Math.min(expiresIn, timeoutMs);
  return {
    waiting: {
      method: 'device',
      url: httpUrl(data.verification_uri_complete) ?? verificationUri,
      verificationUri,
      userCode: data.user_code,
      expiresAt: new Date(expiresAtMs).toISOString(),
    },
    deviceCode: data.device_code,
    interval: typeof data.interval === 'number' && data.interval > 0 ? data.interval : 5,
    expiresAtMs,
  };
}

/**
 * Poll the token endpoint until the person approves, denies, or the code
 * expires. Every poll waits the server's interval first (never earlier), which
 * grows by 5 seconds after `slow_down` or a request that got no answer, and
 * neither a wait nor a request runs past the deadline (`--timeout`, or the
 * code's own expiry if sooner).
 */
export async function pollDeviceToken(
  authorization: DeviceAuthorization
): Promise<OAuthTokenResponse> {
  const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));
  let intervalMs = authorization.interval * 1000;
  for (;;) {
    const remaining = authorization.expiresAtMs - Date.now();
    if (remaining <= intervalMs) {
      // The next poll would come after the deadline: wait it out, then stop.
      await sleep(Math.max(0, remaining));
      throw new CliError('login_timeout', 'Timed out waiting for the device code to be approved.');
    }
    await sleep(intervalMs);
    try {
      return await requestToken(
        {
          grant_type: OAUTH_CONFIG.DEVICE_CODE_GRANT,
          device_code: authorization.deviceCode,
          client_id: OAUTH_CONFIG.CLIENT_ID,
        },
        authorization.expiresAtMs - Date.now()
      );
    } catch (error) {
      if (!(error instanceof OAuthError)) {
        // Network or server trouble: keep waiting until the code expires. Without an
        // answer (a timeout or a lost connection) poll less often, as RFC 8628 §3.5 asks.
        if (axios.isAxiosError(error) && !error.response) {
          intervalMs += 5000;
        }
        continue;
      }
      if (error.error === 'authorization_pending') continue;
      if (error.error === 'slow_down') {
        intervalMs += 5000;
        continue;
      }
      if (error.error === 'access_denied') {
        throw new CliError('access_denied', 'Access was denied on the approval page.');
      }
      if (error.error === 'expired_token') {
        throw new CliError('login_timeout', 'The device code expired before it was approved.');
      }
      throw error;
    }
  }
}

function escapeHtml(value: string): string {
  return value.replace(/[&<>"']/g, (character) => {
    const entities: Record<string, string> = {
      '&': '&amp;',
      '<': '&lt;',
      '>': '&gt;',
      '"': '&quot;',
      "'": '&#39;',
    };
    return entities[character];
  });
}
