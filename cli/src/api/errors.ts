/**
 * Stable error codes for API calls made by setup commands.
 *
 * `callApi` maps login and activation failures. Setup commands also need a
 * stable `code` for every other refusal, so agents can branch on it:
 *
 * - a typed refusal (`{"detail": {"code", "message"}}`) keeps the server's code;
 * - otherwise the HTTP status picks the code (`forbidden`, `not_found`,
 *   `conflict`, `invalid_request`, `rate_limited`, `server_error`) and the
 *   server's detail text is the message;
 * - a 429 also carries its `Retry-After` as `retryAfterSeconds` in the `--json`
 *   error, so an agent knows when to try again;
 * - no response at all is `network_error`.
 */

import axios from 'axios';
import { retryAfterSeconds } from './retry-after.js';
import { CliError, ExitCode, type ExitCodeValue } from '../cli/runtime.js';

let serverOrigin: () => string = () => {
  throw new Error('No server is set for error messages: call useServerOrigin first.');
};

/**
 * The server these errors name ("Could not reach Struct at …"). Each mode's server module sets it
 * when it loads, so the shared errors never import one mode's configuration.
 */
export function useServerOrigin(origin: () => string): void {
  serverOrigin = origin;
}

/** The origin a failed call was sent to, which may be the observability API's; else the server's. */
function unreachedOrigin(error: unknown): string {
  const base = axios.isAxiosError(error) ? error.config?.baseURL : undefined;
  if (base) {
    try {
      return new URL(base).origin;
    } catch {
      // the configured server's, below
    }
  }
  return serverOrigin();
}

/** An HTTP refusal from Struct, with the status and raw detail for callers that refine it. */
export class ApiError extends CliError {
  constructor(
    code: string,
    message: string,
    readonly status: number,
    readonly detail: unknown,
    exitCode: ExitCodeValue = ExitCode.Error,
    details: Record<string, unknown> = {},
    /** The answer's `Retry-After` in whole seconds, whatever its status (the `--json` error shows a 429's only). */
    readonly retryAfterSeconds?: number
  ) {
    super(code, message, exitCode, details);
    this.name = 'ApiError';
  }
}

/**
 * Refusals that need a person to check a value Struct read (exit 3): an SSH bastion's host key Struct
 * has not been told to trust, or one that changed. The fingerprint is in the error's details.
 */
const CHECK_REQUIRED = new Set(['ssh_host_key_needed', 'ssh_host_key_changed']);
const FINGERPRINT = /^SHA256:[A-Za-z0-9+/]{43}$/;

const STATUS_CODES: Record<number, string> = {
  400: 'invalid_request',
  403: 'forbidden',
  404: 'not_found',
  409: 'conflict',
  422: 'invalid_request',
  429: 'rate_limited',
};

/** An answer's `Retry-After` in whole seconds, or undefined when it has none. */
function retryAfter(response: { headers?: unknown }): number | undefined {
  const headers = response.headers as Record<string, unknown> | undefined;
  return retryAfterSeconds(headers?.['retry-after'], { legacyNumeric: true });
}

/** A 429's `Retry-After` (whole seconds), for the `--json` error; nothing for other answers. */
function retryDetails(response: { status: number; headers?: unknown }): Record<string, unknown> {
  const seconds = response.status === 429 ? retryAfter(response) : undefined;
  return seconds === undefined ? {} : { retryAfterSeconds: seconds };
}

function detailMessage(detail: unknown): string | undefined {
  if (typeof detail === 'string' && detail.trim()) {
    return detail.trim();
  }
  // FastAPI validation errors: [{loc, msg}, ...]
  if (Array.isArray(detail)) {
    const messages = detail
      .map((entry) => {
        const item = entry as { loc?: unknown; msg?: unknown };
        if (typeof item?.msg !== 'string') return undefined;
        const field = Array.isArray(item.loc) ? item.loc.filter((p) => p !== 'body').join('.') : '';
        return field ? `${field}: ${item.msg}` : item.msg;
      })
      .filter((message): message is string => Boolean(message));
    return messages.length ? messages.join('; ') : undefined;
  }
  return undefined;
}

