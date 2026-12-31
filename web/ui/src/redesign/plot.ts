import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { chartFontsReady, chartFontsSettled, PLOT_SIZE, type ChartMode } from './chartProfile';
import { followColumn } from './plotColumn';
import { legendEntryCount, legendForWidth, legendRefitLabelLimit } from './plotLegend';
import {
  chartLayout,
  drawWidthFor,
  type NarrowFix,
  nextNarrowFix,
  sizeForWidth,
  withFallbackSize,
} from './plotSize';

export * from './plotColumn';
export * from './plotLegend';
export * from './plotSize';

export type PlotBounds = { left: number; top: number; width: number; height: number };
export type PlotView = {
  origin(): [number, number];
  padding(): number | { left?: number; top?: number; right?: number };
  width(): number;
  height(): number;
  scenegraph(): object;
  container(): HTMLElement | null;
};

export const VEGA_LITE_SCHEMA = 'https://vega.github.io/schema/vega-lite/v6.json';
export const PLOT_OPTIONS = { ast: true, actions: false, renderer: 'svg' } as const;

export function withoutOwnConfig(spec: Record<string, unknown>): Record<string, unknown> {
  const { usermeta, ...rest } = spec;
  delete rest.config;
  if (typeof usermeta !== 'object' || usermeta === null || !('embedOptions' in usermeta)) {
    return usermeta === undefined ? rest : { ...rest, usermeta };
  }
  const ownMeta: Record<string, unknown> = { ...usermeta };
  delete ownMeta.embedOptions;
  return Object.keys(ownMeta).length > 0 ? { ...rest, usermeta: ownMeta } : rest;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null;
}

/**
 * Whether a scenegraph node placed at least one data mark item. Axes, legends
 * and titles are marks with their own roles, so they don't count, and neither
 * does an item Vega marks `defined: false` (a point it can't place, such as a
 * null or text value on a number axis).
 */
function placedMarks(node: unknown): boolean {
  if (!isRecord(node)) {
    return false;
  }
  const children: unknown[] = Array.isArray(node.items) ? node.items : [];
  if (typeof node.marktype === 'string' && node.marktype !== 'group') {
    return (
      node.role === 'mark' && children.some((item) => isRecord(item) && item.defined !== false)
    );
  }
  return children.some(placedMarks);
}

/** The drawn SVG's width and height (0 when there is none). */
export function drawnSvgSize(view: PlotView): { width: number; height: number } {
  const svg = view.container()?.querySelector('svg');
  return {
    width: Number(svg?.getAttribute('width') ?? 0),
    height: Number(svg?.getAttribute('height') ?? 0),
  };
}

/**
 * Whether the chart came out 0 px wide or 0 px tall: the drawn SVG (or none),
 * or, for a single or layered view, its plot area. A multi-panel chart's
 * top-level width and height are 0 by design, so only its SVG counts.
 */
export function drewZeroSize(view: PlotView, multiPanel = false): boolean {
  const { width, height } = drawnSvgSize(view);
  if (!(width > 0 && height > 0)) {
    return true;
  }
  return !multiPanel && !(view.width() > 0 && view.height() > 0);
}

/**
 * The datum under a click. A line or area is one path whose own datum is its first sample, so a
 * click on one resolves to the sample of that path nearest the pointer along x.
 */
export function clickedSample(
  view: PlotView,
  event: unknown,
  item: unknown
): Record<string, unknown> | null {
  if (!isRecord(item)) {
    return null;
  }
  const mark = isRecord(item.mark) ? item.mark : null;
  if (!mark || (mark.marktype !== 'line' && mark.marktype !== 'area')) {
    return isRecord(item.datum) ? item.datum : null;
  }
  const container = view.container();
  if (!container || !isRecord(event) || typeof event.clientX !== 'number') {
    return null;
  }
  let x = event.clientX - container.getBoundingClientRect().left - plotBounds(view).left;
  let { group } = mark;
  while (isRecord(group)) {
    x -= typeof group.x === 'number' ? group.x : 0;
    group = isRecord(group.mark) ? group.mark.group : null;
  }
  let nearest: Record<string, unknown> | null = null;
  let distance = Infinity;
  for (const sample of Array.isArray(mark.items) ? mark.items : []) {
    if (isRecord(sample) && isRecord(sample.datum) && typeof sample.x === 'number') {
      const away = Math.abs(sample.x - x);
      if (away < distance) {
        [nearest, distance] = [sample.datum, away];
      }
    }
  }
  return nearest;
}

/**
 * The width a chart at its own size takes without its top legend: its plot, the axes to its left
 * and its right padding. It grows to hold a legend wider than that. The left padding is left out,
 * as it is from where Vega says a legend ends.
 */
