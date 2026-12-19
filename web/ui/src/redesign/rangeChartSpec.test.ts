import { compile } from 'vega-lite';
import { describe, expect, it } from 'vitest';
import { DESIGN_CHART_COLORS } from './chartColors';
import { chartProfile } from './chartProfile';
import { rangeChartSpec } from './rangeChartSpec';

const window = { from: Date.UTC(2026, 11, 8, 10), to: Date.UTC(2026, 11, 8, 11) };

type Layer = {
  data: { values: Array<{ time?: string }> };
  mark: { clip?: boolean };
  encoding: {
    x: { scale: { domain: number[]; padding: number; nice: boolean } };
    tooltip: Array<{ field: string; title: string }>;
  };
};

describe('rangeChartSpec', () => {
  const spec = rangeChartSpec({
    window,
    series: [
      {
        name: 'requests',
        points: [
          { at: window.from - 60_000, value: 1 },
          { at: window.from + 60_000, value: 2 },
        ],
      },
    ],
    comparison: { name: 'a day earlier', points: [{ at: window.from + 60_000, value: 3 }] },
    kind: 'bar',
    colors: DESIGN_CHART_COLORS.light,
  });
  const [series, comparison] = spec.layer as Layer[];

  it('rounds and fades single bars without clipping them in a stack', () => {
    expect(series).toMatchObject({
      encoding: { y: { stack: null } },
      mark: {
        cornerRadiusEnd: 2,
        fill: {
          gradient: 'linear',
          stops: [{ color: DESIGN_CHART_COLORS.light.series[0] }, { color: 'transparent' }],
        },
      },
    });
    const compiled = compile({ ...spec, config: chartProfile('light') } as never).spec;
    expect(JSON.stringify(compiled)).not.toContain('stack_group_');
  });

  it('keeps the plot edges exactly at the window, bars included', () => {
    expect(series.encoding.x.scale).toMatchObject({
      domain: [window.from, window.to],
      padding: 0,
      nice: false,
    });
  });

  it('clips the series and the comparison to the plot', () => {
    expect(series.mark.clip).toBe(true);
    expect(comparison.mark.clip).toBe(true);
  });

  it('shows each row’s time in UTC words in the tooltip, whatever the browser’s zone', () => {
    expect(series.encoding.tooltip).toContainEqual({ field: 'time', title: 'Time (UTC)' });
    expect(series.data.values[1].time).toContain('10:01:00');
    expect(comparison.data.values[0].time).toContain('10:01:00');
  });

  it('writes the y axis zero as 0: a series zero throughout would print 0.000000', () => {
    const flat = rangeChartSpec({
      window,
      series: [{ name: 'errors', points: [{ at: window.from, value: 0 }] }],
      colors: DESIGN_CHART_COLORS.light,
    });
    const [line] = flat.layer as Array<{ encoding: { y: { axis: { labelExpr?: string } } } }>;
    // Vega gives an axis label `datum.value` (the tick) and `datum.label` (its own text).
    expect(line.encoding.y.axis.labelExpr).toBe("datum.value === 0 ? '0' : datum.label");
  });
});

describe('rangeChartSpec bars', () => {
  it('draws stacked bars as one mark, not in rounded groups the clip cuts to nothing', () => {
    const spec = rangeChartSpec({
      window,
      series: [
        { name: 'logs', points: [{ at: window.from + 60_000, value: 4 }] },
        { name: 'errors', points: [{ at: window.from + 60_000, value: 1 }] },
      ],
      kind: 'bar',
      colors: DESIGN_CHART_COLORS.light,
    });
    // The web profile rounds bar ends; rounded stacked bars compile to `stack_group_` groups whose
    // clip has no height in the browser.
    const compiled = JSON.stringify(
      compile({ ...spec, config: chartProfile('light') } as never).spec
    );
    expect(compiled).toContain('"type":"rect"');
    expect(compiled).not.toContain('stack_group_');
  });
});

describe('rangeChartSpec colours', () => {
  it('draws a single series in the first series hue and a status series in the error colour', () => {
    const one = rangeChartSpec({
      window,
      series: [{ name: 'logs', points: [{ at: window.from + 60_000, value: 4 }] }],
      kind: 'bar',
      colors: DESIGN_CHART_COLORS.dark,
    });
    const [bars] = one.layer as Array<{ mark: { fill: { stops: Array<{ color: string }> } } }>;
    expect(bars.mark.fill.stops[0].color).toBe('#36d1bd');
    const status = rangeChartSpec({
      window,
      series: [
        { name: 'errors', points: [{ at: window.from + 60_000, value: 1 }] },
        { name: 'retries', points: [{ at: window.from + 60_000, value: 2 }] },
      ],
      status: true,
      colors: DESIGN_CHART_COLORS.light,
    });
    const [lines] = status.layer as Array<{ encoding: { color: { scale: { range: string[] } } } }>;
    expect(lines.encoding.color.scale.range).toEqual(['#c15045', '#d4695e']);
  });
});
