import { act, cleanup, render, screen, waitFor } from '@testing-library/react';
import { valueChartSpec } from 'struct-web-ui/monitors';
import { DESIGN_CHART_COLORS } from 'struct-web-ui/redesign/chartColors';
import {
  CHART_FONT_FACES,
  DESIGN_CHART_FONT,
  chartProfile,
  withPlotTooltips,
} from 'struct-web-ui/redesign/chartProfile';
import { View } from 'vega';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { Plot, RangeChart } from './RangeChart';
import { drawPlot } from './plot';

const from = Date.UTC(2026, 0, 1, 10);
const window = { from, to: from + 3_600_000 };
const points = [1, 3, 2].map((value, i) => ({ at: from + i * 600_000, value }));
const series = ['p50', 'p95', 'p99'].map((name) => ({ name, points }));
const fonts = Object.getOwnPropertyDescriptor(document, 'fonts');

beforeEach(() => {
  vi.spyOn(HTMLElement.prototype, 'clientWidth', 'get').mockReturnValue(640);
  vi.spyOn(HTMLElement.prototype, 'getClientRects').mockReturnValue([
    new DOMRect(0, 0, 640, 200),
  ] as unknown as DOMRectList);
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  if (fonts) Object.defineProperty(document, 'fonts', fonts);
  else Reflect.deleteProperty(document, 'fonts');
  document.documentElement.classList.remove('dark');
});

describe('time plots', () => {
  it('measures with the chart fonts, aligns the brush, and redraws the layers in dark mode', async () => {
    let loaded!: () => void;
    const wait = new Promise<void>((resolve) => {
      loaded = resolve;
    });
    const load = vi.fn(() => wait);
    Object.defineProperty(document, 'fonts', { configurable: true, value: { load } });
    const { container } = render(
      <RangeChart
        window={window}
        series={series}
        comparison={{ name: 'Yesterday', points }}
        height={130}
        label="Latency"
        onSelect={vi.fn()}
      />
    );
    expect(load.mock.calls).toEqual(CHART_FONT_FACES.map((face) => [face]));
    expect(container.querySelector('.vega-chart[aria-busy]')).toHaveStyle({ minHeight: '250px' });
    expect(container.querySelector('.vega-chart svg')).toBeNull();
    await act(async () => loaded());
    const brush = await screen.findByTestId('range-brush');
    const svg = container.querySelector('.vega-chart svg');
    expect(svg).toHaveAttribute('width', '640');
    expect(brush).toHaveStyle({ height: '130px' });
    expect(svg?.querySelector('g')).toHaveAttribute(
      'transform',
      `translate(${parseFloat(brush.style.left)},${parseFloat(brush.style.top)})`
    );
    expect(svg?.querySelector('.role-axis-label text')).toHaveAttribute(
      'font-family',
      DESIGN_CHART_FONT
    );
    expect(svg?.querySelector('.role-axis-label text')).toHaveAttribute('font-size', '10px');
    expect(svg?.querySelectorAll('.role-legend-label text')).toHaveLength(3);
    expect(svg?.querySelector('.mark-line path')).toHaveAttribute(
      'stroke',
      DESIGN_CHART_COLORS.light.series[0]
    );
    expect(svg?.querySelector('[stroke-dasharray="4,3"]')).not.toBeNull();
    expect(svg?.querySelector('.mark-symbol.role-mark')).toBeNull();
    await act(async () => {
      document.documentElement.classList.add('dark');
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await waitFor(() => {
      const chart = container.querySelector('.vega-chart svg');
      expect(chart?.querySelector('.role-axis-label text')).toHaveAttribute(
        'fill',
        DESIGN_CHART_COLORS.dark.inkMid
      );
      expect(chart?.querySelector('.mark-line path')).toHaveAttribute(
        'stroke',
        DESIGN_CHART_COLORS.dark.series[0]
      );
    });
  });

  it('draws a monitor threshold and firing band with local interpreted SVG and no external actions', async () => {
    const colors = DESIGN_CHART_COLORS.dark;
    const spec = valueChartSpec({
      window,
      name: 'Errors',
      points,
      limit: 2,
      colors,
      spans: [{ ...window, kind: 'firing' }],
    });
    const target = document.createElement('div');
    const overridden = {
      ...spec,
      config: { font: 'serif' },
      usermeta: { embedOptions: { renderer: 'canvas', ast: false, actions: true } },
    };
    const result = await drawPlot(target, overridden, withPlotTooltips(chartProfile('dark')));
    try {
      expect(result.embedOptions).toMatchObject({
        ast: true,
        actions: false,
        renderer: 'svg',
        config: { font: DESIGN_CHART_FONT, mark: { tooltip: { content: 'encoding' } } },
      });
      expect(result.view.height()).toBe(96);
      expect(target.querySelector(`.mark-rect [fill="${colors.status}"]`)).not.toBeNull();
      expect(target.querySelector(`.mark-rule [stroke="${colors.status}"]`)).not.toBeNull();
      await expect(result.view.loader().http('https://example.invalid/data', {})).rejects.toThrow(
        'Remote data loading is disabled'
      );
    } finally {
      result.finalize();
    }
  });

  it('finalizes a plot with no drawable samples and uses its supplied empty state', async () => {
    const finalize = vi.spyOn(View.prototype, 'finalize');
    const spec = valueChartSpec({
      window,
      name: 'Count',
      points: [{ at: from, value: null }],
      limit: null,
      colors: DESIGN_CHART_COLORS.light,
    });
    render(<Plot spec={spec} emptyFallback={<span>Empty plot</span>} />);
    await act(() => vi.dynamicImportSettled());
    expect(await screen.findByText('Empty plot')).toBeInTheDocument();
    expect(finalize).toHaveBeenCalled();
  });
});
