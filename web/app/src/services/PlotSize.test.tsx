import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { Route, Routes, useLocation } from 'react-router-dom';
import { dashboardListFixture } from 'struct-web-ui/fixtures';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { DashboardPage } from '../dashboards/DashboardsPage';
import { json, renderSignedIn, stubServer } from '../test/server';
import * as drawing from './plot';
import { Plot } from './RangeChart';

// These draw with the real vega-embed, so they see the size and marks a chart ends up with.

const at = (minutes: number) => Date.UTC(2026, 0, 1, 10, minutes);
const rows = Array.from({ length: 10 }, (_, i) => ({ at: at(i), value: i + 1, limit: 5 }));
const x = { field: 'at', type: 'temporal' };
const y = { field: 'value', type: 'quantitative', title: 'Errors per minute' };
const LINE = { data: { values: rows }, mark: 'line', encoding: { x, y } };
/** What a dashboard's chart panel asks for: a plot height and no width. */
const PANEL = {
  height: 154,
  layer: [{ data: { values: rows }, mark: 'line', encoding: { x, y } }],
};
const BARS = {
  data: { values: ['checkout', 'payments', 'search'].map((name, i) => ({ name, errors: 9 - i })) },
  mark: 'bar',
  encoding: {
    x: { field: 'name', type: 'nominal' },
    y: { field: 'errors', type: 'quantitative' },
  },
};
/** Bars on a category y axis with 40-character labels. */
const LONG_LABELS = {
  data: {
    values: ['checkout', 'payments', 'search', 'ledger'].map((name, i) => ({
      name: `${name}-gateway`.padEnd(40, '-'),
      errors: 9 - i,
    })),
  },
  mark: 'bar',
  encoding: {
    x: { field: 'errors', type: 'quantitative' },
    y: { field: 'name', type: 'nominal' },
  },
};

/** A line whose y axis takes at least `minExtent` px of its width. */
const wideAxis = (minExtent: number) => ({
  ...LINE,
  encoding: { x, y: { ...y, axis: { minExtent } } },
});

const observers = new Set<() => void>();
let column = 0;

/** Gives every chart's column a new width, as a browser reports it. */
function resizeColumn(width: number) {
  column = width;
  act(() => observers.forEach((report) => report()));
}

beforeEach(() => {
  vi.stubGlobal(
    'ResizeObserver',
    class {
      private readonly report: () => void;
      constructor(callback: ResizeObserverCallback) {
        this.report = () =>
          callback([{ contentRect: { width: column } } as ResizeObserverEntry], this);
      }
      observe() {
        observers.add(this.report);
      }
      unobserve() {}
      disconnect() {
        observers.delete(this.report);
      }
    }
  );
  vi.spyOn(HTMLElement.prototype, 'clientWidth', 'get').mockImplementation(() => column);
  vi.spyOn(HTMLElement.prototype, 'getClientRects').mockReturnValue([
    new DOMRect(0, 0, 640, 200),
  ] as unknown as DOMRectList);
});

