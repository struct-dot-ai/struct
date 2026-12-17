import type { ReactNode } from 'react';
import { vi } from 'vitest';
import type { ChartPlot } from '../../charts/PlotContext';
import { printDocument } from '../../telemetry/explore-document';
import { setExploreTracker } from '../../telemetry/transport';
import { ExploreProvider } from '../ExploreProvider';
import type {
  ExploreApi,
  ExploreDashboards,
  ExploreRead,
  ExploreSource,
  ExploreTransport,
  SavedQueriesApi,
} from '../source';

/** The telemetry routes, as mocks each test answers. */
export const queryTelemetry = vi.fn<ExploreApi['queryTelemetry']>();
export const describeTelemetry = vi.fn<ExploreApi['describeTelemetry']>();
export const listTelemetryServices = vi.fn<ExploreApi['listTelemetryServices']>();
export const readMetricLabels = vi.fn<ExploreApi['readMetricLabels']>();
/** The answer `queryTelemetry` gives now, so a test can wrap it. */
export function queryAnswer(): ExploreApi['queryTelemetry'] | undefined {
  return queryTelemetry.getMockImplementation() as ExploreApi['queryTelemetry'] | undefined;
}

export const api: ExploreApi = {
  queryTelemetry,
  describeTelemetry,
  listTelemetryServices,
  readMetricLabels,
};

/** The saved-query routes, as mocks. */
export const listSavedQueries = vi.fn<SavedQueriesApi['listSavedQueries']>();
export const createSavedQuery = vi.fn<SavedQueriesApi['createSavedQuery']>();
export const updateSavedQuery = vi.fn<SavedQueriesApi['updateSavedQuery']>();
export const deleteSavedQuery = vi.fn<SavedQueriesApi['deleteSavedQuery']>();
export const savedQueries: SavedQueriesApi = {
  listSavedQueries,
  createSavedQuery,
  updateSavedQuery,
  deleteSavedQuery,
};

export type { ChartPlot } from '../../charts/PlotContext';
export type { ExploreRead, SavedQuery, TelemetryQueryAnswer } from '../source';

/** An answer as an HTTP client gives it. */
export type ApiAnswer<T> = {
  data: T;
  status?: number;
  statusText?: string;
  headers?: Record<string, unknown>;
  config?: unknown;
};

/** An HTTP client's headers, as a test's request carries them. */
export class HttpHeaders {}

type FailedResponse = {
  status: number;
  statusText?: string;
  headers?: Record<string, unknown>;
  data?: unknown;
  config?: unknown;
};

/** A refused request, as an HTTP client rejects with it: its status, body and headers. */
export class HttpError extends Error {
  readonly response?: FailedResponse;
  constructor(
    message?: string,
    readonly code?: string,
    _config?: unknown,
    _request?: unknown,
    response?: FailedResponse
  ) {
    super(message);
    this.response = response;
  }
}

/** A request the caller cancelled. */
export class CanceledError extends Error {
  override name = 'CanceledError';
}

/** The app's call: sends the read with its signal and answers its data. */
export const transport: ExploreTransport = async (signal, load) => (await load({ signal })).data;

/** A draft's read for components tested outside the page. */
export const pageRead: ExploreRead = async (signal, load) => (await load({ signal }, api)).data;

/** A chart that names what it shows, and draws its overlay over a fixed plot. */
export const TestPlot: ChartPlot = ({ spec, plotOverlay }) => (
  <div>
    <div role="img" aria-label={(spec as { description?: string }).description ?? 'chart'} />
    {plotOverlay?.({ left: 40, top: 100, width: 200, height: 80 })}
  </div>
);

/** What the test source answers when Explore asks whether the person may change monitors, and how often it asked. */
export const permission = { allowed: true, asked: 0 };

function TestMonitorPermission({ children }: { children: (canConfigure: boolean) => ReactNode }) {
  permission.asked += 1;
  return children(permission.allowed);
}

/** Where usage events go in tests: spy on `trackEvent` to read them. */
export const logger = {
  trackEvent(name: string, properties: Record<string, unknown>): void {
    void name;
    void properties;
  },
};

const track = (name: string, properties: Record<string, unknown>) =>
  logger.trackEvent(name, properties);
setExploreTracker(track);

export function testSource(overrides: Partial<ExploreSource> = {}): ExploreSource {
  return {
    read: transport,
    api,
    Plot: TestPlot,
    MonitorPermission: TestMonitorPermission,
    track,
    newMonitorHref: (params) => `/monitors/new?${new URLSearchParams(params)}`,
    ...overrides,
  };
}

/** Explore's source around `children`, with `overrides` (saved queries, a renderer). */
export function WithExplore({
  children,
  ...overrides
}: Partial<ExploreSource> & { children: ReactNode; dashboards?: ExploreDashboards }) {
  return <ExploreProvider source={testSource(overrides)}>{children}</ExploreProvider>;
}

/**
 * A stand-in for an app's Dashboards: the dialog shows what the chart menu hands it, and Update
 * panel (when Explore was opened from a panel) names the run it would save.
 */
export function testDashboards({ update = false }: { update?: boolean } = {}): ExploreDashboards {
  return {
    check: (ran) =>
      ran.kind === 'query' ? { ok: true } : { ok: false, reason: 'Only a query can be a panel.' },
    AddToDashboard: ({ ran, title, open }) =>
      open ? (
        <div role="dialog" aria-label="Add to dashboard">
          {JSON.stringify({ title, ran })}
        </div>
      ) : null,
    ...(update
      ? {
          UpdatePanel: ({ ran }: { ran: Parameters<typeof printDocument>[0] }) => (
            <button type="button" aria-description={printDocument(ran)}>
              Update panel
            </button>
          ),
        }
      : {}),
  };
}
