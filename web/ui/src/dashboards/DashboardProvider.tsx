import type { ReactNode } from 'react';
import { ChartPlotContext } from '../charts/PlotContext';
import { DashboardContext, type DashboardSource } from './source';

/** Gives the dashboard pages an app's source: its reads, person, links and chart renderer. */
export function DashboardProvider({
  source,
  children,
}: {
  source: DashboardSource;
  children: ReactNode;
}) {
  return (
    <DashboardContext.Provider value={source}>
      <ChartPlotContext.Provider value={source.Plot}>{children}</ChartPlotContext.Provider>
    </DashboardContext.Provider>
  );
}
