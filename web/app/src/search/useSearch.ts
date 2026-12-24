import type { Monitor } from 'struct-web-ui/monitors';
import { observationLink } from 'struct-web-ui/observations';
import { useTimeRange } from 'struct-web-ui/redesign/useTimeRange';
import {
  useSearchQuery,
  type SearchItem,
  type SearchRequest,
  type SearchResults,
  type SearchTriggerProps,
} from 'struct-web-ui/search';
import { serviceLink, SERVICES_DEFAULT_RANGE } from 'struct-web-ui/services/serviceLinks';
import { ApiError, apiRequest, withParams } from '../api';
import { monitorPath } from '../monitors/reads';
import { observationApi } from '../observations/api';
import { useInventory } from '../services/reads';
import { useSession } from '../session';

export type ResultType = 'page' | 'dashboard' | 'monitor' | 'observation' | 'service';
type Results = SearchResults<ResultType>;
type Request = SearchRequest<ResultType>;
const GROUP_LIMIT = 3;
const READER_TIMEOUT_MS = 800;

function reason(error: unknown) {
  if (error instanceof ApiError) {
    if (error.status === 401 || error.status === 403) return 'scope';
    if (error.status === 408 || error.status === 504) return 'timeout';
  }
  return error instanceof DOMException && error.name === 'TimeoutError' ? 'timeout' : 'error';
}

async function monitors(csrf: string, q: string, signal: AbortSignal) {
  const data = await apiRequest<{ monitors: Monitor[] }>(csrf, withParams('/monitors/', { q }), {
    signal,
  });
  return data.monitors.map(({ id, name, description, currentState }): SearchItem<'monitor'> => {
    if (typeof id !== 'string' || typeof name !== 'string' || typeof currentState !== 'string') {
      throw new Error('Invalid monitor');
    }
    return {
      type: 'monitor',
      id,
      title: name,
      url: monitorPath(id),
      status: currentState,
      snippet: typeof description === 'string' ? description : null,
    };
  });
}

type DashboardRow = { id: string; title: string; folder?: string | null };

async function dashboards(csrf: string, { query, page }: Request, signal: AbortSignal) {
  const data = await apiRequest<{ dashboards: DashboardRow[]; nextCursor?: string | null }>(
    csrf,
    withParams('/dashboards', {
      q: query || undefined,
      limit: page ? 20 : GROUP_LIMIT,
      cursor: page?.cursor ?? undefined,
    }),
    { signal }
  );
  const items = data.dashboards.map(({ id, title, folder }): SearchItem<'dashboard'> => {
    if (typeof id !== 'string' || typeof title !== 'string') {
      throw new Error('Invalid dashboard');
    }
    return {
      type: 'dashboard',
      id,
      title,
      url: `/dashboards/${encodeURIComponent(id)}`,
      snippet: typeof folder === 'string' ? folder : null,
    };
  });
  return { items, nextCursor: data.nextCursor ?? null };
}

async function observations(csrf: string, { query, page }: Request, signal: AbortSignal) {
  const { rows, nextCursor } = await observationApi(csrf).list(
    { q: query, previews: 'exclude', limit: page ? 20 : GROUP_LIMIT, cursor: page?.cursor ?? null },
    signal
  );
  if (rows.some((row) => !row.observationId || row.preview)) {
    throw new Error('Invalid observation');
  }
  const items = rows.map(
    (row): SearchItem<'observation'> => ({
      type: 'observation',
      id: `${row.scopeId}/${row.observationId}`,
      title: row.observationId,
      url: observationLink(row),
      status: row.status,
      snippet: row.description,
      context: { service: row.serviceName, environment: row.environment },
    })
  );
  return { items, nextCursor };
}

export function useSearch(jumps: SearchTriggerProps['jumps'], input: Request) {
  const { csrf } = useSession();
  const { read, names } = useInventory(false);
  const time = useTimeRange({ defaultRange: SERVICES_DEFAULT_RANGE });
  const { query, page } = input;
  const search = useSearchQuery(input, {
    name: 'search',
    read: async (signal): Promise<Results> => {
      const results: Results = { results: [], counts: {}, skipped: [] };
      const term = query.toLowerCase();
      const wants = (type: ResultType, path: string) =>
        (!page || page.type === type) && jumps.some(({ url }) => url === path);
      if (!page) {
        for (const { title, url } of jumps) {
          if (title.toLowerCase().includes(term)) {
            results.results.push({ type: 'page', id: url, title, url, snippet: '' });
          }
        }
      }

      const deadline = AbortSignal.any([signal, AbortSignal.timeout(READER_TIMEOUT_MS)]);
      const [dashboard, monitor, observation] = await Promise.allSettled([
        wants('dashboard', '/dashboards') ? dashboards(csrf, input, deadline) : null,
        wants('monitor', '/monitors') ? monitors(csrf, query, deadline) : null,
        wants('observation', '/observations') ? observations(csrf, input, deadline) : null,
      ]);
      signal.throwIfAborted();
      if (dashboard.status === 'rejected') {
        results.skipped.push({ type: 'dashboard', reason: reason(dashboard.reason) });
      } else if (dashboard.value) {
        const { items, nextCursor } = dashboard.value;
        results.results.push(...items);
        if (page) results.nextCursor = nextCursor;
        else if (nextCursor) results.more = [...(results.more ?? []), 'dashboard'];
        else results.counts.dashboard = items.length;
      }
      if (monitor.status === 'rejected') {
        results.skipped.push({ type: 'monitor', reason: reason(monitor.reason) });
      } else if (monitor.value) {
        results.counts.monitor = monitor.value.length;
        results.results.push(...(page ? monitor.value : monitor.value.slice(0, GROUP_LIMIT)));
      }
      if (observation.status === 'rejected') {
        results.skipped.push({ type: 'observation', reason: reason(observation.reason) });
      } else if (observation.value) {
        const { items, nextCursor } = observation.value;
        results.results.push(...items);
        if (page) results.nextCursor = nextCursor;
        else if (nextCursor) results.more = [...(results.more ?? []), 'observation'];
        else results.counts.observation = items.length;
      }
      return results;
    },
  });
  if (
    !search.data ||
    search.isPlaceholderData ||
    !read.isSuccess ||
    (page && page.type !== 'service') ||
    !jumps.some(({ url }) => url === '/services')
  ) {
    return { search };
  }
  const term = query.toLowerCase();
  const matches = names.filter(
    (name) => name !== '.' && name !== '..' && name.toLowerCase().includes(term)
  );
  const services = (page ? matches : matches.slice(0, GROUP_LIMIT)).map((name) => ({
    type: 'service' as const,
    id: name,
    title: name,
    url: serviceLink(name, time),
  }));
  const data = {
    ...search.data,
    counts: { ...search.data.counts, service: matches.length },
    results: [...search.data.results, ...services],
  };
  return { search: { ...search, data } };
}
