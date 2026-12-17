import type { MonitorSeverity } from '../models';

/** What a check judges a run by: the statuses that pass, the longest it may take, a text. */
export type SyntheticAssertions = {
  statuses?: string[];
  maxDurationMs?: number | null;
  bodyContains?: string | null;
};

/** A synthetic check as `GET /api/synthetic-monitors` reads it: header values are never sent. */
export type SyntheticMonitor = {
  id: string;
  name: string;
  url: string;
  method: string;
  /** Header names, each with a masked value. */
  headers?: Record<string, string>;
  intervalSeconds: number;
  timeoutSeconds: number;
  assertions: SyntheticAssertions;
  locations?: string[];
  enabled: boolean;
  /** The monitor that alerts on its runs; null when it does not alert. */
  alertMonitorId?: string | null;
  severity?: MonitorSeverity | null;
  consecutiveFailures: number;
  nextRunAt?: string | null;
  lastRunAt?: string | null;
  lastSuccessAt?: string | null;
  lastStatusCode?: number | null;
  lastDurationMs?: number | null;
  lastError?: string | null;
  createdAt?: string | null;
  updatedAt?: string | null;
};

export type SyntheticMonitorList = {
  observabilityEnabled: boolean;
  maxMonitors: number;
  monitors: SyntheticMonitor[];
};

/** One run's answer: a test, a run of a stored check, or Run now. None is stored. */
export type SyntheticMonitorRunResult = {
  passed: boolean;
  attempts: number;
  statusCode?: number | null;
  durationSeconds: number;
  errorType?: string | null;
  error?: string | null;
  tlsDaysRemaining?: number | null;
};

export type SyntheticMonitorCreate = {
  name: string;
  url: string;
  method?: 'GET' | 'HEAD';
  headers?: Record<string, string>;
  intervalSeconds?: 60 | 300 | 900 | 3600;
  timeoutSeconds?: number;
  assertions?: SyntheticAssertions;
  enabled?: boolean;
  alert?: boolean;
  notificationGroupIds?: string[];
  severity?: MonitorSeverity;
};

export type SyntheticMonitorUpdate = Partial<SyntheticMonitorCreate>;
