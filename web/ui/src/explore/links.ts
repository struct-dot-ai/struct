import {
  facetClause,
  starterFor,
  starterLogs,
  writeExploreLink,
} from '../telemetry/explore-document';
import type { ExploreDocument, ExploreRange } from '../telemetry/explore-document';
import { serviceClause } from '../services/documents';
import type { TimeRangeControl } from '../redesign/useTimeRange';

/** Explore at `/explore`, opened on a document. */
export function exploreHref(document: ExploreDocument): string {
  return `/explore?${writeExploreLink(document)}`;
}

function exploreRange(time: Pick<TimeRangeControl, 'state' | 'window'>): ExploreRange {
  return 'range' in time.state
    ? { last: time.state.range }
    : {
        start: new Date(time.window.from).toISOString(),
        end: new Date(time.window.to).toISOString(),
      };
}

/** Explore's Logs, filtered on the service, over the page's range. */
export function serviceExploreLink(
  service: string,
  time: Pick<TimeRangeControl, 'state' | 'window'>
): string {
  const document = starterLogs(exploreRange(time));
  const [query] = document.queries;
  return exploreHref({ ...document, queries: [{ ...query, filter: serviceClause(service) }] });
}

/** Explore over the last day, on the logs or spans an Observation's filter matches. */
export function observationExploreLink(signal: 'logs' | 'traces', filter: string): string {
  const document = starterFor(signal, { last: '1d' }, 'spans');
  const [query] = document.queries;
  return exploreHref({ ...document, queries: [{ ...query, filter }] });
}

/** Explore, on every span of one trace over the last day. */
export function traceExploreLink(traceId: string): string {
  const document = starterFor('traces', { last: '1d' }, 'spans');
  const [query] = document.queries;
  const filter = facetClause('trace_id', traceId) ?? '';
  return exploreHref({ ...document, queries: [{ ...query, filter }] });
}
