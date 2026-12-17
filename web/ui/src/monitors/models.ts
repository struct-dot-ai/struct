export type MonitorSeverity = 'info' | 'warning' | 'critical';
export type MonitorKind = 'metrics' | 'logs' | 'traces' | 'slo' | 'synthetic';
export type MonitorThreshold = {
  comparator: 'gt' | 'gte' | 'lt' | 'lte' | 'eq' | 'neq';
  value: number;
};
export type MonitorReviewReason = {
  code: 'fired_often' | 'cannot_run' | 'delivery_failed' | 'quiet' | 'off';
  count?: number | null;
  since?: string | null;
};

type State =
  | 'inactive'
  | 'pending'
  | 'firing'
  | 'resolved'
  | 'no_data'
  | 'evaluation_error'
  | 'stale_pending'
  | 'recovering'
  | 'expired'
  | 'unhealthy';

export type Monitor = {
  id: string;
  name: string;
  description?: string | null;
  severity: MonitorSeverity;
  sourceType: 'template' | 'condition';
  sourceConfig: Record<string, unknown>;
  threshold?: MonitorThreshold | null;
  cadenceSeconds: number;
  evaluationWindowSeconds: number;
  enabled: boolean;
  currentState: State;
  recoveryForSeconds?: number;
  kind?: MonitorKind | null;
  services?: string[] | null;
  labels?: Record<string, string>;
  groupByKeys?: string[];
  forSeconds?: number;
  noDataBehavior?: 'ignore' | 'alert' | 'resolve';
  deliveryConfigs?: {
    type: string;
    config?: Record<string, unknown>;
    repeatIntervalSeconds?: number | null;
  }[];
  notificationGroupIds?: string[];
  cardSummary?: string | null;
  silencedUntil?: string | null;
  lastEvaluatedAt?: string | null;
  anomalyBandState?: 'learning' | 'stale' | 'ready' | null;
  reviewReasons?: MonitorReviewReason[] | null;
  noDataThresholdSeconds?: number;
  health?: {
    state?: 'healthy' | 'unhealthy';
    failedChecksInARow?: number;
    unhealthySince?: string | null;
    lastError?: string | null;
    fixer?: 'struct' | 'author' | null;
    fix?: string | null;
  };
};

export type MonitorFiring = {
  id: string;
  monitorId: string;
  state: State;
  startedAt: string;
  endedAt?: string | null;
  queryValue?: number | null;
  evaluationDetails?: Record<string, unknown>;
  groupDimensions?: Record<string, string>;
  fingerprint: string;
  recoveringSince?: string | null;
  recoveryClearSeconds?: number | null;
  missingSince?: string | null;
};

export type MonitorFiringListItem = MonitorFiring & {
  monitorName: string;
  monitorDeleted?: boolean;
  severity?: MonitorSeverity | null;
};

export type ListMonitorFiringsParams = {
  monitor_id?: string;
  open_only?: boolean;
  since?: string;
  until?: string;
  limit?: number;
  offset?: number;
  state?: State[];
  alerts_only?: boolean;
  no_data_alert?: boolean;
  severity?: MonitorSeverity[];
  q?: string;
  include_deleted?: boolean;
};

export type SummaryParams = Omit<ListMonitorFiringsParams, 'limit' | 'offset'> & {
  since: string;
  bucket_seconds: number;
};
export type MonitorFiringPage = { firings: MonitorFiringListItem[]; hasMore: boolean };
export type MonitorFiringSummary = {
  since: string;
  until: string;
  bucketSeconds: number;
  buckets: { start: string; total: number; open: number }[];
  total: number;
  open: number;
};

export type MonitorFiringSend = {
  receiver: string;
  kind: string;
  target: string;
  groupId?: string | null;
  groupName?: string | null;
  configured: boolean;
  sentAt?: string | null;
  reminders?: number;
  allClearAt?: string | null;
  status: 'sent' | 'failed' | 'not_sent';
};
export type MonitorFiringDetail = {
  firing: MonitorFiringListItem;
  sends?: MonitorFiringSend[];
  deliveryFailures?: { kind: string; category: string; reason: string; at?: string | null }[];
  earlierFirings?: MonitorFiring[];
  alsoFiring?: MonitorFiringListItem[];
  issue?: { id: string; title: string; status: string } | null;
};

export type SeriesParams =
  | { start: string; end: string }
  | { window_seconds: number; bucket_seconds: number };
export type MonitorTimeseriesBucket = { at: string; value?: number | null };
export type MonitorTimeseriesResult = {
  buckets: MonitorTimeseriesBucket[];
  firings: Pick<MonitorFiring, 'id' | 'state' | 'startedAt' | 'endedAt' | 'groupDimensions'>[];
  threshold?: MonitorThreshold | null;
  bucketSeconds: number;
  windowSeconds: number;
  cadenceSeconds: number;
  queryError?: string | null;
  unitLabel?: string | null;
  groups?: { groupDimensions: Record<string, string>; buckets: MonitorTimeseriesBucket[] }[];
  groupsTruncated?: number;
};
