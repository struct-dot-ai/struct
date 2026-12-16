/**
 * Workspace activation messaging. New workspaces can log in before a setup call
 * activates them; the CLI tells the user how to get activated (from `GET /api/me`)
 * and never opens a browser page for it.
 */

import { CliError, ExitCode } from '../cli/runtime.js';

// Fallback for servers that omit the onboarding link.
export const SETUP_CALL_URL = 'https://cal.com/deepanm/struct-onboarding';
export const SUPPORT_EMAIL = 'team@struct.ai';

export interface WorkspaceActivation {
  activated: boolean;
  /** Null when the identity provider could not say; booking advice is then left out. */
  setupCallBooked: boolean | null;
  bookingUrl?: string;
}

/**
 * Normalize the `activation` field of `GET /api/me`. Returns null when it is
 * unknown (no workspace, or the identity provider could not answer). Servers
 * that resolve the login's workspace always send `bookingUrl`, so an answer
 * without it is not trusted either.
 */
export function activationFromMe(data: unknown): WorkspaceActivation | null {
  const body = (data ?? {}) as {
    activated?: unknown;
    setupCallBooked?: unknown;
    bookingUrl?: unknown;
  };
  if (typeof body.activated !== 'boolean' || typeof body.bookingUrl !== 'string') {
    return null;
  }
  const activation: WorkspaceActivation = {
    activated: body.activated,
    setupCallBooked: typeof body.setupCallBooked === 'boolean' ? body.setupCallBooked : null,
  };
  if (!activation.activated && activation.setupCallBooked === false) {
    activation.bookingUrl = bookingUrlOrDefault(body.bookingUrl);
  }
  return activation;
}

export function bookingUrlOrDefault(value: unknown): string {
  return typeof value === 'string' && /^https?:\/\//.test(value) ? value : SETUP_CALL_URL;
}

export function notBookedMessage(bookingUrl: string): string {
  return [
    "Your workspace isn't activated yet. Book a short setup call to activate it:",
    `  ${bookingUrl}`,
    `Questions? Email ${SUPPORT_EMAIL}`,
  ].join('\n');
}

/** Not activated, and whether a setup call is booked is unknown: no booking advice. */
export function notActivatedMessage(): string {
  return ["Your workspace isn't activated yet.", `Questions? Email ${SUPPORT_EMAIL}`].join('\n');
}

export function bookedMessage(): string {
  return [
    "Your workspace isn't activated yet. We'll email you after your setup call.",
    `Questions? Email ${SUPPORT_EMAIL}`,
  ].join('\n');
}

/** The message for a workspace that is not activated, or null when it is activated. */
export function activationMessage(activation: WorkspaceActivation): string | null {
  if (activation.activated) {
    return null;
  }
  if (activation.setupCallBooked === null) {
    return notActivatedMessage();
  }
  return activation.setupCallBooked
    ? bookedMessage()
    : notBookedMessage(activation.bookingUrl ?? SETUP_CALL_URL);
}

/** Fields for a `--json` result; empty when activation could not be determined. */
export function activationFields(
  activation: WorkspaceActivation | null
): Partial<WorkspaceActivation> {
  return activation ? { ...activation } : {};
}

/**
 * The server refused a request because the workspace is not activated (not an auth problem).
 * When the server named a booking page, `--json` errors also carry it as `bookingUrl`.
 */
export function accountNotActivatedError(bookingUrl: unknown): CliError {
  const url = bookingUrlOrDefault(bookingUrl);
  return new CliError(
    'account_not_activated',
    notBookedMessage(url),
    ExitCode.Error,
    bookingUrl === undefined || bookingUrl === null ? {} : { bookingUrl: url }
  );
}
