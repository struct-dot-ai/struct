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
  status: string;
  statusStrong: string;
  statusSoft: string;
  statusFaint: string;
  agent: string;
  /** The series ramp, `--series-0` to `--series-7`. */
  series: readonly string[];
};

export const DESIGN_CHART_COLORS: Readonly<Record<'light' | 'dark', DesignChartColors>> = {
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
    status: '#c03030',
    statusStrong: '#7f1212',
    statusSoft: '#d4695e',
    statusFaint: '#dda39c',
    agent: '#eb711f',
    series: [
      '#16161a',
      '#8a8a85',
      '#c4c4be',
      '#5c5c62',
      '#a9a9b0',
      '#d6d6d1',
      '#3b3b43',
      '#b8b8b2',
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
    status: '#f16562',
    statusStrong: '#ff988c',
    statusSoft: '#bb4a48',
    statusFaint: '#852d2c',
    agent: '#eb711f',
    series: [
      '#f2f2f7',
      '#a1a1a5',
      '#dddde2',
      '#8e8e92',
      '#c9c9cd',
      '#7b7b7f',
      '#b5b5b9',
      '#69696d',
    ],
  },
};
