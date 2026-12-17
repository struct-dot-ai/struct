import type { ReactNode } from 'react';
import { ChartPlotContext } from '../charts/PlotContext';
import { setExploreTracker } from '../telemetry/transport';
import { ExploreContext, type ExploreSource } from './source';

/** Gives Explore an app's source: its reads, renderer, permissions and optional saves. */
export function ExploreProvider({
  source,
  children,
}: {
  source: ExploreSource;
  children: ReactNode;
}) {
  setExploreTracker(source.track);
  return (
    <ExploreContext.Provider value={source}>
      <ChartPlotContext.Provider value={source.Plot}>{children}</ChartPlotContext.Provider>
    </ExploreContext.Provider>
  );
}
