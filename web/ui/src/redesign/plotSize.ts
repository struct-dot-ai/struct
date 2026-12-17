import { PLOT_SIZE } from './chartProfile';

/** The height a chart that came out 0 px on a side is drawn again at. */
export const MIN_CHART_HEIGHT = 320;

/**
 * Room for the axes, padding and title around a plot, for the placeholder of
 * a chart whose numeric height is its plot height.
 */
const AXES_HEIGHT_ESTIMATE = 120;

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
