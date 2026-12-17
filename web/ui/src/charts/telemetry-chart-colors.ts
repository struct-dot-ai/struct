import type { SemanticRole } from '../dashboards/dashboard-v1';
import type { StructChartColorName } from './chartDesign';

/**
 * Keep authored outcomes distinct from ordinary categories and neutral baselines.
 */
export const roleColors: Record<SemanticRole, StructChartColorName> = {
  primary: 'teal',
  secondary: 'blue',
  tertiary: 'amber',
  other: 'gray',
  baseline: 'gray',
  threshold: 'red',
  error: 'red',
  warning: 'red-soft',
  critical: 'red-strong',
  ok: 'green',
  event: 'gray-strong',
};

/**
 * The palette name a role's text draws in: a reference line's label, a breached
 * stat's value. Text a reader needs is 4.5:1 or more on the sheet and on a raised
 * surface in both modes, so a role whose colour is lighter than that writes in the
 * nearest readable shade. Red text uses the strong shade on panel surfaces.
 */
export const roleTextColors: Record<SemanticRole, StructChartColorName> = {
  primary: 'teal',
  secondary: 'blue',
  tertiary: 'gray-strong',
  other: 'gray-strong',
  baseline: 'gray-strong',
  threshold: 'red-strong',
  error: 'red-strong',
  warning: 'red-strong',
  critical: 'red-strong',
  ok: 'green',
  event: 'gray-strong',
};

export const seriesDashPatterns = [
  [1, 0],
  [6, 3],
  [2, 2],
  [9, 2, 2, 2],
  [1, 3],
  [10, 4],
];
