import { useMemo } from 'react';
import { useTheme } from 'next-themes';
import { Navigate, useLocation } from 'react-router-dom';
import {
  ExplorePage as Page,
  ExploreProvider,
  exploreHref,
  readExploreLink,
  resolveChartNames,
  type ExplorePlotProps,
  type ExploreSource,
} from 'struct-web-ui/explore';
import { starterSpans } from 'struct-web-ui';
import { Plot } from '../services/RangeChart';
import { useSession } from '../session';
import { exploreApi, exploreTransport } from './api';

/** The app's renderer, with Explore's palette names in the page's colours. */
function ExplorePlot(props: ExplorePlotProps) {
  const { resolvedTheme } = useTheme();
  const mode = resolvedTheme === 'dark' ? 'dark' : 'light';
  const spec = useMemo(() => resolveChartNames(props.spec, mode), [props.spec, mode]);
  return <Plot {...props} spec={spec} emptyFallback={props.emptyFallback ?? null} />;
}

/**
 * `/explore`: the Logs, Traces and Metrics tabs over the server's telemetry, on the document in
 * the link (`?q=`), or a tab's new query. A new link opens a new Explore.
 */
export function ExplorePage() {
  const { csrf, me, signal } = useSession();
  const { search } = useLocation();
  const source = useMemo<ExploreSource>(
    () => ({
      read: exploreTransport(signal),
      api: exploreApi(csrf),
      Plot: ExplorePlot,
      canConfigure: me.permission === 'admin',
      newMonitorHref: (params) => `/monitors/new?${new URLSearchParams(params)}`,
    }),
    [csrf, me.permission, signal]
  );
  const initial = useMemo(() => readExploreLink(new URLSearchParams(search)), [search]);
  return (
    <ExploreProvider source={source}>
      <Page key={search} initial={initial} />
    </ExploreProvider>
  );
}

/** The recent-spans address this app had before Explore: the Traces tab's spans, last hour. */
export function RecentSpansRedirect() {
  return <Navigate to={exploreHref(starterSpans({ last: '1h' }))} replace />;
}
