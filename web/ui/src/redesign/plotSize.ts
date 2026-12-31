/**
 * How big a chart is drawn on the page.
 *
 * Charts are laid out at the size they are shown, never drawn large and shrunk with CSS: Vega maps
 * the pointer to data without undoing a CSS scale, so a shrunk layered or area chart shows the
 * wrong tooltip or none. (Print is the exception: there is no pointer on paper, so print CSS
 * shrinks the SVG.)
 */
import { PLOT_SIZE } from './chartProfile';

/** The height a chart that came out 0 px on a side is drawn again at. */
export const MIN_CHART_HEIGHT = 320;

/**
 * A default-size chart narrower than 900 px is `max(240, round(width × 0.42))` tall: 378 at 900,
 * the web profile's height, down to 240 at 571 and below.
 */
const DEFAULT_HEIGHT_RATIO = 0.42;
const MIN_DEFAULT_HEIGHT = 240;

/**
 * The smallest plot, in px on each side, a chart narrowed to its column may come out with. Its
 * title, legend and axes don't shrink with the column, so they can leave the plot too little room
 * (see `NarrowFix`).
 */
const MIN_PLOT_SIZE = 120;

/** How many times the narrowest width for a 120 px plot is tried before the chart's own width. */
const MAX_MIN_WIDTH_TRIES = 3;

/**
 * Room for the axes, padding and title around a plot, for the placeholder of
 * a chart whose numeric height is its plot height.
 */
const AXES_HEIGHT_ESTIMATE = 120;

/**
 * How a chart is drawn again after a draw didn't suit the column. The parts combine, since a plot
 * can come out both too narrow and too short.
 * - `columnWidth`: an explicit-size chart whose plot fit the column but whose axes took it past the
 *   column's edge is narrowed to the column after all;
 * - `fullHeight`: a default-size chart whose plot came out too short is drawn 378 px tall, as it is
 *   at 900 px;
 * - `minWidth`: a chart whose plot came out too narrow is drawn at the narrowest width that gives
 *   it a 120 px plot, and scrolls sideways (`widthTries` counts the attempts);
 * - `ownWidth`: if that still leaves the plot too narrow, or the plot came out wider than the
 *   chart asks for, the chart is drawn at its own width.
 */
export type NarrowFix = {
  columnWidth?: boolean;
  fullHeight?: boolean;
  minWidth?: number;
  widthTries?: number;
  ownWidth?: boolean;
};

/**
 * - `own`: the spec sets `autosize`, a width that isn't a number (such as `"container"` or
 *   `{"step": 20}`), or such a height with no numeric width. Drawn at its own size, never narrowed.
 * - `multiPanel`: concat, facet or repeat. Drawn as written.
 * - `explicit`: a numeric width or height, which is the plot size. A numeric width narrows to the
 *   column whatever the height is.
 * - `default`: the web profile's 900 × 378.
 */
export type ChartLayout = 'multiPanel' | 'own' | 'explicit' | 'default';

type Spec = Record<string, unknown>;

