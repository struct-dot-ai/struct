import { describe, expect, it } from 'vitest';
import cases from './resolve-chart-names.cases.json';
import {
  CHART_INTENSITY,
  DESIGN_CHART_COLORS,
  DESIGN_CHART_PALETTE,
  HEATMAP_INTENSITY,
  WEB_SERIES,
} from './chartDesign';
import { chartLook, resolveChartNames } from './chartTheme';

const MODES = ['light', 'dark'] as const;

/** WCAG 2 contrast of two `#rrggbb` colours. */
function contrast(a: string, b: string): number {
  const luminance = (hex: string) => {
    const [r, g, b] = [1, 3, 5].map((i) => {
      const c = parseInt(hex.slice(i, i + 2), 16) / 255;
      return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
    });
    return 0.2126 * r + 0.7152 * g + 0.0722 * b;
  };
  const [light, dark] = [luminance(a), luminance(b)].sort((x, y) => y - x);
  return (light + 0.05) / (dark + 0.05);
}

describe('chartLook', () => {
  it.each(MODES)('draws each category in palette order, never green or red, %s', (mode) => {
    const { palette } = chartLook(mode);
    const { series } = DESIGN_CHART_COLORS[mode];
    expect(WEB_SERIES.map((key) => palette[key])).toEqual(series);
    expect(new Set(series).size).toBe(8);
    expect(series).not.toContain(palette.green);
    expect(series).not.toContain(palette.red);
  });

  it.each(MODES)('keeps series visible against both surfaces, %s', (mode) => {
    const { sheet, raised, series } = DESIGN_CHART_COLORS[mode];
    for (const color of series) {
      expect(contrast(color, sheet)).toBeGreaterThanOrEqual(3);
      expect(contrast(color, raised)).toBeGreaterThanOrEqual(3);
    }
  });

  it.each(MODES)('uses increasing contrast for larger values, %s', (mode) => {
    const { sheet } = DESIGN_CHART_COLORS[mode];
    expect(HEATMAP_INTENSITY.default[mode]).toBe(CHART_INTENSITY[mode]);
    expect(HEATMAP_INTENSITY.ok[mode]).toContain(DESIGN_CHART_COLORS[mode].success);
    expect(HEATMAP_INTENSITY.error[mode]).toContain(DESIGN_CHART_COLORS[mode].error);
    for (const scale of Object.values(HEATMAP_INTENSITY)) {
      const stops = scale[mode];
      for (let i = 1; i < stops.length; i++) {
        expect(contrast(stops[i], sheet)).toBeGreaterThan(contrast(stops[i - 1], sheet));
      }
    }
  });

  it.each(MODES)('keeps red for failure and status, and nothing else, %s', (mode) => {
    const colors = DESIGN_CHART_COLORS[mode];
    const { palette, trace } = chartLook(mode);
    const reds = [
      colors.status,
      colors.error,
      colors.statusStrong,
      colors.statusSoft,
      colors.statusFaint,
    ];
    expect([palette.red, palette['red-strong'], palette['red-soft']]).toEqual([
      colors.error,
      colors.statusStrong,
      colors.statusSoft,
    ]);
    for (const [name, color] of Object.entries(palette)) {
      expect([name, reds.includes(color)]).toEqual([name, name.startsWith('red')]);
    }
    expect(trace).toEqual({ ok: colors.series[0], error: colors.error });
  });

  it.each(MODES)('picks the palette by mode, %s', (mode) => {
    const other = mode === 'light' ? 'dark' : 'light';
    expect(chartLook(mode).palette).toBe(DESIGN_CHART_PALETTE[mode]);
    expect(chartLook(mode).palette.teal).not.toBe(chartLook(other).palette.teal);
    expect(chartLook(mode)).toBe(chartLook(mode));
  });
});

describe('resolveChartNames', () => {
  // Each case's expected spec is what Struct's hosted charts give for it, but for one rule: a
  // brush's mark takes the web palette here, as every other named colour does.
  const brushInWebColors = (spec: Record<string, unknown>, mode: 'light' | 'dark') => ({
    ...spec,
    params: (spec.params as Array<Record<string, unknown>>).map((param) =>
      param.name === 'brush'
        ? {
            ...param,
            select: {
              type: 'interval',
              mark: {
                fill: DESIGN_CHART_PALETTE[mode]['amber-soft'],
                stroke: DESIGN_CHART_PALETTE[mode].amber,
                fillOpacity: 0.2,
              },
            },
          }
        : param
    ),
  });

  it.each(cases.cases.flatMap((c) => MODES.map((mode) => [c.name, mode, c] as const)))(
    'matches the case: %s (%s)',
    (name, mode, { spec, expected }) => {
      const want = name.startsWith('a brush mark')
        ? brushInWebColors(expected[mode], mode)
        : expected[mode];
      expect(resolveChartNames(spec, mode)).toEqual(want);
    }
  );

  it('keeps a key named __proto__ an own key, never the prototype', () => {
    const spec = JSON.parse(
      '{"mark": "point", "encoding": {"__proto__": {"field": "evil"}, "x": {"field": "a", "type": "quantitative"}}}'
    ) as Record<string, unknown>;
    const encoding = resolveChartNames(spec, 'dark').encoding as Record<string, unknown>;
    expect(Object.getPrototypeOf(encoding)).toBe(Object.prototype);
    expect(Object.keys(encoding).sort()).toEqual(['__proto__', 'x']);
    expect((encoding as { field?: unknown }).field).toBeUndefined();
  });

  it('leaves the spec it is given as it was', () => {
    const spec = { mark: { type: 'line', color: 'orange' }, encoding: { color: { value: 'red' } } };
    const before = JSON.stringify(spec);
    resolveChartNames(spec, 'dark');
    expect(JSON.stringify(spec)).toBe(before);
  });
});
