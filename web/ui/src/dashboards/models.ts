// Types of the API's requests and answers that the dashboard pages read and send.
import type { Monitor } from '../monitors/models';

export type DashboardActorViewType =
  (typeof DashboardActorViewType)[keyof typeof DashboardActorViewType];

export const DashboardActorViewType = {
  person: 'person',
  agent: 'agent',
} as const;

export type ObservationActorChannel =
  (typeof ObservationActorChannel)[keyof typeof ObservationActorChannel];

export const ObservationActorChannel = {
  web: 'web',
  cli: 'cli',
  api: 'api',
  mcp: 'mcp',
  agent: 'agent',
  admin: 'admin',
  unknown: 'unknown',
} as const;

export type ObservationActorKind = (typeof ObservationActorKind)[keyof typeof ObservationActorKind];

export const ObservationActorKind = {
  person: 'person',
  mcp_client: 'mcp_client',
  workspace_key: 'workspace_key',
  struct_agent: 'struct_agent',
  struct_staff: 'struct_staff',
  legacy_credential: 'legacy_credential',
} as const;

/**
 * Who created a draft or published it.
 *
 * ``clientName`` is the name an OAuth client registered for itself: shown, never trusted.
 */
export interface ObservationActor {
  kind: ObservationActorKind;
  channel: ObservationActorChannel;
  /** The person, for person and mcp_client */
  userId?: string | null;
  /** The OAuth client the person signed in with */
  clientId?: string | null;
  /** The client's self-declared name, display only */
  clientName?: string | null;
  /** The workspace key, staff token or deleted credential */
  credentialId?: string | null;
  agentType?: string | null;
  agentId?: string | null;
}

/**
 * Who owns a dashboard or saved a version: the document's ``{type, name, via}`` and the stored actor.
 */
export interface DashboardActorView {
  type: DashboardActorViewType;
  name: string;
  /** How an agent acted, e.g. "Priya's MCP connection" */
  via?: string | null;
  actor: ObservationActor;
}

export type DashboardSummaryVisibility =
  (typeof DashboardSummaryVisibility)[keyof typeof DashboardSummaryVisibility];

export const DashboardSummaryVisibility = {
  private: 'private',
  team: 'team',
} as const;

export interface DashboardSummary {
  /** Permanent id; links use it */
  id: string;
  /** The document's id, fixed at creation */
  slug: string;
  title: string;
  folder?: string | null;
  visibility: DashboardSummaryVisibility;
  /** None for a dashboard an API key created */
  owner?: DashboardActorView | null;
  latestVersion: number;
  panelCount: number;
  createdAt: string;
  updatedAt: string;
  /** The latest version's author */
  updatedBy: DashboardActorView;
  deletedAt?: string | null;
  link: string;
}

export interface DashboardVersionSummary {
  version: number;
  savedAt: string;
  author: DashboardActorView;
  basedOnVersion?: number | null;
  restoredFromVersion?: number | null;
}

export interface DashboardDetail {
  dashboard: DashboardSummary;
  version: DashboardVersionSummary;
  /** The version's struct.dashboard/v1 JSON, exactly as saved */
  documentText: string;
}

/**
 * A refusal Struct wrote: a stable ``code`` and a sentence saying what to do.
 */
export interface DashboardErrorDetail {
  /** dashboard_not_found, dashboard_forbidden, dashboard_conflict, dashboard_too_large, invalid_cursor or invalid_request */
  code: string;
  message: string;
}

export interface DashboardErrorEnvelope {
  detail: DashboardErrorDetail;
}

export interface DashboardFolder {
  name: string;
  dashboardCount: number;
}

export interface DashboardFolderList {
  /** Folders of the dashboards the caller can read (deleted ones left out), by name ignoring case */
  folders: DashboardFolder[];
  /** How many of those dashboards have no folder */
  noFolderCount: number;
}

/**
 * `chosen`: a workspace admin chose it. `automatic`: nothing is chosen, or the chosen dashboard was deleted or made private, so Struct shows the earliest-created team dashboard
 */
export type DashboardHomeSource = (typeof DashboardHomeSource)[keyof typeof DashboardHomeSource];

export const DashboardHomeSource = {
  chosen: 'chosen',
  automatic: 'automatic',
} as const;

/**
 * The dashboard the app opens on, one for the whole workspace.
 */
export interface DashboardHome {
  /** The home dashboard, as the list shows it; null when the workspace has no team dashboard */
  dashboard: DashboardSummary | null;
  /** `chosen`: a workspace admin chose it. `automatic`: nothing is chosen, or the chosen dashboard was deleted or made private, so Struct shows the earliest-created team dashboard */
  source: DashboardHomeSource;
}

/**
 * One problem in a document: a JSON Pointer and what to change.
 */
export interface DashboardIssue {
  where: string;
  problem: string;
}

/**
 * A document that can't be saved (``code`` ``dashboard_invalid``): every error, and every warning.
 */
export interface DashboardInvalidDetail {
  code: 'dashboard_invalid';
  message: string;
  errors: DashboardIssue[];
  warnings: DashboardIssue[];
}

export interface DashboardList {
  dashboards: DashboardSummary[];
  nextCursor?: string | null;
}

export type DashboardChangeKind = (typeof DashboardChangeKind)[keyof typeof DashboardChangeKind];

export const DashboardChangeKind = {
  added: 'added',
  removed: 'removed',
  changed: 'changed',
} as const;

export interface DashboardChange {
  /** JSON Pointer of the changed value */
  path: string;
  kind: DashboardChangeKind;
  before?: unknown;
  after?: unknown;
}

export interface DashboardChangeCounts {
  added: number;
  removed: number;
  changed: number;
}

export interface DashboardDiff {
  /** None when compared with an unsaved document */
  fromVersion?: number | null;
  /** None when compared with an unsaved document */
  toVersion?: number | null;
  changes: DashboardChange[];
  summary: DashboardChangeCounts;
}

/**
 * rollup: rollups served each of its reads (raw rows at most for partial buckets at the edges); raw: each read read raw rows; mixed: some of each. Null when the read failed before planning anything.
 */
export type DashboardPanelReadSource =
  | (typeof DashboardPanelReadSource)[keyof typeof DashboardPanelReadSource]
  | null;

export const DashboardPanelReadSource = {
  rollup: 'rollup',
  raw: 'raw',
  mixed: 'mixed',
} as const;

/**
 * The dashboard read budget stopped the read. By default, rows (10,000,000 rows read in one traces or logs statement, an IN query(...) dependency's included; a metrics statement has no row limit) refuses the save; time (10 s for a statement, 15 s for the read) saves with a warning. The expanded profile raises these limits, and the panel message names the effective limit
 */
export type DashboardPanelReadStopped =
  | (typeof DashboardPanelReadStopped)[keyof typeof DashboardPanelReadStopped]
  | null;

export const DashboardPanelReadStopped = {
  rows: 'rows',
  time: 'time',
} as const;

/**
 * A dashboard time series read at a wider step than its document's.
 *
 * Only a read marked with ``dashboard`` is widened; every other read keeps the document's step.
 */
export interface TelemetryQueryStepWidened {
  /** The step the series was read at, so the result's buckets are this wide: the finest step wider than the document's, from the steps a heatmap widens to, that gives at most 1,500 buckets per series over the range. */
  step: string;
  /** The document's step. */
  requestedStep: string;
  /** The buckets per series the document's step gives over the range: more than 1,500. */
  requestedBuckets: number;
}

/**
 * How the save check read one query a panel reads: where from, why raw rows, and what it cost.
 *
 * ``readRows`` and ``seconds`` are what ClickHouse reported for the read's statements, not an estimate.
 */
