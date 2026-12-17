import { ApiError, NOT_STRUCT, readMe } from '../api';
import type { Session } from '../session';
import type { SessionAnswer } from './api';

/** What a failed sign-in step says: the server's own message when it gave one. */
export function problemText(error: unknown) {
  if (error instanceof ApiError && error.code === NOT_STRUCT) {
    return 'The server at /api did not answer as a Struct server.';
  }
  if (error instanceof ApiError && error.status === 429) {
    return 'Too many attempts. Wait a few minutes, then try again.';
  }
  if (
    error instanceof ApiError &&
    error.status >= 400 &&
    error.status < 500 &&
    (error.code || error.status === 422)
  ) {
    return error.message;
  }
  return 'Could not reach the Struct server. Try again.';
}

/** The app's session from a sign-in's answer: its CSRF token and who signed in. */
export async function startSession(answer: SessionAnswer): Promise<Session> {
  if (typeof answer.csrfToken !== 'string' || !answer.csrfToken) {
    throw new ApiError(200, NOT_STRUCT, 'The answer was not a Struct server’s.');
  }
  const me = await readMe(answer.csrfToken);
  return { csrf: answer.csrfToken, me };
}
