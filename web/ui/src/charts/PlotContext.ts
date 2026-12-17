import { createContext, useContext, type ReactNode } from 'react';
import type { PlotBounds } from '../redesign/plot';

export type PlotOverlay = (bounds: PlotBounds) => ReactNode;

/**
 * A chart renderer's props. The spec may name palette colours (`"teal"`); the renderer draws them
 * in its mode (see `resolveChartNames`). It loads when it is first drawn, inside a Suspense.
 */
export type ChartPlotProps = {
  spec: object;
  className?: string;
  emptyFallback?: ReactNode;
  errorFallback?: (message: string) => ReactNode;
  onPointClick?: (datum: Record<string, unknown>) => void;
  plotOverlay?: PlotOverlay;
};

/** The app's chart renderer. */
export type ChartPlot = (props: ChartPlotProps) => ReactNode;

export const ChartPlotContext = createContext<ChartPlot | null>(null);

export function useChartPlot(): ChartPlot {
  const plot = useContext(ChartPlotContext);
  if (!plot) throw new Error('Missing ChartPlotContext');
  return plot;
}