export interface DashboardPanelRead {
  /** The query's id in the document's `queries` */
  query: string;
  /** rollup: rollups served each of its reads (raw rows at most for partial buckets at the edges); raw: each read read raw rows; mixed: some of each. Null when the read failed before planning anything. */
  source?: DashboardPanelReadSource;
  /** Why it read raw rows, as the query plan says it; null when rollups served it */
  reason?: string | null;
  /** Rows ClickHouse reported its statements reading; null when it reported none */
  readRows?: number | null;
  /** Seconds ClickHouse reported its statements with a summary taking, to the microsecond; null when none did */
  seconds?: number | null;
  /** The dashboard read budget stopped the read. By default, rows (10,000,000 rows read in one traces or logs statement, an IN query(...) dependency's included; a metrics statement has no row limit) refuses the save; time (10 s for a statement, 15 s for the read) saves with a warning. The expanded profile raises these limits, and the panel message names the effective limit */
  stopped?: DashboardPanelReadStopped;
  /** Set when the dashboard shows this time series at a wider step than the query's own over the window the check read it over, as a dashboard read answers it; the panel's warnings say so too */
  stepWidened?: TelemetryQueryStepWidened | null;
}

export type DashboardPanelResultStatus =
  (typeof DashboardPanelResultStatus)[keyof typeof DashboardPanelResultStatus];

export const DashboardPanelResultStatus = {
  has_data: 'has_data',
  empty: 'empty',
  error: 'error',
  timed_out: 'timed_out',
  not_run: 'not_run',
} as const;

/**
 * What a panel showed during the save probe.
 */
export interface DashboardPanelResult {
  panelId: string;
  status: DashboardPanelResultStatus;
  /** The queries the panel reads */
  queries: string[];
  /** Why a panel is empty, failed, timed out or didn't run */
  message?: string | null;
  /** How each query the panel reads was read, one entry per query. A query cancelled at the save check's outer deadline has none; one whose read that deadline cut keeps its plan and any reported statements, with stopped null; the panel's other queries keep theirs */
  reads?: DashboardPanelRead[];
}

/**
 * A save's outcome. A dry run saves nothing: ``dashboard`` is the current version, if any.
 */
export interface DashboardSaveResult {
  dryRun: boolean;
  /** True when a new version was saved, or a dry run found content that would save one; false when the content matches the latest version or the idempotency key replays an earlier save */
  changed: boolean;
  /** None for a dry-run create */
  dashboard?: DashboardDetail | null;
  panels: DashboardPanelResult[];
  warnings: DashboardIssue[];
  /** An update's changes from the version it replaced */
  changes?: DashboardDiff | null;
  link?: string | null;
}

export interface DashboardVersionList {
  versions: DashboardVersionSummary[];
  /** Pass as `before` for older versions */
  nextBefore?: number | null;
}

export type DeleteDashboardParams = {
  /**
   * @minimum 1
   */
  expectedVersion: number;
};

export type DeploymentRecordSource =
  (typeof DeploymentRecordSource)[keyof typeof DeploymentRecordSource];

export const DeploymentRecordSource = {
  github: 'github',
  custom: 'custom',
} as const;

export type DeploymentRecordStatus =
  (typeof DeploymentRecordStatus)[keyof typeof DeploymentRecordStatus];

export const DeploymentRecordStatus = {
  success: 'success',
  failure: 'failure',
  error: 'error',
} as const;

export interface DeploymentRecord {
  id: string;
  source: DeploymentRecordSource;
  repository: string;
  environment: string;
  sha: string;
  previousSha?: string | null;
  status: DeploymentRecordStatus;
  deployedAt: string;
  githubDeploymentId?: string | null;
  workflowRunId?: string | null;
}

export interface DeploymentHistory {
  deployments: DeploymentRecord[];
  hasMore: boolean;
  limit: number;
  offset: number;
}

export type GetDashboardParams = {
  version?: number | null;
};

export type GetSloPanelParams = {
  sloId?: string | null;
  service?: string | null;
};

export type ListDashboardVersionsParams = {
  before?: number | null;
  /**
   * @minimum 1
   * @maximum 100
   */
  limit?: number;
};

export type ListDashboardsVisibility =
  | (typeof ListDashboardsVisibility)[keyof typeof ListDashboardsVisibility]
  | null;

export const ListDashboardsVisibility = {
  private: 'private',
  team: 'team',
} as const;

export type ListDashboardsParams = {
  /**
   * Words in the title or folder
   */
  search?: string | null;
  /**
   * Alias for `search`. `search` takes precedence when both are provided.
   */
  q?: string | null;
  folder?: string | null;
  visibility?: ListDashboardsVisibility;
  /**
   * List deleted dashboards you can restore instead
   */
  deleted?: boolean;
  cursor?: string | null;
  /**
   * @minimum 1
   * @maximum 100
   */
  limit?: number;
  /**
   * Only dashboards without a folder
   */
  noFolder?: boolean;
};

export type ListDeploymentsStatus =
  | (typeof ListDeploymentsStatus)[keyof typeof ListDeploymentsStatus]
  | null;

export const ListDeploymentsStatus = {
  success: 'success',
  failure: 'failure',
  error: 'error',
} as const;

export type ListDeploymentsParams = {
  repository?: string | null;
  environment?: string | null;
  status?: ListDeploymentsStatus;
  since?: string | null;
  until?: string | null;
  /**
   * @minimum 1
   * @maximum 100
   */
  limit?: number;
  /**
   * @minimum 0
   */
  offset?: number;
};

export type ListMonitorsMonitorsGetParams = {
  q?: string | null;
  /**
   * Also work out each monitor's reviewReasons (why it may need a look) from its firings, health and history; without it reviewReasons is null.
   */
  include_review_reasons?: boolean;
};

export type ListSlosParams = {
  service?: string | null;
};

export type MonitorEvaluationCoverageSelectionStatus =
  (typeof MonitorEvaluationCoverageSelectionStatus)[keyof typeof MonitorEvaluationCoverageSelectionStatus];

export const MonitorEvaluationCoverageSelectionStatus = {
  unfiltered: 'unfiltered',
  matched: 'matched',
  no_observed_exact_match: 'no_observed_exact_match',
  unknown_attribution: 'unknown_attribution',
  incomplete: 'incomplete',
} as const;

export interface MonitorEvaluationCoverage {
  selectionStatus?: MonitorEvaluationCoverageSelectionStatus;
  partial?: boolean;
  unknownAttribution?: boolean;
  missingProjection?: boolean;
  evaluationLimited?: boolean;
  absenceExpired?: boolean;
  absenceOverflow?: boolean;
  aggregateOnly?: boolean;
  scanLimited?: boolean;
  moreResults?: boolean;
}

export type MonitorEvaluationGroupKind =
  (typeof MonitorEvaluationGroupKind)[keyof typeof MonitorEvaluationGroupKind];

export const MonitorEvaluationGroupKind = {
  group: 'group',
  aggregate: 'aggregate',
} as const;

export type MonitorEvaluationGroupLimitationsItem =
  (typeof MonitorEvaluationGroupLimitationsItem)[keyof typeof MonitorEvaluationGroupLimitationsItem];

export const MonitorEvaluationGroupLimitationsItem = {
  band_learning: 'band_learning',
  band_stale: 'band_stale',
  histogram_series_excluded: 'histogram_series_excluded',
  each_new_row_more: 'each_new_row_more',
} as const;

export type MonitorEvaluationGroupOutcome =
  | (typeof MonitorEvaluationGroupOutcome)[keyof typeof MonitorEvaluationGroupOutcome]
  | null;

export const MonitorEvaluationGroupOutcome = {
  breach: 'breach',
  clear: 'clear',
  missing: 'missing',
} as const;

export type MonitorEvaluationGroupState =
  (typeof MonitorEvaluationGroupState)[keyof typeof MonitorEvaluationGroupState];