export function chartOwnWidth(view: PlotView): number {
  const padding = view.padding();
  return (
    view.origin()[0] + view.width() + (typeof padding === 'number' ? padding : (padding.right ?? 0))
  );
}

/** A key for a spec's content: the same for equal specs, whatever their key order. */
function contentKey(value: unknown): string {
  if (Array.isArray(value)) {
    return `[${value.map(contentKey).join(',')}]`;
  }
  if (typeof value === 'object' && value !== null) {
    const entries = Object.entries(value as Record<string, unknown>)
      .filter(([, child]) => child !== undefined)
      .sort(([a], [b]) => a.localeCompare(b, 'en'));
    return `{${entries.map(([key, child]) => `${JSON.stringify(key)}:${contentKey(child)}`).join(',')}}`;
  }
  return JSON.stringify(value) ?? 'null';
}

function pageMode(): ChartMode {
  return document.documentElement.classList.contains('dark') ? 'dark' : 'light';
}

export function useChartMode() {
  const [mode, setMode] = useState(pageMode);
  useEffect(() => {
    const checkMode = () => setMode(pageMode());
    checkMode();
    const observer = new MutationObserver(checkMode);
    observer.observe(document.documentElement, { attributes: true, attributeFilter: ['class'] });
    return () => observer.disconnect();
  }, []);
  return mode;
}

export function usePlotState<T extends object>(spec: T) {
  const mode = useChartMode();
  const [column, setColumn] = useState<number | null>(null);
  const [renderError, setRenderError] = useState<string | null>(null);
  const [drawn, setDrawn] = useState<{ specKey: string; problem: 'empty' | 'zeroSize' } | null>(
    null
  );
  const specKey = useMemo(() => contentKey(spec), [spec]);
  const specJson = useMemo(() => JSON.stringify(spec), [spec]);
  const content = useMemo(() => JSON.parse(specJson) as T & Record<string, unknown>, [specJson]);
  const problem = drawn?.specKey === specKey ? drawn.problem : null;
  useEffect(() => setRenderError(null), [specKey]);
  return {
    mode,
    column,
    setColumn,
    content,
    specKey,
    problem,
    setDrawn,
    renderError,
    setRenderError,
  };
}

/**
 * A chart's size in its column (see `plotSize`): the spec to draw, the width its legend is sized
 * for, and `fitPlot`, which looks at a finished draw and says whether it asked for another one that
 * suits the column better. A chart drawn at its own plot width (`keepsWidth`) fits its legend
 * first, so it isn't narrowed to the column, and its plot stretched, for the legend's sake.
 */
export function usePlotSize(
  content: Record<string, unknown>,
  specKey: string,
  column: number | null,
  zeroSize: boolean
) {
  const [narrow, setNarrow] = useState<{
    specKey: string;
    column: number | null;
    fix: NarrowFix;
  } | null>(null);
  const layout = useMemo(() => chartLayout(content), [content]);
  const fix = narrow?.specKey === specKey && narrow.column === column ? narrow.fix : null;
  const drawWidth = drawWidthFor(content, column, fix);
  const fullHeight = fix?.fullHeight === true;
  const plotWidth =
    layout === 'explicit' && !zeroSize && typeof content.width === 'number' ? content.width : null;
  const sized = useMemo(
    () => (zeroSize ? withFallbackSize(content) : sizeForWidth(content, drawWidth, { fullHeight })),
    [content, drawWidth, fullHeight, zeroSize]
  );
  const fitPlot = useCallback(
    (view: PlotView) => {
      const { width } = drawnSvgSize(view);
      let next: NarrowFix | null = null;
      if (drawWidth !== null) {
        next = nextNarrowFix(
          fix,
          { width, plotWidth: view.width(), plotHeight: view.height() },
          content
        );
      } else if (layout === 'explicit' && fix === null && column !== null && width > column) {
        // Its plot fit the column, but not with its axes around it.
        next = { columnWidth: true };
      }
      if (next === null) return false;
      setNarrow({ specKey, column, fix: next });
      return true;
    },
    [column, content, drawWidth, fix, layout, specKey]
  );
  return {
    sized,
    legendWidth: drawWidth ?? plotWidth ?? undefined,
    keepsWidth: drawWidth === null && plotWidth !== null,
    fitPlot,
  };
}

