/** What `GET /api/me` answers: who is signed in and what they may do. */
export type MeResponse = {
  user: { id: string; name?: string | null; email?: string | null };
  role: string | null;
  permission: 'member' | 'configure' | 'admin';
};

/** An answer that was not what the request needs, with the server's `detail.code` when it gave one. */
export class ApiError extends Error {
  constructor(
    readonly status: number,
    readonly code: string | undefined,
    message: string,
    /** Whole seconds the server asked to wait before asking again (`Retry-After`), else 0. */
    readonly retryAfter = 0,
    /** The answer's JSON, when it had any: a refusal's details. */
    readonly body: unknown = undefined,
    /** The entries of a 422 whose `detail` lists them, each with its `loc` and `msg`. */
    readonly issues?: readonly unknown[]
  ) {
    super(message);
  }
}

/** The code of an answer that is not a Struct server's: a page, or JSON of another shape. */
export const NOT_STRUCT = 'not_struct';

export function describeApiError(error: unknown): string | undefined {
  if (!(error instanceof ApiError)) return;
  const { status, code } = error;
  if (code === NOT_STRUCT) return 'The server returned an unexpected answer.';
  if (status === 401) return 'Your session has ended. Sign in again.';
  if (status === 403) return 'Your role does not allow this.';
  if (code === 'not_available' || status === 501) return 'Unavailable on this server.';
  if (status === 400 || status === 422) return 'The server refused the request.';
  if (status === 503 || status === 429) return 'Struct is busy. Try again later.';
  if (status === 504 || status === 408) return 'The request timed out.';
}

export function withParams(path: string, params: object) {
  const query = new URLSearchParams();
  for (const [name, value] of Object.entries(params)) {
    for (const item of Array.isArray(value) ? value : [value]) {
      if (item != null) query.append(name, String(item));
    }
  }
  return query.size ? `${path}?${query}` : path;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

/** A `Retry-After` in seconds, rounded up; 0 when there is none, or it is a date. */
function retryAfterOf(header: string | null): number {
  const seconds = header?.trim() ? Number(header) : NaN;
  return Number.isFinite(seconds) && seconds > 0 ? Math.ceil(seconds) : 0;
}

function detailOf(data: unknown): { code?: string; message?: string } {
  const detail = isRecord(data) ? data.detail : undefined;
  if (typeof detail === 'string') {
    return { message: detail };
  }
  if (Array.isArray(detail)) {
    const first: unknown = detail[0];
    return isRecord(first) && typeof first.msg === 'string' ? { message: first.msg } : {};
  }
  if (!isRecord(detail)) {
    return {};
  }
  return {
    code: typeof detail.code === 'string' ? detail.code : undefined,
    message: typeof detail.message === 'string' ? detail.message : undefined,
  };
}

type RequestOptions = { method?: string; body?: unknown; signal?: AbortSignal };

/**
 * One request to the server's API at `/api` on the app's own origin. The browser sends the session
 * cookie (`credentials: 'same-origin'`); a change other than GET or HEAD carries the session's CSRF
 * token in `x-struct-csrf`. Only first-time setup sends a key, as `Authorization`. It never follows
 * a redirect, so the session goes nowhere else. Resolves to the answer's JSON object, or to undefined
 * for a `204 No Content`; rejects with an `ApiError` for any other status and for a success that is
 * not a JSON object (a page, when `/api` does not reach a Struct server).
 */
export async function sendRequest<T>(
  path: string,
  { method = 'GET', body, signal, csrf, key }: RequestOptions & { csrf?: string; key?: string } = {}
): Promise<T> {
  const changes = method !== 'GET' && method !== 'HEAD';
  const response = await fetch(`/api${path}`, {
    method,
    headers: {
      Accept: 'application/json',
      ...(key ? { Authorization: `Bearer ${key}` } : {}),
      ...(changes && csrf ? { 'x-struct-csrf': csrf } : {}),
      ...(body === undefined ? {} : { 'Content-Type': 'application/json' }),
    },
    body: body === undefined ? undefined : JSON.stringify(body),
    signal,
    credentials: 'same-origin',
    cache: 'no-store',
    redirect: 'error',
  });
  const text = await response.text();
  let data: unknown;
  try {
    data = JSON.parse(text);
  } catch {
    data = undefined;
  }
  if (!response.ok) {
    const { code, message } = detailOf(data);
    throw new ApiError(
      response.status,
      code,
      message ?? `The server answered ${response.status}.`,
      retryAfterOf(response.headers.get('Retry-After')),
      data,
      isRecord(data) && Array.isArray(data.detail) ? data.detail : undefined
    );
  }
  if (response.status === 204) {
    return undefined as T;
  }
  if (!isRecord(data)) {
    throw new ApiError(
      response.status,
      NOT_STRUCT,
      'The answer was not a Struct server’s. Check that /api reaches one.'
    );
  }
  return data as T;
}

/** A request as the signed-in person: their session cookie, and `csrf` on a change. */
export function apiRequest<T>(csrf: string, path: string, options: RequestOptions = {}) {
  return sendRequest<T>(path, { ...options, csrf });
}

const PERMISSIONS: ReadonlySet<unknown> = new Set(['member', 'configure', 'admin']);

/** Who is signed in, checked with `GET /api/me`; an answer without a user and a permission fails. */
export async function readMe(csrf: string, signal?: AbortSignal): Promise<MeResponse> {
  const me = await apiRequest<Record<string, unknown>>(csrf, '/me', { signal });
  if (!isRecord(me.user) || typeof me.user.id !== 'string' || !PERMISSIONS.has(me.permission)) {
    throw new ApiError(
      200,
      NOT_STRUCT,
      'The answer was not a Struct server’s. Check that /api reaches one.'
    );
  }
  return me as MeResponse;
}