export const MonitorEvaluationGroupState = {
  current: 'current',
  stale: 'stale',
  absent: 'absent',
  unavailable: 'unavailable',
} as const;

export interface MonitorEvaluationGroup {
  groupId: string;
  kind: MonitorEvaluationGroupKind;
  serviceName?: string | null;
  evaluatedAt?: string | null;
  absentSince?: string | null;
  state: MonitorEvaluationGroupState;
  outcome?: MonitorEvaluationGroupOutcome;
  limitations?: MonitorEvaluationGroupLimitationsItem[];
}

export interface MonitorEvaluationQuery {
  /**
   * Exact service names, matched case-sensitively.
   * @minItems 1
   * @maxItems 100
   * @items.minLength 1
   */
  services?: string[];
  monitorId?: string | null;
  cursor?: string | null;
  /** Inventory: default 10, maximum 20. Monitor groups: default 50, maximum 100. */
  limit?: number | null;
}

export type MonitorEvaluationResultFreshness =
  (typeof MonitorEvaluationResultFreshness)[keyof typeof MonitorEvaluationResultFreshness];

export const MonitorEvaluationResultFreshness = {
  fresh: 'fresh',
  stale: 'stale',
  unknown: 'unknown',
} as const;

export type MonitorEvaluationResultLimitationsItem =
  (typeof MonitorEvaluationResultLimitationsItem)[keyof typeof MonitorEvaluationResultLimitationsItem];

export const MonitorEvaluationResultLimitationsItem = {
  band_learning: 'band_learning',
  band_stale: 'band_stale',
  histogram_series_excluded: 'histogram_series_excluded',
  each_new_row_more: 'each_new_row_more',
} as const;

export type MonitorEvaluationResultState =
  (typeof MonitorEvaluationResultState)[keyof typeof MonitorEvaluationResultState];

export const MonitorEvaluationResultState = {
  disabled: 'disabled',
  unsupported: 'unsupported',
  unevaluated: 'unevaluated',
  evaluated: 'evaluated',
  no_data: 'no_data',
  error: 'error',
} as const;

export interface MonitorEvaluationResult {
  monitorId: string;
  name: string;
  state: MonitorEvaluationResultState;
  checkAt?: string | null;
  evaluatedAt?: string | null;
  completedAt?: string | null;
  lastSuccessAt?: string | null;
  freshUntil?: string | null;
  freshness: MonitorEvaluationResultFreshness;
  limitations?: MonitorEvaluationResultLimitationsItem[];
  groups: MonitorEvaluationGroup[];
  nextGroupCursor?: string | null;
  coverage: MonitorEvaluationCoverage;
}

export interface MonitorEvaluationQueryResult {
  monitors: MonitorEvaluationResult[];
  nextCursor?: string | null;
  readAt: string;
  coverage: MonitorEvaluationCoverage;
}

export type MonitorFiringListItemEvaluationDetails = { [key: string]: unknown };

/**
 * Per-group alerting (M5.5) — the dimension values for this firing instance, e.g. {'gen_ai.tool.name': 'web_search'}. Empty `{}` for monitors without grouping.
 */
export type MonitorFiringListItemGroupDimensions = { [key: string]: string };

/**
 * The monitor's severity now (firings store none).
 */
export type MonitorFiringListItemSeverity =
  | (typeof MonitorFiringListItemSeverity)[keyof typeof MonitorFiringListItemSeverity]
  | null;

export const MonitorFiringListItemSeverity = {
  info: 'info',
  warning: 'warning',
  critical: 'critical',
} as const;

export type MonitorFiringListItemState =
  (typeof MonitorFiringListItemState)[keyof typeof MonitorFiringListItemState];

export const MonitorFiringListItemState = {
  inactive: 'inactive',
  pending: 'pending',
  firing: 'firing',
  resolved: 'resolved',
  no_data: 'no_data',
  evaluation_error: 'evaluation_error',
  stale_pending: 'stale_pending',
  recovering: 'recovering',
  expired: 'expired',
  unhealthy: 'unhealthy',
} as const;

export interface MonitorFiringListItem {
  id: string;
  monitorId: string;
  state: MonitorFiringListItemState;
  startedAt: string;
  endedAt?: string | null;
  queryValue?: number | null;
  evaluationDetails?: MonitorFiringListItemEvaluationDetails;
  /** Per-group alerting (M5.5) — the dimension values for this firing instance, e.g. {'gen_ai.tool.name': 'web_search'}. Empty `{}` for monitors without grouping. */
  groupDimensions?: MonitorFiringListItemGroupDimensions;
  fingerprint: string;
  /** Set while this open firing waits out the monitor's `recoveryForSeconds`: when its first clear evaluation ran. Null otherwise, including once the firing is closed. */
  recoveringSince?: string | null;
  /** Seconds of the recovery hold already spent clear (paused time excluded). The firing resolves at the first clear evaluation where this reaches the monitor's `recoveryForSeconds`. Null when the firing is not recovering. */
  recoveryClearSeconds?: number | null;
  /** Grouped monitors: the first evaluation this group had no data. Cleared when it reports again; an `expired` firing keeps it. Null otherwise. */
  missingSince?: string | null;
  monitorName: string;
  /** The monitor was deleted; its closed firings are kept 180 days after they end. */
  monitorDeleted?: boolean;
  /** The monitor's severity now (firings store none). */
  severity?: MonitorFiringListItemSeverity;
  /** The synthetic monitor whose alert rule the monitor is, when it is one. */
  syntheticMonitorId?: string | null;
}

/**
 * While unhealthy, whose fix it is: 'author' when the monitor must be edited (it used its whole time budget, or returned too many groups; its creator is told when Struct can reach them, else Struct's on-call); 'struct' for anything else, which Struct's on-call fixes. Null while healthy.
 */
export type MonitorHealthFixer =
  | (typeof MonitorHealthFixer)[keyof typeof MonitorHealthFixer]
  | null;

export const MonitorHealthFixer = {
  struct: 'struct',
  author: 'author',
} as const;

/**
 * 'unhealthy' after 3 failed checks in a row (a check retried after a transient ClickHouse error counts once); the next successful check makes it 'healthy'. An unhealthy monitor can't alert until it is fixed.
 */
export type MonitorHealthState = (typeof MonitorHealthState)[keyof typeof MonitorHealthState];

export const MonitorHealthState = {
  healthy: 'healthy',
  unhealthy: 'unhealthy',
} as const;

/**
 * Whether a monitor's checks run.
 */
export interface MonitorHealth {
  /** 'unhealthy' after 3 failed checks in a row (a check retried after a transient ClickHouse error counts once); the next successful check makes it 'healthy'. An unhealthy monitor can't alert until it is fixed. */
  state?: MonitorHealthState;
  /** Failed checks since the last successful one. */
  failedChecksInARow?: number;
  /** When the monitor became unhealthy. */
  unhealthySince?: string | null;
  /** The latest failed check's error; null once a check succeeds. */
  lastError?: string | null;
  /** While unhealthy, whose fix it is: 'author' when the monitor must be edited (it used its whole time budget, or returned too many groups; its creator is told when Struct can reach them, else Struct's on-call); 'struct' for anything else, which Struct's on-call fixes. Null while healthy. */
  fixer?: MonitorHealthFixer;
  /** For an author-fixable error, what to change; else null. */
  fix?: string | null;
}

export interface MonitorListResponse {
  monitors: (Omit<Monitor, 'health'> & { health?: MonitorHealth | null })[];
}

/**
 * pending: the lookup didn't answer within 2 seconds, or at once for a read marked as a dashboard's, and is still running, so the next query likely has its answer; busy: there was no capacity to look it up, and the next query asks again; timeout, memory, bytes_read: the lookup hit a ClickHouse limit; error: another failure. A failed lookup is asked again after 5 minutes.
 */
