import { useQuery, useQueryClient } from '@tanstack/react-query';
import { useMemo, type ReactNode } from 'react';
import { toast } from 'sonner';
import {
  KeysContext,
  SDK_SCOPES,
  type ApiKey,
  type ApiKeyScope,
  type KeysSource,
  type NewKey,
} from 'struct-web-ui/keys';
import { ApiError, apiRequest, describeApiError, NOT_STRUCT, withParams } from '../api';
import { useSession } from '../session';

const API_KEYS = '/api-keys/';
const INGEST_KEYS = '/ingest-keys/';

/**
 * What a key made on the page can do on any server. A sending key comes from the ingest route
 * only: until `STRUCT_API_KEY_ISSUANCE` is `signed`, a key of the API route cannot send. The
 * server records no deployments, so `deployments:write` would allow nothing.
 */
const SCOPES: readonly ApiKeyScope[] = [
  'telemetry:read',
  'monitors:read',
  'monitors:write',
  'observations:publish',
  'dashboards:read',
  'dashboards:write',
];

type KeyList = { data: ApiKey[]; pagination: { total_items: number } };

/** A key's own address: a legacy ingest key is managed by the ingest routes, any other here. */
function keyPath({ id, tokenType }: ApiKey) {
  return `${tokenType === 'ingest_key' ? INGEST_KEYS : API_KEYS}${encodeURIComponent(id)}`;
}

function describe(error: unknown) {
  return error instanceof ApiError && error.code && error.code !== NOT_STRUCT
    ? error.message
    : describeApiError(error);
}

/** The API keys' reads and writes for the page inside it, which only the admin role may use. */
export function Keys({ children }: { children: ReactNode }) {
  const { csrf, signal } = useSession();
  const client = useQueryClient();
  const source = useMemo<KeysSource>(() => {
    const send = async <T,>(path: string, method: string, body?: unknown) => {
      try {
        return await apiRequest<T>(csrf, path, { method, body, signal });
      } finally {
        void client.invalidateQueries({ queryKey: ['api-keys'] });
      }
    };
    return {
      scopes: SCOPES,
      useKeys: ({ page, limit }) =>
        useQuery({
          queryKey: ['api-keys', page, limit],
          staleTime: 30_000,
          queryFn: async ({ signal: stop }) => {
            const { data, pagination } = await apiRequest<KeyList>(
              csrf,
              withParams(API_KEYS, { active_only: true, include_ingest: true, page, limit }),
              { signal: stop }
            );
            if (!Array.isArray(data) || typeof pagination?.total_items !== 'number') {
              throw new Error('Invalid keys');
            }
            return { keys: data, total: pagination.total_items };
          },
        }),
      createSdkKey: async (body) => ({
        token: (await send<NewKey>(INGEST_KEYS, 'POST', body)).token,
        scopes: SDK_SCOPES,
      }),
      createApiKey: async (body) => {
        const { token, scopes } = await send<NewKey>(API_KEYS, 'POST', body);
        return { token, scopes };
      },
      revoke: (key) => send(keyPath(key), 'DELETE'),
      addPair: (key, pair) => send(`${keyPath(key)}/observation-grants`, 'POST', pair),
      removePair: (key, grantId) =>
        send(`${keyPath(key)}/observation-grants/${encodeURIComponent(grantId)}`, 'DELETE'),
      docsHref: 'https://docs.struct.ai/self-hosting/keys',
      sendsAfterRevoke: 'for up to 10 seconds',
      describe,
      toast,
    };
  }, [csrf, signal, client]);
  return <KeysContext value={source}>{children}</KeysContext>;
}
