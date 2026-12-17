import { durationSeconds } from '../charts/telemetry-chart-time';
import {
  EXPLORE_LINK_MAX_CHARS,
  EXPLORE_STEPS,
  type ExploreDocument,
  exploreUrl,
} from '../telemetry/explore-document';
import { type DashboardReads, useBoundDocuments } from './dashboard-read';
import type { TelemetryQueryRequest } from './models';

/** Half of the 5 minutes a clicked point opens in Explore. */
const AROUND_POINT_MS = 150_000;

/**
 * The smallest step that fits the clicked 5 minutes in 120 buckets and divides every shift the
 * document keeps, since a shift must be a whole number of steps; none keeps the panel's step.
 */
function aroundPointStep(document: ExploreDocument) {
  const queries = Array.isArray(document.queries)
    ? (document.queries as Array<{ shift?: unknown }>)
    : [];
  const shifts = [document.shift, ...queries.map((query) => query?.shift)]
    .filter((shift): shift is string => typeof shift === 'string')
    .map(durationSeconds);
  return EXPLORE_STEPS.find((step) => {
    const seconds = durationSeconds(step);
    return (
      Math.ceil((2 * AROUND_POINT_MS) / (seconds * 1000)) + 1 <= 120 &&
      shifts.every((shift) => shift % seconds === 0)
    );
  });
}

function explorePath(document: ExploreDocument) {
  const { origin } = window.location;
  const url = exploreUrl(origin, document);
  return url.length <= EXPLORE_LINK_MAX_CHARS ? url.slice(origin.length) : null;
}

/** One document a panel reads: `key` identifies its request, `label` names it in the menu. */
export type DashboardExploreSource = {
  key: string;
  label: string;
  request?: TelemetryQueryRequest | null;
};

/** Why a document has no link: its read has not answered, failed without a document, or the link is too long. */
export type DashboardExploreUnavailable = 'loading' | 'failed' | 'too_long';

export type DashboardExploreLinks = ReturnType<typeof useDashboardExploreLinks>;

/**
 * Explore links for each document a panel reads, built from the document the server ran for it,
 * so its variables are bound as on the dashboard. A link depends only on its own read: it is
 * offered once that read answers, including a failed read that returned its bound document.
 */
export function useDashboardExploreLinks(scope: DashboardReads, sources: DashboardExploreSource[]) {
  const bound = useBoundDocuments(
    scope,
    sources.map(({ request }) => request)
  );
  return {
    entries: sources.map(({ key, label }, index) => {
      const document = bound[index];
      if (!document || document === 'failed') {
        const unavailable: DashboardExploreUnavailable = document ? 'failed' : 'loading';
        return { key, label, href: null, unavailable };
      }
      const href = explorePath(document);
      const unavailable: DashboardExploreUnavailable | null = href ? null : 'too_long';
      return { key, label, href, unavailable };
    }),
    around: (ms: number, key: unknown) => {
      const document = bound[sources.findIndex((source) => source.key === key)];
      return document && document !== 'failed'
        ? explorePath({
            ...document,
            ...(document.step === undefined
              ? {}
              : { step: aroundPointStep(document) ?? document.step }),
            range: {
              start: new Date(ms - AROUND_POINT_MS).toISOString(),
              end: new Date(ms + AROUND_POINT_MS).toISOString(),
            },
          })
        : null;
    },
  };
}