export type UncheckedNameReason = (typeof UncheckedNameReason)[keyof typeof UncheckedNameReason];

export const UncheckedNameReason = {
  pending: 'pending',
  busy: 'busy',
  timeout: 'timeout',
  memory: 'memory',
  bytes_read: 'bytes_read',
  error: 'error',
} as const;

export type UncheckedNameSignal = (typeof UncheckedNameSignal)[keyof typeof UncheckedNameSignal];

export const UncheckedNameSignal = {
  traces: 'traces',
  logs: 'logs',
  metrics: 'metrics',
} as const;

export interface UncheckedName {
  signal: UncheckedNameSignal;
  /** The field or metric name as the document writes it. */
  name: string;
  /** pending: the lookup didn't answer within 2 seconds, or at once for a read marked as a dashboard's, and is still running, so the next query likely has its answer; busy: there was no capacity to look it up, and the next query asks again; timeout, memory, bytes_read: the lookup hit a ClickHouse limit; error: another failure. A failed lookup is asked again after 5 minutes. */
  reason: UncheckedNameReason;
}

export interface NamesUnchecked {
  names: UncheckedName[];
  /** What to do before trusting an empty result. */
  hint: string;
}

/**
 * Known delivery state, or null without evidence.
 */
export type ObservationListRowStatus =
  | (typeof ObservationListRowStatus)[keyof typeof ObservationListRowStatus]
  | null;

export const ObservationListRowStatus = {
  delivering: 'delivering',
  unhealthy: 'unhealthy',
  no_data_yet: 'no_data_yet',
  artifact_pending: 'artifact_pending',
  stopped: 'stopped',
} as const;

export interface RestoreDashboardVersionRequest {
  /**
   * The latest version the restore replaces
   * @minimum 1
   */
  expectedVersion: number;
  idempotencyKey?: string | null;
}

export interface SetDashboardHomeRequest {
  /** A team dashboard's id or slug; null clears the choice, so Struct picks the home again */
  dashboardId: string | null;
}

/**
 * Struct's one role map for setup actions, from least to most access.
 *
 * - ``member``: any workspace member. Reading, automations, skills and
 *   changing a single monitor (mute, route, retire).
 * - ``configure``: admins always; members too unless the workspace turns on
 *   "Restrict connections to admins". Connections, triage, Auto Monitors
 *   settings, deployment and Struct monitors, deploy signal.
 * - ``admin``: org admins (and Struct super admins). Keys, billing, the
 *   connection access policy and Fix agent configuration.
 */
export type SetupPermission = (typeof SetupPermission)[keyof typeof SetupPermission];

export const SetupPermission = {
  member: 'member',
  configure: 'configure',
  admin: 'admin',
} as const;

export type SloAlertKind = (typeof SloAlertKind)[keyof typeof SloAlertKind];

export const SloAlertKind = {
  fast: 'fast',
  slow: 'slow',
} as const;

export type SloAlertSeverity = (typeof SloAlertSeverity)[keyof typeof SloAlertSeverity];

export const SloAlertSeverity = {
  info: 'info',
  warning: 'warning',
  critical: 'critical',
} as const;

/**
 * One of the SLO's two burn alerts: a monitor the SLO owns.
 */
export interface SloAlert {
  kind: SloAlertKind;
  /** Null while the monitor is missing; the next change of the SLO makes it again. */
  monitorId: string | null;
  name?: string | null;
  severity: SloAlertSeverity;
  /** It fires when both windows burn faster than this: 14.4 (fast) or 6 (slow). */
  burnRate: number;
  /** The share of the budget that rate uses in its long window: 2 or 5 for a 30-day window, scaled for 7 and 90 days. */
  budgetPercent: number;
  longWindowSeconds: number;
  shortWindowSeconds: number;
  cadenceSeconds: number;
  enabled?: boolean;
  /** The monitor's current state, as a monitor reads it. */
  state?: string | null;
  silencedUntil?: string | null;
}

export type SloIndicator = (typeof SloIndicator)[keyof typeof SloIndicator];

export const SloIndicator = {
  availability: 'availability',
  latency: 'latency',
} as const;

export type SloNoDataBehavior = (typeof SloNoDataBehavior)[keyof typeof SloNoDataBehavior] | null;

export const SloNoDataBehavior = {
  ignore: 'ignore',
  resolve: 'resolve',
  alert: 'alert',
} as const;

export interface Slo {
  id: string;
  name: string;
  service: string;
  filter?: string | null;
  indicator: SloIndicator;
  latencyThresholdMs?: number | null;
  targetPercent: number;
  windowDays: number;
  enabled: boolean;
  /** Where both alerts send (read from them). */
  notificationGroupIds?: string[];
  noDataBehavior?: SloNoDataBehavior;
  noDataThresholdSeconds?: number | null;
  /** The fast burn alert, then the slow one. */
  alerts: SloAlert[];
  createdBy?: string | null;
  createdAt?: string | null;
  updatedAt?: string | null;
}

/**
 * The SLO over its rolling window, ending ``asOf``. Numbers are null when they can't be known:
 * nothing counted, or the read failed (``error`` says why).
 */
export interface SloBudget {
  asOf: string;
  /** Where the window starts: `asOf` minus the window's days; a 90-day window starts at its first whole hour. */
  windowStart: string;
  /** Requests counted over the window. */
  total?: number | null;
  /** Of those, the ones that were not good. */
  bad?: number | null;
  /** The error budget: how many may fail, (1 - target) x total. */
  allowedBad?: number | null;
  attainedPercent?: number | null;
  /** 100 x (1 - bad / allowedBad). Below 0 when the budget is spent: -20 is 20% over. */
  budgetLeftPercent?: number | null;
  /** How fast the last hour used the budget: 1 uses it all in the window. */
  burn1h?: number | null;
  /** How fast the last 6 hours used it. */
  burn6h?: number | null;
  /** At the last hour's burn, in how many seconds the budget left runs out; null when the burn is 1 or less or no budget is left. It takes the requests to keep coming at the window's average rate and leaves out the budget that comes back as old requests leave the rolling window: a pace, not a forecast. */
  exhaustedInSeconds?: number | null;
  error?: string | null;
}

export type SloCreateFastBurnSeverity =
  (typeof SloCreateFastBurnSeverity)[keyof typeof SloCreateFastBurnSeverity];

export const SloCreateFastBurnSeverity = {
  info: 'info',
  warning: 'warning',
  critical: 'critical',
} as const;

/**
 * availability: a request is good when it did not fail. latency: good when it took at most latencyThresholdMs.
 */
export type SloCreateIndicator = (typeof SloCreateIndicator)[keyof typeof SloCreateIndicator];

export const SloCreateIndicator = {
  availability: 'availability',
  latency: 'latency',
} as const;

/**
 * What both alerts do when no request has been counted for noDataThresholdSeconds.
 */
export type SloCreateNoDataBehavior =
  (typeof SloCreateNoDataBehavior)[keyof typeof SloCreateNoDataBehavior];

export const SloCreateNoDataBehavior = {
  ignore: 'ignore',
  resolve: 'resolve',
  alert: 'alert',
} as const;

export type SloCreateSlowBurnSeverity =
  (typeof SloCreateSlowBurnSeverity)[keyof typeof SloCreateSlowBurnSeverity];

export const SloCreateSlowBurnSeverity = {
  info: 'info',
  warning: 'warning',
  critical: 'critical',
} as const;

export type SloCreateWindowDays = (typeof SloCreateWindowDays)[keyof typeof SloCreateWindowDays];

export const SloCreateWindowDays = {
  NUMBER_7: 7,
  NUMBER_30: 30,
  NUMBER_90: 90,
} as const;

