import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { Sparkline } from 'struct-web-ui';
import type { ChartPlotProps } from 'struct-web-ui/charts/PlotContext';
import { chartProfile, withPlotTooltips } from 'struct-web-ui/redesign/chartProfile';
import {
  chartOwnWidth,
  clickedSample,
  drawnSvgSize,
  drewZeroSize,
  followColumn,
  hasPlotMarks,
  isMultiPanelChart,
  reservedHeight,
  useChartMode,
  usePlotFrame,
  usePlotLegend,
  usePlotSize,
  usePlotState,
} from 'struct-web-ui/redesign/plot';
import { RangeChart as Chart, type RangeChartProps } from 'struct-web-ui/redesign/RangeChart';
import { DEFAULT_RANGE_HEIGHT } from 'struct-web-ui/redesign/rangeChartSpec';

/**
 * Draws a Vega-Lite spec in the app's chart profile, as wide as the column it sits in up to the
 * chart's own width (see `plotSize`). A chart that can't fit scrolls sideways. A click on a mark
 * with data calls `onPointClick`; a spec that fails to draw shows `errorFallback`, else a short
 * note.
 */
export function Plot({
  spec,
  className,
  emptyFallback,
  errorFallback,
  onPointClick,
  plotOverlay,
}: ChartPlotProps) {
  const node = useRef<HTMLDivElement>(null);
  const {
    mode,
    column,
    setColumn,
    content,
    specKey,
    problem,
    setDrawn,
    renderError,
    setRenderError,
  } = usePlotState(spec);
  const fallback = problem === 'zeroSize';
  const { sized, legendWidth, keepsWidth, fitPlot } = usePlotSize(
    content,
    specKey,
    column,
    fallback
  );
  const { sizing, fitLegend } = usePlotLegend(content, specKey, column, legendWidth);
  const config = useMemo(() => {
    const theme = withPlotTooltips(chartProfile(mode));
    return { ...theme, legend: { ...theme.legend, ...sizing } };
  }, [mode, sizing]);
  const visible = renderError === null && problem !== 'empty';
  const { wrapper, ready, key, currentView, onDraw, plot } = usePlotFrame({
    spec: sized,
    config,
    visible,
    interactive: !!plotOverlay,
    className,
    setColumn,
    placeholderHeight: reservedHeight(sized),
  });

  useEffect(() => {
    if (!currentView) return;
    if (!hasPlotMarks(currentView)) {
      setDrawn({ specKey, problem: 'empty' });
      return;
    }
    const { width } = drawnSvgSize(currentView);
    const legendEnd = keepsWidth ? Math.min(width, chartOwnWidth(currentView)) : width;
    if (!fallback) {
      if (keepsWidth && fitLegend(currentView, legendEnd)) return;
      if (fitPlot(currentView)) return;
      if (drewZeroSize(currentView, isMultiPanelChart(content))) {
        setDrawn({ specKey, problem: 'zeroSize' });
        return;
      }
    }
    fitLegend(currentView, legendEnd);
  }, [content, currentView, fallback, fitLegend, fitPlot, keepsWidth, setDrawn, specKey]);

  useLayoutEffect(() => {
    const box = node.current;
    if (!box || !visible || !ready) return;
    let active = true;
    let dispose: (() => void) | undefined;
    const target = document.createElement('div');
    target.style.width = '100%';
    box.replaceChildren(target);
    async function draw() {
      const { drawPlot } = await import('./plot');
      if (!active) return;
      const result = await drawPlot(target, sized, config);
      if (!active) {
        result.finalize();
        return;
      }
      dispose = () => result.finalize();
      if (onPointClick) {
        result.view.addEventListener('click', (event, item) => {
          const datum = clickedSample(result.view, event, item);
          if (datum) {
            onPointClick(datum);
          }
        });
      }
      onDraw(result);
    }
    void draw().catch(() => {
      if (active) setRenderError('Could not draw chart');
    });
    return () => {
      active = false;
      dispose?.();
      target.remove();
    };
  }, [column, config, key, onDraw, onPointClick, ready, setRenderError, sized, visible]);
  if (renderError !== null) {
    if (errorFallback) return errorFallback(renderError);
    return (
      <span role="alert" className="text-ink-mid text-small">
        {renderError}
      </span>
    );
  }
  if (problem === 'empty') return emptyFallback;
  return (
    <div {...wrapper}>
      <div ref={node} />
      {plot ? plotOverlay?.(plot) : null}
    </div>
  );
}

export function RangeChart(props: RangeChartProps) {
  const mode = useChartMode();
  const ref = useRef<HTMLDivElement>(null);
  const [measured, setMeasured] = useState(false);
  useLayoutEffect(() => {
    const box = ref.current;
    if (!box || measured) return;
    return followColumn(box, () => setMeasured(true));
  }, [measured]);
  const { series, window, label, status, height = DEFAULT_RANGE_HEIGHT } = props;
  if (measured) return <Chart {...props} mode={mode} Plot={Plot} />;
  return (
    <div ref={ref} className="min-w-0">
      {series.length === 1 ? (
        <Sparkline
          points={series[0].points}
          label={label.replace(/\. Drag across to zoom to that time range\.$/, '')}
          from={window.from}
          to={window.to}
          status={status}
          className="h-16"
        />
      ) : (
        <div role="img" aria-label={label} className="border-hair border-b" style={{ height }} />
      )}
    </div>
  );
}