export function usePlotLegend(
  content: Record<string, unknown>,
  specKey: string,
  column: number | null,
  width = Math.min(column ?? PLOT_SIZE.width, PLOT_SIZE.width),
  refit = legendRefitLabelLimit
) {
  const [fit, setFit] = useState<{ specKey: string; width: number; labelLimit: number } | null>(
    null
  );
  const entries = useMemo(() => legendEntryCount(content), [content]);
  const fitted = fit?.specKey === specKey && fit.width === width ? fit.labelLimit : null;
  const sizing = useMemo(() => {
    const initial = legendForWidth(width, entries);
    return fitted === null ? initial : { ...initial, labelLimit: fitted };
  }, [width, entries, fitted]);
  const fitLegend = useCallback(
    (view: PlotView, drawnWidth: number) => {
      if (fitted !== null) return false;
      const labelLimit = refit(view, view.container(), {
        width: drawnWidth,
        labelLimit: sizing.labelLimit,
      });
      if (labelLimit === null) return false;
      setFit({ specKey, width, labelLimit });
      return true;
    },
    [fitted, refit, sizing, specKey, width]
  );
  return { sizing, fitLegend };
}

export function hasPlotMarks(view: PlotView) {
  const scene = view.scenegraph();
  return placedMarks('root' in scene ? scene.root : scene);
}

function plotBounds(view: PlotView): PlotBounds {
  const [x, y] = view.origin();
  const padding = view.padding();
  return {
    left: x + (typeof padding === 'number' ? padding : (padding.left ?? 0)),
    top: y + (typeof padding === 'number' ? padding : (padding.top ?? 0)),
    width: view.width(),
    height: view.height(),
  };
}

type PlotFrame = {
  spec: object | null;
  config: object;
  visible: boolean;
  interactive: boolean;
  setColumn: (width: number) => void;
  placeholderHeight?: number;
  className?: string;
};

export function usePlotFrame<V extends PlotView>({
  spec,
  config,
  visible,
  interactive,
  setColumn,
  placeholderHeight,
  className,
}: PlotFrame) {
  const wrapperRef = useRef<HTMLDivElement>(null);
  const [fontsReady, setFontsReady] = useState(chartFontsSettled);
  const [columnChecked, setColumnChecked] = useState(false);
  const [lastDraw, setLastDraw] = useState<{
    view: V;
    drewSpec: object | null;
    drewConfig: string;
    hidden: boolean;
    count: number;
  } | null>(null);
  const [shownDraw, setShownDraw] = useState({ count: 0, height: 0 });
  const configKey = useMemo(() => contentKey(config), [config]);

  useEffect(() => {
    if (fontsReady) return;
    let active = true;
    void chartFontsReady().then(() => {
      if (active) setFontsReady(true);
    });
    return () => {
      active = false;
    };
  }, [fontsReady]);

  useLayoutEffect(() => {
    const element = wrapperRef.current;
    if (!visible || element === null) return;
    const stop = followColumn(element, setColumn);
    setColumnChecked(true);
    return stop;
  }, [visible, setColumn]);

  useEffect(() => {
    const element = wrapperRef.current;
    if (!lastDraw?.hidden || element === null || typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver(() => {
      if (element.getClientRects().length > 0) {
        observer.disconnect();
        const { height } = element.getBoundingClientRect();
        setShownDraw(({ count }) => ({ count: count + 1, height }));
      }
    });
    observer.observe(element);
    return () => observer.disconnect();
  }, [lastDraw]);

  const onDraw = useCallback(
    ({ view }: { view: V }) =>
      setLastDraw({
        view,
        drewSpec: spec,
        drewConfig: configKey,
        hidden: wrapperRef.current?.getClientRects().length === 0,
        count: shownDraw.count,
      }),
    [configKey, shownDraw.count, spec]
  );
  const ready = fontsReady && columnChecked;
  const held = ready && lastDraw !== null && lastDraw.count !== shownDraw.count;
  const view =
    lastDraw?.drewSpec === spec && lastDraw.drewConfig === configKey ? lastDraw.view : null;
  const plot =
    interactive && ready && view && view.width() > 0 && view.height() > 0 ? plotBounds(view) : null;
  const wrapper = {
    ref: wrapperRef,
    className: [
      'vega-chart w-full overflow-x-auto [letter-spacing:normal] print:overflow-visible print:[&_svg]:h-auto print:[&_svg]:max-w-full',
      interactive && 'relative touch-pan-y [&_svg]:cursor-crosshair',
      className,
    ]
      .filter(Boolean)
      .join(' '),
    'aria-busy': ready ? undefined : true,
    style: ready && !held ? undefined : { minHeight: held ? shownDraw.height : placeholderHeight },
  };
  return {
    wrapper,
    ready,
    onDraw,
    plot,
    key: shownDraw.count,
    view: lastDraw?.view,
    currentView: lastDraw?.hidden ? null : view,
  };
}