export interface SloCreate {
  /**
   * The service.name whose server spans it counts.
   * @minLength 1
   * @maxLength 255
   */
  service: string;
  /** Narrows what it counts, in the condition filter language, on fields the span rollups keep (http.route, http.request.method, http.response.status_code, span.name, resource.deployment.environment, gen_ai.*): http.route = '/v1/login'. Empty counts every request. */
  filter?: string | null;
  /** availability: a request is good when it did not fail. latency: good when it took at most latencyThresholdMs. */
  indicator?: SloCreateIndicator;
  latencyThresholdMs?: number | null;
  /** The share of good requests it aims for, in percent, below 100 (99.9). */
  targetPercent: number;
  /**
   * @minLength 1
   * @maxLength 100
   */
  name: string;
  windowDays?: SloCreateWindowDays;
  fastBurnSeverity?: SloCreateFastBurnSeverity;
  slowBurnSeverity?: SloCreateSlowBurnSeverity;
  /** What both alerts do when no request has been counted for noDataThresholdSeconds. */
  noDataBehavior?: SloCreateNoDataBehavior;
  /**
   * @minimum 60
   * @maximum 86400
   */
  noDataThresholdSeconds?: number;
  /**
   * @minItems 1
   * @maxItems 10
   */
  notificationGroupIds: string[];
  enabled?: boolean;
}

export interface SloBudgetPoint {
  /** The end of the step. */
  at: string;
  /** Budget left of the window's budget after every request counted up to ``at``. */
  budgetLeftPercent: number | null;
}

export interface SloBurnPoint {
  at: string;
  burn1h?: number | null;
  burn6h?: number | null;
}

export type SloDetailIndicator = (typeof SloDetailIndicator)[keyof typeof SloDetailIndicator];

export const SloDetailIndicator = {
  availability: 'availability',
  latency: 'latency',
} as const;

export type SloDetailNoDataBehavior =
  | (typeof SloDetailNoDataBehavior)[keyof typeof SloDetailNoDataBehavior]
  | null;

export const SloDetailNoDataBehavior = {
  ignore: 'ignore',
  resolve: 'resolve',
  alert: 'alert',
} as const;

export interface SloUsedBy {
  /** The http.route; empty for requests without one. */
  route: string;
  bad: number;
  /** Its share of the window's budget, in percent. */
  budgetPercent: number | null;
}

export interface SloDetail {
  id: string;
  name: string;
  service: string;
  filter?: string | null;
  indicator: SloDetailIndicator;
  latencyThresholdMs?: number | null;
  targetPercent: number;
  windowDays: number;
  enabled: boolean;
  /** Where both alerts send (read from them). */
  notificationGroupIds?: string[];
  noDataBehavior?: SloDetailNoDataBehavior;
  noDataThresholdSeconds?: number | null;
  /** The fast burn alert, then the slow one. */
  alerts: SloAlert[];
  createdBy?: string | null;
  createdAt?: string | null;
  updatedAt?: string | null;
  budget: SloBudget;
  /** When the window's first step with a request counted starts (at the earliest the window's start); null when none. */
  firstCountedAt?: string | null;
  /** The window in steps of 2 hours (7 days), 8 hours (30) or 1 day (90), oldest first: 84 or 90 steps, and one more when the window's ends fall inside a step. */
  budgetSeries: SloBudgetPoint[];
  /** The last 6 hours every 5 minutes: the 1 h and 6 h burn. */
  burnSeries: SloBurnPoint[];
  /** The five routes with the most bad requests over the window. */
  usedBy: SloUsedBy[];
  /** Both alerts' firings of the last 30 days, newest first. */
  firings: MonitorFiringListItem[];
}

export type SloSummaryIndicator = (typeof SloSummaryIndicator)[keyof typeof SloSummaryIndicator];

export const SloSummaryIndicator = {
  availability: 'availability',
  latency: 'latency',
} as const;

export type SloSummaryNoDataBehavior =
  | (typeof SloSummaryNoDataBehavior)[keyof typeof SloSummaryNoDataBehavior]
  | null;

export const SloSummaryNoDataBehavior = {
  ignore: 'ignore',
  resolve: 'resolve',
  alert: 'alert',
} as const;

export interface SloSummary {
  id: string;
  name: string;
  service: string;
  filter?: string | null;
  indicator: SloSummaryIndicator;
  latencyThresholdMs?: number | null;
  targetPercent: number;
  windowDays: number;
  enabled: boolean;
  /** Where both alerts send (read from them). */
  notificationGroupIds?: string[];
  noDataBehavior?: SloSummaryNoDataBehavior;
  noDataThresholdSeconds?: number | null;
  /** The fast burn alert, then the slow one. */
  alerts: SloAlert[];
  createdBy?: string | null;
  createdAt?: string | null;
  updatedAt?: string | null;
  budget: SloBudget;
}

export interface SloList {
  slos: SloSummary[];
}

export interface SloPanelItem {
  slo: SloSummary;
  budgetSeries: SloBudgetPoint[];
}

/**
 * What a dashboard's SLO panel shows: one SLO, or every SLO of a service. Empty when it is gone or there are none.
 */
export interface SloPanel {
  slos: SloPanelItem[];
}

export interface SloPreviewFiring {
  /** The check that would have fired first. */
  startedAt: string;
  /** The check that would have recovered; null when it would still be firing. */
  endedAt?: string | null;
  peakBurn: number;
}

/**
 * Both alerts run over the last 7 days of what a draft counts, each as often as its monitor checks: every 5
 * minutes, or every whole hour for a latency SLO's slow alert. ``points`` are 2-hour points of 5-minute burns.
 *
 * The checks are on the cadence's grid, and the one at ``t`` counts ``[t - window, t)``: what a monitor's check
 * counts at ``t`` minus 1 ns, since a monitor's windows end at its check, included. A saved monitor checks at its
 * own phase of its cadence, so its checks fall between these.
 */
export interface SloPreview {
  since: string;
  until: string;
  total?: number | null;
  bad?: number | null;
  attainedPercent?: number | null;
  /** 84 points of 2 hours: the highest 1 h and 6 h burn in each. */
  points?: SloBurnPoint[];
  fastFirings?: SloPreviewFiring[];
  slowFirings?: SloPreviewFiring[];
  error?: string | null;
}

/**
 * availability: a request is good when it did not fail. latency: good when it took at most latencyThresholdMs.
 */
export type SloPreviewRequestIndicator =
  (typeof SloPreviewRequestIndicator)[keyof typeof SloPreviewRequestIndicator];

export const SloPreviewRequestIndicator = {
  availability: 'availability',
  latency: 'latency',
} as const;

export interface SloPreviewRequest {
  /**
   * The service.name whose server spans it counts.
   * @minLength 1
   * @maxLength 255
   */
  service: string;
  /** Narrows what it counts, in the condition filter language, on fields the span rollups keep (http.route, http.request.method, http.response.status_code, span.name, resource.deployment.environment, gen_ai.*): http.route = '/v1/login'. Empty counts every request. */
  filter?: string | null;
  /** availability: a request is good when it did not fail. latency: good when it took at most latencyThresholdMs. */
  indicator?: SloPreviewRequestIndicator;
  latencyThresholdMs?: number | null;
  /** The share of good requests it aims for, in percent, below 100 (99.9). */
  targetPercent: number;
}

export type SloUpdateFastBurnSeverity =
  | (typeof SloUpdateFastBurnSeverity)[keyof typeof SloUpdateFastBurnSeverity]
  | null;

export const SloUpdateFastBurnSeverity = {
  info: 'info',
  warning: 'warning',
  critical: 'critical',
} as const;

export type SloUpdateIndicator =
  | (typeof SloUpdateIndicator)[keyof typeof SloUpdateIndicator]
  | null;

