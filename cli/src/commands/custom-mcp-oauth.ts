/**
 * `struct connect custom-mcp --url … --auth oauth`: authorize Struct with the MCP server's OAuth in a
 * browser, as `struct login` does. The server starts the authorization (`POST
 * /api/custom-mcp-providers/oauth/start`), the CLI prints the link (and opens it when it can), then polls
 * `GET /api/custom-mcp-providers/oauth/sessions/{id}` until the person finished. The session belongs to
 * this login's user and workspace, and to this URL; its id is what the connect then saves with.
 */
import chalk from 'chalk';
import {
  getCustomMcpOauthSessionCustomMcpProvidersOauthSessionsSessionIdGet,
  startCustomMcpOauthCustomMcpProvidersOauthStartPost,
} from '../generated/cloud.js';
import type { OAuthStartRequestClientAuthMethod } from '../generated/cloud.js';
import { ApiError } from '../api/errors.js';
import { callSetup } from '../api/setup.js';
import { type Credential } from '../auth/credentials.js';
import { openBrowser } from '../auth/oauth-flow.js';
import { MIN_REQUEST_MS, pollUntil } from '../cli/poll.js';
import { CliError, info, waitingEvent } from '../cli/runtime.js';
import { TIMEOUTS } from '../constants.js';
import { headlessReason } from './login.js';

/** How long the server keeps an authorization (its OAuth state lives 10 minutes). */
const WAIT_MS = 10 * 60 * 1000;

/** An OAuth client the MCP server's admin created for Struct (none: Struct registers one). */
export interface CustomMcpOauthClient {
  clientId?: string;
  clientSecret?: string;
  /** How that client sends its secret (`client_secret_post` or `client_secret_basic`). */
  clientAuthMethod?: string;
}

/** The finished authorization's session id, for `oauth_session_id`. */
export async function authorizeCustomMcp(
  url: string,
  credential: Credential,
  { clientId, clientSecret, clientAuthMethod }: CustomMcpOauthClient = {},
  { pollMs = Number(process.env.STRUCT_POLL_INTERVAL_MS) || 2000, browser = true } = {}
): Promise<string> {
  const started = await callSetup(
    (request) =>
      startCustomMcpOauthCustomMcpProvidersOauthStartPost(
        {
          url,
          ...(clientId ? { clientId } : {}),
          ...(clientSecret ? { clientSecret } : {}),
          ...(clientSecret && clientAuthMethod
            ? { clientAuthMethod: clientAuthMethod as OAuthStartRequestClientAuthMethod }
            : {}),
        },
        request
      ),
    credential
  );
  const link = started.authorizationUrl;
  const sessionId = started.oauthSessionId;
  // The link first, so an agent can pass it on while a browser opens.
  waitingEvent({ provider: 'custom_mcp', url: link, sessionId });
  const opened = browser && !headlessReason() && (await openBrowser(link));
  info(
    chalk.bold(
      opened
        ? 'Opened this link in your browser to authorize Struct with the MCP server:'
        : 'Open this link in a browser to authorize Struct with the MCP server:'
    )
  );
  info(`  ${link}`);
  info(chalk.dim('The authorization lasts 10 minutes.\n\nWaiting...'));
  const status = await waitForAuthorization(
    (timeLeft) =>
      callSetup((request) => {
        // callSetup may first renew the login (awaited in full): the time left is measured again
        // right before sending, and no request outlives the deadline.
        const left = timeLeft();
        if (left < MIN_REQUEST_MS) return Promise.reject(authorizationTimedOut());
        return getCustomMcpOauthSessionCustomMcpProvidersOauthSessionsSessionIdGet(sessionId, {
          ...request,
          timeout: Math.min(request.timeout ?? TIMEOUTS.DEFAULT_REQUEST_MS, left),
        });
      }, credential).then((session) => session.status),
    { deadline: Date.now() + WAIT_MS, pollMs }
  );
  if (status === 'failed') {
    throw new CliError(
      'oauth_failed',
      'The MCP server did not authorize Struct (declined, or the token exchange failed). Nothing was saved.'
    );
  }
  return sessionId;
}

const authorizationTimedOut = () =>
  new CliError(
    'timeout',
    'Stopped waiting for the authorization. Run the command again when you can finish it in a browser.'
  );

/**
 * Poll until the authorization is `complete` or `failed`, within `deadline` (`pollUntil`: every request and
 * sleep fits in the time left, a brief outage is retried, a late answer is not accepted). A 404 means the
 * session expired or is someone else's. Exported for tests.
 */
export async function waitForAuthorization(
  poll: (timeLeft: () => number) => Promise<string>,
  { deadline, pollMs, now = Date.now }: { deadline: number; pollMs: number; now?: () => number }
): Promise<'complete' | 'failed'> {
  const status = await pollUntil(poll, {
    deadline,
    now,
    intervalMs: () => pollMs,
    isFinal: (answer) => answer === 'complete' || answer === 'failed',
    timedOut: authorizationTimedOut,
    mapError: (error) =>
      error instanceof ApiError && error.status === 404
        ? new CliError(
            'oauth_session_expired',
            'The authorization expired or was not found. Run the command again.'
          )
        : undefined,
  });
  return status as 'complete' | 'failed';
}