afterEach(() => {
  cleanup();
  observers.clear();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

/** The drawn chart's size, and its plot's: the root view's background, inside the axes. */
function size() {
  const svg = document.querySelector('.vega-chart svg');
  const plot = /^M0,0h([\d.]+)v([\d.]+)/.exec(
    svg?.querySelector('.role-frame.root path.background')?.getAttribute('d') ?? ''
  );
  return {
    width: Number(svg?.getAttribute('width')),
    height: Number(svg?.getAttribute('height')),
    plotWidth: Number(plot?.[1]),
    plotHeight: Number(plot?.[2]),
  };
}

/** The size once no new draw has come for a while: a draw can ask for another. */
async function settled() {
  let last = '';
  let since = 0;
  await waitFor(
    () => {
      const now = document.querySelector('.vega-chart')?.innerHTML ?? '';
      if (now !== last) [last, since] = [now, Date.now()];
      expect(size().width).toBeGreaterThan(0);
      expect(Date.now() - since).toBeGreaterThan(250);
    },
    { timeout: 4000 }
  );
  return size();
}

async function drawnIn(width: number, spec: object) {
  column = width;
  render(<Plot spec={spec} />);
  return settled();
}

describe('a chart in its column', () => {
  it('fits a dashboard panel, keeps the plot height it asks for, and follows a resize', async () => {
    column = 519;
    render(
      <Plot spec={PANEL} plotOverlay={(bounds) => <div data-testid="overlay" style={bounds} />} />
    );
    const narrow = await settled();
    expect(narrow).toMatchObject({ width: 519, plotHeight: 154 });
    expect(screen.getByTestId('overlay')).toHaveStyle({
      width: `${narrow.plotWidth}px`,
      height: '154px',
    });

    resizeColumn(1078);
    await waitFor(() => expect(size()).toMatchObject({ width: 900, plotHeight: 154 }));
    resizeColumn(320);
    await waitFor(() => expect(size()).toMatchObject({ width: 320, plotHeight: 154 }));
  });

  it('scales the height of a chart that sets no size, down to 240 px', async () => {
    expect(await drawnIn(1200, LINE)).toMatchObject({ width: 900, height: 378 });
    cleanup();
    expect(await drawnIn(720, LINE)).toMatchObject({ width: 720, height: 302 });
    cleanup();
    expect(await drawnIn(450, LINE)).toMatchObject({ width: 450, height: 240 });
  });

  it('keeps a plot size of its own, narrowed only when the chart is wider than the column', async () => {
    const own = { ...BARS, width: 420, height: 200 };
    expect(await drawnIn(640, own)).toMatchObject({ plotWidth: 420, plotHeight: 200 });
    cleanup();
    // The 420 px plot fits 450 px, but not with its axes around it.
    expect(await drawnIn(450, own)).toMatchObject({ width: 450, plotHeight: 200 });
    cleanup();
    expect(await drawnIn(300, own)).toMatchObject({ width: 300, plotHeight: 200 });
  });

  it.each([
    ['a nominal y', LONG_LABELS.encoding.y],
    ['a band scale', { field: 'name', scale: { type: 'band' } }],
  ])('keeps the step per category of %s when only a width is set', async (_, categories) => {
    const own = {
      ...LONG_LABELS,
      width: 300,
      encoding: { ...LONG_LABELS.encoding, y: categories },
    };
    expect(await drawnIn(1200, own)).toMatchObject({ plotWidth: 300, plotHeight: 4 * 20 });
    cleanup();
    expect(await drawnIn(460, own)).toMatchObject({ width: 460, plotHeight: 4 * 20 });
  });

  it('leaves a chart that sizes itself as it is written', async () => {
    const own = { ...LINE, width: 700, height: 200, autosize: { type: 'none' } };
    expect(await drawnIn(450, own)).toMatchObject({ width: 700, height: 200 });
    cleanup();
    const steps = { ...BARS, width: { step: 30 }, height: 100 };
    expect(await drawnIn(60, steps)).toMatchObject({ plotWidth: 3 * 30, plotHeight: 100 });
    cleanup();
    const container = { ...LINE, width: 'container', height: 150 };
    expect(await drawnIn(450, container)).toMatchObject({ width: 450, plotHeight: 150 });
    resizeColumn(300);
    await waitFor(() => expect(size()).toMatchObject({ width: 300, plotHeight: 150 }));
  });

  const cell = { width: 120, height: 80, mark: 'point', encoding: { x, y } };
  const half = { field: 'half', type: 'nominal' };
  const repeated = { x, y: { field: { repeat: 'column' }, type: 'quantitative' } };
  it.each([
    ['hconcat', { hconcat: [cell, cell] }],
    ['vconcat', { vconcat: [cell, cell] }],
    ['concat', { concat: [cell, cell], columns: 1 }],
    ['facet', { facet: { column: half }, spec: cell }],
    ['a row encoding', { ...cell, encoding: { x, y, row: half } }],
    ['repeat', { repeat: { column: ['value', 'at'] }, spec: { ...cell, encoding: repeated } }],
  ])('draws the panels of %s once, at the size they are written with', async (_, spec) => {
    const drawPlot = vi.spyOn(drawing, 'drawPlot');
    const values = rows.map((row, i) => ({ ...row, half: i % 2 }));
    await drawnIn(200, { data: { values }, ...spec });
    const frames = [...document.querySelectorAll('.vega-chart path.background')];
    const cells = frames.filter((path) => path.getAttribute('d')?.startsWith('M0,0h120v80'));
    expect(cells).toHaveLength(2);
    expect(drawPlot).toHaveBeenCalledTimes(1);
  });

  it('fits the legends of a chart with its own width before it narrows the chart', async () => {
    // Vega puts the second legend beside the first, so they start out wider than the chart.
    const values = rows.flatMap((row) =>
      ['eu-west', 'us-east'].map((region) => ({
        ...row,
        region: `checkout in ${region}`,
        version: `release for ${region}`,
      }))
    );
    const spec = {
      ...LINE,
      data: { values },
      encoding: {
        x,
        y,
        color: { field: 'region', type: 'nominal' },
        strokeDash: { field: 'version', type: 'nominal' },
      },
      width: 260,
      height: 160,
    };
    const drawPlot = vi.spyOn(drawing, 'drawPlot');
    // As wide as without its legends, 318 px.
    const drawn = await drawnIn(320, spec);
    expect(drawn).toMatchObject({ width: 318, plotWidth: 260, plotHeight: 160 });
    expect(drawPlot).toHaveBeenCalledTimes(2);
    cleanup();
    expect(await drawnIn(900, spec)).toEqual(drawn);
  });

  it('scrolls to legends too wide for its column without stretching the plot', async () => {
    const channels = ['color', 'fill', 'shape', 'strokeDash', 'opacity'];
    const each = (value: (channel: string) => unknown) =>
      Object.fromEntries(channels.map((channel) => [channel, value(channel)]));
    const values = rows.map((row, i) => ({
      ...row,
      ...each((name) => `${name} of release ${i % 2}`),
    }));
    const legends = each((field) => ({ field, type: 'nominal' }));
    const drawPlot = vi.spyOn(drawing, 'drawPlot');
    const spec = {
      ...LINE,
      data: { values },
      encoding: { x, y, ...legends },
      width: 260,
      height: 160,
    };
    const drawn = await drawnIn(320, spec);
    expect(drawn).toMatchObject({ plotWidth: 260, plotHeight: 160 });
    expect(drawn.width).toBeGreaterThan(320);
    expect(drawPlot).toHaveBeenCalledTimes(4);
  });
});

describe('a plot its column leaves too little room', () => {
  it('is drawn as tall as at 900 px when its title and axes squash it', async () => {
    const spec = {
      ...LINE,
      title: {
        text: 'Errors',
        subtitle: ['Per minute', 'All regions', 'Cards only', 'No retries'],
      },
      encoding: { x: { ...x, axis: { title: ['10:00 to 10:10 UTC', 'Checkout'] } }, y },
    };
    const { width, height, plotHeight } = await drawnIn(450, spec);
    expect([width, height]).toEqual([450, 378]);
    expect(plotHeight).toBeGreaterThanOrEqual(120);
  });

  it.each([260, 150])('scrolls at the width that leaves it 120 px, in %i px', async (width) => {
    const drawn = await drawnIn(width, LONG_LABELS);
    expect(drawn.width).toBeGreaterThan(260);
    expect(drawn.width).toBeLessThan(900);
    expect(drawn.plotWidth).toBeGreaterThanOrEqual(115);
    expect(drawn.plotWidth).toBeLessThanOrEqual(135);
  });

  it('takes no more than 120 px of the plot width a chart asks for', async () => {
    const drawPlot = vi.spyOn(drawing, 'drawPlot');
    const drawn = await drawnIn(150, { ...wideAxis(220), width: 300, height: 200 });
    expect(drawn).toMatchObject({ plotWidth: 120, plotHeight: 200 });
    expect(drawn.width).toBeLessThan(220 + 120 + 60);
    expect(drawPlot).toHaveBeenCalledTimes(4);
    cleanup();
    expect(await drawnIn(80, { ...wideAxis(220), width: 100, height: 200 })).toMatchObject({
      plotWidth: 100,
    });
    expect(drawPlot).toHaveBeenCalledTimes(4 + 2);
  });

  it('stops after three wider widths, and starts again for a new column or chart', async () => {
    const drawPlot = vi.spyOn(drawing, 'drawPlot');
    const drawn = async (count: number, expected: object) => {
      await waitFor(() => expect(drawPlot).toHaveBeenCalledTimes(count), { timeout: 4000 });
      expect(await settled()).toMatchObject(expected);
      expect(drawPlot).toHaveBeenCalledTimes(count);
    };
    column = 150;
    const { rerender } = render(<Plot spec={wideAxis(700)} />);
    // The column, three widths that leave no plot, then the chart's own width.
    await drawn(5, { width: 900, height: 378 });
    resizeColumn(640);
    await drawn(8, { plotWidth: 120 });
    expect(size().width).toBeLessThan(900);
    resizeColumn(150);
    await drawn(13, { width: 900, height: 378 });
    rerender(<Plot spec={LINE} />);
    await drawn(15, { width: 180, height: 240 });
  });

  it('is drawn 320 px tall when it comes out 0 px tall', async () => {
    // The rule's `y` has no type, so Vega-Lite reads it as categories and splits the y scale.
    const spec = {
      data: { values: rows },
      layer: [
        { mark: 'line', encoding: { y } },
        { mark: 'rule', encoding: { y: { field: 'limit' } } },
      ],
      encoding: { x },
    };
    expect(await drawnIn(1200, spec)).toMatchObject({ height: 320 });
  });
});

/** The nth line or area drawn, and where each of its samples is across the page. */
function samplesOf(mark: string, nth = 0) {
  const path = document.querySelectorAll(`.role-mark.mark-${mark} path`)[nth];
  let offset = 0;
  for (let node = path.parentElement; node; node = node.parentElement) {
    offset += Number(/translate\((-?[\d.]+)/.exec(node.getAttribute('transform') ?? '')?.[1] ?? 0);
  }
  const xs = [...path.getAttribute('d')!.matchAll(/[ML]\s*(-?[\d.]+)/g)];
  return { path, xs: xs.map(([, left]) => offset + Number(left)) };
}

function Location() {
  const { pathname, search } = useLocation();
  return <output>{pathname + decodeURIComponent(search)}</output>;
}

describe('a click on a chart', () => {
  it.each(['line', 'area'])('gives the sample of a %s nearest the pointer', async (mark) => {
    const onPointClick = vi.fn();
    column = 519;
    const [layer] = PANEL.layer;
    render(<Plot spec={{ ...PANEL, layer: [{ ...layer, mark }] }} onPointClick={onPointClick} />);
    await settled();
    const { path, xs } = samplesOf(mark);
    for (const index of [9, 4, 0]) {
      fireEvent.click(path, { clientX: xs[index] + 3 });
      await waitFor(() => expect(onPointClick).toHaveBeenLastCalledWith(rowAt(index)));
    }
    fireEvent.click(document.querySelector('.vega-chart svg')!);
    expect(onPointClick).toHaveBeenCalledTimes(3);
  });

  it('gives the sample of a line in the second of two panels', async () => {
    const onPointClick = vi.fn();
    column = 900;
    const panel = { ...LINE, width: 200, height: 80 };
    render(<Plot spec={{ hconcat: [panel, panel] }} onPointClick={onPointClick} />);
    await settled();
    const { path, xs } = samplesOf('line', 1);
    fireEvent.click(path, { clientX: xs[4] });
    await waitFor(() => expect(onPointClick).toHaveBeenLastCalledWith(rowAt(4)));
  });

  it.each(['line', 'area'])(
    'opens Explore at the clicked sample of a dense %s',
    async (mark) => {
      vi.stubGlobal(
        'IntersectionObserver',
        class {
          constructor(private readonly report: (entries: object[]) => void) {}
          observe() {
            this.report([{ isIntersecting: true }]);
          }
          disconnect() {}
        }
      );
      const iso = (minutes: number) => new Date(at(0) + minutes * 60_000).toISOString();
      const [dashboard] = dashboardListFixture.dashboards;
      const page = `/dashboards/${dashboard.slug}`;
      const range = { start: iso(0), end: iso(120) };
      const query = {
        kind: 'query',
        result: 'time_series',
        step: '1m',
        queries: [{ name: 'n', signal: 'traces', aggregation: 'count()' }],
      };
      const documentText = JSON.stringify({
        format: 'struct.dashboard/v1',
        title: dashboard.title,
        time: { from: range.start, to: range.end },
        queries: { requests: query },
        panels: { Requests: { type: 'chart', layers: [{ query: 'requests', mark }] } },
        layout: [['Requests']],
      });
      const points = Array.from({ length: 120 }, (_, i) => ({
        bucket: iso(i),
        group: '',
        values: { n: 1 + (i % 7) },
      }));
      const answers: Record<string, object> = {
        [`/api${page}`]: { dashboard, version: { version: 3 }, documentText },
        '/api/telemetry/query': {
          ok: true,
          result: { points },
          boundDocument: { ...query, range },
          evalTime: range.end,
        },
        '/api/monitors/firings': { firings: [], hasMore: false, limit: 50, offset: 0 },
      };
      stubServer(({ url }) => json(200, answers[url.split('?')[0]] ?? {}));
      column = 519;
      renderSignedIn(
        <>
          <Routes location={page}>
            <Route path="/dashboards/:dashboardId" element={<DashboardPage />} />
          </Routes>
          <Location />
        </>
      );
      for (const width of [519, 720]) {
        resizeColumn(width);
        await waitFor(() => expect(size().width).toBe(width), { timeout: 4000 });
        // 4 and 6 px apart, so a place a few px off is another sample's.
        for (const index of [0, 60, 118]) {
          const around = { start: iso(index - 2.5), end: iso(index + 2.5) };
          // The page stays, and draws its chart again after each link it opens.
          await waitFor(() => {
            const { path, xs } = samplesOf(mark);
            fireEvent.click(path, { clientX: xs[index] });
            expect(screen.getByRole('status')).toHaveTextContent(JSON.stringify(around));
          });
        }
      }
    },
    20_000
  );
});

const rowAt = (index: number) => expect.objectContaining({ value: index + 1 }) as unknown;