export const SloUpdateIndicator = {
  availability: 'availability',
  latency: 'latency',
} as const;

export type SloUpdateNoDataBehavior =
  | (typeof SloUpdateNoDataBehavior)[keyof typeof SloUpdateNoDataBehavior]
  | null;

export const SloUpdateNoDataBehavior = {
  ignore: 'ignore',
  resolve: 'resolve',
  alert: 'alert',
} as const;

export type SloUpdateSlowBurnSeverity =
  | (typeof SloUpdateSlowBurnSeverity)[keyof typeof SloUpdateSlowBurnSeverity]
  | null;

export const SloUpdateSlowBurnSeverity = {
  info: 'info',
  warning: 'warning',
  critical: 'critical',
} as const;

export type SloUpdateWindowDays =
  | (typeof SloUpdateWindowDays)[keyof typeof SloUpdateWindowDays]
  | null;

export const SloUpdateWindowDays = {
  NUMBER_7: 7,
  NUMBER_30: 30,
  NUMBER_90: 90,
} as const;

/**
 * What to change; a field left out is kept. ``enabled`` turns the SLO and both alerts off or on.
 */
export interface SloUpdate {
  name?: string | null;
  service?: string | null;
  filter?: string | null;
  indicator?: SloUpdateIndicator;
  latencyThresholdMs?: number | null;
  targetPercent?: number | null;
  windowDays?: SloUpdateWindowDays;
  fastBurnSeverity?: SloUpdateFastBurnSeverity;
  slowBurnSeverity?: SloUpdateSlowBurnSeverity;
  noDataBehavior?: SloUpdateNoDataBehavior;
  noDataThresholdSeconds?: number | null;
  notificationGroupIds?: string[] | null;
  enabled?: boolean | null;
}

/**
 * free or paid (Autumn's answer about the Observability plan: Team or a contract is paid; Observability Free, or no Observability plan, as on an agent trial, is free); exempt (the workspace is billing-exempt); billing_disabled (billing is off in this environment); unclaimed (an agent-created workspace nobody has claimed); unknown (Autumn could not be asked).
 */
export type TelemetryAllowancePlanKind =
  (typeof TelemetryAllowancePlanKind)[keyof typeof TelemetryAllowancePlanKind];

export const TelemetryAllowancePlanKind = {
  free: 'free',
  paid: 'paid',
  exempt: 'exempt',
  billing_disabled: 'billing_disabled',
  unclaimed: 'unclaimed',
  unknown: 'unknown',
} as const;

/**
 * One metric's labels over a run's window and filter, for Explore's breakdowns, and with ``valuesOf``
 * one label's values, for a dashboard variable's picker.
 */
export interface TelemetryMetricLabelsRequest {
  /**
   * The metric's name.
   * @minLength 1
   * @maxLength 512
   */
  metric: string;
  /** The query's filter; no filter reads every series of the metric. */
  filter?: string | null;
  /** The window's start (inclusive), with a time zone. */
  start: string;
  /** The window's end (exclusive), after start. */
  end: string;
  /** A label, named as a query names it (a key, resource.<key> or service.name), whose most common values to return as `values`. Omit it to read no values. */
  valuesOf?: string | null;
}

/**
 * A part of a discovery read that stopped at a ClickHouse limit and was left out.
 */
export interface TelemetryDiscoveryPart {
  signal: string;
  part: string;
  /** timeout, memory or bytes_read */
  reason: string;
}

/**
 * The answer is partial: these parts were left out.
 */
export interface TelemetryDiscoveryNotice {
  partial: boolean;
  failedParts: TelemetryDiscoveryPart[];
}

/**
 * One label of the metric in the window.
 */
export interface TelemetryMetricLabel {
  /** The label as a query names it: a key, resource.<key> or service.name. */
  name: string;
  /** Its distinct values in the window's rolled-up hours; null when only the raw read of the window's other points found it, which returns keys only, or when the rolled-up hours hold one value and that raw read found it too, so the rest may hold another. */
  distinctValues: number | null;
}

/**
 * The whole hours answered by the rollup; any raw sample is limited to the window's last hour.
 */
export interface TelemetryRolledUpHours {
  start: string;
  end: string;
}

/**
 * The metric's labels in the window, or why the metric couldn't be confirmed.
 */
export interface TelemetryMetricLabelsResponse {
  metric?: string | null;
  /** By name. */
  labels?: TelemetryMetricLabel[];
  /** With valuesOf: that label's values in the window's rolled-up hours (`rolledUp`), most points first, at most 10, as stored; empty when no series there carries it. Null without valuesOf, when no rolled-up hour of the window holds the metric (the window has none, or the metric's points are all newer than the rollup's refresh), and when the values read stopped at a limit (`discoveryNotice` names `rollup.values`): no read listed them. */
  values?: string[] | null;
  rolledUp?: TelemetryRolledUpHours | null;
  /** Present when a part hit a ClickHouse limit: the labels may be incomplete. */
  discoveryNotice?: TelemetryDiscoveryNotice | null;
  /** No read confirmed the metric or its type. */
  error?: string | null;
  didYouMean?: string[] | null;
}

/**
 * `rows`: by default a traces or logs statement reached 10,000,000 rows read (a metrics statement has no row limit). `time`: a statement ran 10 seconds, or the whole read 15 seconds by default. The response message names the effective limit when the expanded profile is selected.
 */
export type TelemetryQueryBudgetStopLimit =
  (typeof TelemetryQueryBudgetStopLimit)[keyof typeof TelemetryQueryBudgetStopLimit];

export const TelemetryQueryBudgetStopLimit = {
  rows: 'rows',
  time: 'time',
} as const;

/**
 * A dashboard read stopped at the dashboard read budget: which limit stopped it.
 *
 * Only a read marked with ``dashboard`` runs under the budget; every other read keeps the general limits.
 */
export interface TelemetryQueryBudgetStop {
  /** Always this code; `limit` says which limit stopped the read. */
  code?: 'telemetry_query_over_budget';
  /** `rows`: by default a traces or logs statement reached 10,000,000 rows read (a metrics statement has no row limit). `time`: a statement ran 10 seconds, or the whole read 15 seconds by default. The response message names the effective limit when the expanded profile is selected. */
  limit: TelemetryQueryBudgetStopLimit;
  /** Which limit stopped the read, and to narrow the time range or the filter. */
  message: string;
}

/**
 * The dashboard viewer's mark on a read: the dashboard, and the panel, it is for.
 *
 * Checked for shape only, never against stored dashboards: the mark only makes a read cheaper.
 */
export interface TelemetryQueryDashboard {
  /**
   * The dashboard's id, as the dashboards API returns it.
   * @minLength 1
   * @maxLength 200
   * @pattern ^[^\x00]+$
   */
  id: string;
  /** The key of the panel whose card reads, in the dashboard's panels; omitted for a variable picker's read. */
  panel?: string | null;
}

/**
 * A Struct query document (kind "query"): queries, a range and a result shape.
 */
export type TelemetryQueryRequestDocument = { [key: string]: unknown };

export interface TelemetryQueryVariable {
  /** @pattern ^[A-Za-z][A-Za-z0-9_]{0,31}$ */
  name: string;
  /**
   * @minLength 1
   * @maxLength 160
   */
  field: string;
  multi?: boolean;
  /** A single selection, a nonempty list for multi-select, or the string 'all' to omit the predicate. */
  value: string | boolean | number | (string | boolean | number)[];
}

