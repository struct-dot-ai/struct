import { createContext, useContext, type ComponentType } from 'react';
import type { RangeChartProps } from '../redesign/RangeChart';
import type { ObservationActionKind } from './observationActions';
import type { LoadOutcome } from './observationDetail';
import type { ObservationState } from './observationState';

type Delivery = Exclude<ObservationState, 'unknown'>;

export type ObservationListRow = {
  scopeId: string;
  serviceName: string;
  environment: string;
  observationId: string;
  description: string;
  expiresAt: string | null;
  preview: { state: 'active' | 'ended' | 'expired'; matches: number } | null;
  status: Delivery | null;
  volume24h: { events: number; spans: number } | null;
  healthReason: string | null;
};

export type ObservationDefinitionContent = {
  runtime: string | null;
  definition: Record<string, unknown>;
};

export type ObservationVersion = {
  definitionId: string;
  description?: string | null;
  content?: ObservationDefinitionContent | null;
};

export type Observation = {
  observationId: string;
  overlayId?: string | null;
  enabled: boolean;
  baselineRevision: number;
  description: string;
  versions: ObservationVersion[];
  memberships?: { owner: { kind: 'baseline' } | { overlayId: string } }[];
};

export type ObservationOverlay = {
  overlayId: string;
  revision: number;
  expiresAt: string;
  previewId: string | null;
};

export type ObservationHealthIssue = {
  streamId: string;
  conditionKey: string;
  reason: string;
  code?: string | null;
  detailCode?: string;
  detail?: string;
  lastSeenAt?: string | null;
};

export type ObservationVerificationItem = {
  observationId: string;
  enabled: boolean;
  status: Delivery;
  traceCount?: number;
  logCount?: number;
  metricsSeen?: string[];
  metricsTruncated?: boolean;
  healthIssues?: ObservationHealthIssue[];
  lastSeenAt?: string | null;
};

export type HistoryFilter = { scopeId: string; observationId: string };
type HistoryParams = HistoryFilter & { includeDrafts?: boolean };
type Page = { nextCursor?: string | null };
type CatalogParams = {
  previews: 'only' | 'exclude';
  limit?: number;
  q?: string;
  service?: string[];
  environment?: string[];
};

export type ChangeActor = {
  label: string;
  nameId?: string | null;
  suffix?: string;
  agent?: boolean;
};

export type ObservationHistoryEntry = {
  kind: 'publication' | 'draft';
  id: string;
  at: string;
  serviceName?: string | null;
  environment?: string | null;
  revision?: number | null;
  operations?: { counts: Record<string, number> } | null;
  actor?: ChangeActor | null;
};

export type CreateObservationDraftRequest = {
  serviceName: string;
  environment: string;
  target: { kind: 'baseline' } | { kind: 'overlay'; id: string };
  expectedTargetRevision: number;
  operations: (
    | { kind: 'stopObservation'; observationId: string }
    | { kind: 'restoreObservation'; observationId: string }
    | { kind: 'removeObservation'; observationId: string }
    | { kind: 'endOverlay' }
    | { kind: 'setOverlayExpiry'; completion: { expiresAt: string } }
  )[];
};

export type QueryTelemetry = (
  document: Record<string, unknown>,
  signal: AbortSignal
) => Promise<{ ok: boolean; errors?: string[]; error?: string | null; result?: unknown }>;

export type ObservationApi = {
  listKey: (params: CatalogParams) => readonly unknown[];
  list: (
    params: CatalogParams & { cursor: string | null },
    signal: AbortSignal
  ) => Promise<Page & { rows: ObservationListRow[] }>;
  scope: (
    id: string,
    signal: AbortSignal
  ) => Promise<{ id: string; serviceName: string; environment: string; baselineRevision: number }>;
  observations: (
    id: string,
    params: { includeDefinitions?: boolean; limit: number; cursor?: string | null },
    signal?: AbortSignal
  ) => Promise<
    Page & { revision: number; observations: Observation[]; overlays?: ObservationOverlay[] }
  >;
  definitions: (
    ids: readonly string[],
    signal: AbortSignal
  ) => Promise<{ definitionId: string; definition: Record<string, unknown> }[]>;
  verify: (
    id: string,
    params: { observation_id: string; since_seconds: number },
    signal: AbortSignal
  ) => Promise<{
    observations?: ObservationVerificationItem[];
    processHealthIssues?: ObservationHealthIssue[];
    healthTruncated?: boolean;
  }>;
  historyKey: (filters?: HistoryParams) => readonly unknown[];
  history: (
    params: Partial<HistoryParams> & { cursor: string | null },
    signal: AbortSignal
  ) => Promise<Page & { entries: ObservationHistoryEntry[] }>;
  query: QueryTelemetry;
};

export type ObservationChanges = {
  createDraft: (request: CreateObservationDraftRequest) => Promise<string>;
  publish: (draftId: string) => Promise<void>;
  signal?: AbortSignal;
  message: (error: unknown) => string | undefined;
};

export type ObservationSource = {
  cacheId: string | null | undefined;
  api: ObservationApi;
  failure: (error: unknown) => {
    status?: number;
    code?: string;
    detail?: string;
    missing?: boolean;
  };
  RangeChart: ComponentType<RangeChartProps>;
  useActorNames: (needed: boolean) => ReadonlyMap<string, string>;
  useAddSetup: () => 'connected' | { server: string } | null;
  useChanges?: () => ObservationChanges | undefined;
  exploreLink?: (signal: 'logs' | 'traces', filter: string) => string;
  exploreTraceLink?: (traceId: string) => string;
  onLoad?: (outcome: LoadOutcome) => void;
  onAction?: (action: ObservationActionKind, outcome: 'published' | 'refused' | 'failed') => void;
};

export const ObservationsContext = createContext<ObservationSource | null>(null);

export function useObservations() {
  const source = useContext(ObservationsContext);
  if (!source) throw new Error('Missing ObservationsContext');
  return source;
}
