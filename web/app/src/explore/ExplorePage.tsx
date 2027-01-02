import { useMemo, type ReactNode } from 'react';
import { useTheme } from 'next-themes';
import { Navigate, useLocation } from 'react-router-dom';
import {
  ExploreIdentityContext,
  ExplorePage as Page,
  ExploreProvider,
  exploreHref,
  readExploreLink,
  resolveChartNames,
  type ExplorePlotProps,
  type ExploreSource,
} from 'struct-web-ui/explore';
import { starterSpans } from 'struct-web-ui';
import {
  ExploreDashboardActions,
  exploreDashboards,
  readDashboardTarget,
} from 'struct-web-ui/dashboards';
import { ServerDashboards } from '../dashboards/DashboardsPage';
import { Plot } from '../services/RangeChart';
import { useSession } from '../session';
import { exploreApi, exploreSavedQueries, exploreTransport } from './api';

/** Create monitor on a chart is offered to a person with the admin role. */
function AdminPermission({ children }: { children: (canConfigure: boolean) => ReactNode }) {
  const { me } = useSession();
  return children(me.permission === 'admin');
}

/** The app's renderer, with Explore's palette names in the page's colours. */
function ExplorePlot(props: ExplorePlotProps) {
  const { resolvedTheme } = useTheme();
  const mode = resolvedTheme === 'dark' ? 'dark' : 'light';
  const spec = useMemo(() => resolveChartNames(props.spec, mode), [props.spec, mode]);
  return <Plot {...props} spec={spec} emptyFallback={props.emptyFallback ?? null} />;
}

/**
 * `/explore`: the Logs, Traces and Metrics tabs over the server's telemetry, on the document in
 * the link (`?q=`), or a tab's new query, with saved queries, Add to dashboard, and Update panel
 * when a dashboard opened it. A new link opens a new Explore.
 */
export function ExplorePage() {
  const { csrf, me, signal } = useSession();
  const { search } = useLocation();
  const source = useMemo<ExploreSource>(
    () => ({
      read: exploreTransport(signal),
      api: exploreApi(csrf),
      savedQueries: exploreSavedQueries(csrf),
      Plot: ExplorePlot,
      MonitorPermission: AdminPermission,
      newMonitorHref: (params) => `/monitors/new?${new URLSearchParams(params)}`,
    }),
    [csrf, signal]
  );
  const params = useMemo(() => new URLSearchParams(search), [search]);
  const initial = useMemo(() => readExploreLink(params), [params]);
  const target = useMemo(() => readDashboardTarget(params), [params]);
  const dashboards = useMemo(() => exploreDashboards(target), [target]);
  // Recent runs are kept per person; a server has one workspace.
  const identity = useMemo(() => ({ workspace: 'local', user: me.user.id }), [me.user.id]);
  return (
    <ExploreIdentityContext value={identity}>
      <ServerDashboards>
        <ExploreProvider source={source}>
          <Page
            key={search}
            initial={initial}
            actions={(ran, tab) => (
              <ExploreDashboardActions ran={ran} target={target} chart={tab === 'metrics'} />
            )}
            dashboards={dashboards}
          />
        </ExploreProvider>
      </ServerDashboards>
    </ExploreIdentityContext>
  );
}

/** The recent-spans address this app had before Explore: the Traces tab's spans, last hour. */
export function RecentSpansRedirect() {
  return <Navigate to={exploreHref(starterSpans({ last: '1h' }))} replace />;
}