export interface TelemetryQueryRequest {
  /** A Struct query document (kind "query"): queries, a range and a result shape. */
  document: TelemetryQueryRequestDocument;
  /**
   * Opt in to binding dashboard variables in query filters. Omit to use the document unchanged.
   * @maxItems 20
   */
  variables?: TelemetryQueryVariable[];
  /** Set by the dashboard viewer on its reads; omit it otherwise. A marked read doesn't wait for name checks (a name not answered yet is listed in namesUnchecked as pending) and runs no row estimate: each estimatedRows in its plan is null, and the plan adds readRows, the rows ClickHouse reported reading (null when it reported none), and on each entry that read a rollup rollupsFrom, the time from which the rollups it read hold that query's data. Under the default dashboard read budget each statement stops at 10 seconds, a traces or logs statement also at 10,000,000 rows read (a metrics statement has no row limit), and the whole read at 15 seconds. The expanded profile raises these limits. The response message names the effective limit. A read stopped there answers with error and budgetStop. A time series it reads has at most 1,500 buckets per series: past that it is read at the finest wider step that fits, and answers with stepWidened. */
  dashboard?: TelemetryQueryDashboard | null;
}

/**
 * The recorded deployment a query's range was anchored to.
 */
export interface TelemetryQueryRangeDeployment {
  id: string;
  /** owner/name */
  repository: string;
  environment: string;
  sha: string;
  /** success, failure or error */
  status: string;
  /** ISO 8601, UTC */
  deployedAt: string;
}

/**
 * What a range anchored to a deployment resolved to: the absolute window read, to cite.
 */
export interface TelemetryQueryRange {
  /** The window's start, ISO 8601 UTC, included. */
  start: string;
  /** The window's end, ISO 8601 UTC, excluded. */
  end: string;
  deployment: TelemetryQueryRangeDeployment;
  /** The evaluation time ended the range: the deployment or its `after` reached past it. */
  clamped: boolean;
  /** Why the range was clamped. */
  note?: string | null;
}

/**
 * The document passed to the query tool after variable binding, with an 'all' selection's predicates removed. It equals the request's document when the request had no variables; its presence does not imply the query ran.
 */
export type TelemetryQueryResponseBoundDocument = { [key: string]: unknown } | null;

export type TelemetryQueryResponseParsedFilters = { [key: string]: unknown } | null;

/**
 * Where each query read from.
 */
export type TelemetryQueryResponsePlan = { [key: string]: unknown } | null;

/**
 * The typed result: its shape follows the document's result.
 */
export type TelemetryQueryResponseResult = { [key: string]: unknown } | null;

export interface TelemetryQueryResponse {
  /** False when the document is invalid; errors says how to fix it. */
  ok: boolean;
  errors?: string[];
  parsedFilters?: TelemetryQueryResponseParsedFilters;
  evalTime?: string | null;
  /** Set when the document's range is anchored to a deployment: the deployment and the window read. */
  range?: TelemetryQueryRange | null;
  /** The typed result: its shape follows the document's result. */
  result?: TelemetryQueryResponseResult;
  /** Where each query read from. */
  plan?: TelemetryQueryResponsePlan;
  /** The document is valid but the query could not run. */
  error?: string | null;
  /** Set only for a read marked with `dashboard` that the dashboard read budget stopped: which limit stopped it. `error` then carries the same message. */
  budgetStop?: TelemetryQueryBudgetStop | null;
  /** Set only for a read marked with `dashboard` whose time series would have more than 1,500 buckets per series at its document's step: the step it was read at instead. */
  stepWidened?: TelemetryQueryStepWidened | null;
  /** The document passed to the query tool after variable binding, with an 'all' selection's predicates removed. It equals the request's document when the request had no variables; its presence does not imply the query ran. */
  boundDocument?: TelemetryQueryResponseBoundDocument;
  /** Names the document uses that couldn't be checked against the telemetry in time; the query ran anyway. A misspelled one would read as no data. */
  namesUnchecked?: NamesUnchecked | null;
}

/**
 * ok; near from 80% of the included amount; over from 100%, evaluated against `usedBytes` in the allowance window. Always ok without an included amount.
 */
export type TelemetryAllowanceLevel =
  (typeof TelemetryAllowanceLevel)[keyof typeof TelemetryAllowanceLevel];

export const TelemetryAllowanceLevel = {
  ok: 'ok',
  near: 'near',
  over: 'over',
} as const;

/**
 * Current usage against what the plan includes, for a warning.
 *
 * Covers the workspace's current monthly billing period for REST `?period=0..24` and all MCP
 * reads, and the current UTC calendar month for legacy REST requests omitting `period` (while
 * always populating billing metadata in `anchorAt` and `resetsAt`).
 */
export interface TelemetryAllowance {
  /** Floored UTC hour start of the allowance window (current billing period for REST `period=0..24` and MCP; current UTC calendar month for legacy REST requests omitting `period`). */
  monthStart: string;
  /** Floored UTC hour end of the allowance window (exclusive; current billing period for REST `period=0..24` and MCP; current UTC calendar month for legacy REST requests omitting `period`). */
  monthEnd: string;
  /** The workspace's exact UTC billing anchor timestamp (from Autumn, or UTC 1st fallback). */
  anchorAt?: string | null;
  /** The exact UTC timestamp when the workspace's current billing period resets. */
  resetsAt?: string | null;
  /** free or paid (Autumn's answer about the Observability plan: Team or a contract is paid; Observability Free, or no Observability plan, as on an agent trial, is free); exempt (the workspace is billing-exempt); billing_disabled (billing is off in this environment); unclaimed (an agent-created workspace nobody has claimed); unknown (Autumn could not be asked). */
  planKind: TelemetryAllowancePlanKind;
  /** Metered bytes the plan includes in the allowance window. Only the free plan has an amount; null for every other kind: none is defined. */
  includedBytes: number | null;
  /** Metered bytes sent in the allowance window (current billing period for REST `period=0..24` and MCP; current UTC calendar month for legacy REST requests omitting `period`), whatever period is queried. */
  usedBytes: number;
  /** ok; near from 80% of the included amount; over from 100%, evaluated against `usedBytes` in the allowance window. Always ok without an included amount. */
  level: TelemetryAllowanceLevel;
}

/**
 * Why: free_allowance (the free plan's monthly amount is used) or workspace_cap (the monthly cap the workspace set for itself is reached); null when not blocked.
 */
export type TelemetryIngestBlockReason =
  | (typeof TelemetryIngestBlockReason)[keyof typeof TelemetryIngestBlockReason]
  | null;

export const TelemetryIngestBlockReason = {
  free_allowance: 'free_allowance',
  workspace_cap: 'workspace_cap',
} as const;

/**
 * Whether Struct has recorded a block on the workspace's telemetry (the usage cap writes it).
 */
export interface TelemetryIngestBlock {
  blocked: boolean;
  /** When the block ends; null when not blocked. */
  blockedUntil: string | null;
  /** Why: free_allowance (the free plan's monthly amount is used) or workspace_cap (the monthly cap the workspace set for itself is reached); null when not blocked. */
  reason: TelemetryIngestBlockReason;
}

/**
 * free (the Free plan, or no Observability plan yet, which Struct treats as Free); team (the Team plan); contract (an Observability plan Struct arranged with the workspace, shown as Enterprise).
 */
export type TelemetryPlanTier = (typeof TelemetryPlanTier)[keyof typeof TelemetryPlanTier];

export const TelemetryPlanTier = {
  free: 'free',
  team: 'team',
  contract: 'contract',
} as const;

/**
 * The workspace's Observability plan for the current billing period, as it is billed.
 */
