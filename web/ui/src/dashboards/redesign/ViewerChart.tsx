import { type ComponentProps, useId } from 'react';
import { useTheme } from 'next-themes';
import { chartLook } from '../../charts/chartTheme';
import { TelemetryChartFigure } from '../../charts/TelemetryChartFigure';
import type { TimeMark } from '../../charts/time-overlay/time-marks';
import { type ReadoutRow, TimeOverlay } from '../../charts/time-overlay/TimeOverlay';
import { type ChartFigure, DashboardChartPanel, type ReadyChart } from '../DashboardChartPanel';
import { useDashboardInteraction, usePanelViewKey } from './DashboardInteractionContext';

const whole = new Intl.NumberFormat('en-US', { maximumFractionDigits: 2 });
const fine = new Intl.NumberFormat('en-US', { maximumSignificantDigits: 3 });

/** A value at the hover line, with the chart's unit. */
function readoutValue(value: number, unit?: string | null) {
  const text = value === 0 || Math.abs(value) >= 1 ? whole.format(value) : fine.format(value);
  return unit ? `${text} ${unit}` : text;
}

/** A series layer without Vega's own tooltip: the hover line's values say the same for every series. */
/** A stacked bar's rows drawn from zero: isolated, it no longer sits on the hidden series. */
function fromZero(layer: object) {
  const { data } = layer as { data?: { values?: unknown } };
  const values = data?.values;
  if (!Array.isArray(values)) {
    return layer;
  }
  return {
    ...layer,
    data: {
      ...data,
      values: values.map((row: Record<string, unknown>) =>
        // The measurement itself, not `y - base`, which a large base can round away.
        typeof row.base === 'number' && typeof row.value === 'number'
          ? { ...row, y: row.value, base: 0 }
          : row
      ),
    },
  };
}

function withoutTooltip(layer: object) {
  const { encoding } = layer as { encoding?: Record<string, unknown> };
  if (!encoding || !('tooltip' in encoding)) {
    return layer;
  }
  // `null`, not absent: the config's `mark.tooltip` would otherwise bring the automatic one back.
  return { ...layer, encoding: { ...encoding, tooltip: null } };
}

const drawn = (
  marks: readonly TimeMark[],
  kind: TimeMark['kind'],
  [start, end]: readonly number[]
) => marks.some((mark) => mark.kind === kind && mark.at <= end && (mark.end ?? mark.at) >= start);

function ViewerFigure({
  viewKey,
  figure,
  chart,
  unit,
}: {
  viewKey: string;
  figure: ChartFigure;
  chart: ReadyChart;
  unit?: string | null;
}) {
  const { hover, zoom, isolated, isolate, marks } = useDashboardInteraction();
  const source = useId();
  const { resolvedTheme } = useTheme();
  const { palette } = chartLook(resolvedTheme === 'dark' ? 'dark' : 'light');
  const { owners, domain, readouts, legend } = chart;
  const series = new Set(owners.filter((owner): owner is string => owner !== null));
  const chosen = isolated[viewKey];
  // A series that is no longer read (another window, another choice) isolates nothing.
  const only = chosen !== undefined && series.has(chosen) ? chosen : null;
  const spec = {
    ...chart.spec,
    layer: chart.spec.layer.flatMap((layer, index) => {
      const owner = owners[index];
      if (owner === null) {
        return [layer];
      }
      if (only === null) {
        return [withoutTooltip(layer)];
      }
      return owner === only ? [withoutTooltip(fromZero(layer))] : [];
    }),
  };
  const readout = (at: number): ReadoutRow[] =>
    legend.flatMap(({ id, title, color, dash, opacity }) => {
      if (!series.has(id) || (only !== null && id !== only)) {
        return [];
      }
      const point = readouts
        .find((entry) => entry.id === id)
        ?.points.find(({ from, to }) => from <= at && at < to);
      return point
        ? [
            {
              key: id,
              title,
              value: readoutValue(point.value, unit),
              color: palette[color],
              dash,
              opacity,
            },
          ]
        : [];
    });
  const legendExtra = domain ? (
    <>
      {drawn(marks.shown, 'deploy', domain) ? (
        <span className="inline-flex items-center gap-1.5">
          <span aria-hidden className="bg-edge-control h-2.5 w-px shrink-0" />
          deploy
        </span>
      ) : null}
      {drawn(marks.shown, 'firing', domain) ? (
        <span className="inline-flex items-center gap-1.5">
          <span
            aria-hidden
            className="bg-status-tint border-status-soft size-[9px] shrink-0 border-l"
          />
          firing
        </span>
      ) : null}
    </>
  ) : null;
  return (
    <TelemetryChartFigure
      {...figure}
      spec={spec}
      isolate={{
        selected: only,
        ids: series,
        toggle: (id) => isolate(viewKey, id === only ? null : id),
      }}
      legendExtra={legendExtra}
      plotOverlay={
        domain
          ? (bounds) => (
              <TimeOverlay
                bounds={bounds}
                domain={domain}
                hover={hover}
                source={source}
                readout={readout}
                marks={marks.shown}
                onZoom={zoom}
              />
            )
          : undefined
      }
    />
  );
}

/**
 * Every chart on the dashboard renders through this one wrapper. Over `main`'s chart it
 * draws the page's hover line with this chart's values, makes each series' legend entry show it
 * alone, turns a drag across the plot into the page's window, and marks the workspace's deploys
 * and firings. A chart whose window is not known yet draws as it is.
 */
export function ViewerChart(props: ComponentProps<typeof DashboardChartPanel>) {
  const viewKey = usePanelViewKey() || props.scope.panel || props.title;
  return (
    <DashboardChartPanel
      {...props}
      renderFigure={(figure, chart) => (
        <ViewerFigure viewKey={viewKey} figure={figure} chart={chart} unit={props.panel.unit} />
      )}
    />
  );
}
