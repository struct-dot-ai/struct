/**
 * Which calls go to the observability API's address instead of the API server's.
 *
 * Matching is exact on method and path: a parameter matches one non-empty segment, except the
 * Observation id of `GET /observations/scopes/{scope_id}/observations/{observation_id}`, which
 * takes the rest of the path. A static sibling such as `GET /notification-groups/phone-numbers`
 * never matches a parameter.
 */

import { OBSERVABILITY_ROUTES } from '../generated/routes.js';
export { OBSERVABILITY_ROUTES };

const REST_OF_PATH = '/observations/scopes/{scope_id}/observations/{observation_id}';

/** Static paths the API server routes ahead of a moved parameterized route. */
const STATIC_SIBLINGS = new Set([
  '/notification-groups/phone-numbers',
  '/notification-groups/pagerduty-services',
]);

interface CompiledRoute {
  method: string;
  segments: (string | null)[];
  restOfPath: boolean;
}

function trimSlash(path: string): string {
  return path.length > 1 && path.endsWith('/') ? path.slice(0, -1) : path;
}

const COMPILED: CompiledRoute[] = OBSERVABILITY_ROUTES.map(([method, path]) => ({
  method,
  segments: trimSlash(path)
    .split('/')
    .slice(1)
    .map((part) => (part.startsWith('{') ? null : part)),
  restOfPath: path === REST_OF_PATH,
}));

function matches(route: CompiledRoute, parts: string[]): boolean {
  const { segments } = route;
  if (route.restOfPath ? parts.length < segments.length : parts.length !== segments.length) {
    return false;
  }
  return segments.every((segment, index) =>
    segment === null ? parts[index] !== '' : parts[index] === segment
  );
}

/**
 * Whether a call goes to the observability API: `method` and `url` as axios holds them, the path
 * relative to the `/api` base (`/monitors/abc`), possibly with a query string.
 */
export function isObservabilityRoute(method: string | undefined, url: string | undefined): boolean {
  if (!url || !url.startsWith('/')) return false;
  const path = trimSlash(url.split(/[?#]/, 1)[0]);
  const verb = (method ?? 'get').toUpperCase();
  if (verb === 'GET' && STATIC_SIBLINGS.has(path)) return false;
  const parts = path.split('/').slice(1);
  return COMPILED.some((route) => route.method === verb && matches(route, parts));
}