export interface TelemetryPlan {
  /** free (the Free plan, or no Observability plan yet, which Struct treats as Free); team (the Team plan); contract (an Observability plan Struct arranged with the workspace, shown as Enterprise). */
  tier: TelemetryPlanTier;
  /** What people call it: Free, Team or Enterprise. */
  name: string;
  /** Metered bytes the plan includes this month. Null for a contract without a set amount. */
  includedBytes: number | null;
  /** Metered bytes counted against the plan this month. Read from the billing provider when `countedByBilling`, so it matches the invoice: it can trail the usage store by about an hour, starts from zero in the month a workspace moves from Free to Team, and stops at the workspace's own cap. */
  usedBytes: number;
  /** True when the billing provider counts this plan's telemetry. False when it holds no balance yet, or an unlimited one it does not count (a contract without a set amount). Then the used amount is the usage store's count for this month; the included amount is the Free allowance Struct enforces on Free and null on Team or a contract; and Team's overage and estimated usage charge are 0. */
  countedByBilling: boolean;
  /** When the billing provider starts counting again (the next calendar month in UTC); null when it did not say. */
  resetsAt: string | null;
  /** The plan's price a month in US cents: 0 for Free, 4000 for Team (prorated in the month of an upgrade); null for a contract. */
  monthlyPriceCents: number | null;
  /** Team only: 40, the price of each GB (1,000 MB) past the included amount; null otherwise. */
  overageCentsPerGb: number | null;
  /** Team only: whole GB past the included amount so far this month, rounded up as billed; null otherwise. */
  overageGb: number | null;
  /** Team only: `overageGb` times `overageCentsPerGb`, in US cents, so far this month. An estimate: the monthly price, tax and any usage still to be reported are not in it. Null otherwise. */
  estimatedUsageChargeCents: number | null;
}

export interface TelemetryUsageByEncoding {
  /** Request bodies after decompression, as accepted: the billable figure. */
  meteredBytes: number;
  /** Request bodies as received on the wire (compressed when the sender compressed them). */
  wireBytes: number;
  /** Requests Struct accepted and queued. */
  requests: number;
  /** Spans, log records and metric data points, counted only for requests that carried a count (protobuf and compact Observation batches; JSON bodies carry none). */
  records: number;
  /** How many of `requests` carried a record count. */
  requestsWithRecordCount: number;
  /** proto, json or compact. */
  encoding: string;
}

export interface TelemetryUsageBySignal {
  /** Request bodies after decompression, as accepted: the billable figure. */
  meteredBytes: number;
  /** Request bodies as received on the wire (compressed when the sender compressed them). */
  wireBytes: number;
  /** Requests Struct accepted and queued. */
  requests: number;
  /** Spans, log records and metric data points, counted only for requests that carried a count (protobuf and compact Observation batches; JSON bodies carry none). */
  records: number;
  /** How many of `requests` carried a record count. */
  requestsWithRecordCount: number;
  /** traces, logs, metrics or observations. */
  signal: string;
}

/**
 * current_period when period=0; period for an earlier billing period; current_month for legacy requests omitting period or an explicitly requested current UTC calendar month; month for an earlier UTC month; range for start and end.
 */
export type TelemetryUsagePeriodKind =
  (typeof TelemetryUsagePeriodKind)[keyof typeof TelemetryUsagePeriodKind];

export const TelemetryUsagePeriodKind = {
  current_period: 'current_period',
  period: 'period',
  current_month: 'current_month',
  month: 'month',
  range: 'range',
} as const;

/**
 * The hours the figures cover, ``[start, end)`` in UTC, each a whole hour.
 */
export interface TelemetryUsagePeriod {
  /** current_period when period=0; period for an earlier billing period; current_month for legacy requests omitting period or an explicitly requested current UTC calendar month; month for an earlier UTC month; range for start and end. */
  kind: TelemetryUsagePeriodKind;
  start: string;
  /** Exclusive. Hours after now have no usage yet. */
  end: string;
}

export interface TelemetryUsagePoint {
  /** Request bodies after decompression, as accepted: the billable figure. */
  meteredBytes: number;
  /** Request bodies as received on the wire (compressed when the sender compressed them). */
  wireBytes: number;
  /** Requests Struct accepted and queued. */
  requests: number;
  /** Spans, log records and metric data points, counted only for requests that carried a count (protobuf and compact Observation batches; JSON bodies carry none). */
  records: number;
  /** How many of `requests` carried a record count. */
  requestsWithRecordCount: number;
  /** The hour, or the day at 00:00 UTC, this point covers. */
  start: string;
}

export type TelemetryUsageSeriesGranularity =
  (typeof TelemetryUsageSeriesGranularity)[keyof typeof TelemetryUsageSeriesGranularity];

export const TelemetryUsageSeriesGranularity = {
  hour: 'hour',
  day: 'day',
} as const;

/**
 * One point per hour (periods of 48 hours or less) or per UTC day, oldest first, from the
 * period's start to the earlier of its end and now. A bucket with no usage is a zero point.
 */
export interface TelemetryUsageSeries {
  granularity: TelemetryUsageSeriesGranularity;
  points: TelemetryUsagePoint[];
}

export interface TelemetryUsageTotals {
  /** Request bodies after decompression, as accepted: the billable figure. */
  meteredBytes: number;
  /** Request bodies as received on the wire (compressed when the sender compressed them). */
  wireBytes: number;
  /** Requests Struct accepted and queued. */
  requests: number;
  /** Spans, log records and metric data points, counted only for requests that carried a count (protobuf and compact Observation batches; JSON bodies carry none). */
  records: number;
  /** How many of `requests` carried a record count. */
  requestsWithRecordCount: number;
  /** True when some requests carried no record count, so `records` undercounts. */
  recordsPartial: boolean;
}

/**
 * The monthly cap a workspace admin set on the workspace's own telemetry, as Struct holds it.
 */
export interface TelemetryWorkspaceCap {
  /** Metered bytes the workspace allows itself each billing period (falling back to UTC calendar months when no billing anchor exists); null: no cap of its own. Once this billing period's usage reaches it, Struct refuses the workspace's telemetry with 429 until the billing period ends or the cap is raised or removed. */
  capBytes: number | null;
  /** Metered bytes counted against the workspace cap in its active enforcement window (current workspace billing period, falling back to UTC calendar month when no anchor exists). Null when no cap is set and no workspace_cap block is active, or when an uncached Autumn billing-anchor lookup fails transiently (`resolve_bounds_checked` returns `ok=False`). */
  usedBytes?: number | null;
  /** True when the block in force is this cap's (block reason workspace_cap). */
  blocking: boolean;
}

/**
 * One workspace's telemetry usage for a period, with this month's allowance, plan, cap and block.
 */
export interface TelemetryUsage {
  period: TelemetryUsagePeriod;
  totals: TelemetryUsageTotals;
  /** Most metered bytes first. */
  bySignal: TelemetryUsageBySignal[];
  /** Most metered bytes first. */
  byEncoding: TelemetryUsageByEncoding[];
  series: TelemetryUsageSeries;
  allowance: TelemetryAllowance;
  /** This month's Observability plan. Null when no plan applies (billing exempt, billing off, an unclaimed workspace) or the billing provider could not answer (`allowance.planKind` unknown). */
  plan: TelemetryPlan | null;
  cap: TelemetryWorkspaceCap;
  block: TelemetryIngestBlock;
}

export interface UpdateDashboardRequest {
  /** The whole struct.dashboard/v1 document as JSON text */
  document: string;
  /**
   * The latest version this edit replaces
   * @minimum 1
   */
  expectedVersion: number;
  idempotencyKey?: string | null;
  dryRun?: boolean;
}

export type UpdateDashboardVisibilityRequestVisibility =
  (typeof UpdateDashboardVisibilityRequestVisibility)[keyof typeof UpdateDashboardVisibilityRequestVisibility];

export const UpdateDashboardVisibilityRequestVisibility = {
  private: 'private',
  team: 'team',
} as const;

export interface UpdateDashboardVisibilityRequest {
  visibility: UpdateDashboardVisibilityRequestVisibility;
  /** @minimum 1 */
  expectedVersion: number;
  /** The dashboard's updatedAt as last read */
  expectedUpdatedAt: string;
}
