import { cleanup, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it } from 'vitest';
import { ChartPlotContext } from '../../charts/PlotContext';
import { DESIGN_CHART_COLORS } from '../../charts/chartDesign';
import type { SeriesPoint } from '../../charts/telemetry-chart';
import { TimeSeriesView } from './TimeSeriesView';

// The legend is the figure's own HTML; the chart itself is not drawn here.
const Plot = () => <div data-testid="chart" />;

const points: SeriesPoint[] = [0, 1, 2].flatMap((minute) => [
  { bucket: `2026-11-27T00:0${minute}:00Z`, group: 'status=ERROR', values: { count: 2 } },
  { bucket: `2026-11-27T00:0${minute}:00Z`, group: 'status=WARN', values: { count: 4 } },
  { bucket: `2026-11-27T00:0${minute}:00Z`, group: 'status=OK', values: { count: 9 } },
]);
const document = {
  step: '1m',
  range: { start: '2026-11-27T00:00:00Z', end: '2026-11-27T00:03:00Z' },
};

/** Each legend entry's line colour, by its label. */
function legendColors(): Record<string, string | null> {
  const entries = [...screen.getByRole('figure').querySelectorAll('figcaption > span')];
  return Object.fromEntries(
    entries.map((entry) => [
      entry.textContent ?? '',
      entry.querySelector('path')?.getAttribute('stroke') ?? null,
    ])
  );
}

afterEach(cleanup);

describe('TimeSeriesView colours', () => {
  it('draws a failed group red and other groups in palette order', () => {
    render(
      <ChartPlotContext.Provider value={Plot}>
        <TimeSeriesView document={document} points={points} />
      </ChartPlotContext.Provider>
    );

    expect(legendColors()).toEqual({
      'status=ERROR · count': DESIGN_CHART_COLORS.light.error,
      'status=OK · count': DESIGN_CHART_COLORS.light.series[0],
      'status=WARN · count': DESIGN_CHART_COLORS.light.series[1],
    });
  });
});
