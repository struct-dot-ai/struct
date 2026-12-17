import { useTheme } from 'next-themes';
import { RangeChart, type RangeChartProps } from '../redesign/RangeChart';
import { useChartPlot } from '../charts/PlotContext';

/** The shared time chart, drawn by the app's renderer in the page's mode. */
export function ExploreRangeChart(props: RangeChartProps) {
  const Plot = useChartPlot();
  const { resolvedTheme } = useTheme();
  return <RangeChart {...props} Plot={Plot} mode={resolvedTheme === 'dark' ? 'dark' : 'light'} />;
}
