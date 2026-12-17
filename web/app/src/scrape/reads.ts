import { useQuery, useQueryClient } from '@tanstack/react-query';
import { MINUTE } from 'struct-web-ui/redesign/timeWords';
import { ApiError, apiRequest } from '../api';
import { useSession } from '../session';
import type {
  ScrapeEndpoint,
  ScrapeEndpointList,
  ScrapePreset,
  ScrapeRequest,
  ScrapeTestResult,
} from './scrape-facts';

const ENDPOINTS = '/metric-scrape-endpoints';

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

/** The installation's scrape endpoints, read again every minute for their last scrape. */
export function useScrapeEndpoints() {
  const { csrf } = useSession();
  return useQuery({
    queryKey: ['scrape-endpoints', 'list'],
    refetchInterval: MINUTE,
    queryFn: async ({ signal }) => {
      const data = await apiRequest<ScrapeEndpointList>(csrf, ENDPOINTS, { signal });
      if (!Array.isArray(data.endpoints) || typeof data.scrapeIntervalSeconds !== 'number') {
        throw new Error('Invalid endpoints');
      }
      return { ...data, endpoints: data.endpoints.map(endpointRecord) };
    },
  });
}

/** The presets: one per service whose endpoint is fixed, and `generic`. */
export function useScrapePresets() {
  const { csrf } = useSession();
  return useQuery({
    queryKey: ['scrape-endpoints', 'presets'],
    staleTime: Infinity,
    queryFn: async ({ signal }) => {
      const data = await apiRequest<{ presets: ScrapePreset[] }>(csrf, `${ENDPOINTS}/presets`, {
        signal,
      });
      if (!Array.isArray(data.presets) || !data.presets.every((p) => typeof p.key === 'string')) {
        throw new Error('Invalid presets');
      }
      return data.presets;
    },
  });
}

/** The writes, each followed by a fresh read of the list. */
export function useScrapeWrites() {
  const { csrf, signal } = useSession();
  const client = useQueryClient();
  const refresh = () => client.invalidateQueries({ queryKey: ['scrape-endpoints', 'list'] });
  const send = <T>(path: string, method: string, body?: unknown) =>
    apiRequest<T>(csrf, path, { method, body, signal });
  return {
    test: (body: ScrapeRequest) => send<ScrapeTestResult>(`${ENDPOINTS}/test`, 'POST', body),
    async add(body: ScrapeRequest) {
      const added = endpointRecord(await send<ScrapeEndpoint>(ENDPOINTS, 'POST', body));
      await refresh();
      return added;
    },
    async setEnabled(id: string, enabled: boolean) {
      try {
        return endpointRecord(await send<ScrapeEndpoint>(endpointPath(id), 'PATCH', { enabled }));
      } finally {
        await refresh();
      }
    },
    async remove(id: string) {
      try {
        await send<undefined>(endpointPath(id), 'DELETE');
      } finally {
        await refresh();
      }
    },
  };
}
