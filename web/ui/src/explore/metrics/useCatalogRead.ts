import { useEffect } from 'react';
import { skipToken, useQuery } from '@tanstack/react-query';
import { oneShot, type Refusal } from '../components/useExploreTraceDetail';
import type { ExploreRead, TelemetryDescribeParams } from '../source';
import { catalogAnswer } from '../../telemetry/explore-metrics';
import { describeExploreFailure } from '../../telemetry/explore-results';

/**
 * Catalog reads stay cached while Explore is open, so reopening a picker or the tab reads
 * nothing; the Metrics tab removes them when Explore closes.
 */
const kept = { ...oneShot, gcTime: Infinity } as const;

/**
 * Each catalog read's refusal, kept by the tab rather than the query cache so its retry delay
 * outlives closing the picker or leaving the tab: a refused read waits for **Try again**. `seen` is
 * the last query error already recorded.
 */
export type CatalogReads = Record<string, { refused?: Refusal; seen: number }>;

export type CatalogReadContext = {
  readWorkspace: ExploreRead;
  instanceId: string;
  catalogReads: CatalogReads;
  recordCatalogRead: (key: string, next: CatalogReads[string]) => void;
  /** The tab is the open one (`ExploreDraft.active`): a hidden tab starts no read. */
  shown: boolean;
  /** Seconds left on the page's hold (`ExploreDraft.retryIn`): no catalog read starts before. */
  holdIn: number;
};

export const CATALOG_FAMILIES = ['explore-metric-catalog', 'explore-metric-detail'] as const;

/**
 * One catalog read (`describe`) while `active` and the tab shows; an HTTP-200 `error` answer fails
 * it. `subject` names the read part by part (a listing's search and page, a detail's metric), so
 * two different reads never share a key. Under the page's hold a due read waits
 * (`waitIn`); a refusal holds the page by itself, through the page's one read (`readWorkspace`).
 */
export function useCatalogRead<T>(
  { readWorkspace, instanceId, catalogReads, recordCatalogRead, shown, holdIn }: CatalogReadContext,
  family: (typeof CATALOG_FAMILIES)[number],
  subject: ReadonlyArray<string | number>,
  active: boolean,
  params: TelemetryDescribeParams,
  select: (response: unknown) => T
) {
  const key = JSON.stringify([family, ...subject]);
  const state = catalogReads[key];
  const read = useQuery({
    queryKey: [family, instanceId, ...subject],
    queryFn:
      active && shown && !state?.refused && holdIn === 0
        ? ({ signal }) =>
            readWorkspace(signal, (options, api) => api.describeTelemetry(params, options)).then(
              catalogAnswer
            )
        : skipToken,
    select,
    ...kept,
  });
  const seen = state?.seen ?? 0;
  useEffect(() => {
    if (read.error && read.errorUpdatedAt > seen) {
      const refused = {
        failure: describeExploreFailure(read.error),
        failedAt: read.errorUpdatedAt,
      };
      recordCatalogRead(key, { refused, seen: read.errorUpdatedAt });
    }
  }, [read.error, read.errorUpdatedAt, seen, key, recordCatalogRead]);
  return {
    read,
    refused: state?.refused,
    retry: () => recordCatalogRead(key, { seen }),
    /** Seconds before this due read starts, while the page is held; 0 when it isn't waiting. */
    waitIn:
      active && !state?.refused && holdIn > 0 && read.data === undefined && !read.isFetching
        ? holdIn
        : 0,
  };
}
