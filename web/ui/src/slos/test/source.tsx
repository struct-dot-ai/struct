import { QueryClient, QueryClientProvider, type QueryKey } from '@tanstack/react-query';
import type { ReactNode } from 'react';
import { vi, type Mock } from 'vitest';
import { getListSlosQueryKey } from '../../dashboards/keys';
import type { GroupList } from '../../monitors/form/source';
import type { MonitorSilence } from '../../monitors/source';
import { getGetSloQueryKey } from '../routes';
import { SloContext, type SloApi, type SloSource } from '../source';

/** The burn monitors' health read, as `useSloAlertHealth` asks for it. */
export const monitorsKey = [
  '/monitors/',
  { include_review_reasons: true },
  'slo-alert-health',
] as const;
export const slosKey = getListSlosQueryKey();
export const sloKey = getGetSloQueryKey;

export type FakeApi = { [K in keyof SloApi]: Mock<SloApi[K]> };

/** Every route answers nothing until a test says what it answers. */
export function fakeApi(): FakeApi {
  const waiting = () => vi.fn(() => new Promise<never>(() => undefined));
  return {
    listSlos: waiting(),
    getSlo: waiting(),
    createSlo: waiting(),
    updateSlo: waiting(),
    deleteSlo: waiting(),
    previewSlo: waiting(),
    listMonitors: waiting(),
    listTelemetryServices: waiting(),
  } as unknown as FakeApi;
}

/** A failed call as an HTTP client reports it: the status and the server's `{ detail }`. */
export function refused(status: number, detail: unknown) {
  return Object.assign(new Error('refused'), { response: { status, data: { detail } } });
}

export function groupList(
  groups: { id: string; name: string }[] | undefined,
  state: 'read' | 'loading' | 'failed' = 'read',
  refetch: () => unknown = vi.fn()
): GroupList {
  return {
    data: state === 'read' ? groups : undefined,
    isPending: state === 'loading',
    isError: state === 'failed',
    isSuccess: state === 'read',
    isFetching: false,
    refetch,
  };
}

export type Fakes = {
  api: FakeApi;
  groups: () => GroupList;
  silence: MonitorSilence | null;
  refreshMonitors: Mock<(monitorIds?: readonly string[]) => Promise<void>>;
  allowed: boolean;
};

export function fakes(overrides: Partial<Fakes> = {}): Fakes {
  return {
    api: fakeApi(),
    groups: () => groupList([]),
    silence: {
      pending: false,
      silence: vi.fn(async (monitors) => [...monitors]),
      endSilence: vi.fn(async () => undefined) as unknown as MonitorSilence['endSilence'],
    },
    refreshMonitors: vi.fn(async () => undefined),
    allowed: true,
    ...overrides,
  };
}

export function sloSource(f: Fakes): SloSource {
  return {
    read: (signal, load) => load({ signal }, f.api).then((answer) => answer.data),
    useAccess: () => ({ allowed: f.allowed, answered: true }),
    useSilence: () => f.silence,
    useNotificationGroups: () => f.groups(),
    useRefreshMonitors: () => f.refreshMonitors,
  };
}

/**
 * A query client whose answers stay fresh, so a test's seeded reads show on the first render and
 * are read again only when the page asks (Try again, or after a write).
 */
export function testClient() {
  return new QueryClient({
    defaultOptions: { queries: { retry: false, retryOnMount: false, staleTime: Infinity } },
  });
}

/** Seeds a read as answered, or as failed (keeping `data` when given, as a failed refresh does). */
export function seed(client: QueryClient, queryKey: QueryKey, data: unknown, error?: unknown) {
  if (error === undefined) {
    client.setQueryData(queryKey, data);
    return;
  }
  const query = client.getQueryCache().build(client, { queryKey });
  query.setState({
    ...query.state,
    data,
    dataUpdatedAt: data === undefined ? 0 : Date.now(),
    error: error as Error,
    errorUpdatedAt: Date.now(),
    status: 'error',
    fetchStatus: 'idle',
  });
}

export function SloTestProvider({
  client,
  f,
  children,
}: {
  client: QueryClient;
  f: Fakes;
  children: ReactNode;
}) {
  return (
    <QueryClientProvider client={client}>
      <SloContext.Provider value={sloSource(f)}>{children}</SloContext.Provider>
    </QueryClientProvider>
  );
}
