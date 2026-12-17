import { useMonitors } from '../source';
import { useMemo } from 'react';
import { DESIGN_CHART_COLORS } from '../../redesign/chartColors';
import { RangeBrush } from '../../redesign/RangeChart';
import type { TimeWindow } from '../../redesign/timeWords';
import { cn } from '../../cn';
import { valueChartSpec, type ValueChartData } from './value-chart-spec';

/**
 * A monitor's value over a window with its limit, firings and gaps (see `valueChartSpec`). With
 * `onSelect`, a drag across it selects a time range (the time bar's `setWindow`).
 */
export function ValueChart({
  label,
  onSelect,
  className,
  ...chart
}: ValueChartData & {
  label: string;
  onSelect?: (window: TimeWindow) => void;
  className?: string;
}) {
  const { Plot, useChartMode } = useMonitors();
  const colors = DESIGN_CHART_COLORS[useChartMode()];
  const { window, name, points, limit, spans, marks, height } = chart;
  const spec = useMemo(
    () => valueChartSpec({ window, name, points, limit, spans, marks, height, colors }),
    [window, name, points, limit, spans, marks, height, colors]
  );
  return (
    <figure
      role="img"
      aria-label={onSelect ? `${label}. Drag across it to select a time range.` : label}
      className={cn('m-0 min-w-0', onSelect && 'select-none', className)}
    >
      <Plot
        emptyFallback={null}
        spec={spec}
        plotOverlay={
          onSelect
            ? (bounds) => <RangeBrush bounds={bounds} window={window} onSelect={onSelect} />
            : undefined
        }
      />
    </figure>
  );
}
