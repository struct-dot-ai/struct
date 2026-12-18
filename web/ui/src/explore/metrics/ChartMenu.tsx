import { useId, useMemo, useState } from 'react';
import { useNavigate } from 'react-router-dom';
import { toast } from 'sonner';
import { MoreMenu, MoreMenuItem } from '../../redesign/MoreMenu';
import { exploreUrl, type ExploreDocument } from '../../telemetry/explore-document';
import type { MetricsModel } from '../../telemetry/explore-metrics';
import type { MetricSeries } from '../../telemetry/metric-series';
import { useExplore } from '../source';
import { chartMonitor } from './chart-monitor';
import { trackChartAction } from './metrics-telemetry';
import { chartName } from './metrics-words';
import type { ExploreDashboards } from '../tab-types';

/**
 * The chart's own actions, on what the chart shows (the last run): Update panel beside the menu
 * when Explore was opened from a dashboard panel, and the menu with Add to dashboard (where the app
 * has Dashboards), Create monitor (the new monitor form with the chart's condition, for people who
 * may change monitors; disabled, saying why, when the chart's step can't be a monitor's window) and
 * Copy link. A document the builder can't show (`model` null) still has every action but Create
 * monitor.
 */
export function ChartMenu(props: ChartMenuProps) {
  // The monitors pages' own check: changing monitors needs the configure permission.
  const { MonitorPermission } = useExplore();
  return (
    <MonitorPermission>
      {(canConfigure) => <ChartActions {...props} canConfigure={canConfigure} />}
    </MonitorPermission>
  );
}

type ChartMenuProps = {
  ran: ExploreDocument;
  model: MetricsModel | null;
  series: readonly MetricSeries[];
  dashboards?: ExploreDashboards;
};

function ChartActions({
  ran,
  model,
  series,
  dashboards,
  canConfigure,
}: ChartMenuProps & { canConfigure: boolean }) {
  const navigate = useNavigate();
  const reasonId = useId();
  const { newMonitorHref } = useExplore();
  const [adding, setAdding] = useState(false);
  const query = dashboards?.check(ran);
  // Once per run, not per render: a large result holds hundreds of thousands of points.
  const monitor = useMemo(() => (model ? chartMonitor(model, series) : null), [model, series]);
  const name = model ? chartName(model) : null;
  const UpdatePanel = dashboards?.UpdatePanel;
  const AddToDashboard = dashboards?.AddToDashboard;
  return (
    <>
      {UpdatePanel ? (
        <UpdatePanel ran={ran} onOutcome={(outcome) => trackChartAction('update_panel', outcome)} />
      ) : null}
      <MoreMenu label="Chart actions">
        {query ? (
          <MoreMenuItem
            disabled={!query.ok}
            title={query.ok ? undefined : query.reason}
            onSelect={() => {
              trackChartAction('add_to_dashboard', 'opened');
              setAdding(true);
            }}
          >
            Add to dashboard
          </MoreMenuItem>
        ) : null}
        {canConfigure && monitor && name ? (
          <>
            <MoreMenuItem
              disabled={!monitor.ok}
              aria-describedby={monitor.ok ? undefined : reasonId}
              onSelect={() => {
                if (monitor.ok) {
                  trackChartAction('create_monitor', 'opened');
                  void navigate(
                    newMonitorHref({ condition: JSON.stringify(monitor.condition), name })
                  );
                }
              }}
            >
              Create monitor
            </MoreMenuItem>
            {monitor.ok ? null : (
              <p id={reasonId} className="text-ink-mid m-0 max-w-[260px] px-2 pb-1.5 text-[11px]">
                {monitor.reason}
              </p>
            )}
          </>
        ) : null}
        <MoreMenuItem
          onSelect={() =>
            void navigator.clipboard
              .writeText(exploreUrl(window.location.origin, ran))
              .then(() => {
                trackChartAction('copy_link', 'copied');
                toast.success('Link copied');
              })
              .catch(() => {
                trackChartAction('copy_link', 'failed');
                toast.error('Could not copy the link');
              })
          }
        >
          Copy link
        </MoreMenuItem>
      </MoreMenu>
      {AddToDashboard && query?.ok ? (
        <AddToDashboard ran={ran} title={name} open={adding} onOpenChange={setAdding} />
      ) : null}
    </>
  );
}