function isRecord(value: unknown): value is Spec {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

/** Whether a spec is a concat, facet or repeat, or a single view faceted by an encoding. */
export function isMultiPanelChart(spec: Spec): boolean {
  const { encoding } = spec;
  return (
    ['hconcat', 'vconcat', 'concat', 'facet', 'repeat'].some((key) => key in spec) ||
    (isRecord(encoding) && ['row', 'column', 'facet'].some((channel) => channel in encoding))
  );
}

export function chartLayout(spec: Spec): ChartLayout {
  if ('autosize' in spec) {
    return 'own';
  }
  if (isMultiPanelChart(spec)) {
    return 'multiPanel';
  }
  const { width, height } = spec;
  if (typeof width === 'number') {
    return 'explicit';
  }
  if (width !== undefined || (height !== undefined && typeof height !== 'number')) {
    return 'own';
  }
  return typeof height === 'number' ? 'explicit' : 'default';
}

const CONTINUOUS_SCALE_TYPES = [
  'linear',
  'log',
  'pow',
  'sqrt',
  'symlog',
  'identity',
  'sequential',
  'time',
  'utc',
  'quantile',
  'quantize',
  'threshold',
];

/** Whether Vega-Lite reads a position channel as categories, with or without a `type`. */
function isCategoryPosition(channel: Spec): boolean {
  const isField = 'field' in channel;
  if (!isField && !('datum' in channel)) {
    return false;
  }
  if (typeof channel.type === 'string') {
    return channel.type === 'nominal' || channel.type === 'ordinal';
  }
  if (!isField) {
    return typeof channel.datum === 'string';
  }
  if (Array.isArray(channel.sort)) {
    return true;
  }
  const { aggregate } = channel;
  const argAggregate = isRecord(aggregate) && ('argmax' in aggregate || 'argmin' in aggregate);
  if (channel.timeUnit || channel.bin || (aggregate && !argAggregate)) {
    return false;
  }
  const scaleType = isRecord(channel.scale) ? channel.scale.type : undefined;
  return !(typeof scaleType === 'string' && CONTINUOUS_SCALE_TYPES.includes(scaleType));
}

function yChannels(spec: Spec): Spec[] {
  const own = isRecord(spec.encoding) && isRecord(spec.encoding.y) ? [spec.encoding.y] : [];
  const layers = Array.isArray(spec.layer) ? spec.layer.filter(isRecord).flatMap(yChannels) : [];
  return [...own, ...layers];
}

const isStep = (size: unknown) => isRecord(size) && 'step' in size;

/** Whether a spec's height is a step per y category. */
function hasStepHeight(spec: Spec): boolean {
  return spec.height === undefined ? yChannels(spec).some(isCategoryPosition) : isStep(spec.height);
}

/**
 * The spec with its own numeric size as its plot size, the axes added around it. The theme's
 * `autosize: fit` would take them out of it instead. A side the spec doesn't set keeps the theme's
 * total, except that Vega-Lite can't fit a side that is a step per category, so that one is `pad`.
 */
function withPlotSize(spec: Spec): Spec {
  if ('autosize' in spec) {
    return spec;
  }
  const ownWidth = typeof spec.width === 'number';
  const ownHeight = typeof spec.height === 'number';
  if (ownWidth ? ownHeight || hasStepHeight(spec) : ownHeight && isStep(spec.width)) {
    return { ...spec, autosize: { type: 'pad' } };
  }
  if (ownWidth || ownHeight) {
    return { ...spec, autosize: { type: ownHeight ? 'fit-x' : 'fit-y', contains: 'padding' } };
  }
  return spec;
}

/**
 * The column width a spec is narrowed to, or `null` when the chart keeps its own size there: a
 * column at least as wide as the chart, a multi-panel or own-size spec, or a column not measured.
 */
function columnForSizing(spec: Spec, column: number | null): number | null {
  const layout = chartLayout(spec);
  if (column === null || (layout !== 'explicit' && layout !== 'default')) {
    return null;
  }
  const natural = typeof spec.width === 'number' ? spec.width : PLOT_SIZE.width;
  return column < natural ? column : null;
}

/** The width to narrow a chart to, after a fix (or `null` for its own width). */
export function drawWidthFor(
  spec: Spec,
  column: number | null,
  fix: NarrowFix | null
): number | null {
  if (fix?.ownWidth) {
    return null;
  }
  if (fix?.minWidth !== undefined) {
    // A numeric `width` is the plot's, so it is no limit on the chart's (see `nextNarrowFix`).
    return typeof spec.width === 'number' ? fix.minWidth : columnForSizing(spec, fix.minWidth);
  }
  return fix?.columnWidth ? column : columnForSizing(spec, column);
}

/** The autosize type a sized spec asks for (the theme's `fit` when it sets none). */
export function autosizeType(autosize: unknown): unknown {
  if (typeof autosize === 'string') {
    return autosize;
  }
  if (typeof autosize === 'object' && autosize !== null && 'type' in autosize) {
    return autosize.type;
  }
  return 'fit';
}

/**
 * The spec as drawn at `width` px (from `drawWidthFor`; `null` for its own width).
 * - A default-size chart is `width` wide and `max(240, round(width × 0.42))` tall, or 378 px with
 *   `fullHeight`.
 * - An explicit-size chart is `width` wide in total and keeps its plot height: a numeric one, or a
 *   step per y category. A width-only chart with a continuous y keeps the theme's total height.
 * - An own-size or multi-panel spec keeps the size it was written with.
 */
export function sizeForWidth(
  spec: Spec,
  width: number | null,
  { fullHeight = false }: { fullHeight?: boolean } = {}
): Spec {
  const layout = chartLayout(spec);
  if (layout === 'explicit' || layout === 'own') {
    const ownSize = withPlotSize(spec);
    if (width === null || layout === 'own') {
      return ownSize;
    }
    const type = autosizeType(ownSize.autosize) === 'fit-y' ? 'fit' : 'fit-x';
    return { ...spec, width, autosize: { type, contains: 'padding' } };
  }
  if (layout === 'default' && width !== null) {
    const scaled = Math.max(MIN_DEFAULT_HEIGHT, Math.round(width * DEFAULT_HEIGHT_RATIO));
    return { ...spec, width, height: fullHeight ? PLOT_SIZE.height : scaled };
  }
  return spec;
}

/**
 * The spec drawn again after it came out 0 px wide or tall: the column's full
 * width and 320 px tall in total.
 */
export function withFallbackSize<T extends Record<string, unknown>>(spec: T) {
  return {
    ...spec,
    width: 'container',
    height: MIN_CHART_HEIGHT,
    autosize: { type: 'fit', contains: 'padding' },
  };
}

/**
 * Room to hold for a chart while it waits to be drawn, so the page doesn't
 * jump: its total height where the spec gives it, its plot height plus room
 * for the axes where the height is the plot's, and the web profile's 378 px
 * otherwise (a multi-panel chart's height isn't known before it is drawn).
 */
export function reservedHeight(sizedSpec: Record<string, unknown>): number {
  const { height, autosize } = sizedSpec;
  if (typeof height !== 'number' || height <= 0) {
    return PLOT_SIZE.height;
  }
  const type = autosizeType(autosize);
  return type === 'pad' || type === 'fit-x' ? height + AXES_HEIGHT_ESTIMATE : height;
}

/**
 * The fix after a narrowed chart's draw, or `null` when its plot had room: too narrow, the next
 * width to try for a 120 px plot (or its own width after `MAX_MIN_WIDTH_TRIES`, or at once when it
 * asks for a plot no wider than that); too short (a default-size chart), the theme's full height.
 * Both can apply at once. A plot wider than the chart asks for means only its legend ran past the
 * column, so the chart goes back to its own width and scrolls.
 *
 * The axes, legend and padding take the same room at any width, so one try is exact, unless the
 * plot was squashed to 0: that only shows that they took at least the whole width. Hence a few.
 */
export function nextNarrowFix(
  fix: NarrowFix | null,
  drawn: { width: number; plotWidth: number; plotHeight: number },
  spec: Spec
): NarrowFix | null {
  const ownPlot = typeof spec.width === 'number' ? spec.width : Infinity;
  if (drawn.plotWidth > ownPlot) {
    return { ...fix, ownWidth: true };
  }
  const tooNarrow = drawn.plotWidth < Math.min(MIN_PLOT_SIZE, ownPlot);
  const tooShort =
    chartLayout(spec) === 'default' && drawn.plotHeight < MIN_PLOT_SIZE && !fix?.fullHeight;
  if (!tooNarrow && !tooShort) {
    return null;
  }
  const next: NarrowFix = { ...fix };
  if (tooShort) {
    next.fullHeight = true;
  }
  if (tooNarrow) {
    const tries = fix?.widthTries ?? 0;
    const width = Math.ceil(drawn.width - Math.max(0, drawn.plotWidth) + MIN_PLOT_SIZE);
    if (ownPlot > MIN_PLOT_SIZE && tries < MAX_MIN_WIDTH_TRIES && width > drawn.width) {
      next.minWidth = width;
      next.widthTries = tries + 1;
    } else {
      next.ownWidth = true;
    }
  }
  return next;
}
