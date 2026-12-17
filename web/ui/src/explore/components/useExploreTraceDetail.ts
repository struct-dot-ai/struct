import { skipToken, useQuery } from '@tanstack/react-query';
import type { ExploreRead } from '../source';
import { traceDocument, type ExploreDocument } from '../../telemetry/explore-document';
import {
  describeExploreFailure,
  readExploreTrace,
  type ExploreFailure,
  type ExploreTrace,
} from '../../telemetry/explore-results';

export type Refusal = { failure: ExploreFailure; failedAt: number };
/**
 * One opened item's trace read. The document is fixed when the trace first opens, so reselection
 * and retries reuse it. The refusal lives here, not in the query cache, so its delay outlives
 * closing the item; a refused read waits for an explicit retry. `traceSeen` is the last query
 * error already recorded.
 */
export type TraceReads = {
  trace?: ExploreDocument | null;
  traceRefused?: Refusal;
  traceSeen: number;
};

export const oneShot = {
  retry: false,
  gcTime: 0,
  staleTime: Infinity,
  refetchOnWindowFocus: false,
  refetchOnReconnect: false,
} as const;

/**
 * Kept while the trace stays open, so reselecting a span reads nothing. A refused read stays
 * refused on remount or reselection and reads again only from its retry button.
 */
export const kept = {
  ...oneShot,
  gcTime: Infinity,
  enabled: (query: { state: { status: string } }) => query.state.status !== 'error',
} as const;

/**
 * Reads the trace of one opened log or span while `open` holds. Changing `queryKey` or closing
 * aborts the read in flight, and its answer is never shown. While `held` (Explore's page-wide
 * hold) the read doesn't start; it starts once the hold has passed. `observe` wraps the
 * read, to report its outcome.
 */
export function useExploreTraceDetail({
  queryKey,
  open,
  traceId,
  at,
  reads,
  record,
  readWorkspace,
  held = false,
  observe = (_signal, run) => run(),
}: {
  queryKey: readonly unknown[];
  open: boolean;
  traceId: string;
  at: string | null;
  reads: TraceReads;
  record: (next: Partial<TraceReads>) => void;
  readWorkspace: ExploreRead;
  held?: boolean;
  observe?: (signal: AbortSignal, run: () => Promise<ExploreTrace>) => Promise<ExploreTrace>;
}) {
  if (open && traceId && at && reads.trace === undefined) {
    record({ trace: traceDocument(traceId, at, new Date()) });
  }
  const document = reads.trace;
  const trace = useQuery({
    queryKey,
    queryFn:
      open && document && !reads.traceRefused && !held
        ? ({ signal }) => observe(signal, () => readExploreTrace(document, signal, readWorkspace))
        : skipToken,
    ...oneShot,
  });
  if (open && trace.error && trace.errorUpdatedAt > reads.traceSeen) {
    record({
      traceRefused: {
        failure: describeExploreFailure(trace.error),
        failedAt: trace.errorUpdatedAt,
      },
      traceSeen: trace.errorUpdatedAt,
    });
  }
  return trace;
}
