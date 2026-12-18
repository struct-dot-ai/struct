import { createContext, useContext, type ComponentType, type ReactNode } from 'react';
import type { ChartPlot } from '../charts/PlotContext';
import type { ExploreDocument } from '../telemetry/explore-document';
import type {
  ExploreApi,
  ExploreAnswer,
  ExploreRequest,
  ExploreTracker,
  ExploreTransport,
} from '../telemetry/transport';
import type { ExploreTabId } from './explore-tabs';
import type { ChartActionOutcome } from './metrics/metrics-telemetry';

export * from '../telemetry/transport';
export type { ChartPlotProps as ExplorePlotProps, PlotOverlay } from '../charts/PlotContext';

export type SavedQueryVisibility = 'private' | 'team';
export type SavedQuery = {
  id: string;
  name: string;
  signal: ExploreTabId;
  visibility: SavedQueryVisibility;
  document: ExploreDocument;
  ownerName: string;
  mine: boolean;
  canDelete: boolean;
  createdAt: string;
  updatedAt: string;
};
export type SavedQueryCreate = {
  name: string;
  signal: ExploreTabId;
  visibility?: SavedQueryVisibility;
  document: ExploreDocument;
};
export type SavedQueryUpdate = {
  name?: string | null;
  signal?: ExploreTabId | null;
  visibility?: SavedQueryVisibility | null;
  document?: ExploreDocument | null;
};

/** The saved-query routes, where the server has them. */
export type SavedQueriesApi = {
  listSavedQueries: (
    params: { signal: ExploreTabId },
    request?: ExploreRequest
  ) => ExploreAnswer<{ queries: SavedQuery[] }>;
  createSavedQuery: (body: SavedQueryCreate, request?: ExploreRequest) => ExploreAnswer<SavedQuery>;
  updateSavedQuery: (
    id: string,
    body: SavedQueryUpdate,
    request?: ExploreRequest
  ) => ExploreAnswer<SavedQuery>;
  deleteSavedQuery: (id: string, request?: ExploreRequest) => ExploreAnswer<unknown>;
};

/** What Add to dashboard can add: a chart's query, or why not. */
export type DashboardCheck = { ok: true } | { ok: false; reason: string };

/**
 * Where a chart's menu adds a panel, when the app has Dashboards: whether the chart can be a panel,
 * the dialog that adds it, and Update panel when Explore was opened from a panel.
 */
export type ExploreDashboards = {
  check: (ran: ExploreDocument) => DashboardCheck;
  AddToDashboard: ComponentType<{
    ran: ExploreDocument;
    title: string | null;
    open: boolean;
    onOpenChange: (open: boolean) => void;
  }>;
  UpdatePanel?: ComponentType<{
    ran: ExploreDocument;
    onOutcome: (outcome: ChartActionOutcome) => void;
  }>;
};

/**
 * What an app gives Explore: its reads, the chart renderer, what the signed-in person may do and
 * where links go. Saved queries and dashboards are optional; without them their controls are not
 * offered.
 */
export type ExploreSource = {
  /** The app's call, under the signed-in person's credential. */
  read: ExploreTransport;
  api: ExploreApi;
  /** Draws a Vega-Lite chart. */
  Plot: ChartPlot;
  /**
   * Whether the signed-in person may change monitors (Create monitor on a chart), passed to
   * `children`. Explore renders it only with a chart's menu, so an app that reads the permission
   * reads it when a chart needs it.
   */
  MonitorPermission: ComponentType<{ children: (canConfigure: boolean) => ReactNode }>;
  /** The new monitor form, with a condition and a name carried over. */
  newMonitorHref: (params: { condition: string; name: string }) => string;
  /** Saved queries' routes, and the call their writes go through (not held by a refusal). */
  savedQueries?: SavedQueriesApi;
  /** Records a usage event, where the app records any. */
  track?: ExploreTracker;
};

export const ExploreContext = createContext<ExploreSource | null>(null);

export function useExplore(): ExploreSource {
  const source = useContext(ExploreContext);
  if (!source) throw new Error('Missing ExploreContext');
  return source;
}
