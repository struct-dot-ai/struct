/**
 * Struct CLI Constants
 */

import { createRequire } from 'node:module';
import { TIMEOUTS as OBSERVABILITY_TIMEOUTS } from './observability/timeouts.js';

const { version } = createRequire(import.meta.url)('../package.json');
export const USER_AGENT = `struct-cli/${version}`;

// OAuth configuration. The server registers http://127.0.0.1/callback for
// struct-cli and accepts any loopback port (RFC 8252), so the CLI binds an
// ephemeral port on 127.0.0.1 for each login.
export const OAUTH_CONFIG = {
  CLIENT_ID: 'struct-cli',
  CALLBACK_HOST: '127.0.0.1',
  CALLBACK_PATH: '/callback',
  SCOPE: 'read write',
  /** `struct login --admin`: adds the separately approved admin permission (keys and the deploy webhook). */
  ADMIN_SCOPE: 'read write admin',
  DEVICE_CODE_GRANT: 'urn:ietf:params:oauth:grant-type:device_code',
  /** `struct init`: the agent's login once a person claims its workspace (auth.md claim grant). */
  CLAIM_GRANT: 'urn:workos:agent-auth:grant-type:claim',
};

export const DEFAULT_API_URL = 'https://api.struct.ai';
/** The hosted cloud's observability API, for the operations in `api/observability-routes`. */
export const DEFAULT_OBSERVABILITY_API_URL = 'https://obs-api.struct.ai';

// API configuration
export const API_CONFIG = {
  BASE_URL: process.env.STRUCT_API_URL || DEFAULT_API_URL,
  /** Unset: the hosted observability API with Struct's hosted API, else BASE_URL (`observabilityBaseUrl`). */
  OBSERVABILITY_BASE_URL: process.env.STRUCT_OBSERVABILITY_API_URL as string | undefined,
  AUTHORIZE_PATH: '/api/oauth/authorize',
  TOKEN_PATH: '/api/oauth/token',
  AUTHORIZATION_SERVER_METADATA_PATH: '/.well-known/oauth-authorization-server',
  MCP_RESOURCE_METADATA_PATH: '/.well-known/oauth-protected-resource/mcp',
};

// Local configuration
export const LOCAL_CONFIG = {
  CONFIG_DIR: '.struct',
  PROFILES_DIR: 'profiles',
  /** `struct init`: the claim token of a workspace not claimed yet, one per server. */
  PENDING_CLAIMS_DIR: 'pending-claims',
  STATE_FILE: 'state.json',
};

// One refresh request (see "Login states" in src/config/profiles.ts).
const REFRESH_REQUEST_MS = 15000;
// The most refresh requests one command sends under a profile lock: the token that was sent and
// one resend after a lost answer, then the same two for the refresh token of a recovered pair whose
// access token had expired (`renew` in src/auth/credentials.ts).
const REFRESH_SENDS_PER_LOCK = 4;
// Time under the lock besides those requests (reading and writing the profile and its record).
const LOCK_WAIT_MARGIN_MS = 15000;

// Allow a running automation 30 s to finish, plus time for the response.
const AUTOMATION_DRAIN_MS = 30000;
const AUTOMATION_DELETE_MARGIN_MS = 60000;

// Membership changes can wait for a lock and up to three identity provider calls.
const MEMBER_LOCK_WAIT_MS = 10000;
const MEMBER_IDENTITY_CALL_MS = 15000;
const MEMBER_MARGIN_MS = 30000;

// Allow for name validation and panel queries before a dashboard save.
const DASHBOARD_SAVE_MS = 60000;

// HTTP timeouts. The observability commands' own (requests, monitors, queries, Observations and
// notification groups) are in observability/timeouts, shared by both modes.
export const TIMEOUTS = {
  /** Provider discovery is bounded at 60 s; saving also verifies roots for up to 60 s. */
  SKILL_READ_MS: 60000,
  NOTION_READ_MS: 75000,
  NOTION_CONFIGURE_MS: 180000,
  ...OBSERVABILITY_TIMEOUTS,
  /**
   * Past the usage answer's 40-second server budget, so its 503
   * `telemetry_usage_busy` reaches the caller instead of a client timeout.
   */
  TELEMETRY_USAGE_MS: 60000,
  DASHBOARD_SAVE_MS,
  /** 30 s drain + 60 s margin = 90 s. */
  AUTOMATION_DELETE_MS: AUTOMATION_DRAIN_MS + AUTOMATION_DELETE_MARGIN_MS,
  /** 120 s provisioning budget + 60 s margin = 180 s. */
  WEBHOOK_CHANGE_MS: 180000,
  /** 10 s lock + 3 × 15 s identity calls + 30 s margin = 85 s; never retried. */
  MEMBER_CHANGE_MS: MEMBER_LOCK_WAIT_MS + 3 * MEMBER_IDENTITY_CALL_MS + MEMBER_MARGIN_MS,
  /** A connection test can wait on provider retries and slow logins (a warehouse resuming). */
  CONNECTION_TEST_MS: 120000,
  /**
   * `synthetic-monitors test` and `run`: the server gives the run's attempts 52 s (two attempts of
   * up to 20 s, the pause between them, and waits for its own lookups), and a test first looks
   * its URL up for up to 5 s. 57 s, and a margin for the request and the answer.
   */
  SYNTHETIC_RUN_MS: 75000,
  /** 45 s of charts + 3 renders of 30 s + 30 s margin = 165 s. */
  PDF_EXPORT_MS: 165000,
  LOGIN_DEFAULT_SECONDS: 900, // how long login waits for a person to approve
  // How long the browser that brought the code waits for the login's outcome (the token
  // exchange and the workspace check) before its page sends the person to the terminal.
  CALLBACK_ANSWER_MS: 60000,
  // Longer than the longest renewal under a profile lock (every refresh request timing out, plus a
  // margin), and than any other request made under it (logout's revocation, DEFAULT_REQUEST_MS),
  // so a waiting process outlasts a working holder. Only a lock whose owner on this host has
  // exited is ever recovered; waiting for any other ends in `credential_locked`.
  LOCK_WAIT_MS: REFRESH_REQUEST_MS * REFRESH_SENDS_PER_LOCK + LOCK_WAIT_MARGIN_MS,
  REFRESH_REQUEST_MS,
  REFRESH_SENDS_PER_LOCK,
};