const isTyped = (detail: unknown) => {
  const typed = detail as { code?: unknown; message?: unknown } | undefined;
  return typeof typed?.code === 'string' && typeof typed?.message === 'string';
};

/**
 * Plain-text 5xx details Struct sends only when it refused a write before saving. Any other
 * text, such as the generic "Internal Server Error" or a proxy's "Bad gateway", says nothing
 * about whether the write was stored.
 */
const REFUSED_BEFORE_SAVING = new Set([
  'Artifact creation is temporarily unavailable. Please retry.',
]);

const refusedBeforeSaving = (detail: unknown) =>
  isTyped(detail) || (typeof detail === 'string' && REFUSED_BEFORE_SAVING.has(detail.trim()));

/**
 * Whether a failed write may still have been saved: no answer, or a 5xx that isn't one of
 * Struct's refusals made before saving (a proxy's 502 or 504, a crash, a lost commit
 * acknowledgement), since those can arrive after Struct stored it. Typed 5xx refusals are
 * decided before saving. Takes the request's error as thrown or as `toCliError` mapped it.
 */
export function writeMayHaveSaved(error: unknown): boolean {
  if (error instanceof ApiError) {
    return error.status >= 500 && !refusedBeforeSaving(error.detail);
  }
  if (error instanceof CliError) return error.code === 'network_error';
  if (!axios.isAxiosError(error)) return false;
  if (!error.response) return true;
  const detail = (error.response.data as { detail?: unknown } | undefined)?.detail;
  return error.response.status >= 500 && !refusedBeforeSaving(detail);
}

/**
 * The error for a write `writeMayHaveSaved` can't rule out: the same code as without it
 * (`network_error`, or `server_error` for a 5xx), and how to check (`check`, such as "check
 * with `struct agent artifacts list`") before trying again. The CLI never sends a write again by
 * itself, since a new attempt can save a second copy.
 */
export function maybeSavedError(error: unknown, subject: string, check: string): CliError {
  const status =
    error instanceof ApiError
      ? error.status
      : axios.isAxiosError(error)
        ? error.response?.status
        : undefined;
  const [code, reason] =
    status === undefined
      ? ['network_error', `Could not reach Struct at ${unreachedOrigin(error)}.`]
      : ['server_error', `Struct answered HTTP ${status} without saying whether it saved.`];
  return new CliError(
    code,
    `${reason} Struct may still have saved ${subject}: ${check} before trying again.`
  );
}

/** Turn any failure from a generated API call into a CliError with a stable code. */
export function toCliError(error: unknown): unknown {
  if (error instanceof CliError || !axios.isAxiosError(error)) {
    return error;
  }
  const response = error.response;
  if (!response) {
    return new CliError('network_error', `Could not reach Struct at ${unreachedOrigin(error)}.`);
  }
  const detail = (response.data as { detail?: unknown } | undefined)?.detail;
  const typed = detail as { code?: unknown; message?: unknown } | undefined;
  if (typed && typeof typed.code === 'string' && typeof typed.message === 'string') {
    if (CHECK_REQUIRED.has(typed.code)) {
      const fingerprint = (detail as { sshHostKeyFingerprint?: unknown }).sshHostKeyFingerprint;
      return new ApiError(
        typed.code,
        typed.message,
        response.status,
        detail,
        ExitCode.CheckRequired,
        typeof fingerprint === 'string' && FINGERPRINT.test(fingerprint)
          ? { sshHostKeyFingerprint: fingerprint }
          : {}
      );
    }
    return new ApiError(
      typed.code,
      typed.message,
      response.status,
      detail,
      ExitCode.Error,
      retryDetails(response),
      retryAfter(response)
    );
  }
  const code =
    STATUS_CODES[response.status] ?? (response.status >= 500 ? 'server_error' : 'http_error');
  const message = detailMessage(detail) ?? `Struct answered HTTP ${response.status}.`;
  return new ApiError(
    code,
    message,
    response.status,
    detail,
    ExitCode.Error,
    retryDetails(response),
    retryAfter(response)
  );
}
