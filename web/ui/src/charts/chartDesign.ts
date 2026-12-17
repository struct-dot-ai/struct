/**
 * Explore's chart look, in Light and Dark.
 *
 * Series keep the same hue across modes, with brighter shades on dark surfaces.
 * Explicit successes use green. Red marks failures and breached thresholds.
 *
 * The colours are the design's roles (Light and Dark Ink). Vega needs concrete colours, so they
 * are written here.
 */

/** The chart palette's names: 10 colour families, each as `name-soft`, `name` and `name-strong`. */
export const CHART_COLOR_NAMES = [
  'orange-soft',
  'orange',
  'orange-strong',
  'amber-soft',
  'amber',
  'amber-strong',
  'green-soft',
  'green',
  'green-strong',
  'teal-soft',
  'teal',
  'teal-strong',
  'blue-soft',
  'blue',
  'blue-strong',
  'indigo-soft',
  'indigo',
  'indigo-strong',
  'violet-soft',
  'violet',
  'violet-strong',
  'pink-soft',
  'pink',
  'pink-strong',
  'red-soft',
  'red',
  'red-strong',
  'gray-soft',
  'gray',
  'gray-strong',
] as const;

/** A palette name a spec can use as a colour (`"color": "teal"`). */
export type StructChartColorName = (typeof CHART_COLOR_NAMES)[number];
export type StructChartMode = 'light' | 'dark';

// Keep red and green out of automatic scales, even when many groups are returned.
export const WEB_SERIES = [
  'teal',
  'blue',
  'amber',
  'gray-strong',
  'pink',
  'indigo',
  'orange',
  'violet',
] as const satisfies readonly StructChartColorName[];

/** Ordered values gain contrast against the sheet as they increase. */
export const CHART_INTENSITY = {
  light: ['#d5f1ea', '#80d5bf', '#1ca18b', '#006e66', '#004742'],
  dark: ['#183933', '#17584f', '#168d7d', '#46cdb2', '#b3f8df'],
} as const;

/** A heatmap's outcome is chosen by its author. Magnitude only affects the shade. */
export const HEATMAP_INTENSITY = {
  default: CHART_INTENSITY,
  ok: {
    light: ['#d9f5df', '#9bdcae', '#4cb477', '#107b3c', '#064729'],
    dark: ['#183720', '#255b35', '#389554', '#51de81', '#c6fad1'],
  },
  error: {
    light: ['#ffe1dc', '#ffb0a6', '#ec796d', '#c15045', '#7c2c26'],
    dark: ['#402422', '#723632', '#b54b42', '#ff7265', '#ffb9af'],
  },
} as const;

/** The design's colour roles a chart draws with, for one mode. */
export type DesignChartColors = {
  sheet: string;
  raised: string;
  ink: string;
  inkSec: string;
  inkMid: string;
  inkMuted: string;
  inkFaint: string;
  edge: string;
  edgeStrong: string;
  edgeControl: string;
  hair: string;
  bar: string;
  dot: string;
  track: string;
  success: string;
  /** Coral for failed spans and error series. */
  error: string;
  status: string;
  statusStrong: string;
  statusSoft: string;
  statusFaint: string;
  /** Struct Agent's orange. No chart theme colour uses it. */
  agent: string;
  /** The categorical palette, `--series-0` to `--series-7`. */
  series: readonly string[];
};

export const DESIGN_CHART_COLORS: Readonly<Record<StructChartMode, DesignChartColors>> = {
  light: {
    sheet: '#ffffff',
    raised: '#ffffff',
    ink: '#16161a',
    inkSec: '#3b3b43',
    inkMid: '#62626b',
    inkMuted: '#8a8a85',
    inkFaint: '#a3a39e',
    edge: 'rgba(22, 22, 26, 0.08)',
    edgeStrong: 'rgba(22, 22, 26, 0.14)',
    edgeControl: 'rgba(22, 22, 26, 0.28)',
    hair: 'rgba(22, 22, 26, 0.048)',
    bar: '#b9b9b3',
    dot: '#c4c4be',
    track: '#e3e3de',
    success: '#107b3c',
    error: '#c15045',
    status: '#c03030',
    statusStrong: '#7f1212',
    statusSoft: '#d4695e',
    statusFaint: '#dda39c',
    agent: '#eb711f',
    series: [
      '#007d70',
      '#27688d',
      '#b46c05',
      '#686e78',
      '#b04e78',
      '#5265ad',
      '#a05e45',
      '#8751ce',
    ],
  },
  dark: {
    sheet: '#1e1e23',
    raised: '#29292f',
    ink: '#f3f3f0',
    inkSec: '#cecfd4',
    inkMid: '#b2b3b8',
    inkMuted: '#98989d',
    inkFaint: '#737378',
    edge: 'rgba(243, 243, 240, 0.11)',
    edgeStrong: 'rgba(243, 243, 240, 0.185)',
    edgeControl: 'rgba(243, 243, 240, 0.36)',
    hair: 'rgba(243, 243, 240, 0.07)',
    bar: '#6e6f74',
    dot: '#6e6f74',
    track: '#333338',
    success: '#51de81',
    error: '#ff7265',
    status: '#f16562',
    statusStrong: '#ff988c',
    statusSoft: '#bb4a48',
    statusFaint: '#852d2c',
    agent: '#eb711f',
    series: [
      '#36d1bd',
      '#78b9d9',
      '#ffbd57',
      '#adb5c4',
      '#e593b2',
      '#98a9ec',
      '#e1a48a',
      '#c197ff',
    ],
  },
};

function designPalette(mode: StructChartMode): Record<StructChartColorName, string> {
  const colors = DESIGN_CHART_COLORS[mode];
  const named: Partial<Record<StructChartColorName, string>> = {
    green: colors.success,
    'green-strong': mode === 'dark' ? '#b3f5b9' : '#0e532e',
    'green-soft': mode === 'dark' ? '#458f56' : '#92ce9f',
    red: colors.error,
    'red-strong': colors.statusStrong,
    'red-soft': colors.statusSoft,
    gray: colors.bar,
    'blue-strong': mode === 'dark' ? '#b2e1f4' : '#174461',
    'gray-soft': colors.dot,
  };
  WEB_SERIES.forEach((name, index) => {
    const color = colors.series[index];
    named[name] = color;
    if (name !== 'gray-strong') {
      named[`${name}-soft`] = color;
      if (name !== 'blue') {
        named[`${name}-strong`] = color;
      }
    }
  });
  return named as Record<StructChartColorName, string>;
}

export const DESIGN_CHART_PALETTE: Readonly<
  Record<StructChartMode, Readonly<Record<StructChartColorName, string>>>
> = { light: designPalette('light'), dark: designPalette('dark') };

/** The fill under an area's line, as the design draws it. */
export const DESIGN_AREA_OPACITY = 0.14;

/** A vertical fade. Bars use only the first quarter so the entire bar stays legible. */
export function seriesFill(color: string, kind: 'area' | 'bar') {
  return {
    gradient: 'linear' as const,
    x1: 0,
    y1: 0,
    x2: 0,
    y2: kind === 'bar' ? 4 : 1,
    stops: [
      { offset: 0, color },
      { offset: 1, color: 'transparent' },
    ],
  };
}
