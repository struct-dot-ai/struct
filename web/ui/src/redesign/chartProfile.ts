import { DESIGN_CHART_COLORS } from './chartColors';

export type ChartMode = keyof typeof DESIGN_CHART_COLORS;
export const DESIGN_CHART_FONT = "'Inter Variable', Inter, sans-serif";
export const DESIGN_AREA_OPACITY = 0.14;
export const PLOT_SIZE = { width: 900, height: 378 } as const;

export function chartProfile(mode: ChartMode) {
  const colors = DESIGN_CHART_COLORS[mode];
  const labels = {
    labelFont: DESIGN_CHART_FONT,
    labelFontWeight: 400,
    labelColor: colors.inkMid,
    titleFont: DESIGN_CHART_FONT,
    titleColor: colors.inkMid,
  } as const;
  return {
    background: 'transparent',
    padding: { left: 4, right: 16, top: 4, bottom: 4 },
    autosize: { type: 'fit', contains: 'padding' },
    font: DESIGN_CHART_FONT,
    view: {
      continuousWidth: PLOT_SIZE.width,
      continuousHeight: PLOT_SIZE.height,
      discreteWidth: PLOT_SIZE.width,
      stroke: null,
    },
    axis: {
      ...labels,
      labelFontSize: 10,
      labelPadding: 6,
      titleFontSize: 10,
      titleFontWeight: 400,
      domain: false,
      ticks: false,
      gridColor: colors.hair,
      gridWidth: 1,
      domainColor: colors.edgeStrong,
      tickColor: colors.edgeStrong,
    },
    axisX: {
      domain: true,
      grid: false,
      labelFlush: false,
      titleAnchor: 'start',
      titleAlign: 'left',
      titlePadding: 10,
      titleLineHeight: 14,
    },
    axisY: { grid: true, tickCount: 4 },
    axisTemporal: {
      tickCount: 6,
      format: {
        year: '%Y',
        quarter: '%b',
        month: '%b',
        week: '%b %-d',
        date: '%b %-d',
        hours: '%H:%M',
        minutes: '%H:%M',
        seconds: '%H:%M:%S',
        milliseconds: '%H:%M:%S.%L',
      },
    },
    legend: {
      ...labels,
      orient: 'top',
      labelFontSize: 11,
      titleFontSize: 0,
      titlePadding: 0,
      symbolType: 'stroke',
      symbolSize: 144,
      symbolStrokeWidth: 2,
      symbolBaseFillColor: colors.inkMuted,
      symbolBaseStrokeColor: colors.inkMuted,
      columnPadding: 14,
    },
    mark: { color: colors.series[0] },
    line: { strokeWidth: 1.5, strokeCap: 'round', strokeJoin: 'round' },
    area: { strokeWidth: 1.5 },
    rule: { color: colors.inkMid, strokeWidth: 1 },
    bar: { cornerRadiusEnd: 2, discreteBandSize: { band: 0.65 } },
  } as const;
}

export function withPlotTooltips<T extends { mark?: object }>(profile: T) {
  return {
    ...profile,
    mark: { ...profile.mark, tooltip: { content: 'encoding' as const } },
  };
}

/**
 * The app's faces the web profile draws with, as CSS font shorthands for
 * `document.fonts.load`: Inter, one variable file, at regular for text,
 * medium for facet headers and semibold for titles.
 */
export const CHART_FONT_FACES = [
  '400 10px "Inter Variable"',
  '500 12px "Inter Variable"',
  '600 13px "Inter Variable"',
] as const;

/** Longest a chart waits for its font before drawing with a fallback. */
const FONT_WAIT_MS = 3000;

/** One wait per font set, shared by every chart on the page. */
const fontWaits = new WeakMap<FontFaceSet, Promise<void>>();
const settledFontSets = new WeakSet<FontFaceSet>();

/**
 * Resolves once the chart's faces have loaded, so Vega measures and lays
 * out text with the font it draws. A face that fails to load, or takes longer
 * than a few seconds, does not hold the chart back. The wait is shared, so
 * only the first chart on a page waits.
 */
export function chartFontsReady(): Promise<void> {
  if (!('fonts' in document)) {
    return Promise.resolve();
  }
  const fonts = document.fonts;
  const cached = fontWaits.get(fonts);
  if (cached !== undefined) {
    return cached;
  }
  let timer: ReturnType<typeof setTimeout> | undefined;
  const timeout = new Promise<void>((resolve) => {
    timer = setTimeout(resolve, FONT_WAIT_MS);
  });
  const loaded = Promise.all(CHART_FONT_FACES.map((face) => fonts.load(face))).then(
    () => undefined,
    () => undefined
  );
  const wait = Promise.race([loaded, timeout]).finally(() => {
    clearTimeout(timer);
    settledFontSets.add(fonts);
  });
  fontWaits.set(fonts, wait);
  return wait;
}

/** Whether the font wait has already finished, so a chart can draw on its first render. */
export function chartFontsSettled(): boolean {
  return !('fonts' in document) || settledFontSets.has(document.fonts);
}
