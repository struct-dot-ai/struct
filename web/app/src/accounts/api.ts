import { ApiError, apiRequest, sendRequest } from '../api';

/** A person with an account, as `GET /api/members` lists them. */
export type Member = {
  userId: string;
  email: string;
  name?: string | null;
  role: 'admin' | 'member';
  joinedAt: string;
};

/** A signed-in browser session: its person and the CSRF token its changes carry. */
export type SessionAnswer = { user: Member; csrfToken: string; expiresAt: string };

/** An invitation or a password reset link. `url` and `token` come only when it is made. */
export type Link = {
  id: string;
  email: string;
  role: 'admin' | 'member';
  status: 'pending' | 'accepted' | 'revoked' | 'expired';
  createdAt: string;
  expiresAt: string;
  url?: string;
  token?: string;
};

/** What asked for a device code, as `POST /api/oauth/device/verify` shows it. */
export type DeviceRequest = {
  userCode: string;
  clientId: string;
  deviceName?: string | null;
  createdAt: string;
  expiresAt: string;
};

/** Whether the server still waits for its first admin. Needs no sign-in. */
export async function readSetupRequired(signal?: AbortSignal): Promise<boolean> {
  const state = await sendRequest<{ setupRequired?: unknown }>('/auth/state', { signal });
  return state.setupRequired === true;
}

/** The session the browser's cookie names, or `null` when there is none. */
export async function readSession(signal?: AbortSignal): Promise<SessionAnswer | null> {
  try {
    return await sendRequest<SessionAnswer>('/auth/session', { signal });
  } catch (error) {
    if (error instanceof ApiError && error.status === 401) return null;
    throw error;
  }
}

export function signIn(email: string, password: string) {
  return sendRequest<SessionAnswer>('/auth/sign-in', {
    method: 'POST',
    body: { email, password },
  });
}

/** The administrator key makes the first admin, once; the key goes with this request only. */
export function setUpFirstAdmin(
  key: string,
  person: { email: string; name: string; password: string }
) {
  return sendRequest<SessionAnswer>('/auth/setup', { method: 'POST', body: person, key });
}

/** Accept an invitation or a password reset link: sets the password and signs in. */
export function acceptLink(token: string, password: string, name?: string) {
  return sendRequest<SessionAnswer>('/auth/links/accept', {
    method: 'POST',
    body: { token, password, ...(name ? { name } : {}) },
  });
}

/** End the session on the server. A session already gone counts as ended. */
export async function signOut(csrf: string) {
  try {
    await apiRequest(csrf, '/auth/sign-out', { method: 'POST' });
  } catch (error) {
    if (!(error instanceof ApiError && error.status === 401)) throw error;
  }
}

/** Change your own password. The server ends your other sessions and keeps this one. */
export function changePassword(
  csrf: string,
  currentPassword: string,
  newPassword: string,
  signal?: AbortSignal
) {
  return apiRequest<{ changed: boolean }>(csrf, '/auth/password', {
    method: 'POST',
    body: { currentPassword, newPassword },
    signal,
  });
}

export const memberReads = {
  members: (csrf: string, signal?: AbortSignal) =>
    apiRequest<{ members: Member[] }>(csrf, '/members', { signal }).then(({ members }) => members),
  invitations: (csrf: string, signal?: AbortSignal) =>
    apiRequest<{ invitations: Link[] }>(csrf, '/members/invitations', { signal }).then(
      ({ invitations }) => invitations
    ),
};

export function invite(csrf: string, email: string, role: Member['role'], signal?: AbortSignal) {
  return apiRequest<Link>(csrf, '/members/invitations', {
    method: 'POST',
    body: { email, role },
    signal,
  });
}

export function revokeInvitation(csrf: string, id: string, signal?: AbortSignal) {
  return apiRequest<Link>(csrf, `/members/invitations/${encodeURIComponent(id)}`, {
    method: 'DELETE',
    signal,
  });
}

export function setRole(csrf: string, userId: string, role: Member['role'], signal?: AbortSignal) {
  return apiRequest<Member>(csrf, `/members/${encodeURIComponent(userId)}`, {
    method: 'PATCH',
    body: { role },
    signal,
  });
}

export function removeMember(csrf: string, userId: string, signal?: AbortSignal) {
  return apiRequest(csrf, `/members/${encodeURIComponent(userId)}`, { method: 'DELETE', signal });
}

export function makeResetLink(csrf: string, userId: string, signal?: AbortSignal) {
  return apiRequest<Link>(csrf, `/members/${encodeURIComponent(userId)}/password-reset`, {
    method: 'POST',
    signal,
  });
}

export function verifyDeviceCode(csrf: string, userCode: string, signal?: AbortSignal) {
  return apiRequest<DeviceRequest>(csrf, '/oauth/device/verify', {
    method: 'POST',
    body: { userCode },
    signal,
  });
}

export function decideDeviceCode(
  csrf: string,
  userCode: string,
  approved: boolean,
  signal?: AbortSignal
) {
  return apiRequest<{ userCode: string; approved: boolean }>(csrf, '/oauth/device/approve', {
    method: 'POST',
    body: { userCode, approved },
    signal,
  });
}
