import { useMemo } from 'react';
import { heatmapData } from '../charts/heatmap-grid';
import { HeatmapPlot } from '../charts/HeatmapPlot';
import type { HeatmapPanel, TimeRange } from './dashboard-v1';
import { type DashboardPanelScope, useDashboardPanelRead } from './dashboard-read';
import { DashboardQueryEmpty, DashboardQueryError } from './DashboardQueryState';
import type { TelemetryQueryRequest } from './models';

export function DashboardHeatmapPanel({
  panel,
  title,
  time,
  request,
  scope,
}: {
  panel: HeatmapPanel;
  title: string;
  time: TimeRange;
  request: TelemetryQueryRequest;
  scope: DashboardPanelScope;
}) {
  const { read, retry } = useDashboardPanelRead(scope, request);
  const response = read.data;
  const data = useMemo(
    () => (response ? heatmapData(response.result, time, response.evalTime) : undefined),
    [response, time]
  );
  if (read.isError || (response && !data)) {
    return <DashboardQueryError error={read.error} onRetry={retry} />;
  }
  if (!data) {
    return <p role="status">Loading…</p>;
  }
  return (
    <div className="space-y-2">
      {response?.namesUnchecked ? (
        <p role="status">
          Some field or metric names couldn’t be verified. Results may be incomplete.
        </p>
      ) : null}
      {data.requestedStep ? (
        <p role="status" className="text-xs">
          Time step widened from {data.requestedStep} to {data.step}.
        </p>
      ) : null}
      {data.grid ? (
        <HeatmapPlot
          grid={data.grid}
          title={title}
          unit={panel.unit}
          step={data.step}
          role={panel.role}
        />
      ) : (
        <DashboardQueryEmpty text={panel.empty_text} />
      )}
    </div>
  );
}
