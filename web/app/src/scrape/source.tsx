import { useQueryClient, useQuery } from '@tanstack/react-query';
import { useMemo, type ReactNode } from 'react';
import { toast } from 'sonner';
import {
  ScrapeContext,
  type ScrapeEndpoint,
  type ScrapeEndpointList,
  type ScrapePreset,
  type ScrapeSource,
  type ScrapeTestResult,
} from 'struct-web-ui/ingestion';
import { MINUTE } from 'struct-web-ui/redesign/timeWords';
import { ApiError, apiRequest, describeApiError } from '../api';
import { useSession } from '../session';

const ENDPOINTS = '/metric-scrape-endpoints';

/** Where the endpoints are listed: Settings, on its Ingestion tab. */
export const SCRAPE_HREF = '/settings?tab=ingestion';
/** The page that adds one endpoint. */
export const ADD_SCRAPE_HREF = '/settings/scrape-endpoints/new';

function endpointPath(id: string) {
  if (!id || id === '.' || id === '..' || /[/\\]/.test(id) || ['test', 'presets'].includes(id)) {
    throw new ApiError(404, undefined, 'Invalid endpoint');
  }
  return `${ENDPOINTS}/${encodeURIComponent(id)}`;
}

function endpointRecord(data: ScrapeEndpoint): ScrapeEndpoint {
  if (
    !data ||
    typeof data.id !== 'string' ||
    typeof data.name !== 'string' ||
    typeof data.url !== 'string' ||
    typeof data.enabled !== 'boolean'
  ) {
    throw new Error('Invalid endpoint');
  }
  return data;
}

/**
 * The scrape endpoints' reads and writes for the pages inside it, over the server's
 * `/api/metric-scrape-endpoints`, which only the admin role may use.
 */
export function Scrapes({ children }: { children: ReactNode }) {
  const { csrf, signal } = useSession();
  const client = useQueryClient();
  const source = useMemo<ScrapeSource>(() => {
    const send = <T,>(path: string, method: string, body?: unknown) =>
      apiRequest<T>(csrf, path, { method, body, signal });
    const refresh = () => client.invalidateQueries({ queryKey: ['scrape-endpoints', 'list'] });
    return {
      useEndpoints: () =>
        useQuery({
          queryKey: ['scrape-endpoints', 'list'],
          refetchInterval: MINUTE,
          queryFn: async ({ signal: stop }) => {
            const data = await apiRequest<ScrapeEndpointList>(csrf, ENDPOINTS, { signal: stop });
            if (!Array.isArray(data.endpoints) || typeof data.scrapeIntervalSeconds !== 'number') {
              throw new Error('Invalid endpoints');
            }
            return { ...data, endpoints: data.endpoints.map(endpointRecord) };
          },
        }),
      usePresets: () =>
        useQuery({
          queryKey: ['scrape-endpoints', 'presets'],
          staleTime: Infinity,
          queryFn: async ({ signal: stop }) => {
            const data = await apiRequest<{ presets: ScrapePreset[] }>(
              csrf,
              `${ENDPOINTS}/presets`,
              { signal: stop }
            );
            if (
              !Array.isArray(data.presets) ||
              !data.presets.every((p) => typeof p.key === 'string')
            ) {
              throw new Error('Invalid presets');
            }
            return data.presets;
          },
        }),
      test: (body) => send<ScrapeTestResult>(`${ENDPOINTS}/test`, 'POST', body),
      async add(body) {
        const added = endpointRecord(await send<ScrapeEndpoint>(ENDPOINTS, 'POST', body));
        await refresh();
        return added;
      },
      async setEnabled(id, enabled) {
        try {
          return endpointRecord(await send<ScrapeEndpoint>(endpointPath(id), 'PATCH', { enabled }));
        } finally {
          await refresh();
        }
      },
      async remove(id) {
        try {
          await send<undefined>(endpointPath(id), 'DELETE');
        } finally {
          await refresh();
        }
      },
      hrefs: {
        list: SCRAPE_HREF,
        add: ADD_SCRAPE_HREF,
        service: (name) => `/services/${encodeURIComponent(name)}`,
      },
      failure: (error) =>
        error instanceof ApiError ? { status: error.status, message: error.message } : {},
      describe: describeApiError,
      toast,
    };
  }, [csrf, signal, client]);
  return <ScrapeContext value={source}>{children}</ScrapeContext>;
}
