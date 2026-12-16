/**
 * The configured Struct server (STRUCT_API_URL), the transport for every
 * request, and the observability API's address (STRUCT_OBSERVABILITY_API_URL),
 * where the observability operations go. Every command validates them the same
 * way, so a bad value is always a usage error (exit 2).
 */

import { useServerOrigin } from '../api/errors.js';
import { usageError } from '../cli/runtime.js';
import { API_CONFIG, DEFAULT_API_URL, DEFAULT_OBSERVABILITY_API_URL } from '../constants.js';

/** `value` as a server URL: http(s), with a host and no credentials; else a usage error. */
function parseServer(value: string, setting: string, example: string): URL {
  let url: URL | null = null;
  try {
    url = new URL(value);
  } catch {
    // reported below
  }
  if (
    !url ||
    !['http:', 'https:'].includes(url.protocol) ||
    !url.hostname ||
    url.username ||
    url.password
  ) {
    throw usageError(
      `${setting} is invalid. Set it to a server URL such as ${example}, or unset it.`
    );
  }
  return url;
}

/** The configured server URL: http(s), with a host and no credentials. */
export function serverBaseUrl(): URL {
  return parseServer(API_CONFIG.BASE_URL, 'STRUCT_API_URL', DEFAULT_API_URL);
}

/**
 * Where the observability operations go (`OBSERVABILITY_ROUTES`): STRUCT_OBSERVABILITY_API_URL
 * when set; else https://obs-api.struct.ai when the server is Struct's hosted API
 * (https://api.struct.ai); else the configured server, which then serves them itself.
 */
export function observabilityBaseUrl(): URL {
  const configured = API_CONFIG.OBSERVABILITY_BASE_URL?.trim();
  if (configured) {
    return parseServer(configured, 'STRUCT_OBSERVABILITY_API_URL', DEFAULT_OBSERVABILITY_API_URL);
  }
  const server = serverBaseUrl();
  return server.origin === new URL(DEFAULT_API_URL).origin
    ? new URL(DEFAULT_OBSERVABILITY_API_URL)
    : server;
}

/** `pathname` on the observability API's address, as `serverUrl` builds it. */
export function observabilityUrl(pathname: string): string {
  return onServer(observabilityBaseUrl(), pathname);
}

/** The configured server's normalized origin (scheme, host and port). */
export function serverOrigin(): string {
  return serverBaseUrl().origin;
}

// Errors such as "Could not reach Struct at …" name this server.
useServerOrigin(serverOrigin);

/**
 * `pathname` on the configured server. Only the path is assigned, so a value
 * such as `//other.example/x` stays a path and can never change the host.
 */
export function serverUrl(pathname: string): string {
  return onServer(serverBaseUrl(), pathname);
}

function onServer(url: URL, pathname: string): string {
  url.pathname = pathname;
  url.search = '';
  url.hash = '';
  return url.toString();
}
