import { createContext, useContext } from 'react';
import type { UseQueryResult } from '@tanstack/react-query';
import type { Monitor } from '../models';
import type { MonitorSource } from '../source';
import type { CheckEvent } from './check-events';
import type { CheckRuns } from './check-runs';
import type {
  SyntheticMonitor,
  SyntheticMonitorCreate,
  SyntheticMonitorList,
  SyntheticMonitorRunResult,
  SyntheticMonitorUpdate,
} from './models';

/** What a failed request said: its status, and the server's typed refusal or 422 entries. */
export type RequestFailure = {
  status?: number;
  /** `detail.code` of a typed refusal. */
  code?: string;
  /** `detail.message` of a typed refusal, or the text of a plain one. */
  message?: string;
  /** The entries of a 422, each with its `loc` and `msg`. */
  issues?: readonly unknown[];
};

/**
 * Where the synthetic checks' pages read and write, given by the app around them: the routes,
 * the reads (each a TanStack Query read), the writes, and what the person may do.
 */
export type SyntheticSource = {
  /** The monitor list, the open firings and the groups, read as the Monitors page reads them. */
  monitors: Pick<MonitorSource, 'useMonitorList' | 'useOpenFirings' | 'useGroups'>;
  /** Every check, refreshed every minute. */
  useChecks: () => UseQueryResult<SyntheticMonitorList>;
  /** One check, read afresh on every open. */
  useCheck: (id: string, enabled: boolean) => UseQueryResult<SyntheticMonitor>;
  /** A check's alert monitor, stale at once; one that is not there is not retried. */
  useRule: (id: string | undefined) => UseQueryResult<Monitor>;
  /** Every check's last 24 hours of runs, refreshed every minute; waits while `enabled` is false. */
  useRuns: (enabled: boolean) => UseQueryResult<CheckRuns>;
  /** Whether the person may change checks. */
  canConfigure: boolean;
  test: (body: SyntheticMonitorCreate) => Promise<SyntheticMonitorRunResult>;
  run: (id: string) => Promise<SyntheticMonitorRunResult>;
  create: (body: SyntheticMonitorCreate) => Promise<unknown>;
  update: (id: string, body: SyntheticMonitorUpdate) => Promise<unknown>;
  remove: (id: string) => Promise<unknown>;
  /** Reads the checks again, with the monitors and firings of the alert monitors named. */
  refresh: (ruleIds: readonly string[]) => Promise<void>;
  hrefs: { list: string; new: string; edit: (id: string) => string };
  /**
   * Whether the form refuses a URL that is not public before asking the server. The server has
   * the last word either way: an installation may allow networks of its own.
   */
  publicUrlsOnly: boolean;
  failure: (error: unknown) => RequestFailure;
  track?: (event: CheckEvent) => void;
  toast: { success: (message: string) => void; error: (message: string) => void };
};

export const SyntheticContext = createContext<SyntheticSource | null>(null);

export function useSynthetics() {
  const source = useContext(SyntheticContext);
  if (!source) throw new Error('Missing SyntheticContext');
  return source;
}

/** A failure's message, or `fallback` when the server gave none. */
export function failureMessage(failure: RequestFailure, fallback: string): string {
  return failure.message?.trim() || fallback;
}
