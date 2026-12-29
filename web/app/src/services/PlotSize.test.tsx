import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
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

  it('keeps a step per category as the height of a chart that sets only its width', async () => {
    const own = { ...LONG_LABELS, width: 300 };
    expect(await drawnIn(1200, own)).toMatchObject({ plotWidth: 300, plotHeight: 4 * 20 });
    cleanup();
    expect(await drawnIn(460, own)).toMatchObject({ width: 460, plotHeight: 4 * 20 });
  });

  it('leaves a chart that sizes itself as it is written', async () => {
    const own = { ...LINE, width: 700, height: 200, autosize: { type: 'none' } };
    expect(await drawnIn(450, own)).toMatchObject({ width: 700, height: 200 });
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
    const drawn = await drawnIn(360, spec);
    expect(drawn).toMatchObject({ plotWidth: 260, plotHeight: 160 });
    expect(drawn.width).toBeLessThan(360);
    cleanup();
    expect(await drawnIn(900, spec)).toEqual(drawn);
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

describe('a click on a chart', () => {
  it.each(['line', 'area'])('gives the sample of a %s nearest the pointer', async (mark) => {
    const onPointClick = vi.fn();
    column = 519;
    const [layer] = PANEL.layer;
    render(<Plot spec={{ ...PANEL, layer: [{ ...layer, mark }] }} onPointClick={onPointClick} />);
    await settled();
    const path = document.querySelector(`.mark-${mark} path`)!;
    const xs = [...path.getAttribute('d')!.matchAll(/[ML]\s*(-?[\d.]+)/g)].map(([, left]) =>
      Number(left)
    );
    let offset = 0;
    for (let node = path.parentElement; node; node = node.parentElement) {
      offset += Number(
        /translate\((-?[\d.]+)/.exec(node.getAttribute('transform') ?? '')?.[1] ?? 0
      );
    }
    for (const index of [9, 4, 0]) {
      fireEvent.click(path, { clientX: offset + xs[index] + 3 });
      await waitFor(() => expect(onPointClick).toHaveBeenLastCalledWith(rowAt(index)));
    }
    fireEvent.click(document.querySelector('.vega-chart svg')!);
    expect(onPointClick).toHaveBeenCalledTimes(3);
  });
});

const rowAt = (index: number) => expect.objectContaining({ value: index + 1 }) as unknown;
